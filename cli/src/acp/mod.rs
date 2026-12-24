//! ACP v1 frontend for the CLI's in-process conversations.

mod mapping;
mod mcp;
mod search;
mod trust;

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};

use agent_client_protocol::schema::ProtocolVersion;
use agent_client_protocol::v1::schema as acp;
use agent_client_protocol::v1::ConnectionTo;
use agent_client_protocol::{Agent, Client, Error, ErrorCode, RequestCancellation, Result, Stdio};
use sakanacode_core::client::LlmClient;
use sakanacode_core::protocol::{EventMsg, Op};
use sakanacode_core::session::client::{Conversation, Submitter};
use sakanacode_core::session::store::SessionStore;
use sakanacode_core::session::OpenSessionError;
use sakanacode_core::transcript;
use tokio::sync::Mutex as AsyncMutex;
use tokio::sync::Notify;

use crate::cli::PermissionMode;
use crate::spawn::{self, ClientSettings};

struct Settings {
    client: ClientSettings,
    mode: PermissionMode,
    allow_network: bool,
    engine: Option<String>,
    store: Arc<SessionStore>,
}

#[derive(Default)]
struct State {
    form_elicitation: OnceLock<bool>,
    sessions: Mutex<HashMap<acp::SessionId, Arc<Session>>>,
}

struct Session {
    active: Arc<AsyncMutex<Option<ActiveConversation>>>,
    submitter: Mutex<Option<Submitter>>,
    cwd: PathBuf,
    client: LlmClient,
    cancellation: Mutex<PromptCancellation>,
    cancelled: Notify,
    mcp_warning: Mutex<Option<String>>,
    supports_form: bool,
    resuming: bool,
}

struct ActiveConversation {
    conversation: Conversation,
    root_agent_id: String,
    restored: VecDeque<RestoredInput>,
}

struct RestoredInput {
    text: String,
    try_steering: bool,
    is_cmd: bool,
}

#[derive(Default)]
enum PromptCancellation {
    #[default]
    Idle,
    Waiting {
        requested: bool,
    },
    Running {
        requested: bool,
    },
}

impl PromptCancellation {
    fn requested(&self) -> bool {
        matches!(
            self,
            Self::Waiting { requested: true } | Self::Running { requested: true }
        )
    }

    fn request(&mut self) -> bool {
        match self {
            Self::Idle => false,
            Self::Waiting { requested } => {
                *requested = true;
                false
            }
            Self::Running { requested } => {
                *requested = true;
                true
            }
        }
    }

    fn wait_for_turn(&mut self) {
        *self = Self::Waiting {
            requested: self.requested(),
        };
    }

    fn turn_started(&mut self) -> bool {
        let requested = self.requested();
        *self = Self::Running { requested };
        requested
    }

    fn finish(&mut self) -> bool {
        std::mem::take(self).requested()
    }
}

impl Session {
    fn update_cancellation(&self, update: impl FnOnce(&mut PromptCancellation) -> bool) -> bool {
        let mut cancellation = self.cancellation.lock().unwrap();
        // Serialize the interrupt with clearing this prompt for its successor.
        if update(&mut cancellation) {
            self.interrupt();
        }
        let requested = cancellation.requested();
        if requested {
            self.cancelled.notify_one();
        }
        requested
    }

    fn interrupt(&self) {
        if let Some(submitter) = self.submitter.lock().unwrap().as_ref() {
            submitter.interrupt();
        }
    }

    async fn cancelled(&self) {
        while !self.cancellation.lock().unwrap().requested() {
            self.cancelled.notified().await;
        }
    }

    fn restore_queue(&self, mut active: ActiveConversation) -> Result<ActiveConversation> {
        if self.resuming {
            let records = transcript::read_records(active.conversation.transcript_path())
                .map_err(internal_error)?;
            if let Some(pending) = records.into_iter().rev().find_map(|record| match record {
                transcript::Record::Queue { pending, .. } => Some(pending),
                _ => None,
            }) {
                for input in pending {
                    let payload = serde_json::to_value(&input).map_err(internal_error)?;
                    active.restored.push_back(RestoredInput {
                        text: input.text().to_owned(),
                        try_steering: payload["try_steering"].as_bool().unwrap_or_default(),
                        is_cmd: payload["is_cmd"].as_bool().unwrap_or_default(),
                    });
                }
            }
        }
        Ok(active)
    }

    fn opener(
        &self,
        settings: &Settings,
        id: &acp::SessionId,
    ) -> Result<
        impl Fn() -> std::result::Result<ActiveConversation, OpenSessionError> + Clone + Send + 'static,
    > {
        if self.resuming {
            check_saved_session(&settings.store, &self.cwd, id)?;
        }
        let engine = spawn::resolve_engine(settings.engine.as_deref(), &self.cwd)
            .map_err(internal_error)?
            .builder;
        let cwd = self.cwd.clone();
        let client = self.client.clone();
        let id = id.clone();
        let mode = settings.mode;
        let allow_network = settings.allow_network;
        let store = Arc::clone(&settings.store);
        Ok(move || {
            let agent = spawn::agent_state(
                client.clone(),
                &cwd,
                mode,
                allow_network,
                engine.clone(),
                Arc::clone(&store),
            );
            let root_agent_id = agent.agent_id().to_owned();
            let conversation = Conversation::resume(&id.0, agent)?;
            Ok(ActiveConversation {
                conversation,
                root_agent_id,
                restored: VecDeque::new(),
            })
        })
    }
}

struct Setup {
    cwd: PathBuf,
    additional_directories: Vec<PathBuf>,
    system_prompt: Option<acp::SystemPrompt>,
    mcp_servers: Vec<acp::McpServer>,
    session_id: Option<acp::SessionId>,
}

/// Serve ACP requests on stdio until the client disconnects.
pub(crate) async fn run(
    client: ClientSettings,
    mode: PermissionMode,
    allow_network: bool,
    engine: Option<String>,
    store: Arc<SessionStore>,
) -> anyhow::Result<()> {
    #[cfg(unix)]
    let (mut terminate, mut interrupt, mut hangup) = {
        use tokio::signal::unix::{signal, SignalKind};

        (
            signal(SignalKind::terminate())?,
            signal(SignalKind::interrupt())?,
            signal(SignalKind::hangup())?,
        )
    };
    let settings = Arc::new(Settings {
        client,
        mode,
        allow_network,
        engine,
        store,
    });
    let state = Arc::new(State::default());
    let initialize = Arc::clone(&state);
    let new = Arc::clone(&state);
    let new_settings = Arc::clone(&settings);
    let resume = Arc::clone(&state);
    let resume_settings = Arc::clone(&settings);
    let prompt = Arc::clone(&state);
    let cancel = Arc::clone(&state);
    let serving = Agent
        .v1()
        .name("sakana")
        .on_receive_request(
            async move |request: acp::InitializeRequest, responder, _| {
                let supports_form = request
                    .client_capabilities
                    .elicitation
                    .is_some_and(|capabilities| capabilities.form.is_some());
                if initialize.form_elicitation.set(supports_form).is_err() {
                    return responder.respond_with_error(Error::new(
                        ErrorCode::INVALID_REQUEST,
                        "ACP is already initialized",
                    ));
                }
                responder.respond(
                    acp::InitializeResponse::new(ProtocolVersion::V1)
                        .agent_capabilities(
                            acp::AgentCapabilities::new().session_capabilities(
                                acp::SessionCapabilities::new()
                                    .resume(acp::SessionResumeCapabilities::new()),
                            ),
                        )
                        .agent_info(
                            acp::Implementation::new("sakana", crate::update::VERSION)
                                .title("Sakana Code"),
                        ),
                )
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |mcp::SetupRequest(request): mcp::SetupRequest<acp::NewSessionRequest>,
                        responder,
                        connection| {
                let state = Arc::clone(&new);
                let settings = Arc::clone(&new_settings);
                connection.spawn(async move {
                    let result = open_session(
                        state,
                        settings,
                        Setup {
                            cwd: request.cwd,
                            additional_directories: request.additional_directories,
                            system_prompt: request.system_prompt,
                            mcp_servers: request.mcp_servers,
                            session_id: None,
                        },
                    )
                    .await
                    .map(acp::NewSessionResponse::new);
                    responder.respond_with_result(result)
                })
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |mcp::SetupRequest(request): mcp::SetupRequest<
                acp::ResumeSessionRequest,
            >,
                        responder,
                        connection| {
                let state = Arc::clone(&resume);
                let settings = Arc::clone(&resume_settings);
                connection.spawn(async move {
                    let result = open_session(
                        state,
                        settings,
                        Setup {
                            cwd: request.cwd,
                            additional_directories: request.additional_directories,
                            system_prompt: request.system_prompt,
                            mcp_servers: request.mcp_servers,
                            session_id: Some(request.session_id),
                        },
                    )
                    .await
                    .map(|_| acp::ResumeSessionResponse::new());
                    responder.respond_with_result(result)
                })
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |request: acp::PromptRequest, responder, connection| {
                let session = match prompt.session(&request.session_id) {
                    Ok(session) => session,
                    Err(error) => return responder.respond_with_error(error),
                };
                let Ok(mut active) = Arc::clone(&session.active).try_lock_owned() else {
                    return responder.respond_with_error(Error::new(
                        ErrorCode::INVALID_REQUEST,
                        "This session already has a prompt in progress",
                    ));
                };
                let text = match mapping::prompt_text(request.prompt) {
                    Ok(text) => text,
                    Err(error) => return responder.respond_with_error(error),
                };
                let settings = Arc::clone(&settings);
                let cancellation = responder.cancellation();
                session.cancellation.lock().unwrap().wait_for_turn();
                connection.clone().spawn(async move {
                    let result = run_prompt(
                        &session,
                        &mut active,
                        &settings,
                        request.session_id,
                        text,
                        cancellation,
                        &connection,
                    )
                    .await;
                    let cancelled = session.cancellation.lock().unwrap().finish();
                    drop(active);
                    let result = if cancelled {
                        Ok(acp::StopReason::Cancelled)
                    } else {
                        result
                    };
                    responder.respond_with_result(result.map(acp::PromptResponse::new))
                })
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_notification(
            async move |notification: acp::CancelNotification, _| {
                if let Ok(session) = cancel.session(&notification.session_id) {
                    session.update_cancellation(PromptCancellation::request);
                }
                Ok(())
            },
            agent_client_protocol::on_receive_notification!(),
        )
        .connect_with(Stdio::new(), async |connection| {
            connection.incoming_closed().await;
            Ok(())
        });
    // A signal can arrive with the client's pipes still open.
    #[cfg(unix)]
    let (result, signal) = tokio::select! {
        result = serving => (result, None),
        _ = terminate.recv() => (Ok(()), Some(libc::SIGTERM)),
        _ = interrupt.recv() => (Ok(()), Some(libc::SIGINT)),
        _ = hangup.recv() => (Ok(()), Some(libc::SIGHUP)),
    };
    #[cfg(not(unix))]
    let result = serving.await;

    // Connection-owned tasks have stopped, releasing their conversation guards.
    // Interrupt all sessions before waiting for their engine loops to finish.
    let sessions = std::mem::take(&mut *state.sessions.lock().unwrap());
    for session in sessions.values() {
        session.interrupt();
    }
    for session in sessions.into_values() {
        if let Some(active) = session.active.lock().await.as_mut() {
            active.conversation.shutdown().await;
        }
    }
    #[cfg(unix)]
    if let Some(signal) = signal {
        std::process::exit(128 + signal);
    }
    result.map_err(Into::into)
}

impl State {
    fn initialized(&self) -> Result<bool> {
        self.form_elicitation.get().copied().ok_or_else(|| {
            Error::new(
                ErrorCode::INVALID_REQUEST,
                "Initialize ACP before opening a session",
            )
        })
    }

    fn session(&self, id: &acp::SessionId) -> Result<Arc<Session>> {
        self.initialized()?;
        self.sessions
            .lock()
            .unwrap()
            .get(id)
            .cloned()
            .ok_or_else(|| Error::new(ErrorCode::RESOURCE_NOT_FOUND, "Unknown session"))
    }
}

async fn open_session(
    state: Arc<State>,
    settings: Arc<Settings>,
    request: Setup,
) -> Result<acp::SessionId> {
    let worker_state = Arc::clone(&state);
    let (id, session) =
        blocking(move || prepare_session(&worker_state, &settings, request)).await?;
    let mut sessions = state.sessions.lock().unwrap();
    if sessions.contains_key(&id) {
        return Err(already_open());
    }
    sessions.insert(id.clone(), Arc::new(session));
    Ok(id)
}

fn prepare_session(
    state: &State,
    settings: &Settings,
    request: Setup,
) -> Result<(acp::SessionId, Session)> {
    let supports_form = state.initialized()?;
    if !request.cwd.is_absolute() || !request.cwd.is_dir() {
        return Err(mapping::invalid_params(
            "cwd must be an existing absolute directory",
        ));
    }
    if !request.additional_directories.is_empty() {
        return Err(mapping::invalid_params(
            "Additional workspace directories are unsupported",
        ));
    }
    if request.system_prompt.is_some() {
        return Err(mapping::invalid_params(
            "Client system prompts are unsupported",
        ));
    }
    let cwd = request.cwd.canonicalize().map_err(internal_error)?;
    let resuming = request.session_id.is_some();
    let id = request
        .session_id
        .unwrap_or_else(|| acp::SessionId::new(transcript::new_session_id()));
    if resuming {
        check_resume(state, &settings.store, &cwd, &id)?;
    }
    let client = settings
        .client
        .client()
        .map_err(|error| Error::new(ErrorCode::AUTH_REQUIRED, error.to_string()))?
        .with_retry();
    let session = Session {
        active: Arc::new(AsyncMutex::new(None)),
        submitter: Mutex::new(None),
        cwd,
        client,
        cancellation: Mutex::default(),
        cancelled: Notify::new(),
        mcp_warning: Mutex::new(if resuming {
            None
        } else {
            mcp::warning(&request.mcp_servers)
        }),
        supports_form,
        resuming,
    };
    // Check repository trust at the first prompt, once the session exists.
    Ok((id, session))
}

async fn open_prompt(
    session: &Arc<Session>,
    settings: &Arc<Settings>,
    id: &acp::SessionId,
    cancellation: RequestCancellation,
    connection: &ConnectionTo<Client>,
) -> Result<Option<ActiveConversation>> {
    let prepare = Arc::clone(session);
    let settings = Arc::clone(settings);
    let prepare_id = id.clone();
    let open = blocking(move || prepare.opener(&settings, &prepare_id)).await?;
    let Some(checked) = trust::open(open, session, id, cancellation, connection).await? else {
        return Ok(None);
    };
    let session = Arc::clone(session);
    blocking(move || session.restore_queue(checked).map(Some)).await
}

async fn run_prompt(
    session: &Arc<Session>,
    active: &mut Option<ActiveConversation>,
    settings: &Arc<Settings>,
    id: acp::SessionId,
    text: String,
    cancellation: RequestCancellation,
    connection: &ConnectionTo<Client>,
) -> Result<acp::StopReason> {
    let opened_here = active.is_none();
    if opened_here {
        let Some(checked) = open_prompt(session, settings, &id, cancellation, connection).await?
        else {
            return Ok(acp::StopReason::Cancelled);
        };
        *session.submitter.lock().unwrap() = Some(checked.conversation.submitter());
        *active = Some(checked);
    }
    if let Some(reason) = prompt_active(
        active.as_mut().unwrap(),
        session,
        &id,
        text,
        opened_here,
        connection,
    )
    .await?
    {
        return Ok(reason);
    }
    // The next prompt must check trust again if this open never submitted any
    // work. A cancelled wait for restored work can also leave core with turns
    // scheduled. Stop before releasing the guard, then reopen any saved queue
    // with the next prompt.
    let mut stopped = active.take().unwrap();
    stopped.conversation.shutdown().await;
    *session.submitter.lock().unwrap() = None;
    Ok(acp::StopReason::Cancelled)
}

async fn prompt_active(
    active: &mut ActiveConversation,
    session: &Session,
    id: &acp::SessionId,
    text: String,
    opened_here: bool,
    connection: &ConnectionTo<Client>,
) -> Result<Option<acp::StopReason>> {
    let submitter = active.conversation.submitter();
    let has_restored_inputs = !active.restored.is_empty();
    {
        // Serialize cancellation with the first submission. An unused new
        // conversation needs to be closed before the next prompt can open it.
        let cancellation = session.cancellation.lock().unwrap();
        if cancellation.requested() {
            return Ok((!opened_here).then_some(acp::StopReason::Cancelled));
        }
        if let Some(warning) = session.mcp_warning.lock().unwrap().take() {
            let update = acp::SessionUpdate::AgentMessageChunk(acp::ContentChunk::new(
                acp::ContentBlock::Text(acp::TextContent::new(warning)),
            ));
            connection.send_notification(acp::SessionNotification::new(id.clone(), update))?;
        }
        if has_restored_inputs {
            // Keep the new input out of core's queue until restored work settles.
            submitter.submit(Op::RunQueue);
        }
    }
    while let Some(message) = active.restored.pop_front() {
        if drain_turn(active, None, Some(message), id, session, connection)
            .await?
            .is_none()
        {
            return Ok(None);
        }
        let mut cancellation = session.cancellation.lock().unwrap();
        cancellation.wait_for_turn();
        if cancellation.requested() {
            return Ok(None);
        }
    }
    let turn_id = {
        let cancellation = session.cancellation.lock().unwrap();
        if cancellation.requested() {
            return Ok((!opened_here || has_restored_inputs).then_some(acp::StopReason::Cancelled));
        }
        submitter.user_input(text)
    };
    drain_turn(active, Some(turn_id), None, id, session, connection).await
}

fn check_resume(
    state: &State,
    store: &SessionStore,
    cwd: &std::path::Path,
    id: &acp::SessionId,
) -> Result<()> {
    if state.sessions.lock().unwrap().contains_key(id) {
        return Err(already_open());
    }
    let path = check_saved_session(store, cwd, id)?;
    // Resuming defers opening the conversation to its first prompt. Check the same
    // advisory lock as core so an already open transcript is still refused.
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .map_err(internal_error)?;
    if matches!(file.try_lock(), Err(std::fs::TryLockError::WouldBlock)) {
        return Err(trust::session_in_use());
    }
    Ok(())
}

fn already_open() -> Error {
    Error::new(
        ErrorCode::INVALID_REQUEST,
        "This session is already open in this ACP process",
    )
}

fn check_saved_session(
    store: &SessionStore,
    cwd: &std::path::Path,
    id: &acp::SessionId,
) -> Result<PathBuf> {
    let missing = || {
        Error::new(
            ErrorCode::RESOURCE_NOT_FOUND,
            "Unknown session in this workspace",
        )
    };
    let raw = id.0.as_ref();
    if raw.is_empty()
        || !raw
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    {
        return Err(missing());
    }
    let path = transcript::session_file_path(cwd, raw);
    // An id is a file stem, never a path or an alias into a different workspace.
    if !path.is_file()
        || path.canonicalize().ok().as_ref() != Some(&path)
        || store
            .get(raw)
            .map_err(internal_error)?
            .is_none_or(|row| row.project != cwd)
    {
        return Err(missing());
    }
    if transcript::summarize(&path).is_none_or(|summary| summary.damaged) {
        return Err(internal_error(
            "The saved session has a damaged transcript. Start a new session to continue.",
        ));
    }
    Ok(path)
}

async fn drain_turn(
    active: &mut ActiveConversation,
    mut turn_id: Option<String>,
    mut restored: Option<RestoredInput>,
    session_id: &acp::SessionId,
    session: &Session,
    connection: &ConnectionTo<Client>,
) -> Result<Option<acp::StopReason>> {
    let mut updates = mapping::TurnUpdates::new(&session.cwd);
    let restored_turn = restored.is_some();
    let mut continuation = None;
    let mut tool_scope = None;
    let mut waiting = true;
    loop {
        let event = if waiting && restored_turn {
            tokio::select! {
                biased;
                _ = session.cancelled() => return Ok(None),
                event = active.conversation.next_event() => event,
            }
        } else {
            // A submitted prompt must settle even if Stop arrived before it
            // started. TurnStarted delivers that pending interrupt.
            active.conversation.next_event().await
        };
        let Some(event) = event else { break };
        if event.sender_id != active.root_agent_id {
            continue;
        }
        if let EventMsg::AutoContinuationDropped {
            submission_id,
            interrupted,
            ..
        } = &event.msg
        {
            if turn_id.as_ref() == Some(submission_id) {
                send_updates(connection, session_id, updates.finish())?;
                let reason = if *interrupted {
                    acp::StopReason::Cancelled
                } else {
                    acp::StopReason::EndTurn
                };
                return Ok(Some(reason));
            }
            if continuation.as_ref() == Some(submission_id) {
                continuation = None;
            }
            continue;
        }
        if turn_id.is_none() && event.msg == EventMsg::TurnStarted {
            turn_id = Some(event.id.clone());
        }
        if turn_id.as_ref() != Some(&event.id) {
            continue;
        }
        // Submission ids restart when a conversation is reopened.
        let scoped_turn =
            tool_scope.get_or_insert_with(|| format!("{}/{}", active.root_agent_id, event.id));
        if event.msg.ends_turn() {
            send_updates(connection, session_id, updates.finish())?;
            let reason = if matches!(event.msg, EventMsg::TurnAborted)
                || session.cancellation.lock().unwrap().requested()
            {
                "Web search cancelled."
            } else {
                "Web search did not finish."
            };
            send_updates(
                connection,
                session_id,
                updates.searches.finish(scoped_turn, reason),
            )?;
        }
        if matches!(event.msg, EventMsg::TurnComplete) {
            if let Some(next_turn_id) = continuation.take() {
                // Keep this prompt active while core runs its announced next turn.
                turn_id = Some(next_turn_id);
                tool_scope = None;
                waiting = true;
                session.cancellation.lock().unwrap().wait_for_turn();
                continue;
            }
        }
        match event.msg {
            EventMsg::TurnStarted => {
                waiting = false;
                if !session.update_cancellation(PromptCancellation::turn_started) {
                    if let Some(message) = restored.take() {
                        let steering = if message.is_cmd {
                            0
                        } else {
                            active
                                .restored
                                .iter()
                                .take_while(|input| input.try_steering && !input.is_cmd)
                                .count()
                        };
                        for input in
                            std::iter::once(message).chain(active.restored.drain(..steering))
                        {
                            connection.send_notification(acp::SessionNotification::new(
                                session_id.clone(),
                                mapping::thought_chunk(format!(
                                    "Running a queued message: {}",
                                    input.text
                                )),
                            ))?;
                        }
                    }
                }
            }
            EventMsg::AutoContinuation { submission_id, .. } => continuation = Some(submission_id),
            EventMsg::StreamRetry {
                attempt,
                max_attempts,
                ..
            } => {
                send_updates(
                    connection,
                    session_id,
                    updates
                        .searches
                        .finish(scoped_turn, "Web search interrupted by a model retry."),
                )?;
                send_updates(connection, session_id, updates.retry(attempt, max_attempts))?;
            }
            terminal if terminal.ends_turn() => {
                let reason = match terminal {
                    EventMsg::TurnAborted => acp::StopReason::Cancelled,
                    EventMsg::TurnComplete => acp::StopReason::EndTurn,
                    EventMsg::Error { message, .. } if !restored_turn => {
                        return Err(internal_error(message));
                    }
                    EventMsg::Error { .. } => {
                        connection.send_notification(acp::SessionNotification::new(
                            session_id.clone(),
                            mapping::thought_chunk("A queued message failed.".to_owned()),
                        ))?;
                        acp::StopReason::EndTurn
                    }
                    _ => unreachable!("ends_turn only matches the three terminal events"),
                };
                return Ok(Some(reason));
            }
            msg => send_updates(connection, session_id, updates.map(scoped_turn, msg))?,
        }
    }
    send_updates(connection, session_id, updates.finish())?;
    if let Some(scoped_turn) = tool_scope {
        send_updates(
            connection,
            session_id,
            updates
                .searches
                .finish(&scoped_turn, "Web search did not finish."),
        )?;
    }
    Err(internal_error(
        "The conversation closed before the prompt finished",
    ))
}

fn send_updates(
    connection: &ConnectionTo<Client>,
    id: &acp::SessionId,
    updates: impl IntoIterator<Item = acp::SessionUpdate>,
) -> Result<()> {
    for update in updates {
        connection.send_notification(acp::SessionNotification::new(id.clone(), update))?;
    }
    Ok(())
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(internal_error)?
}

fn internal_error(error: impl std::fmt::Display) -> Error {
    Error::new(ErrorCode::INTERNAL_ERROR, error.to_string())
}

#[cfg(test)]
mod tests {
    use super::PromptCancellation;

    #[test]
    fn a_queued_cancel_waits_for_start_and_repeated_cancels_interrupt_again() {
        let mut cancellation = PromptCancellation::default();
        cancellation.wait_for_turn();
        assert!(!cancellation.request());
        assert!(cancellation.turn_started());
        assert!(cancellation.request());
        assert!(cancellation.request());
        assert!(cancellation.finish());
    }

    #[test]
    fn cancellation_follows_the_announced_continuation_only_until_the_prompt_ends() {
        let mut cancellation = PromptCancellation::default();
        cancellation.wait_for_turn();
        assert!(!cancellation.turn_started());
        assert!(cancellation.request());
        cancellation.wait_for_turn();
        assert!(!cancellation.request());
        assert!(cancellation.turn_started());
        assert!(cancellation.finish());

        assert!(!cancellation.request());
        cancellation.wait_for_turn();
        assert!(!cancellation.turn_started());
        assert!(!cancellation.finish());
    }
}
