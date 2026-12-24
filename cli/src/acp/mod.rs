//! ACP v1 frontend for the CLI's in-process conversations.

mod mapping;
mod mcp;
mod trust;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};

use agent_client_protocol::schema::ProtocolVersion;
use agent_client_protocol::v1::schema as acp;
use agent_client_protocol::v1::ConnectionTo;
use agent_client_protocol::{Agent, Client, Error, ErrorCode, RequestCancellation, Result, Stdio};
use sakanacode_core::client::LlmClient;
use sakanacode_core::protocol::EventMsg;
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
    submitter: OnceLock<Submitter>,
    cwd: PathBuf,
    client: LlmClient,
    cancellation: Mutex<PromptCancellation>,
    cancelled: Notify,
    mcp_warning: Mutex<Option<String>>,
}

struct ActiveConversation {
    conversation: Conversation,
    root_agent_id: String,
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
    fn update_cancellation(&self, update: impl FnOnce(&mut PromptCancellation) -> bool) {
        let mut cancellation = self.cancellation.lock().unwrap();
        // Serialize the interrupt with clearing this prompt for its successor.
        if update(&mut cancellation) {
            self.interrupt();
        }
        if cancellation.requested() {
            self.cancelled.notify_one();
        }
    }

    fn interrupt(&self) {
        if let Some(submitter) = self.submitter.get() {
            submitter.interrupt();
        }
    }

    async fn cancelled(&self) {
        while !self.cancellation.lock().unwrap().requested() {
            self.cancelled.notified().await;
        }
    }

    fn activate(&self, active: ActiveConversation) -> ActiveConversation {
        let _ = self.submitter.set(active.conversation.submitter());
        active
    }

    fn opener<'a>(
        &'a self,
        settings: &'a Settings,
        id: &'a acp::SessionId,
    ) -> Result<impl Fn() -> std::result::Result<ActiveConversation, OpenSessionError> + 'a> {
        let engine = spawn::resolve_engine(settings.engine.as_deref(), &self.cwd)
            .map_err(internal_error)?
            .builder;
        Ok(move || {
            let agent = spawn::agent_state(
                self.client.clone(),
                &self.cwd,
                settings.mode,
                settings.allow_network,
                engine.clone(),
                Arc::clone(&settings.store),
            );
            let root_agent_id = agent.agent_id().to_owned();
            let conversation = Conversation::resume(&id.0, agent)?;
            Ok(ActiveConversation {
                conversation,
                root_agent_id,
            })
        })
    }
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
                    acp::InitializeResponse::new(ProtocolVersion::V1).agent_info(
                        acp::Implementation::new("sakana", crate::update::VERSION)
                            .title("Sakana Code"),
                    ),
                )
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |mcp::NewSession(request), responder, connection| {
                let state = Arc::clone(&new);
                let settings = Arc::clone(&new_settings);
                connection.spawn(async move {
                    let result = open_session(state, settings, request)
                        .await
                        .map(acp::NewSessionResponse::new);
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
    request: acp::NewSessionRequest,
) -> Result<acp::SessionId> {
    let worker_state = Arc::clone(&state);
    let (id, session) =
        tokio::task::spawn_blocking(move || prepare_session(&worker_state, &settings, request))
            .await
            .map_err(internal_error)??;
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
    request: acp::NewSessionRequest,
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
    let id = acp::SessionId::new(transcript::new_session_id());
    let client = settings
        .client
        .client()
        .map_err(|error| Error::new(ErrorCode::AUTH_REQUIRED, error.to_string()))?
        .with_retry();
    let session = Session {
        active: Arc::new(AsyncMutex::new(None)),
        submitter: OnceLock::new(),
        cwd,
        client,
        cancellation: Mutex::default(),
        cancelled: Notify::new(),
        mcp_warning: Mutex::new(mcp::warning(&request.mcp_servers)),
    };
    // Form-capable clients need a session id before they can show a trust
    // question. Defer the checked conversation open until their first prompt.
    if !supports_form {
        let active = session.opener(settings, &id)?()
            .map_err(|error| trust::open_error(error, &session.cwd))?;
        *session.active.try_lock().unwrap() = Some(session.activate(active));
    }
    Ok((id, session))
}

async fn run_prompt(
    session: &Session,
    active: &mut Option<ActiveConversation>,
    settings: &Settings,
    id: acp::SessionId,
    text: String,
    cancellation: RequestCancellation,
    connection: &ConnectionTo<Client>,
) -> Result<acp::StopReason> {
    let active = match active {
        Some(active) => active,
        pending @ None => {
            let open = session.opener(settings, &id)?;
            let checked = tokio::select! {
                biased;
                _ = session.cancelled() => return Ok(acp::StopReason::Cancelled),
                result = cancellation.run_until_cancelled(trust::open(open, &session.cwd, &id, connection)) => result?,
            };
            pending.insert(session.activate(checked))
        }
    };
    if session.cancellation.lock().unwrap().requested() {
        return Ok(acp::StopReason::Cancelled);
    }
    if let Some(warning) = session.mcp_warning.lock().unwrap().take() {
        let update = acp::SessionUpdate::AgentMessageChunk(acp::ContentChunk::new(
            acp::ContentBlock::Text(acp::TextContent::new(warning)),
        ));
        connection.send_notification(acp::SessionNotification::new(id.clone(), update))?;
    }
    // A cancel can arrive before core claims this submission.
    let turn_id = active.conversation.submitter().user_input(text);
    drain_turn(active, turn_id, &id, session, connection).await
}

fn already_open() -> Error {
    Error::new(
        ErrorCode::INVALID_REQUEST,
        "This session is already open in this ACP process",
    )
}

async fn drain_turn(
    active: &mut ActiveConversation,
    mut turn_id: String,
    session_id: &acp::SessionId,
    session: &Session,
    connection: &ConnectionTo<Client>,
) -> Result<acp::StopReason> {
    let mut updates = mapping::TurnUpdates::new(&session.cwd);
    let mut continuation = None;
    while let Some(event) = active.conversation.next_event().await {
        if event.sender_id != active.root_agent_id {
            continue;
        }
        if let EventMsg::AutoContinuationDropped {
            submission_id,
            interrupted,
            ..
        } = &event.msg
        {
            if *submission_id == turn_id {
                send_updates(connection, session_id, updates.finish())?;
                let reason = if *interrupted {
                    acp::StopReason::Cancelled
                } else {
                    acp::StopReason::EndTurn
                };
                return Ok(reason);
            }
            if continuation.as_ref() == Some(submission_id) {
                continuation = None;
            }
            continue;
        }
        if event.id != turn_id {
            continue;
        }
        if event.msg.ends_turn() {
            send_updates(connection, session_id, updates.finish())?;
        }
        if matches!(event.msg, EventMsg::TurnComplete) {
            if let Some(next_turn_id) = continuation.take() {
                // Keep this prompt active while core runs its announced next turn.
                turn_id = next_turn_id;
                session.cancellation.lock().unwrap().wait_for_turn();
                continue;
            }
        }
        match event.msg {
            EventMsg::TurnStarted => {
                // Interrupt now that the matching turn owns core's cancellation token.
                session.update_cancellation(PromptCancellation::turn_started);
            }
            EventMsg::AutoContinuation { submission_id, .. } => continuation = Some(submission_id),
            EventMsg::StreamRetry {
                attempt,
                max_attempts,
                ..
            } => {
                send_updates(connection, session_id, updates.retry(attempt, max_attempts))?;
            }
            terminal if terminal.ends_turn() => {
                let reason = match terminal {
                    EventMsg::TurnAborted => acp::StopReason::Cancelled,
                    EventMsg::TurnComplete => acp::StopReason::EndTurn,
                    EventMsg::Error { message, .. } => return Err(internal_error(message)),
                    _ => unreachable!("ends_turn only matches the three terminal events"),
                };
                return Ok(reason);
            }
            msg => send_updates(connection, session_id, updates.map(&event.id, msg))?,
        }
    }
    send_updates(connection, session_id, updates.finish())?;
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
