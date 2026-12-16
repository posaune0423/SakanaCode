//! Session module.
//!
//! `client::Conversation` is the public handle (codex's `Codex`): it
//! owns the submission sender and event receiver, and spawns the
//! `engine.main_loop`.

mod approval;
pub mod client;
mod error;
pub mod store;
mod trusted_repos;

pub use error::{OpenSessionError, SessionError};
pub use trusted_repos::trust_signature;

use std::borrow::Cow;
use std::collections::{HashSet, VecDeque};
use std::future::Future;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::agent::{AgentState, MailType};
use crate::client::message::Message;
use crate::client::protocol::{ToolCall, Usage};
use crate::client::{LlmClient, LlmError, LlmStreamHandler};
use crate::constants::agent::{DEFAULT_AUTO_CONTINUATION_LIMIT, TASK_STOP_GRACE};
use crate::constants::envkey::AUTO_COMPACT_TOKEN_LIMIT as AUTO_COMPACT_TOKEN_LIMIT_ENV;
use crate::constants::envkey::AUTO_CONTINUATION_LIMIT as AUTO_CONTINUATION_LIMIT_ENV;
use crate::constants::session_store::LIVE_TOOL_IMAGE_BUDGET;
use crate::constants::tool::FAILURE_EXIT_CODE;
use crate::error::{Coded, CodedError};
use crate::middleware::audit::MiddlewarePointAudit;
use crate::middleware::{
    MiddlewareHost, MiddlewareTurnContext, SessionContinuation, SessionTitleProposal,
    TokenUsageSummary, ToolResultEdit,
};
use crate::protocol::{
    ApprovalRequest, EventMsg, Op, QueueMessageState, Submission, UserInputPayload,
};
use crate::tools::media::{ToolOutputAttachment, ToolOutputImage};
use crate::tools::tooldefs::ToolOutput;
use crate::transcript;
use crate::transcript::{CompactionReason, Record, Transcript};

#[derive(Debug, Default)]
pub struct TokenCounter {
    /// context token count for the last LLM call.
    context_tokens: AtomicU64,
    /// Last measured prompt, covering the first `measured_len` history messages.
    compaction_baseline: AtomicU64,
    measured_len: AtomicUsize,
    /// output token count for the last LLM call.
    last_output_tokens: AtomicU64,
    /// total input token count.
    total_input_tokens: AtomicU64,
    /// total output token count.
    total_output_tokens: AtomicU64,
    /// total cached input token count (a subset of `total_input_tokens`).
    total_cached_input_tokens: AtomicU64,
}

impl TokenCounter {
    /// Construct default with overrided context token count.
    fn default_with_context_tokens(context_tokens: u64) -> Self {
        Self {
            context_tokens: AtomicU64::new(context_tokens),
            ..Self::default()
        }
    }

    /// Update the count from the usage data from [`Usage`].
    fn update(&self, usage: &Usage) {
        self.context_tokens
            .store(usage.prompt_tokens, Ordering::Relaxed);
        self.last_output_tokens
            .store(usage.completion_tokens, Ordering::Relaxed);
        self.total_input_tokens
            .fetch_add(usage.prompt_tokens, Ordering::Relaxed);
        self.total_output_tokens
            .fetch_add(usage.completion_tokens, Ordering::Relaxed);
        self.total_cached_input_tokens
            .fetch_add(usage.cached_prompt_tokens, Ordering::Relaxed);
    }

    /// Obtain the context token count of the last LLM call.
    fn current_context_tokens(&self) -> u64 {
        self.context_tokens.load(Ordering::Relaxed)
    }

    /// Obtain the output token count of the last LLM call.
    fn last_output_tokens(&self) -> u64 {
        self.last_output_tokens.load(Ordering::Relaxed)
    }

    /// Obtain the total input token count.
    fn total_input_tokens(&self) -> u64 {
        self.total_input_tokens.load(Ordering::Relaxed)
    }

    /// Obtain the total output token count.
    fn total_output_tokens(&self) -> u64 {
        self.total_output_tokens.load(Ordering::Relaxed)
    }

    /// Obtain the total cached input token count.
    fn total_cached_input_tokens(&self) -> u64 {
        self.total_cached_input_tokens.load(Ordering::Relaxed)
    }

    /// Stores the given value as the current context token count.
    ///
    /// This function is expected to be called after compaction.
    fn set_context_tokens(&self, tokens: u64) {
        self.context_tokens.store(tokens, Ordering::Relaxed);
    }

    fn measure(&self, tokens: u64, history_len: usize) {
        self.compaction_baseline.store(tokens, Ordering::Relaxed);
        self.measured_len.store(history_len, Ordering::Relaxed);
    }

    /// Make the next budget check compact.
    fn mark_full(&self, limit: u64) {
        self.compaction_baseline.fetch_max(limit, Ordering::Relaxed);
    }

    /// Snapshot the session-cumulative totals as a middleware-facing summary.
    fn summary(&self) -> TokenUsageSummary {
        let input_tokens = self.total_input_tokens();
        let output_tokens = self.total_output_tokens();
        TokenUsageSummary {
            input_tokens,
            output_tokens,
            cached_input_tokens: self.total_cached_input_tokens(),
            total_tokens: input_tokens + output_tokens,
        }
    }
}

pub struct Session {
    /// Stable session id; names the transcript file.
    id: String,
    /// Whether this session was spawned as a nested agent.
    is_subagent: bool,
    /// The live conversation history sent to the model. Grows by `record`;
    /// compaction replaces it wholesale (codex parity). The lossless trajectory
    /// lives in the on-disk transcript, not here.
    history: Mutex<Vec<Message>>,
    /// Record of LLM token usage.
    token_count: TokenCounter,
    /// The user's cap on the auto-compaction threshold, if any.
    compact_override: Option<u64>,
    /// Append-only on-disk log of the message history.
    transcript: Transcript,
    /// Cancel token of the running turn, if any.
    task_cancellation_token: Mutex<Option<CancellationToken>>,
    /// The latest foreground task, so a stopping session can wait for it.
    task: Mutex<Option<JoinHandle<()>>>,
    /// Submit side used by foreground tasks to report completion back to the
    /// engine's fixed event-loop fiber.
    submitter: Option<client::Submitter>,
    /// Submissions waiting for the foreground task slot.
    queue: Mutex<Vec<Submission>>,
    /// `client_message_id`s already accepted, so a resent input runs once.
    accepted: Mutex<VecDeque<String>>,
    /// Whether the running turn has yet to read the queued inputs that prefer
    /// steering; set when it starts and cleared once it has read them.
    steer_queue_pending: AtomicBool,
    /// Tool calls waiting for the user's answer.
    approvals: Mutex<Vec<ApprovalRequest>>,
    /// Middleware-driven autonomy: the accepted continuation slot, the
    /// consecutive-turn ceiling, and the running turn's provenance.
    autonomy: Autonomy,
    /// Agent state
    agent_state: Arc<AgentState>,
}

impl Session {
    pub(crate) fn new<S>(id: S, agent_state: Arc<AgentState>) -> Self
    where
        S: Into<String>,
    {
        let id = id.into();
        let transcript = Transcript::open(agent_state.cwd(), &id);
        let system_prompts = agent_state.system_prompts().to_vec();
        let context_tokens = approx_history_tokens(&system_prompts);
        let session = Self {
            id,
            is_subagent: false,
            history: Mutex::new(Vec::new()),
            token_count: TokenCounter::default_with_context_tokens(context_tokens),
            compact_override: auto_compact_override(),
            transcript,
            task_cancellation_token: Mutex::new(None),
            task: Mutex::new(None),
            submitter: None,
            queue: Mutex::new(Vec::new()),
            accepted: Mutex::new(VecDeque::new()),
            steer_queue_pending: AtomicBool::new(false),
            approvals: Mutex::new(Vec::new()),
            autonomy: Autonomy::new(),
            agent_state,
        };
        session.index_opened();
        for prompt in system_prompts {
            session.record(prompt);
        }
        session
    }

    /// Resume from the transcript: rebuild the live history (folding at the latest
    /// compaction) and reopen the log in append mode without re-writing the system
    /// prompt. Missing/empty/unreadable transcript falls back to a fresh session.
    pub(crate) fn resume(id: String, agent_state: Arc<AgentState>) -> Self {
        let cwd = agent_state.cwd();
        let path = transcript::session_file_path(cwd, &id);
        let (history, queued, accepted) = match transcript::read_records(&path) {
            Ok(records) => restore(records),
            // No file yet: a new session.
            Err(_) if !path.exists() => (Vec::new(), Vec::new(), VecDeque::new()),
            // Exists but unreadable (corrupt/partial write): log, don't silently drop.
            Err(e) => {
                eprintln!(
                    "sakanacode: unreadable transcript {}: {e:#}; starting fresh",
                    path.display()
                );
                (Vec::new(), Vec::new(), VecDeque::new())
            }
        };
        if history.is_empty() {
            // Nothing to resume: start fresh (this writes the system prompt).
            return Self::new(id, agent_state);
        }
        // Append-only reopen; the system prompt already lives in the log.
        let transcript = Transcript::open(cwd, &id);
        let session = Self::from_parts(id, transcript, history, agent_state);
        session
            .agent_state
            .middleware_host()
            .restore_state(&session.id);
        // Restored input waits for `RunQueue` or the next input, never runs by itself.
        *session.queue.lock().unwrap() = queued
            .into_iter()
            .enumerate()
            .map(|(index, input)| Submission::new(format!("resumed-{index}"), input))
            .collect();
        *session.accepted.lock().unwrap() = accepted;
        session
    }

    /// Shared constructor. Seeds `context_tokens` from the history so the trigger
    /// is correct on the first turn (a resumed session may already be near limit).
    fn from_parts(
        id: String,
        transcript: Transcript,
        history: Vec<Message>,
        agent_state: Arc<AgentState>,
    ) -> Self {
        let context_tokens = approx_history_tokens(&history);
        let session = Self {
            id,
            is_subagent: false,
            history: Mutex::new(history),
            token_count: TokenCounter::default_with_context_tokens(context_tokens),
            compact_override: auto_compact_override(),
            transcript,
            task_cancellation_token: Mutex::new(None),
            task: Mutex::new(None),
            submitter: None,
            queue: Mutex::new(Vec::new()),
            accepted: Mutex::new(VecDeque::new()),
            steer_queue_pending: AtomicBool::new(false),
            approvals: Mutex::new(Vec::new()),
            autonomy: Autonomy::new(),
            agent_state,
        };
        session.index_opened();
        session
    }

    /// Append a message to history and to the transcript. The single mutation
    /// point keeps the on-disk log == the messages we send the model (§12).
    pub(crate) fn record(&self, message: Message) {
        self.append(Record::message(message.clone()));
        self.history.lock().unwrap().push(message);
    }

    /// Append to the transcript and, once it is on the log, to the index.
    /// Returns whether it was written, like `Transcript::append`.
    fn append(&self, record: Record) -> bool {
        let written = self.transcript.append(&record);
        if written {
            if let Some(Err(e)) = self
                .agent_state
                .session_store()
                .map(|store| store.touch(&self.id, &record))
            {
                log::warn!("session index: {e:#}");
            }
        }
        written
    }

    /// Register in the frontend's index, if this session holds its
    /// transcript; one held elsewhere writes nothing and is not listed.
    fn index_opened(&self) {
        let Some(store) = self.agent_state.session_store() else {
            return;
        };
        if self.transcript.in_use() {
            return;
        }
        let client = self.agent_state.client();
        if let Err(e) = store.opened(
            &self.id,
            self.agent_state.cwd(),
            self.agent_state.ui_kind(),
            client.model_id(),
            client.reasoning_effort(),
        ) {
            log::warn!("session index: {e:#}");
        }
    }

    /// Evict old tool images in batches to keep live history within the image budget.
    ///
    /// On overflow, aim to free a quarter of the tool-image budget between
    /// prompt rewrites. Keep user files, labels and metadata.
    fn retain_tool_images_within_budget(&self, budget: usize) {
        let mut history = self.history.lock().unwrap();
        let mut total = 0;
        let mut newest = 0;
        let mut batch_start = None;
        for message in history.iter() {
            if message.role == "assistant" {
                batch_start = message
                    .tool_calls
                    .as_ref()
                    .is_some_and(|calls| !calls.is_empty())
                    .then_some(total);
            }
            let bytes: usize = message
                .tool_output_attachments
                .iter()
                .map(ToolOutputAttachment::live_bytes)
                .sum();
            if bytes > 0 {
                total += bytes;
                newest = bytes;
            }
        }
        if total <= budget {
            return;
        }

        // The model sees parallel results only after the whole batch completes.
        // Without a recorded tool call, protect just the newest result.
        let unseen = batch_start.map_or(newest, |start| total - start);
        let target = unseen.clamp(budget * 3 / 4, budget);
        let mut kept_bytes = 0usize;
        for message in history.iter_mut().rev() {
            for attachment in message.tool_output_attachments.iter_mut() {
                if attachment.data_url.is_empty() {
                    continue;
                }
                kept_bytes += attachment.live_bytes();
                if kept_bytes > target {
                    attachment.data_url = String::new();
                }
            }
        }
    }

    /// Append a middleware point audit to the transcript only — it documents a
    /// mutation next to the messages it affected but never enters model-facing
    /// history.
    pub(crate) fn record_middleware(
        &self,
        turn_id: &str,
        call_id: Option<String>,
        audit: MiddlewarePointAudit,
    ) {
        self.append(Record::middleware(turn_id, call_id, audit));
    }

    /// Snapshot of the live history to send the model. codex clones per request
    /// too; the lock is released before any `.await`.
    pub(crate) fn messages(&self) -> Vec<Message> {
        self.history.lock().unwrap().clone()
    }

    pub(crate) fn last_agent_message(&self) -> Option<String> {
        self.history
            .lock()
            .unwrap()
            .iter()
            .rev()
            .find(|message| message.role == "assistant")
            .and_then(|message| message.content.clone())
    }

    /// Attach the event loop's submit side before the session is shared.
    pub(crate) fn with_submitter(mut self, submitter: client::Submitter) -> Self {
        self.submitter = Some(submitter);
        self
    }

    pub(crate) const fn into_subagent(mut self) -> Self {
        self.is_subagent = true;
        self
    }

    /// Claim the foreground task slot.
    ///
    /// Returns `true` when the slot was already occupied.
    pub(crate) fn set_busy(&self) -> bool {
        {
            let mut active = self.task_cancellation_token.lock().unwrap();
            if active.is_some() {
                return true;
            }
            *active = Some(CancellationToken::new());
        }
        false
    }

    /// Release the foreground task slot.
    ///
    /// This is called by the event loop only after it receives `TurnEnd`, which
    /// is sent from the task's drop guard.
    pub(crate) fn unset_busy(&self) {
        *self.task_cancellation_token.lock().unwrap() = None;
    }

    pub(crate) fn is_busy(&self) -> bool {
        self.task_cancellation_token.lock().unwrap().is_some()
    }

    /// Request cancellation without releasing the foreground slot. The task's
    /// `TurnEnd` notification is what eventually releases it.
    pub(crate) fn cancel_task(&self) {
        if let Some(cancel) = self.task_cancellation_token.lock().unwrap().as_ref() {
            cancel.cancel();
        }
    }

    /// Wait until the foreground task is gone. An interrupted task that is still
    /// running after [`TASK_STOP_GRACE`] is aborted.
    pub(crate) async fn wait_task(&self) {
        let Some(mut task) = self.task.lock().unwrap().take() else {
            return;
        };
        let interrupted = self
            .active_cancel_token()
            .is_some_and(|cancel| cancel.is_cancelled());
        if !interrupted {
            let _ = task.await;
        } else if tokio::time::timeout(TASK_STOP_GRACE, &mut task)
            .await
            .is_err()
        {
            task.abort();
            let _ = task.await;
        }
    }

    /// Handle a user interrupt: cancel the in-flight turn and drop the
    /// accepted continuation, if any. User-queued messages are kept.
    ///
    /// Cancel first: acceptance rechecks the token under the slot lock, so a
    /// concurrent proposal is either rejected or found by the drop below.
    pub(crate) fn interrupt_turn(&self) {
        self.cancel_task();
        self.take_continuation_dropped(true, "the turn was interrupted");
    }

    /// Screen a submission before the engine sees it, returning what the engine
    /// gets instead, if anything:
    /// - a resent input (a `client_message_id` already accepted) is dropped;
    /// - an accepted input is echoed to every listener, so each client can show
    ///   what the others sent;
    /// - while nothing runs, older queued input goes first: a new input queues
    ///   behind it, and the oldest is dispatched in its place;
    /// - `RunQueue` dispatches the oldest queued input when nothing runs.
    pub(crate) fn intake(&self, mut submission: Submission) -> Option<Submission> {
        if let Op::UserInput(input) = &mut submission.op {
            if !self.accept_input(input) {
                log::info!(
                    "ignored a resent input (client_message_id={})",
                    input.client_message_id()
                );
                return None;
            }
            // Typed input, steered or queued alike, resets the ceiling.
            if !input.origin().is_synthetic() {
                self.autonomy.consecutive.store(0, Ordering::Relaxed);
            }
            self.emit(&submission.id, EventMsg::UserMessage(input.clone()));
            input.name_attached_files(self.agent_state.cwd(), &self.id);
            if self.is_busy() || self.queue.lock().unwrap().is_empty() {
                return Some(submission);
            }
            // The preference is for the turn active at submission; idle, the
            // input waits behind the older ones for a turn of its own.
            *input = input.clone().with_try_steering(false);
            self.enqueue_submission(submission);
            return self.pop_queue();
        }
        if matches!(submission.op, Op::RunQueue) {
            return (!self.is_busy()).then(|| self.pop_queue()).flatten();
        }
        if let Op::StopSteering { client_message_id } = &submission.op {
            self.stop_steering(&submission.id, client_message_id);
            return None;
        }
        Some(submission)
    }

    /// Remember the input's `client_message_id`; false when it was already
    /// accepted. Inputs without one are always new.
    fn accept_input(&self, input: &UserInputPayload) -> bool {
        let id = input.client_message_id();
        if id.is_empty() {
            return true;
        }
        if !remember(&mut self.accepted.lock().unwrap(), id) {
            return false;
        }
        self.append(Record::accepted(id));
        true
    }

    /// Snapshot the queued user inputs into the transcript, so resume can
    /// restore them. Called with the queue lock held, after a change to them.
    fn persist_queue(&self, queue: &[Submission]) {
        self.append(Record::queue(queue.iter().filter_map(|submission| {
            if let Op::UserInput(input) = &submission.op {
                Some(input)
            } else {
                None
            }
        })));
    }

    /// Queue a submission that needs the foreground task slot.
    ///
    /// Queue-state events are only published for inputs carrying a
    /// `client_message_id`.
    pub(crate) fn enqueue_submission(&self, submission: Submission) {
        debug_assert!(matches!(&submission.op, Op::UserInput(_) | Op::Compact));

        let queue_state_event = if let Op::UserInput(input) = &submission.op {
            (!input.client_message_id().is_empty()).then(|| input.client_message_id().to_owned())
        } else {
            None
        };
        let event_id = submission.id.clone();
        let is_input = matches!(submission.op, Op::UserInput(_));
        let mut queue = self.queue.lock().unwrap();
        queue.push(submission);
        if is_input {
            self.persist_queue(&queue);
        }
        drop(queue);

        if let Some(client_message_id) = queue_state_event {
            self.emit(
                &event_id,
                EventMsg::QueueMessageState {
                    client_message_id,
                    state: QueueMessageState::Queued,
                },
            );
        }
    }

    /// Pop the next queued submission.
    pub(crate) fn pop_queue(&self) -> Option<Submission> {
        let mut queue = self.queue.lock().unwrap();
        if queue.is_empty() {
            return None;
        }
        let submission = queue.remove(0);
        if matches!(submission.op, Op::UserInput(_)) {
            self.persist_queue(&queue);
        }
        drop(queue);
        Some(submission)
    }

    /// Move one queued row to the agent's steering mailbox.
    pub(crate) fn start_steering(&self, event_id: &str, client_message_id: &str) {
        let mut queue = self.queue.lock().unwrap();
        let Some(index) = queue.iter().position(|submission| {
            matches!(
                &submission.op,
                Op::UserInput(input)
                    if input.client_message_id() == client_message_id
            )
        }) else {
            log::warn!("instructed to use client_message_id={client_message_id} as a steering input; however, the message is not in the queue.");
            return;
        };
        let Op::UserInput(input) = &queue[index].op else {
            unreachable!("only user-input submissions can be promoted to steering");
        };
        if self
            .agent_state
            .try_push_mail(
                MailType::Steering {
                    submission_id: queue[index].id.clone(),
                    // Still steered if this turn ends before reading it.
                    input: input.clone().with_try_steering(true),
                },
                Message::user_from_input(input),
            )
            .is_err()
        {
            log::warn!("Instructed to use a queued message as a steering message. However, the turn is now going to finish, and no longer accept the new steering message. This message will be treated as a normal queued message.");
            return;
        }
        queue.remove(index);
        self.persist_queue(&queue);
        drop(queue);

        self.emit(
            event_id,
            EventMsg::QueueMessageState {
                client_message_id: client_message_id.to_owned(),
                state: QueueMessageState::Steering,
            },
        );
    }

    /// Requeue one steering message unless the active turn has already read it.
    pub(crate) fn stop_steering(&self, event_id: &str, client_message_id: &str) {
        // Match start_steering's lock order (queue before mailbox).
        let mut queue = self.queue.lock().unwrap();
        let Some((submission_id, input)) = self.agent_state.take_steering(client_message_id) else {
            return;
        };
        // Deferred by the user: a starting turn must not steer it.
        queue.push(Submission::new(
            submission_id,
            input.with_try_steering(false),
        ));
        self.persist_queue(&queue);
        drop(queue);
        self.emit(
            event_id,
            EventMsg::QueueMessageState {
                client_message_id: client_message_id.to_owned(),
                state: QueueMessageState::Queued,
            },
        );
    }

    /// Read the leading queued inputs that prefer steering into this turn.
    ///
    /// Call it once the turn's opening input is recorded; only the first call
    /// of a turn reads the queue. It stops at the first input without that
    /// preference, and at a command, which opens a turn of its own.
    pub(crate) fn steer_queued_inputs(&self, event_id: &str) {
        if !self.steer_queue_pending.swap(false, Ordering::Relaxed) {
            return;
        }
        // A command is expanded only while it is the last message.
        if self
            .history
            .lock()
            .unwrap()
            .last()
            .is_some_and(|message| message.role == "user" && message.is_cmd)
        {
            return;
        }
        let mut queue = self.queue.lock().unwrap();
        let count = queue
            .iter()
            .take_while(|submission| {
                matches!(
                    &submission.op,
                    Op::UserInput(input) if input.try_steering() && !input.is_cmd()
                )
            })
            .count();
        if count == 0 {
            return;
        }
        let mut steered = Vec::new();
        for submission in queue.drain(..count) {
            if let Op::UserInput(input) = submission.op {
                self.record(Message::user_from_input(&input));
                if !input.client_message_id().is_empty() {
                    steered.push((submission.id, input.client_message_id().to_owned()));
                }
            }
        }
        // Recorded before the queue shrinks on disk: a crash in between
        // repeats an input on resume instead of losing it.
        self.persist_queue(&queue);
        drop(queue);
        for (submission_id, client_message_id) in steered {
            self.emit(
                &submission_id,
                EventMsg::QueueMessageState {
                    client_message_id: client_message_id.clone(),
                    state: QueueMessageState::Steering,
                },
            );
            self.emit(
                event_id,
                EventMsg::QueueMessageState {
                    client_message_id,
                    state: QueueMessageState::Steered,
                },
            );
        }
    }

    /// Drain all agent mail into the conversation history.
    pub(crate) fn drain_mailbox(&self, event_id: &str) -> bool {
        let mail = self.agent_state.take_mail();
        let drained = !mail.is_empty();
        for (mail_type, message) in mail {
            self.record(message);
            if let MailType::Steering { input, .. } = mail_type {
                self.emit(
                    event_id,
                    EventMsg::QueueMessageState {
                        client_message_id: input.client_message_id().to_owned(),
                        state: QueueMessageState::Steered,
                    },
                );
            }
        }
        drained
    }

    /// Return steering mail unread at turn end to the persisted input queue.
    fn requeue_unread_steering(&self) {
        // Use the same lock order as start_steering and stop_steering.
        let mut queue = self.queue.lock().unwrap();
        let mut queued_ids = Vec::new();
        let mut changed = false;
        for (mail_type, _) in self.agent_state.close_and_take_mail() {
            if let MailType::Steering {
                submission_id,
                input,
            } = mail_type
            {
                if !input.client_message_id().is_empty() {
                    queued_ids.push((submission_id.clone(), input.client_message_id().to_owned()));
                }
                queue.push(Submission::new(submission_id, input));
                changed = true;
            } else {
                log::warn!("discarding unread non-steering mail at turn end");
            }
        }
        if changed {
            self.persist_queue(&queue);
        }
        drop(queue);
        for (event_id, client_message_id) in queued_ids {
            self.emit(
                &event_id,
                EventMsg::QueueMessageState {
                    client_message_id,
                    state: QueueMessageState::Queued,
                },
            );
        }
    }

    /// Close an empty mailbox, or leave a non-empty mailbox open.
    pub(crate) fn try_close_mailbox(&self) -> Result<(), ()> {
        self.agent_state.try_close_mailbox()
    }

    /// Apply a compaction (replace-in-place): persist the record first, then swap
    /// the live history only if that succeeded. Returns `false` (history
    /// untouched) on a write failure, so on-disk and in-memory can't diverge.
    pub(crate) fn apply_compaction(
        &self,
        replacement: Vec<Message>,
        summary: String,
        reason: CompactionReason,
        tokens_before: u64,
        tokens_after: u64,
    ) -> bool {
        if !self.append(Record::compaction(
            summary,
            replacement.clone(),
            reason,
            tokens_before,
            tokens_after,
        )) {
            return false;
        }
        *self.history.lock().unwrap() = replacement;
        self.middleware_host().increment_compaction_count();
        true
    }

    /// Record the tokens the last model call reported for the history sent.
    pub(crate) fn set_context_tokens(&self, tokens: u64) {
        self.token_count.set_context_tokens(tokens);
        self.token_count
            .measure(tokens, self.history.lock().unwrap().len());
    }

    /// Fold one completed model call's reported usage into the metrics.
    ///
    /// The ONE recording point: the context signal tracks the call's prompt
    /// size, and the session totals accumulate both sides — turn calls and
    /// compaction summarization calls alike.
    pub(crate) fn record_usage(&self, usage: &Usage) {
        self.token_count.update(usage);
        self.token_count
            .measure(usage.prompt_tokens, self.history.lock().unwrap().len());
    }

    /// Latest known context-token count.
    pub(crate) fn context_tokens(&self) -> u64 {
        self.token_count.current_context_tokens()
    }

    /// Compaction signal: the last measured prompt plus an estimate of everything
    /// recorded since, the reply included (a cancelled reply carries no usage).
    pub(crate) fn compaction_tokens(&self) -> u64 {
        let history = self.history.lock().unwrap();
        let measured = self.token_count.measured_len.load(Ordering::Relaxed);
        self.token_count
            .compaction_baseline
            .load(Ordering::Relaxed)
            .saturating_add(approx_history_tokens(
                &history[measured.min(history.len())..],
            ))
    }

    pub(crate) fn over_compact_limit(&self) -> bool {
        self.compaction_tokens() >= self.compact_limit()
    }

    /// Context-token threshold that triggers auto-compaction.
    /// Emit the terminal `TurnComplete`, preceded by a `ContextUsage`
    /// snapshot.
    ///
    /// The ONE way engines settle a completed task, so the usage event can
    /// never be forgotten and always reflects the post-task history (after
    /// any auto-compaction that ran inside the task).
    pub(crate) fn emit_turn_complete(&self, id: &str) {
        self.emit_context_usage(id);
        self.emit(id, EventMsg::TurnComplete);
    }

    /// Notify middleware and emit the terminal `TurnAborted`.
    ///
    /// An interrupted turn still consumed context (the tokens the completed
    /// model calls reported), so the usage event fires here too — like a
    /// completed turn and like [`Session::emit_turn_failed`]. Only a busy
    /// rejection emits a bare `Error`: there the numbers would describe a
    /// task that never was.
    pub(crate) async fn finish_turn_aborted(&self, id: &str) {
        log::info!("Turn {id} aborted.");
        if let Some(audit) = self
            .middleware_host()
            .notify_turn_cancelled(
                &self.middleware_turn_context(id),
                &self.messages(),
                self.context_tokens(),
                self.token_count.summary(),
            )
            .await
        {
            self.record_middleware(id, None, audit);
        }
        self.emit_context_usage(id);
        self.emit(id, EventMsg::TurnAborted);
    }

    /// Notify middleware and emit the terminal `TurnCompleted`.
    pub(crate) async fn finish_turn_completed(&self, id: &str) {
        log::info!("Turn {id} completed.");
        self.notify_middleware_turn_completed(id).await;
        self.emit_turn_complete(id);
    }

    /// Emit the failure terminal for a turn.
    pub(crate) fn emit_turn_failed<E>(&self, id: &str, error: &E)
    where
        E: CodedError,
    {
        log::error!("Turn {id} failed with error {error}.");

        let message = format!("{error}");
        let error_code = error.code().into_owned();
        let params =
            serde_json::to_value(error.params()).expect("error params must be JSON serializable");
        self.emit_context_usage(id);
        self.append(Record::turn_failed(
            id,
            message.clone(),
            error_code.clone(),
            params.clone(),
        ));
        self.emit(
            id,
            EventMsg::Error {
                message,
                error_code,
                params,
            },
        );
    }

    fn emit_context_usage(&self, id: &str) {
        let context_tokens = self.token_count.current_context_tokens();
        let context_window = crate::model_catalog::context_window(self.client().model_id());
        let compact_limit = self.compact_limit();
        let last_output_tokens = self.token_count.last_output_tokens();
        let total_input_tokens = self.token_count.total_input_tokens();
        let total_output_tokens = self.token_count.total_output_tokens();
        let total_cached_input_tokens = self.token_count.total_cached_input_tokens();
        self.append(Record::token_usage(
            context_tokens,
            context_window,
            compact_limit,
            last_output_tokens,
            total_input_tokens,
            total_output_tokens,
            total_cached_input_tokens,
        ));
        let usage_event = EventMsg::TokenUsage {
            context_tokens,
            context_window,
            compact_limit,
            last_output_tokens,
            total_input_tokens,
            total_output_tokens,
            total_cached_input_tokens,
        };
        log::info!("Token usage: {usage_event:?}");
        self.emit(id, usage_event);
    }

    /// Context-token threshold that triggers auto-compaction. Read live: the
    /// model catalog can fill after the session opens.
    pub(crate) fn compact_limit(&self) -> u64 {
        crate::model_catalog::auto_compact_limit(self.client().model_id(), self.compact_override)
    }

    /// Hard limit, in bytes, on one tool result for the active model: a
    /// quarter of its context window at 4 bytes per token, so one result still
    /// fits in half of it when dense text runs 2 bytes per token. An
    /// uncataloged model gets the fallback window.
    fn tool_output_max_bytes(&self) -> usize {
        let window = match crate::model_catalog::context_window(self.client().model_id()) {
            0 => crate::constants::agent::FALLBACK_CONTEXT_WINDOW,
            window => window,
        };
        usize::try_from(window / 4 * 4).unwrap_or(usize::MAX)
    }

    /// Stable session id (also the transcript file stem).
    pub fn id(&self) -> &str {
        &self.id
    }

    /// Emit an event with the supplied correlation id.
    pub(crate) fn emit(&self, id: &str, msg: EventMsg) {
        self.agent_state.emit(id, msg);
    }

    /// Utility around `emit`: Emit events notifying message is submitted.
    pub(crate) fn notify_submitted(&self, id: &str, client_message_id: &str) {
        if !client_message_id.is_empty() {
            self.emit(
                id,
                EventMsg::QueueMessageState {
                    client_message_id: client_message_id.to_owned(),
                    state: QueueMessageState::Submitted,
                },
            );
        }
    }

    pub(crate) fn active_cancel_token(&self) -> Option<CancellationToken> {
        self.task_cancellation_token
            .lock()
            .ok()
            .and_then(|active| active.clone())
    }

    /// Send internal submission.
    ///
    /// Currently, this method is only for emitting [`Op::TurnEnd`].
    fn submit_internal(&self, op: Op) {
        let Some(submitter) = &self.submitter else {
            log::error!("cannot resend an engine event without an attached submitter");
            return;
        };
        let _ = submitter.submit(op);
    }

    /// Runtime wasm-middleware host loaded from the project config.
    pub(crate) fn middleware_host(&self) -> &MiddlewareHost {
        self.agent_state.middleware_host()
    }

    pub(crate) fn agent_state(&self) -> Arc<AgentState> {
        Arc::clone(&self.agent_state)
    }

    /// Initialize this session's agent state in the background.
    ///
    /// Collecting middleware slash commands runs Wasm modules, so the
    /// conversation starts right away instead of waiting for it.
    fn spawn_agent_initialization(&self) {
        let agent_state = self.agent_state();
        tokio::spawn(async move { agent_state.initialize().await });
    }

    pub(crate) fn client(&self) -> LlmClient {
        // AgentState may be shared by different sessions. Bind a clone here so
        // normal calls, compaction and middleware calls all use this session's
        // identity, while resumed sessions keep their original routing key.
        self.agent_state.client().clone().with_session_id(&self.id)
    }

    pub(crate) fn cwd(&self) -> &Path {
        self.agent_state.cwd()
    }

    /// Spawn a task using the cancellation token installed by the event loop.
    ///
    /// `id` is an identifier of the task (typically a submission id from the
    /// client).
    pub(crate) fn spawn_task<F, Fut>(self: Arc<Self>, id: &str, f: F)
    where
        F: FnOnce(Arc<Self>, CancellationToken) -> Fut + Send + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        let Some(cancel_token) = self.active_cancel_token() else {
            self.emit_turn_failed(
                id,
                &Coded::message_only(
                    "internal: task spawned without claiming the busy slot",
                    "internal.logic",
                ),
            );
            return;
        };
        let id_str = id.to_owned();
        let session = Arc::clone(&self);
        let task = tokio::spawn(async move {
            let _guard = TurnEndGuard {
                session: Arc::clone(&self),
                id: id_str.clone(),
            };
            self.emit(&id_str, EventMsg::TurnStarted);
            f(Arc::clone(&self), cancel_token).await;
        });
        *session.task.lock().unwrap() = Some(task);
    }

    // BELOW ARE UTILITY FUNCTION FOR ENGINE IMPLEMENTATION

    fn middleware_turn_context<'a>(&'a self, id: &'a str) -> MiddlewareTurnContext<'a> {
        MiddlewareTurnContext {
            client: Cow::Owned(self.client()),
            roots: Cow::Owned(self.agent_state().middleware_host().roots().to_owned()),
            session_id: self.id(),
            turn_id: id,
            cwd: self.cwd(),
            is_subagent: self.is_subagent,
            ui_kind: self.agent_state.ui_kind(),
            compaction_count: self.agent_state().middleware_host().compaction_count(),
            session_title: self
                .agent_state
                .session_store()
                .and_then(|store| store.get(self.id()).ok().flatten())
                .map_or_default(|row| row.label().to_owned()),
        }
    }

    /// The capabilities a call's tool declared at registration — what the
    /// call MAY exercise. Empty for an unknown tool or one that declared none.
    fn declared_capabilities(&self, call: &ToolCall) -> Vec<crate::tools::ToolCapability> {
        self.agent_state
            .declared_tool_capabilities(&call.function.name)
    }

    /// Open the mailbox and notify middleware that a turn is starting.
    pub(crate) async fn begin_turn(&self, id: &str, input: &str) {
        self.agent_state.open_mailbox();
        self.steer_queue_pending.store(true, Ordering::Relaxed);
        if let Some(audit) = self
            .middleware_host()
            .notify_turn_started(&self.middleware_turn_context(id), input, &self.messages())
            .await
        {
            self.record_middleware(id, None, audit);
        }
    }

    /// Notify middleware that a turn completed, and resolve the winning
    /// `session.continue` proposal on the spot: accepted into the slot, or
    /// rejected with the reason in the audit.
    pub(crate) async fn notify_middleware_turn_completed(&self, id: &str) {
        let allow_continuation = self.allow_auto_continuation();
        let (mut audit, continuation, title) = self
            .middleware_host()
            .notify_turn_completed(
                &self.middleware_turn_context(id),
                &self.messages(),
                self.context_tokens(),
                self.token_count.summary(),
                allow_continuation,
            )
            .await;
        if let Some(SessionTitleProposal { module_id, title }) = title {
            let point_audit = audit.get_or_insert_with(|| {
                MiddlewarePointAudit::new(crate::middleware::POINT_TURN_END)
            });
            let changed = if self.is_subagent {
                Ok(false)
            } else {
                self.agent_state.session_store().map_or(Ok(false), |store| {
                    store.set_generated_title(self.id(), &title)
                })
            };
            match changed {
                Ok(true) => {
                    point_audit.record_applied(&module_id, "session.title.set", None, Some(&title));
                    self.emit(id, EventMsg::TitleUpdated { title });
                }
                Ok(false) => {
                    point_audit.record_rejected(&module_id, "session.title.set", title.len());
                }
                Err(error) => {
                    log::warn!("session index: {error:#}");
                    point_audit.record_rejected(&module_id, "session.title.set", title.len());
                }
            }
        }
        if let Some(audit) = audit {
            self.record_middleware(id, None, audit);
        }
        if let Some(continuation) = continuation {
            self.accept_or_reject_continuation(id, continuation);
        }
    }

    /// Accept a proposal into the slot and announce it, or reject it with the
    /// reason recorded against the proposing turn.
    fn accept_or_reject_continuation(&self, turn_id: &str, continuation: SessionContinuation) {
        let reject = |detail: &str| {
            log::info!(
                "middleware {}: session.continue rejected: {detail}",
                continuation.module_id
            );
            let mut audit = MiddlewarePointAudit::new(crate::middleware::POINT_TURN_END);
            audit.record_rejected(
                &continuation.module_id,
                "session.continue",
                continuation.content.len(),
            );
            self.record_middleware(turn_id, None, audit);
        };
        // User work first; a rejection is "not now" — the module is asked
        // again at the next turn.end.
        if !self.queue.lock().unwrap().is_empty() {
            reject("user input is waiting");
            return;
        }
        let Some(submitter) = &self.submitter else {
            reject("this session cannot start turns");
            return;
        };
        // Check, announce, and store under the slot lock: an interrupt or
        // shutdown either settles before the store or finds the stored slot.
        let mut slot = self.autonomy.slot.lock().unwrap();
        let vetoed = if slot.closed {
            Some("the session ended")
        } else if self
            .active_cancel_token()
            .is_some_and(|token| token.is_cancelled())
        {
            Some("the turn was interrupted")
        } else if !self.agent_state.has_event_listener() {
            Some("the conversation was closed")
        } else {
            None
        };
        if let Some(detail) = vetoed {
            drop(slot);
            reject(detail);
            return;
        }
        let submission_id = submitter.mint_id();
        self.emit(
            turn_id,
            EventMsg::AutoContinuation {
                submission_id: submission_id.clone(),
                module_id: continuation.module_id.clone(),
                content: continuation.content.clone(),
            },
        );
        slot.pending = Some(PendingContinuation {
            submission_id,
            module_id: continuation.module_id,
            content: continuation.content,
            turn_id: turn_id.to_owned(),
        });
    }

    /// Take the accepted continuation as a ready-to-start submission,
    /// recording it as applied.
    pub(crate) fn take_continuation_submission(&self) -> Option<Submission> {
        // The frontend may have gone away since acceptance; without a
        // listener nobody could observe or interrupt the new turn.
        if !self.agent_state.has_event_listener() {
            self.take_continuation_dropped(false, "the conversation was closed");
            return None;
        }
        let pending = self.autonomy.slot.lock().unwrap().pending.take()?;
        let mut audit = MiddlewarePointAudit::new(crate::middleware::POINT_TURN_END);
        audit.record_applied(
            &pending.module_id,
            "session.continue",
            None,
            Some(&pending.submission_id),
        );
        self.record_middleware(&pending.turn_id, None, audit);
        self.autonomy.consecutive.fetch_add(1, Ordering::Relaxed);
        Some(Submission::new(
            pending.submission_id,
            UserInputPayload::synthetic(pending.content, pending.module_id),
        ))
    }

    /// Drop the accepted continuation, if any, and announce the drop.
    pub(crate) fn take_continuation_dropped(&self, interrupted: bool, detail: &str) {
        let Some(pending) = self.autonomy.slot.lock().unwrap().pending.take() else {
            return;
        };
        log::info!(
            "middleware {}: session.continue {} dropped: {detail}",
            pending.module_id,
            pending.submission_id
        );
        let mut audit = MiddlewarePointAudit::new(crate::middleware::POINT_TURN_END);
        audit.record_rejected(
            &pending.module_id,
            "session.continue",
            pending.content.len(),
        );
        self.record_middleware(&pending.turn_id, None, audit);
        self.emit(
            &pending.turn_id,
            EventMsg::AutoContinuationDropped {
                submission_id: pending.submission_id,
                module_id: pending.module_id,
                interrupted,
                detail: detail.to_owned(),
            },
        );
    }

    /// Close the slot at loop exit: drop any pending continuation and refuse
    /// later stores from a turn task racing shutdown.
    pub(crate) fn close_continuation_slot(&self) {
        self.autonomy.slot.lock().unwrap().closed = true;
        self.take_continuation_dropped(false, "the session ended");
    }

    /// Whether the host can and may start another middleware-authored turn.
    fn allow_auto_continuation(&self) -> bool {
        self.submitter.is_some() && self.autonomy.ceiling_allows()
    }

    /// Record whether the running turn is middleware-authored; turn ends
    /// clear it without resetting the ceiling.
    pub(crate) fn note_turn_provenance(&self, synthetic: bool) {
        self.autonomy.note_provenance(synthetic);
    }

    /// Whether the currently running turn is middleware-authored.
    pub(crate) fn current_turn_synthetic(&self) -> bool {
        self.autonomy.current_turn_synthetic()
    }

    /// Steer a user message into the running turn's mailbox.
    pub(crate) fn steer_user_input(&self, event_id: &str, input: &UserInputPayload) -> bool {
        let pushed = self
            .agent_state
            .try_push_mail(
                crate::agent::MailType::Steering {
                    submission_id: event_id.to_owned(),
                    input: input.clone(),
                },
                Message::user_from_input(input),
            )
            .is_ok();
        if pushed && !input.client_message_id().is_empty() {
            self.emit(
                event_id,
                EventMsg::QueueMessageState {
                    client_message_id: input.client_message_id().to_owned(),
                    state: QueueMessageState::Steering,
                },
            );
        }
        pushed
    }

    /// Send the current history to the model and return its reply.
    ///
    /// Middleware may rewrite both the request and reply. The reply is
    /// announced but not recorded; the caller records it. Model call failures
    /// also emit an `Error` event.
    pub(crate) async fn call_llm(
        &self,
        id: &str,
        cancel: &CancellationToken,
    ) -> Result<Message, SessionError> {
        let agent_state = self.agent_state();
        let mut tool_specs = agent_state.tool_specs();
        let (mut messages, short_circuit, request_audit) = self
            .middleware_host()
            .reduce_model_request(
                self.middleware_turn_context(id),
                self.messages(),
                &mut tool_specs,
            )
            .await;
        if let Some(audit) = request_audit {
            self.record_middleware(id, None, audit);
        }
        let reply_msg = if let Some(reply) = short_circuit {
            // Middleware answered this call itself: the model is not asked,
            // and, like a short-circuited tool's result, the reply is final,
            // so `model.after_response` does not see it either.
            reply
        } else {
            // The history keeps the user's images as files: load them now.
            for message in &mut messages {
                crate::attachments::load_images(
                    agent_state.cwd(),
                    &self.id,
                    &mut message.attachments,
                );
            }
            let handler = EventEmitter {
                id,
                session: self,
                retry_count: 0,
            };
            let reply = self
                .client()
                .stream(&messages, &tool_specs, handler, cancel)
                .await
                .map_err(|e| {
                    if matches!(e, LlmError::ContextWindowExceeded(_)) {
                        self.token_count.mark_full(self.compact_limit());
                    }
                    self.emit_turn_failed(id, &e);
                    log::error!("{e:#}");
                    SessionError::LlmCall(e)
                })?;
            let mut reply_msg = reply.message().clone();

            if let Some(usage) = reply.usage() {
                self.record_usage(usage);
            }

            let response_audit = self
                .middleware_host()
                .reduce_model_response(&self.middleware_turn_context(id), &mut reply_msg)
                .await;
            if let Some(audit) = response_audit {
                self.record_middleware(id, None, audit);
            }
            reply_msg
        };

        self.emit(
            id,
            EventMsg::AgentMessage {
                text: reply_msg
                    .content
                    .as_ref()
                    .map_or_else(String::new, Clone::clone),
                response_id: reply_msg.response_id.clone(),
            },
        );
        Ok(reply_msg)
    }

    pub(crate) async fn call_tool(
        &self,
        id: &str,
        mut call: ToolCall,
        cancel: &CancellationToken,
    ) -> anyhow::Result<(String, Option<i32>)> {
        let declared = self.declared_capabilities(&call);
        let (blocked_output, gate_audit) = self
            .middleware_host()
            .reduce_tool_before(&self.middleware_turn_context(id), &mut call, &declared)
            .await;
        if let Some(audit) = gate_audit {
            self.record_middleware(id, Some(call.id.clone()), audit);
        }

        log::info!(
            "Tool Call: id={}, tool={}, args=[redacted]",
            call.id,
            call.function.name
        );
        self.emit(
            id,
            EventMsg::ToolCallBegin {
                call_id: call.id.clone(),
                tool: call.function.name.clone(),
                args: call.function.arguments.clone(),
            },
        );

        let (output, exit_code, media) = if let Some((mut output, exit_code)) = blocked_output {
            cap_tool_output(&mut output, self.tool_output_max_bytes());
            (output, exit_code, Vec::new())
        } else {
            let dispatched = self
                .agent_state()
                .dispatch_tool(
                    &call.function.name,
                    &call.function.arguments,
                    cancel,
                    &self.id,
                )
                .await;
            match dispatched {
                // Not a result: no `tool.after_execute` until the call has run.
                Ok(ToolOutput {
                    approval: Some(approval),
                    ..
                }) => {
                    let (output, exit_code) = approval::request(self, id, &call, approval);
                    (output, exit_code, Vec::new())
                }
                dispatched => self.settle_tool_result(id, &call, dispatched).await,
            }
        };

        // Typed attachments carry origin (this call id), audit metadata, and
        // the live bytes together.
        let attachments: Vec<_> = media
            .into_iter()
            .map(|image| ToolOutputAttachment::from_validated(&call.id, image))
            .collect();
        let image_urls: Vec<String> = attachments
            .iter()
            .map(|attachment| attachment.data_url.clone())
            .collect();

        self.emit(
            id,
            EventMsg::ToolCallEnd {
                call_id: call.id.clone(),
                output: output.clone(),
                exit_code,
                images: image_urls,
            },
        );
        let mut result = Message::tool_result(call.id, output.clone());
        result.exit_code = exit_code;
        self.record(result);
        // The wire tool result is text-only (see `Message::to_response_items`),
        // so any images the tool produced ride in as a follow-up user message
        // carrying typed tool attachments, lowered to provider image parts only
        // at the request boundary. Recorded after the tool result so the model
        // reads the image where the tool returned it.
        //
        // The text is a non-empty label, not empty: the bytes are not persisted,
        // so after a resume this message is replayed as text only. An empty-
        // content user message is a hard API error; the label keeps the replayed
        // message valid and its attachment metadata records what was shown.
        if !attachments.is_empty() {
            let mut image_msg = Message::user("(image from the previous tool call)");
            image_msg.tool_output_attachments = attachments;
            self.record(image_msg);
            // Bound live memory across a long session by total attachment bytes.
            self.retain_tool_images_within_budget(LIVE_TOOL_IMAGE_BUDGET);
        }
        Ok((output, exit_code))
    }

    /// Turn what a tool returned into the result its call reports: validate
    /// the images, run the `tool.after_execute` pass, and apply the hard limit.
    async fn settle_tool_result(
        &self,
        id: &str,
        call: &ToolCall,
        dispatched: anyhow::Result<ToolOutput>,
    ) -> (String, Option<i32>, Vec<ToolOutputImage>) {
        // Every result meets the hard limit once before it reaches events, the
        // transcript, or model history; one oversized result must never
        // overflow the next model request.
        let max_bytes = self.tool_output_max_bytes();
        let (mut output, exit_code, used, images, dispatch_ok) = match dispatched {
            Ok(r) => (r.output, r.exit_code, r.used, r.images, true),
            Err(e) => failed_tool_dispatch(e),
        };
        // Validate images centrally: a supported data:image within size and
        // dimension bounds, never an arbitrary URL. Rejected images are
        // dropped and the model is told in-band.
        let (mut media, image_notice) = crate::tools::media::validate_all(images);
        // The attachment is gone before any handler runs, so the log starts
        // with it. Its note is appended after the handlers that may change
        // the result, where none can erase it.
        let dropped = image_notice.is_some();
        let success = dispatch_ok && exit_code.is_none_or(|code| code == 0);
        // The host's own edits run inside the pass: after the handlers
        // that may change the result and before those that cannot, so the
        // latter see the result committed to session history.
        let after_audit = self
            .middleware_host()
            .reduce_tool_after(
                &self.middleware_turn_context(id),
                call,
                &mut output,
                &mut media,
                success,
                &used,
                Vec::from_iter(dropped.then_some(ToolResultEdit::ATTACHMENT_DROPPED)),
                |output| {
                    let mut edits = Vec::new();
                    output.push_str(image_notice.as_deref().unwrap_or_default());
                    if cap_tool_output(output, max_bytes) {
                        edits.push(ToolResultEdit::TRUNCATED);
                    }
                    edits
                },
            )
            .await;
        if let Some(audit) = after_audit {
            self.record_middleware(id, Some(call.id.clone()), audit);
        }
        (output, exit_code, media)
    }
}

fn failed_tool_dispatch(
    error: anyhow::Error,
) -> (
    String,
    Option<i32>,
    Vec<crate::tools::ToolCapability>,
    Vec<String>,
    bool,
) {
    (
        format!("error: {error:#}"),
        Some(FAILURE_EXIT_CODE),
        Vec::new(),
        Vec::new(),
        false,
    )
}

struct EventEmitter<'a> {
    id: &'a str,
    session: &'a Session,
    retry_count: usize,
}

impl<'a> LlmStreamHandler for EventEmitter<'a> {
    fn on_message_delta(&mut self, content: &str) -> Result<(), anyhow::Error> {
        self.session.emit(
            self.id,
            EventMsg::AgentMessageDelta {
                delta: content.to_owned(),
            },
        );
        Ok(())
    }
    fn on_reasoning_delta(
        &mut self,
        item_id: &str,
        summary_index: u32,
        delta: &str,
    ) -> Result<(), anyhow::Error> {
        self.session.emit(
            self.id,
            EventMsg::ReasoningSummaryDelta {
                item_id: item_id.to_owned(),
                summary_index,
                delta: delta.to_owned(),
            },
        );
        Ok(())
    }
    fn on_web_search_call(
        &mut self,
        item_id: &str,
        output_index: u32,
        status: &str,
        action: Option<&serde_json::Value>,
    ) -> Result<(), anyhow::Error> {
        self.session.emit(
            self.id,
            EventMsg::WebSearchCall {
                item_id: item_id.to_owned(),
                output_index,
                status: status.to_owned(),
                action: action.cloned(),
            },
        );
        Ok(())
    }
    fn on_retry(&mut self, err: &LlmError, retry_delay: Duration, max_attempts: Option<usize>) {
        self.retry_count += 1;

        log::warn!(
            "llm call failed (retry {}/{max_attempts:?} in {retry_delay:?}): {err}",
            self.retry_count
        );

        self.session.emit(
            self.id,
            EventMsg::StreamRetry {
                attempt: u32::try_from(self.retry_count).unwrap_or(u32::MAX),
                max_attempts: max_attempts.map(|x| u32::try_from(x).unwrap_or(u32::MAX)),
                message: err.to_string(),
            },
        );
    }
}

/// Session-scoped state for middleware-driven autonomy, grouped so
/// [`Session`] itself stays about the conversation.
struct Autonomy {
    /// Ceiling on consecutive middleware-authored turns (0 = unlimited).
    limit: u32,
    /// Middleware-authored turns since the last real user input.
    consecutive: AtomicU32,
    /// The continuation accepted at `turn.end`. At most one, and it never
    /// travels through the submission channel: interrupt clears it, the
    /// engine loop takes it at `TurnEnd`, loop exit closes the slot.
    slot: Mutex<ContinuationSlot>,
    /// Whether the running turn is middleware-authored; user input arriving
    /// during such a turn steers instead of queueing.
    current_turn_synthetic: std::sync::atomic::AtomicBool,
}

impl Autonomy {
    fn new() -> Self {
        Self {
            limit: auto_continuation_limit(),
            consecutive: AtomicU32::new(0),
            slot: Mutex::new(ContinuationSlot::default()),
            current_turn_synthetic: std::sync::atomic::AtomicBool::new(false),
        }
    }

    /// Whether the ceiling permits another middleware-authored turn.
    fn ceiling_allows(&self) -> bool {
        self.limit == 0 || self.consecutive.load(Ordering::Relaxed) < self.limit
    }

    fn note_provenance(&self, synthetic: bool) {
        self.current_turn_synthetic
            .store(synthetic, std::sync::atomic::Ordering::Relaxed);
    }

    fn current_turn_synthetic(&self) -> bool {
        self.current_turn_synthetic
            .load(std::sync::atomic::Ordering::Relaxed)
    }
}

/// Holds the accepted continuation; closed at loop exit so a turn task
/// racing shutdown cannot install one nobody will settle.
#[derive(Default)]
struct ContinuationSlot {
    closed: bool,
    pending: Option<PendingContinuation>,
}

/// A continuation accepted at `turn.end`, waiting for the engine loop to
/// start it.
struct PendingContinuation {
    submission_id: String,
    module_id: String,
    content: String,
    /// The turn whose `turn.end` proposed it, for audit and event correlation.
    turn_id: String,
}

struct TurnEndGuard {
    session: Arc<Session>,
    id: String,
}

impl Drop for TurnEndGuard {
    fn drop(&mut self) {
        if std::thread::panicking() {
            self.session.emit_turn_failed(
                &self.id,
                &Coded::message_only("internal: the turn task panicked", "panic"),
            );
        }
        // No sub-task outlives its turn, however the turn ended.
        self.session.agent_state().abort_sub_tasks();
        // Also runs when a cancelled task is forcibly aborted or the session
        // closes before the engine can drain its mailbox.
        self.session.requeue_unread_steering();
        // A turn that ended before reading its queued inputs leaves them queued.
        self.session
            .steer_queue_pending
            .store(false, Ordering::Relaxed);
        self.session.transcript.sync();
        self.session.submit_internal(Op::TurnEnd);
    }
}

/// The user's auto-compaction override: the `SAKANA_AUTO_COMPACT_TOKEN_LIMIT`
/// env var, then `auto_compact_tokens` in the user config's `[runtime.context]`.
fn auto_compact_override() -> Option<u64> {
    std::env::var(AUTO_COMPACT_TOKEN_LIMIT_ENV)
        .ok()
        .and_then(|s| s.parse().ok())
        .filter(|&n: &u64| n > 0)
        .or_else(|| {
            let path = crate::project_config::global_config_path()?;
            crate::project_config::ContextConfig::load(&path)
                .ok()?
                .auto_compact_tokens
                .filter(|&n| n > 0)
        })
}

/// Resolve the consecutive auto-continuation ceiling from the environment,
/// falling back to [`DEFAULT_AUTO_CONTINUATION_LIMIT`]. `0` disables it.
fn auto_continuation_limit() -> u32 {
    std::env::var(AUTO_CONTINUATION_LIMIT_ENV)
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(DEFAULT_AUTO_CONTINUATION_LIMIT)
}

/// Rough token estimate: `ceil(byte_length / 4)`. Mirrors codex's approximation
/// so the compaction budget selects the same messages. Cheap; also seeds the
/// post-compaction trigger until the next API call reports usage.
pub(crate) const fn approx_token_count(text: &str) -> u64 {
    (text.len() as u64).div_ceil(4)
}

/// Cut `output` to `max_bytes`, keeping both ends under a header that says so:
/// the end of a command's output carries its final error.
///
/// The header counts against `max_bytes`, so a cut result is not cut again.
/// Returns whether it cut.
fn cap_tool_output(output: &mut String, max_bytes: usize) -> bool {
    const MARK: &str = "\n…[truncated]…\n";
    if output.len() <= max_bytes {
        return false;
    }
    let header = format!(
        "Warning: tool output truncated (original {} bytes, middle removed)\n\n",
        output.len()
    );
    let half = max_bytes.saturating_sub(header.len() + MARK.len()) / 2;
    let head = &output[..output.floor_char_boundary(half)];
    let tail = &output[output.ceil_char_boundary(output.len() - half)..];
    *output = format!("{header}{head}{MARK}{tail}");
    true
}

/// Approximate a history's token size, including Responses output items. Those
/// items replace the reconstructed tool-call estimate when present so content
/// is not counted twice.
pub(crate) fn approx_history_tokens(history: &[Message]) -> u64 {
    history
        .iter()
        .map(|m| {
            let content = approx_token_count(m.content.as_deref().unwrap_or(""));
            let structured = if m.response_items.is_empty() {
                m.tool_calls.as_ref().map_or(0, |tc| {
                    approx_token_count(&serde_json::to_string(tc).unwrap_or_default())
                })
            } else {
                approx_token_count(&serde_json::to_string(&m.response_items).unwrap_or_default())
            };
            content + structured
        })
        .sum()
}

/// Reconstruct the live history from a transcript (what resume does).
///
/// This replays records, resetting to each compaction's `replacement`, then
/// replays later messages. Last compaction wins. Raw folded messages stay in
/// the log for [`read_messages`].
///
/// Fill missing tool results in the restored history without changing the log.
/// An interrupted tool may have performed its operation before its result was
/// saved, so recovery reports an unknown outcome rather than retrying it.
///
/// [`read_messages`]: crate::transcript::read_messages
pub fn rebuild(records: Vec<Record>) -> Vec<Message> {
    rebuild_timed(records)
        .into_iter()
        .map(|(_, message)| message)
        .collect()
}

/// [`rebuild`], with the time each message was written: a compaction's for
/// the history it replaced, its call's for a repaired tool result.
pub(crate) fn rebuild_timed(records: Vec<Record>) -> Vec<(u64, Message)> {
    let mut history = Vec::new();
    for record in records {
        match record {
            Record::Message { ts, message } => history.push((ts, message)),
            // An empty replacement would wipe history; ignore it (the constructor
            // rejects empties, but a hand-edited log could carry one).
            Record::Compaction { replacement, .. } if replacement.is_empty() => {
                eprintln!("sakanacode: compaction record has empty replacement; ignoring");
            }
            Record::Compaction {
                ts, replacement, ..
            } => {
                history = replacement
                    .into_iter()
                    .map(|message| (ts, message))
                    .collect();
            }
            // Audit and queue bookkeeping: never part of model-facing history.
            Record::Middleware { .. }
            | Record::Queue { .. }
            | Record::Accepted { .. }
            | Record::TurnFailed { .. }
            | Record::TokenUsage { .. } => {}
        }
    }
    repair_missing_tool_results(history)
}

/// Every message as it was written, interrupted tool calls repaired: the
/// conversation a reader should see, where [`rebuild`] is what the model sees
/// after compaction.
pub(crate) fn replay_timed(records: Vec<Record>) -> Vec<((usize, u64), Message)> {
    let history = records
        .into_iter()
        .enumerate()
        .filter_map(|(position, record)| match record {
            Record::Message { ts, message } => Some(((position, ts), message)),
            Record::Compaction { .. }
            | Record::Middleware { .. }
            | Record::Queue { .. }
            | Record::Accepted { .. }
            | Record::TurnFailed { .. }
            | Record::TokenUsage { .. } => None,
        })
        .collect();
    repair_missing_tool_results(history)
}

/// Everything resume restores from a transcript: the history, the user inputs
/// still queued, and the accepted `client_message_id`s.
fn restore(records: Vec<Record>) -> (Vec<Message>, Vec<UserInputPayload>, VecDeque<String>) {
    let mut queued = Vec::new();
    let mut accepted = VecDeque::new();
    for record in &records {
        if let Record::Queue { pending, .. } = record {
            queued.clone_from(pending);
        } else if let Record::Accepted {
            client_message_id, ..
        } = record
        {
            remember(&mut accepted, client_message_id);
        }
    }
    (rebuild(records), queued, accepted)
}

/// How many accepted `client_message_id`s a session remembers: a resend comes
/// soon after the original, and a long session must not grow without limit.
const ACCEPTED_LIMIT: usize = 1024;

/// Remember `id` among the most recent accepted ids; false when it is already
/// known.
fn remember(accepted: &mut VecDeque<String>, id: &str) -> bool {
    if accepted.iter().any(|known| known == id) {
        return false;
    }
    accepted.push_back(id.to_owned());
    if accepted.len() > ACCEPTED_LIMIT {
        accepted.pop_front();
    }
    true
}

/// Complete interrupted tool calls with an error result when restoring history.
fn repair_missing_tool_results<T: Clone>(history: Vec<(T, Message)>) -> Vec<(T, Message)> {
    let mut calls = Vec::with_capacity(history.len());
    let mut answered = HashSet::new();
    for (_, message) in &history {
        let mut message_calls = Vec::new();
        // Use the same representation as the request builder: raw response
        // items override tool_calls when both are present in an old transcript.
        for item in message.to_response_items() {
            let Some(id) = item["call_id"].as_str().filter(|id| !id.is_empty()) else {
                continue;
            };
            match item["type"].as_str() {
                Some("function_call") => message_calls.push(id.to_owned()),
                Some("function_call_output") => {
                    answered.insert(id.to_owned());
                }
                _ => {}
            }
        }
        calls.push(message_calls);
    }

    let mut repaired = Vec::with_capacity(history.len());
    for ((tag, message), calls) in history.into_iter().zip(calls) {
        repaired.push((tag.clone(), message));
        for id in calls {
            if answered.insert(id.clone()) {
                // Insert beside the call, before subsequent conversation, not
                // at the end of a history that may already have later turns.
                repaired.push((
                    tag.clone(),
                    Message::tool_result(
                        id,
                        r#"{"error":{"code":"agent_aborted","message":"[agent aborted while tool call]","execution_status":"unknown"}}"#,
                    ),
                ));
            }
        }
    }
    repaired
}

#[cfg(test)]
mod tests {
    use super::*;

    use base64::Engine as _;
    use std::path::Path;
    use tokio::sync::mpsc;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use crate::agent::AgentState;
    use crate::client::protocol::FunctionCall;
    use crate::client::retryable::fast_retry_schedule;
    use crate::client::LlmClient;
    use crate::client::LlmError;
    use crate::constants::agent::{DEFAULT_SYSTEM_PROMPT, FALLBACK_AUTO_COMPACT_TOKEN_LIMIT};
    use crate::model_catalog::{self, ModelMetadata};
    use crate::project_config::ToolActivation;
    use crate::protocol::{Attachment, Event};
    use crate::session::client::UserInputOptions;
    use crate::session::store::SessionStore;
    use crate::tools::registry::{root_registry, ModuleSpec};
    use crate::tools::tooldefs::{ToolImpl, ToolOutput};

    #[tokio::test]
    async fn session_affinity_survives_retries_turns_and_resume_without_crossing_sessions() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let server = MockServer::start().await;
        let attempts = AtomicUsize::new(0);
        Mock::given(method("POST"))
            .and(path("/responses"))
            .respond_with(move |_: &wiremock::Request| {
                if attempts.fetch_add(1, Ordering::SeqCst) == 0 {
                    ResponseTemplate::new(503)
                } else {
                    crate::client::mock::completion_response("ok")
                }
            })
            .expect(6)
            .mount(&server)
            .await;
        let cwd = tempfile::tempdir().unwrap();
        let client = LlmClient::new_http(server.uri(), "test-key", "test-model")
            .with_retry_schedule(fast_retry_schedule(1));
        let state = Arc::new(AgentState::new(client, cwd.path()));
        let cancel = CancellationToken::new();
        let session = Session::new("affinity-first", Arc::clone(&state));
        for turn in ["turn-1", "turn-2"] {
            session.record(Message::user(turn));
            session.record(session.call_llm(turn, &cancel).await.unwrap());
        }
        drop(session);
        let resumed = Session::resume("affinity-first".to_owned(), Arc::clone(&state));
        assert!(!resumed.transcript.in_use());
        resumed.call_llm("turn-3", &cancel).await.unwrap();
        // Middleware LLM calls must inherit the same routing identity too.
        resumed
            .middleware_turn_context("turn-3")
            .client
            .oneshot("system", "hello")
            .await
            .unwrap();
        let other = Session::new("affinity-second", state).into_subagent();
        other.call_llm("turn-1", &cancel).await.unwrap();

        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 6);
        for (index, request) in requests.iter().enumerate() {
            let expected = if index < 5 {
                "affinity-first"
            } else {
                "affinity-second"
            };
            assert_eq!(
                request.headers["x-session-affinity"].to_str().unwrap(),
                expected
            );
            assert_eq!(request.headers["x-session-id"], expected);
        }
    }

    #[tokio::test]
    async fn session_affinity_is_omitted_for_unscoped_clients() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/responses"))
            .respond_with(crate::client::mock::completion_response("ok"))
            .expect(2)
            .mount(&server)
            .await;
        let client = LlmClient::new_http(server.uri(), "test-key", "test-model");
        client.oneshot("system", "hello").await.unwrap();
        client
            .with_session_id("old")
            .with_session_id("")
            .oneshot("system", "hello")
            .await
            .unwrap();
        for request in server.received_requests().await.unwrap() {
            assert!(!request.headers.contains_key("x-session-affinity"));
            assert!(!request.headers.contains_key("x-session-id"));
        }
    }

    fn msg(role: &str, content: &str) -> Message {
        match role {
            "user" => Message::user(content),
            "system" => Message::system(content),
            _ => Message {
                role: role.to_owned(),
                content: Some(content.to_owned()),
                tool_output_attachments: Vec::new(),
                attachments: Vec::new(),
                tool_calls: None,
                tool_call_id: None,
                exit_code: None,
                response_items: Vec::new(),
                response_id: None,
                author: None,
                is_cmd: false,
            },
        }
    }

    #[test]
    fn resume_restores_middleware_state_from_its_sidecar() {
        let cwd = tempfile::tempdir().unwrap();
        let agent_state = Arc::new(AgentState::new(LlmClient::new_null(), cwd.path()));
        let session_id = "middleware-state-resume";
        let session = Session::new(session_id, Arc::clone(&agent_state));
        let state_path = transcript::sessions_dir(cwd.path())
            .join(format!("{session_id}.middleware-state.json"));
        std::fs::write(
            &state_path,
            serde_json::to_vec(&std::collections::BTreeMap::from([(
                "@test/state".to_owned(),
                serde_json::json!({ "count": 7, "_private": true }),
            )]))
            .unwrap(),
        )
        .unwrap();
        drop(session);

        let resumed = Session::resume(session_id.to_owned(), agent_state);

        assert_eq!(
            resumed
                .agent_state
                .middleware_host()
                .state_snapshot()
                .get("@test/state"),
            Some(&serde_json::json!({ "count": 7, "_private": true }))
        );
    }

    #[test]
    fn rebuild_without_compaction_is_all_messages() {
        let records = vec![
            Record::message(msg("system", "sys")),
            Record::message(msg("user", "u1")),
            Record::message(msg("assistant", "a1")),
        ];
        let history = rebuild(records);
        assert_eq!(history.len(), 3);
        assert_eq!(history[1].content.as_deref(), Some("u1"));
    }

    /// Build a legacy assistant message with the requested tool calls.
    fn tool_call_message(ids: &[&str]) -> Message {
        Message::assistant("Waiting for tools").with_tool_calls(ids.iter().map(|id| ToolCall {
            id: (*id).to_owned(),
            kind: "function".to_owned(),
            function: crate::client::protocol::FunctionCall {
                name: "wait_sub_tasks".to_owned(),
                arguments: r#"{"subtask_ids":["child"]}"#.to_owned(),
            },
        }))
    }

    #[test]
    fn rebuild_repairs_only_missing_results_before_later_conversation() {
        let history = rebuild(vec![
            Record::message(tool_call_message(&["call_a", "call_b", "call_c"])),
            Record::message(Message::user("child report")),
            Record::message(Message::tool_result("call_b", "completed")),
            Record::message(Message::assistant("next response")),
        ]);
        assert_eq!(history.len(), 6);
        assert_eq!(history[1].tool_call_id.as_deref(), Some("call_a"));
        assert_eq!(history[2].tool_call_id.as_deref(), Some("call_c"));
        for result in &history[1..3] {
            assert_eq!(result.role, "tool");
            let output: serde_json::Value =
                serde_json::from_str(result.content.as_deref().unwrap()).unwrap();
            assert_eq!(
                output,
                serde_json::json!({
                    "error": {
                        "code": "agent_aborted",
                        "message": "[agent aborted while tool call]",
                        "execution_status": "unknown"
                    }
                })
            );
        }
        assert_eq!(history[3].content.as_deref(), Some("child report"));
        assert_eq!(history[4].tool_call_id.as_deref(), Some("call_b"));
        assert_eq!(history[4].content.as_deref(), Some("completed"));
        assert_eq!(history[5].content.as_deref(), Some("next response"));
    }

    #[test]
    fn rebuild_uses_raw_response_items_for_calls_and_results() {
        let call = tool_call_message(&["stale_call"]).with_response_items([
            serde_json::json!({"type": "reasoning", "id": "reasoning_1", "summary": []}),
            serde_json::json!({
                "type": "function_call", "call_id": "call_a",
                "name": "wait_sub_tasks", "arguments": "{}", "status": "completed"
            }),
            serde_json::json!({
                "type": "function_call", "call_id": "call_b",
                "name": "bash", "arguments": "{}", "status": "completed"
            }),
        ]);
        let original_items = call.response_items.clone();
        let history = rebuild(vec![
            Record::message(call),
            Record::message(Message::default().with_response_items([serde_json::json!({
                "type": "function_call_output", "call_id": "call_b", "output": "done"
            })])),
        ]);
        assert_eq!(history.len(), 3);
        assert_eq!(history[0].response_items, original_items);
        assert_eq!(history[1].tool_call_id.as_deref(), Some("call_a"));
        let wire: Vec<_> = history
            .iter()
            .flat_map(Message::to_response_items)
            .collect();
        assert_eq!(wire.len(), 5);
        assert_eq!(wire[3]["type"], "function_call_output");
        assert_eq!(wire[3]["call_id"], "call_a");
        assert_eq!(wire[4]["call_id"], "call_b");
    }

    #[test]
    fn rebuild_skips_middleware_audit_records() {
        let records = vec![
            Record::message(msg("user", "u1")),
            Record::middleware(
                "turn-1",
                None,
                MiddlewarePointAudit::new("model.before_call"),
            ),
            Record::message(msg("tool", "compressed")),
        ];
        let history = rebuild(records);
        assert_eq!(history.len(), 2);
        assert_eq!(history[1].content.as_deref(), Some("compressed"));
    }

    /// A tool result over the hard limit is cut once, centrally, before it is
    /// emitted, recorded, or returned — so one huge result can't overflow the
    /// next model request.
    #[tokio::test]
    async fn call_tool_caps_oversized_result_for_model() {
        let cwd_guard = tempfile::tempdir().unwrap();
        let cwd = cwd_guard.path().to_path_buf();
        let (agent_state, _rx) =
            AgentState::test_with_cwd_and_event_rx(LlmClient::new_null(), &cwd);
        let session = Session::new("s".to_owned(), agent_state);
        let call = ToolCall {
            id: "call_1".to_owned(),
            kind: "function".to_owned(),
            function: FunctionCall {
                name: "bash".to_owned(),
                arguments: r#"{"command":"yes | head -c 600000; echo LAST-LINE"}"#.to_owned(),
            },
        };

        let (output, exit_code) = session
            .call_tool("turn-1", call, &CancellationToken::new())
            .await
            .unwrap();

        assert_eq!(exit_code, Some(0));
        // The null client's model is uncataloged, so the fallback window applies.
        assert!(
            output.starts_with("Warning: tool output truncated (original 600"),
            "{}",
            &output[..80]
        );
        assert!(output.contains("middle removed)\n\nexit code 0\n"));
        assert!(output.ends_with("LAST-LINE\n"));
        assert!(output.len() <= 272_000, "{}", output.len());
    }

    #[tokio::test]
    async fn call_tool_dispatch_errors_report_a_failure_exit_code() {
        let cwd = tempfile::tempdir().unwrap();
        let (agent_state, mut event_rx) =
            AgentState::test_with_cwd_and_event_rx(LlmClient::new_null(), cwd.path());
        let session = Session::new("s".to_owned(), agent_state);
        let call = ToolCall {
            id: "call_1".to_owned(),
            kind: "function".to_owned(),
            function: FunctionCall {
                name: "unknown_tool".to_owned(),
                arguments: "{}".to_owned(),
            },
        };

        let (output, exit_code) = session
            .call_tool("turn-1", call, &CancellationToken::new())
            .await
            .unwrap();

        assert!(output.starts_with("error: unknown tool: unknown_tool"));
        assert_eq!(exit_code, Some(FAILURE_EXIT_CODE));
        let events = std::iter::from_fn(|| event_rx.try_recv().ok())
            .map(|event| event.msg)
            .collect::<Vec<_>>();
        assert!(matches!(
            events.as_slice(),
            [
                EventMsg::ToolCallBegin { call_id, .. },
                EventMsg::ToolCallEnd {
                    call_id: end_call_id,
                    exit_code: Some(FAILURE_EXIT_CODE),
                    ..
                }
            ] if call_id == end_call_id
        ));
    }

    /// The host's note about an attachment it dropped is its own edit of the
    /// result: it lands after the tool's text. The attachment itself is gone
    /// before any handler runs, so the first one is already told.
    #[tokio::test]
    async fn call_tool_notes_a_dropped_attachment_after_the_tools_text() {
        use crate::middleware::audit::MiddlewarePointAudit;
        use crate::middleware::{
            Middleware, MiddlewareAction, MiddlewareEventPayload, MiddlewareState,
            MiddlewareTurnContext, POINT_TOOL_AFTER_EXECUTE,
        };

        // The registry is process-wide, so the probe answers for one tool only.
        static SEEN: Mutex<Vec<(String, String)>> = Mutex::new(Vec::new());
        struct Probe;
        impl Middleware for Probe {
            fn id(&self) -> &str {
                "@test/edit-log-probe"
            }
            fn handles(&self, point: &str) -> bool {
                point == POINT_TOOL_AFTER_EXECUTE
            }
            fn priority(&self) -> i64 {
                0
            }
            fn description(&self) -> &str {
                "records the edit log dropped_shot arrives with"
            }
            fn invoke_one(
                &self,
                _point: &str,
                _context: &MiddlewareTurnContext<'_>,
                payload: MiddlewareEventPayload,
                _state: &mut MiddlewareState,
                _audit: &mut MiddlewarePointAudit,
            ) -> std::pin::Pin<Box<dyn Future<Output = Vec<MiddlewareAction>> + Send>> {
                if let MiddlewareEventPayload::ToolAfterExecutePayload(payload) = payload {
                    if payload.tool_name == "dropped_shot" {
                        *SEEN.lock().unwrap() = payload
                            .result_edit_log
                            .into_iter()
                            .map(|edit| (edit.actor, edit.edit_kind_code))
                            .collect();
                    }
                }
                Box::pin(async { Vec::new() })
            }
        }
        crate::middleware::register_builtin_middleware(Probe).unwrap();

        let cwd_guard = tempfile::tempdir().unwrap();
        let cwd = cwd_guard.path().to_path_buf();
        let spec = serde_json::from_value(serde_json::json!({
            "type": "function",
            "name": "dropped_shot",
            "description": "test image tool",
            "parameters": { "type": "object", "properties": {} },
        }))
        .unwrap();
        // Default-off, so the stub reaches only the agent that turns it on.
        root_registry().register(
            &Arc::new(ModuleSpec::new(
                "@test/dropped-shot",
                "Dropped shot",
                "test stub",
                false,
            )),
            spec,
            ToolImpl::from_async_fn(|_args| async {
                Ok(ToolOutput::text("captured").with_images(["https://x/y.png".to_owned()]))
            }),
            Vec::new(),
        );
        let mut activation = ToolActivation::default();
        activation.set_module_enabled("@test/dropped-shot".to_owned(), true);
        let agent_state = Arc::new(
            AgentState::new(LlmClient::new_null(), &cwd).with_tool_activation(&activation),
        );
        let session = Session::new("s".to_owned(), agent_state);
        let call = ToolCall {
            id: "call_1".to_owned(),
            kind: "function".to_owned(),
            function: FunctionCall {
                name: "dropped_shot".to_owned(),
                arguments: "{}".to_owned(),
            },
        };

        let (output, _exit) = session
            .call_tool("turn-1", call, &CancellationToken::new())
            .await
            .unwrap();

        assert!(
            output.starts_with("captured\n\nNote: 1 of 1 image(s) were dropped"),
            "{output}"
        );
        assert_eq!(
            *SEEN.lock().unwrap(),
            [("host".to_owned(), "attachment_dropped".to_owned())]
        );
    }

    /// A tool that returns images (e.g. a `computer` screenshot) gets those
    /// images injected as a follow-up user message right after the text tool
    /// result, so they reach the model through the `input_image` path while the
    /// wire tool result itself stays text-only.
    #[tokio::test]
    async fn call_tool_injects_tool_images_as_user_message() {
        // A real 1x1 PNG: images now pass central validation, so a bogus URL
        // would be dropped. The validated data URL is canonical (re-emitted
        // from the decoded bytes), so it round-trips to the same string.
        let png = {
            let img = image::RgbaImage::from_pixel(1, 1, image::Rgba([1, 2, 3, 255]));
            let mut buf = Vec::new();
            image::DynamicImage::ImageRgba8(img)
                .write_to(&mut std::io::Cursor::new(&mut buf), image::ImageFormat::Png)
                .unwrap();
            buf
        };
        let data_url = format!(
            "data:image/png;base64,{}",
            base64::engine::general_purpose::STANDARD.encode(&png)
        );

        let cwd_guard = tempfile::tempdir().unwrap();
        let cwd = cwd_guard.path().to_path_buf();
        let spec = serde_json::from_value(serde_json::json!({
            "type": "function",
            "name": "shot",
            "description": "test image tool",
            "parameters": { "type": "object", "properties": {} },
        }))
        .unwrap();
        let tool_url = data_url.clone();
        // Default-off, so the stub reaches only the agent that turns it on.
        root_registry().register(
            &Arc::new(ModuleSpec::new("@test/shot", "Shot", "test stub", false)),
            spec,
            ToolImpl::from_async_fn(move |_args| {
                let url = tool_url.clone();
                async move { Ok(ToolOutput::text("captured").with_images([url])) }
            }),
            // A stub that fabricates its image; it exercises no gated
            // capability.
            Vec::new(),
        );
        let mut activation = ToolActivation::default();
        activation.set_module_enabled("@test/shot".to_owned(), true);
        let agent_state = Arc::new(
            AgentState::new(LlmClient::new_null(), &cwd).with_tool_activation(&activation),
        );
        let session = Session::new("s".to_owned(), agent_state);

        let call = ToolCall {
            id: "call_1".to_owned(),
            kind: "function".to_owned(),
            function: FunctionCall {
                name: "shot".to_owned(),
                arguments: "{}".to_owned(),
            },
        };
        let (output, _exit) = session
            .call_tool("turn-1", call, &CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(output, "captured");

        let history = session.history.lock().unwrap();
        let tool_result = history
            .iter()
            .position(|m| m.role == "tool")
            .expect("tool result recorded");
        // The carrier user message holds a typed tool attachment: durable
        // metadata (persisted) plus the live bytes, associated with the tool
        // call by id.
        let image_msg = &history[tool_result + 1];
        assert_eq!(image_msg.role, "user");
        assert_eq!(image_msg.tool_output_attachments.len(), 1);
        let attachment = &image_msg.tool_output_attachments[0];
        assert_eq!(attachment.data_url, data_url);
        assert_eq!(attachment.meta.mime, "image/png");
        assert_eq!((attachment.meta.width, attachment.meta.height), (1, 1));

        // Regression: attachment bytes are `#[serde(skip)]`, so a resumed session
        // replays this message without them. It must still be a valid user
        // message — non-empty content — or the API rejects the whole request.
        let mut replayed = image_msg.clone();
        replayed
            .tool_output_attachments
            .iter_mut()
            .for_each(|a| a.data_url.clear());
        let wire = replayed.to_response_items();
        let content = wire[0]["content"]
            .as_str()
            .expect("content is a string once images are gone");
        assert!(
            !content.trim().is_empty(),
            "replayed image message must not have empty content"
        );

        drop(history);
    }

    /// Send workspace images to the model in their original format, regardless of extension.
    #[tokio::test]
    async fn read_image_reaches_model_without_conversion() {
        use crate::client::protocol::FunctionCall;
        use base64::Engine as _;

        let dir = tempfile::tempdir().unwrap();
        let state = Arc::new(
            AgentState::new(LlmClient::new_null(), dir.path())
                .with_policy(crate::policy::Policy::read_only([dir.path().to_owned()])),
        );
        let session = Session::new("images".to_owned(), state);
        for format in [
            image::ImageFormat::Png,
            image::ImageFormat::Jpeg,
            image::ImageFormat::WebP,
        ] {
            let img = image::RgbImage::from_pixel(2, 3, image::Rgb([255, 0, 0]));
            let mut bytes = std::io::Cursor::new(Vec::new());
            image::DynamicImage::ImageRgb8(img)
                .write_to(&mut bytes, format)
                .unwrap();
            let bytes = bytes.into_inner();
            let path = dir.path().join("image.txt");
            std::fs::write(&path, &bytes).unwrap();
            // Exercise both absolute and workspace-relative paths.
            let path_arg = if format == image::ImageFormat::Jpeg {
                path.to_str().unwrap()
            } else {
                "image.txt"
            };
            let call = ToolCall {
                id: format!("read_{format:?}"),
                kind: "function".to_owned(),
                function: FunctionCall {
                    name: "read_image".to_owned(),
                    arguments: serde_json::json!({ "path": path_arg }).to_string(),
                },
            };
            let (output, _) = session
                .call_tool("turn", call, &CancellationToken::new())
                .await
                .unwrap();
            assert_eq!(output, format!("Image: {}", path.display()));
            let history = session.history.lock().unwrap().clone();
            let message = history.last().unwrap();
            let attachment = &message.tool_output_attachments[0];
            assert_eq!(attachment.meta.mime, format.to_mime_type());
            assert_eq!((attachment.meta.width, attachment.meta.height), (2, 3));
            let wire = message.to_response_items();
            assert_eq!(wire[0]["content"][1]["type"], "input_image");
            assert_eq!(
                wire[0]["content"][1]["image_url"],
                format!(
                    "data:{};base64,{}",
                    format.to_mime_type(),
                    base64::engine::general_purpose::STANDARD.encode(&bytes)
                )
            );
        }
    }

    fn tool_images(sizes: &[usize]) -> Message {
        let mut message = Message::user("tool images");
        message.tool_output_attachments = sizes
            .iter()
            .map(|&bytes| ToolOutputAttachment {
                call_id: "c".to_owned(),
                data_url: "x".repeat(bytes),
                ..Default::default()
            })
            .collect();
        message
    }

    #[test]
    fn tool_image_retention_preserves_the_wire_prefix_between_overflows() {
        let dir = tempfile::tempdir().unwrap();
        let session = fresh_session(dir.path(), "s");
        let mut user = Message::user("user image");
        user.attachments = vec![attachment()];
        let user_index = session.messages().len();
        session.record(user);

        // Four images exactly fill the budget. Each overflow leaves room for one more.
        let mut previous = Vec::new();
        for count in 1..=8 {
            session.record(tool_images(&[6]));
            session.retain_tool_images_within_budget(24);
            let messages = session.messages();
            let wire: Vec<_> = messages
                .iter()
                .flat_map(Message::to_response_items)
                .collect();
            let overflow = matches!(count, 5 | 7);
            assert_eq!(wire.starts_with(&previous), !overflow, "image {count}");
            let live = wire
                .iter()
                .filter(|item| item["content"].is_array())
                .count();
            assert_eq!(live, if overflow { 3 } else { count.min(4) });
            previous = wire;
        }

        let history = session.messages();
        assert_eq!(history[user_index].attachments, [attachment()]);
        let evicted = &history[user_index + 1];
        assert_eq!(evicted.to_response_items()[0]["content"], "tool images");
        assert_eq!(evicted.tool_output_attachments[0].call_id, "c");
        drop(session);
        let replay = resume_session(dir.path(), "s").messages();
        assert!(replay
            .iter()
            .flat_map(|m| &m.tool_output_attachments)
            .all(|a| a.data_url.is_empty()));
        assert_eq!(
            serde_json::to_value(&history).unwrap(),
            serde_json::to_value(&replay).unwrap()
        );
    }

    #[test]
    fn tool_image_retention_protects_only_the_current_batch() {
        let dir = tempfile::tempdir().unwrap();
        let session = fresh_session(dir.path(), "s");
        // Use each call ID as its image URL, with one byte standing for one MiB.
        let batch = |ids: &[&str]| {
            session.record(tool_call_message(ids));
            for &id in ids {
                session.record(Message::tool_result(id, "image"));
                let mut image = Message::user("tool image");
                image.tool_output_attachments.push(ToolOutputAttachment {
                    call_id: id.to_owned(),
                    data_url: id.to_owned(),
                    ..Default::default()
                });
                session.record(image);
                session.retain_tool_images_within_budget(24);
            }
            session
                .messages()
                .iter()
                .flat_map(Message::to_response_items)
                .filter_map(|item| item["content"][1]["image_url"].as_str().map(str::to_owned))
                .collect::<Vec<_>>()
        };

        assert_eq!(batch(&["older"]), ["older"]);
        let parallel = ["aaaa", "bbbb", "cccc", "dddd", "eeee"];
        assert_eq!(batch(&parallel), parallel);
        // The preceding batch is now seen and can be trimmed to the low watermark.
        assert_eq!(batch(&["later"]), ["cccc", "dddd", "eeee", "later"]);
        let oversized = ["1111", "2222", "3333", "4444", "5555", "6666", "7777"];
        assert_eq!(batch(&oversized), oversized[1..]);
    }

    #[test]
    fn tool_image_retention_protects_the_newest_result_up_to_the_hard_cap() {
        let dir = tempfile::tempdir().unwrap();
        let session = fresh_session(dir.path(), "s");
        let append = |sizes: &[usize]| {
            session.record(tool_images(sizes));
            session.retain_tool_images_within_budget(24);
            session
                .messages()
                .into_iter()
                .flat_map(|m| m.tool_output_attachments)
                .map(|a| a.live_bytes())
                .collect::<Vec<_>>()
        };
        assert_eq!(append(&[4, 1]), [4, 1]);
        // Both newest images fit the hard cap even though they exceed the trim target.
        assert_eq!(append(&[12, 8]), [0, 0, 12, 8]);
        // Keep a prefix of an oversized result, even if the last image would fit alone.
        assert_eq!(append(&[10, 7, 8, 1]), [0, 0, 0, 0, 10, 7, 0, 0]);
        // A later overflow can retain part of that result up to the trim target.
        assert_eq!(append(&[1, 7]), [0, 0, 0, 0, 10, 0, 0, 0, 1, 7]);
    }

    /// `record_middleware` lands the audit in the jsonl next to the messages,
    /// with `call_id` attribution.
    #[test]
    fn record_middleware_appends_audit_to_transcript() {
        use crate::middleware::audit::AppliedMiddlewareAction;
        use crate::transcript::{read_records, session_file_path};

        let cwd_guard = tempfile::tempdir().unwrap();
        let cwd = cwd_guard.path().to_path_buf();
        let (agent_state, _rx) =
            AgentState::test_with_cwd_and_event_rx(LlmClient::new_null(), &cwd);
        let session = Session::new("s".to_owned(), agent_state);

        session.record_middleware(
            "turn-1",
            Some("call_1".to_owned()),
            MiddlewarePointAudit {
                point: "tool.after_execute".to_owned(),
                applied: vec![AppliedMiddlewareAction {
                    module_id: "@test/compress".to_owned(),
                    action: "tool.result.rewrite".to_owned(),
                    before: Some("the original".to_owned()),
                    after: None,
                }],
                rejected: Vec::new(),
            },
        );

        let records = read_records(&session_file_path(&cwd, "s")).unwrap();
        let audits: Vec<_> = records
            .iter()
            .filter_map(|record| match record {
                Record::Middleware { audit, call_id, .. } => Some((audit, call_id)),
                Record::Message { .. }
                | Record::Compaction { .. }
                | Record::Queue { .. }
                | Record::Accepted { .. }
                | Record::TurnFailed { .. }
                | Record::TokenUsage { .. } => None,
            })
            .collect();
        assert_eq!(audits.len(), 1);
        let (audit, call_id) = &audits[0];
        assert_eq!(call_id.as_deref(), Some("call_1"));
        assert_eq!(audit.point, "tool.after_execute");
        assert_eq!(audit.applied[0].before.as_deref(), Some("the original"));
    }

    #[test]
    fn rebuild_resets_to_replacement_then_replays_later() {
        // Live order: record(sys,u1,a1), compaction(replacement=[sys, summary]),
        // then a later turn appends u2.
        let replacement = vec![msg("system", "sys"), msg("user", "summary of u1/a1")];
        let records = vec![
            Record::message(msg("system", "sys")),
            Record::message(msg("user", "u1")),
            Record::message(msg("assistant", "a1")),
            Record::compaction(
                "summary of u1/a1".to_owned(),
                replacement,
                CompactionReason::Tokens,
                100,
                5,
            ),
            Record::message(msg("user", "u2")),
        ];
        let history = rebuild(records);
        // sys + summary (the replacement) + the later u2.
        assert_eq!(history.len(), 3);
        assert_eq!(history[0].content.as_deref(), Some("sys"));
        assert!(history[1].content.as_deref().unwrap().contains("summary"));
        assert_eq!(history[2].content.as_deref(), Some("u2"));
    }

    #[test]
    fn rebuild_last_compaction_wins() {
        let records = vec![
            Record::message(msg("system", "sys")),
            Record::message(msg("user", "u1")),
            Record::compaction(
                "s1".to_owned(),
                vec![msg("system", "sys"), msg("user", "s1")],
                CompactionReason::Tokens,
                10,
                1,
            ),
            Record::message(msg("user", "u2")),
            Record::compaction(
                "s2".to_owned(),
                vec![msg("system", "sys"), msg("user", "s2")],
                CompactionReason::Tokens,
                20,
                2,
            ),
        ];
        let history = rebuild(records);
        // The second compaction's replacement is the live history; nothing after.
        assert_eq!(history.len(), 2);
        assert_eq!(history[1].content.as_deref(), Some("s2"));
    }

    #[test]
    fn rebuild_compaction_as_last_record_returns_replacement() {
        // Steady state right after apply_compaction: nothing appended after it.
        let records = vec![
            Record::message(msg("system", "sys")),
            Record::message(msg("user", "u1")),
            Record::compaction(
                "s1".to_owned(),
                vec![msg("system", "sys"), msg("user", "s1")],
                CompactionReason::Tokens,
                10,
                1,
            ),
        ];
        let history = rebuild(records);
        assert_eq!(history.len(), 2);
        assert_eq!(history[0].content.as_deref(), Some("sys"));
        assert_eq!(history[1].content.as_deref(), Some("s1"));
    }

    #[test]
    fn approx_history_tokens_sums_content() {
        let history = vec![msg("system", "aaaa"), msg("user", "bbbb")];
        // 4 bytes -> (4 + 3) / 4 = 1 token each.
        assert_eq!(approx_history_tokens(&history), 2);
    }

    #[test]
    fn approx_history_tokens_counts_tool_calls() {
        // Assistant tool-call messages carry no text content; their tool_calls
        // must still count, or a tool-heavy resume under-seeds the trigger.
        let m = Message {
            role: "assistant".to_owned(),
            content: None,
            tool_output_attachments: Vec::new(),
            attachments: Vec::new(),
            exit_code: None,
            tool_calls: Some(vec![crate::client::protocol::ToolCall {
                id: "c1".to_owned(),
                kind: "function".to_owned(),
                function: crate::client::protocol::FunctionCall {
                    name: "bash".to_owned(),
                    arguments: "{\"command\":\"ls\"}".to_owned(),
                },
            }]),
            tool_call_id: None,
            response_items: Vec::new(),
            response_id: None,
            author: None,
            is_cmd: false,
        };
        assert!(approx_history_tokens(std::slice::from_ref(&m)) > 0);
    }

    #[test]
    fn steering_moves_only_the_selected_input_from_queue_to_mailbox() {
        let cwd_guard = tempfile::tempdir().unwrap();
        let cwd = cwd_guard.path().to_path_buf();
        let (agent_state, mut event_rx) =
            AgentState::test_with_cwd_and_event_rx(LlmClient::new_null(), &cwd);
        let session = Session::new("s".to_owned(), agent_state);
        session.enqueue_submission(Submission::new(
            "queued-1",
            UserInputPayload::new("wait").with_client_message_id("message-1"),
        ));
        session.enqueue_submission(Submission::new(
            "queued-2",
            UserInputPayload::new("steer").with_client_message_id("message-2"),
        ));

        session.agent_state.open_mailbox();
        session.start_steering("steering", "message-2");

        let queue = session.queue.lock().unwrap();
        assert_eq!(queue.len(), 1);
        let Op::UserInput(queued) = &queue[0].op else {
            panic!("only the unselected user input should remain queued");
        };
        assert_eq!(queued.text(), "wait");
        drop(queue);

        assert!(session
            .agent_state
            .try_push_mail(
                MailType::SubAgent {
                    sender_agent_id: String::new(),
                },
                Message::user("subagent update")
            )
            .is_ok());
        assert!(session.try_close_mailbox().is_err());
        assert!(session.drain_mailbox("active-turn"));
        assert!(!session.drain_mailbox("active-turn"));

        let user_messages = session
            .messages()
            .into_iter()
            .filter(|message| message.role == "user")
            .filter_map(|message| message.content)
            .collect::<Vec<_>>();
        assert_eq!(user_messages, vec!["steer", "subagent update"]);

        let queue_states = std::iter::from_fn(|| event_rx.try_recv().ok())
            .filter_map(|event| {
                let EventMsg::QueueMessageState {
                    client_message_id,
                    state,
                } = event.msg
                else {
                    return None;
                };
                Some((client_message_id, state))
            })
            .collect::<Vec<_>>();
        assert_eq!(
            queue_states,
            vec![
                ("message-1".to_owned(), QueueMessageState::Queued),
                ("message-2".to_owned(), QueueMessageState::Queued),
                ("message-2".to_owned(), QueueMessageState::Steering),
                ("message-2".to_owned(), QueueMessageState::Steered),
            ]
        );
    }

    #[test]
    fn unread_steering_returns_to_queue_but_read_steering_does_not() {
        let (agent_state, mut events) =
            AgentState::test_default_with_event_rx(LlmClient::new_null());
        let session = Session::new("s".to_owned(), agent_state);
        let input = UserInputPayload::new("later")
            .with_client_message_id("m1")
            .with_attachments(vec![attachment()]);
        session.agent_state.open_mailbox();
        assert!(session.steer_user_input("sub-1", &input));
        session.stop_steering("sub-2", "m1");
        assert_eq!(queued_texts(&session), vec!["later"]);
        let queue = session.queue.lock().unwrap();
        assert_eq!(queue[0].id, "sub-1");
        let Op::UserInput(queued) = &queue[0].op else {
            panic!("expected user input")
        };
        assert_eq!(queued.attachments(), [attachment()]);
        drop(queue);
        assert!(!session.drain_mailbox("turn"));

        session.start_steering("sub-3", "m1");
        assert!(session.drain_mailbox("turn"));
        session.stop_steering("sub-4", "m1");
        assert!(queued_texts(&session).is_empty());
        let states = std::iter::from_fn(|| events.try_recv().ok())
            .filter_map(|event| {
                if let EventMsg::QueueMessageState { state, .. } = event.msg {
                    Some(state)
                } else {
                    None
                }
            })
            .collect::<Vec<_>>();
        assert_eq!(
            states,
            vec![
                QueueMessageState::Steering,
                QueueMessageState::Queued,
                QueueMessageState::Steering,
                QueueMessageState::Steered,
            ]
        );
    }

    #[test]
    fn steering_stays_queued_after_an_empty_mailbox_closes() {
        let cwd_guard = tempfile::tempdir().unwrap();
        let cwd = cwd_guard.path().to_path_buf();
        let (agent_state, mut event_rx) =
            AgentState::test_with_cwd_and_event_rx(LlmClient::new_null(), &cwd);
        let session = Session::new("s".to_owned(), agent_state);
        session.enqueue_submission(Submission::new(
            "queued",
            UserInputPayload::new("run next").with_client_message_id("message"),
        ));
        session.agent_state.open_mailbox();
        assert!(session.try_close_mailbox().is_ok());

        session.start_steering("steering", "message");

        let queue = session.queue.lock().unwrap();
        assert_eq!(queue.len(), 1);
        let Op::UserInput(input) = &queue[0].op else {
            panic!("the rejected steering input should stay queued");
        };
        assert_eq!(input.text(), "run next");
        drop(queue);
        let queue_states = std::iter::from_fn(|| event_rx.try_recv().ok())
            .filter_map(|event| {
                let EventMsg::QueueMessageState {
                    client_message_id,
                    state,
                } = event.msg
                else {
                    return None;
                };
                Some((client_message_id, state))
            })
            .collect::<Vec<_>>();
        assert_eq!(
            queue_states,
            vec![("message".to_owned(), QueueMessageState::Queued)]
        );
    }

    /// Start a turn as an engine does, up to reading the queued inputs.
    async fn start_turn(session: &Session, id: &str, text: &str) {
        session.begin_turn(id, text).await;
        session.record(Message::user(text));
        session.steer_queued_inputs(id);
    }

    fn user_texts(session: &Session) -> Vec<String> {
        session
            .messages()
            .into_iter()
            .filter(|message| message.role == "user")
            .filter_map(|message| message.content)
            .collect()
    }

    #[tokio::test]
    async fn a_turn_reads_the_queued_inputs_that_prefer_steering() {
        let (agent_state, mut events) =
            AgentState::test_default_with_event_rx(LlmClient::new_null());
        let session = Session::new("s".to_owned(), agent_state);
        for (text, steer) in [("a", true), ("b", true), ("c", false), ("d", true)] {
            session.enqueue_submission(Submission::new(
                text,
                UserInputPayload::new(text)
                    .with_client_message_id(text)
                    .with_try_steering(steer),
            ));
        }

        // Nothing moves before the engine has recorded its opening input.
        session.begin_turn("turn", "first").await;
        assert_eq!(queued_texts(&session), vec!["a", "b", "c", "d"]);
        session.record(Message::user("first"));
        session.steer_queued_inputs("turn");

        // "d" keeps its place behind "c".
        assert_eq!(queued_texts(&session), vec!["c", "d"]);
        assert_eq!(user_texts(&session), vec!["first", "a", "b"]);
        let states = std::iter::from_fn(|| events.try_recv().ok())
            .filter_map(|event| {
                let EventMsg::QueueMessageState {
                    client_message_id,
                    state,
                } = event.msg
                else {
                    return None;
                };
                (state != QueueMessageState::Queued).then_some((client_message_id, state))
            })
            .collect::<Vec<_>>();
        assert_eq!(
            states,
            vec![
                ("a".to_owned(), QueueMessageState::Steering),
                ("a".to_owned(), QueueMessageState::Steered),
                ("b".to_owned(), QueueMessageState::Steering),
                ("b".to_owned(), QueueMessageState::Steered),
            ]
        );

        // A turn reads the queue once.
        assert_eq!(session.pop_queue().unwrap().id, "c");
        session.steer_queued_inputs("turn");
        assert_eq!(queued_texts(&session), vec!["d"]);
    }

    #[tokio::test]
    async fn a_queued_command_waits_for_a_turn_of_its_own() {
        let (agent_state, _events) = AgentState::test_default_with_event_rx(LlmClient::new_null());
        let session = Session::new("s".to_owned(), agent_state);
        for (text, is_cmd) in [("a", false), ("/demo", true), ("b", false)] {
            session.enqueue_submission(Submission::new(
                text,
                UserInputPayload::new(text)
                    .with_try_steering(true)
                    .with_is_cmd(is_cmd),
            ));
        }

        start_turn(&session, "turn", "first").await;

        assert_eq!(user_texts(&session), vec!["first", "a"]);
        assert_eq!(queued_texts(&session), vec!["/demo", "b"]);
    }

    #[tokio::test]
    async fn deferring_and_promoting_set_the_steering_preference() {
        let (agent_state, _events) = AgentState::test_default_with_event_rx(LlmClient::new_null());
        let session = Session::new("s".to_owned(), agent_state);
        session.agent_state.open_mailbox();
        let deferred = UserInputPayload::new("deferred")
            .with_client_message_id("m1")
            .with_try_steering(true);
        assert!(session.steer_user_input("sub-1", &deferred));
        session.stop_steering("sub-2", "m1");
        session.enqueue_submission(Submission::new(
            "sub-3",
            UserInputPayload::new("promoted").with_client_message_id("m2"),
        ));
        session.start_steering("sub-4", "m2");
        session.requeue_unread_steering();
        assert_eq!(queued_texts(&session), vec!["deferred", "promoted"]);

        // A starting turn leaves the deferred head queued.
        start_turn(&session, "turn-1", "first").await;
        assert_eq!(queued_texts(&session), vec!["deferred", "promoted"]);

        // Its own turn also reads the promoted one.
        assert_eq!(session.pop_queue().unwrap().id, "sub-1");
        start_turn(&session, "turn-2", "deferred").await;
        assert!(queued_texts(&session).is_empty());
        assert_eq!(user_texts(&session), vec!["first", "deferred", "promoted"]);
    }

    #[tokio::test]
    async fn interrupt_requeues_unread_steering_before_turn_end() {
        let cwd_guard = tempfile::tempdir().unwrap();
        let (agent_state, mut events) =
            AgentState::test_with_cwd_and_event_rx(LlmClient::new_null(), cwd_guard.path());
        let (tx_sub, mut rx_sub) = mpsc::unbounded_channel();
        let session = Arc::new(
            Session::new("s".to_owned(), agent_state)
                .with_submitter(client::Submitter::new(tx_sub)),
        );
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        assert!(!session.set_busy());
        session.agent_state.open_mailbox();
        Arc::clone(&session).spawn_task("turn", move |_, cancel| async move {
            started_tx.send(()).unwrap();
            cancel.cancelled().await;
            release_rx.await.unwrap();
        });
        started_rx.await.unwrap();
        let input = UserInputPayload::new("run next")
            .with_client_message_id("message")
            .with_attachments(vec![attachment()]);
        assert!(session.steer_user_input("original-submission", &input));

        session.interrupt_turn();
        release_tx.send(()).unwrap();
        let turn_end = rx_sub.recv().await.unwrap();
        assert!(matches!(turn_end.op, Op::TurnEnd));
        session.wait_task().await;

        let records = transcript::read_records(session.transcript.path()).unwrap();
        assert!(matches!(records.last(), Some(Record::Queue { pending, .. })
            if pending.len() == 1 && pending[0].text() == "run next"));
        let queued = session.pop_queue().unwrap();
        assert_eq!(queued.id, "original-submission");
        assert!(matches!(queued.op, Op::UserInput(input)
            if input.text() == "run next" && input.attachments() == [attachment()]));
        assert!(session.agent_state.peek_mail().is_empty());
        assert!(session
            .agent_state
            .try_push_mail(
                MailType::Steering {
                    submission_id: "late".to_owned(),
                    input,
                },
                Message::user("late")
            )
            .is_err());
        let states = std::iter::from_fn(|| events.try_recv().ok())
            .filter_map(|event| {
                if let EventMsg::QueueMessageState { state, .. } = event.msg {
                    Some(state)
                } else {
                    None
                }
            })
            .collect::<Vec<_>>();
        assert_eq!(
            states,
            vec![QueueMessageState::Steering, QueueMessageState::Queued]
        );
    }

    #[tokio::test]
    async fn forcibly_aborted_turn_requeues_unread_steering() {
        let (session, _, mut rx_sub, _) = test_session_with_channels();
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        assert!(!session.set_busy());
        session.agent_state.open_mailbox();
        Arc::clone(&session).spawn_task("turn", move |_, _| async move {
            started_tx.send(()).unwrap();
            std::future::pending::<()>().await;
        });
        started_rx.await.unwrap();
        assert!(session.steer_user_input(
            "original-submission",
            &UserInputPayload::new("run next").with_client_message_id("message"),
        ));
        session.task.lock().unwrap().as_ref().unwrap().abort();
        session.wait_task().await;

        assert!(matches!(rx_sub.recv().await.unwrap().op, Op::TurnEnd));
        assert_eq!(queued_texts(&session), vec!["run next"]);
        assert!(session.agent_state.peek_mail().is_empty());
    }

    /// A task that dies by PANIC still resolves its submission: the guard
    /// emits the usage snapshot and an `Error` terminal, so no client can
    /// hang on a silently dead turn.
    #[tokio::test]
    async fn a_panicking_task_still_emits_a_failure_terminal() {
        let (agent_state, mut rx) = AgentState::test_default_with_event_rx(LlmClient::new_null());
        let session = Arc::new(Session::new("s".to_owned(), agent_state));
        assert!(!session.set_busy());
        Arc::clone(&session).spawn_task("sub-1", |_session, _cancel| async {
            panic!("boom");
        });

        let mut msgs = Vec::new();
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while let Some(ev) = rx.recv().await {
                let done = matches!(ev.msg, EventMsg::Error { .. });
                msgs.push(ev.msg);
                if done {
                    break;
                }
            }
        })
        .await
        .expect("the panicked task must still terminate its submission");
        assert!(
            matches!(msgs[msgs.len() - 2], EventMsg::TokenUsage { .. }),
            "even a panicked turn is metered, got {msgs:?}"
        );
        assert!(
            matches!(&msgs[msgs.len() - 1], EventMsg::Error { message, .. } if message.contains("panicked"))
        );
    }

    #[tokio::test]
    async fn cancellation_keeps_busy_until_the_task_actually_ends() {
        let (agent_state, _event_rx) =
            AgentState::test_default_with_event_rx(LlmClient::new_null());
        let (tx_sub, mut rx_sub) = mpsc::unbounded_channel();
        let session = Arc::new(
            Session::new("s".to_owned(), agent_state)
                .with_submitter(client::Submitter::new(tx_sub)),
        );
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();

        assert!(!session.set_busy());
        Arc::clone(&session).spawn_task("sub-1", move |_session, cancel| async move {
            started_tx.send(()).unwrap();
            cancel.cancelled().await;
            // Model/tool cleanup may continue after cancellation is observed.
            release_rx.await.unwrap();
        });

        started_rx.await.unwrap();
        session.cancel_task();
        assert!(session.is_busy());
        assert!(
            rx_sub.try_recv().is_err(),
            "TurnEnd must not be sent by cancellation alone"
        );

        release_tx.send(()).unwrap();
        let turn_end = tokio::time::timeout(std::time::Duration::from_secs(1), rx_sub.recv())
            .await
            .expect("task completion should be reported")
            .expect("submission channel should remain open");
        assert!(matches!(turn_end.op, Op::TurnEnd));
        assert!(
            session.is_busy(),
            "only the event loop may release the busy slot"
        );

        session.unset_busy();
        assert!(!session.is_busy());
    }

    /// The summary folds turn calls and compaction calls alike, so a
    /// budgeting module sees real total spend.
    #[test]
    fn token_counter_summary_accumulates_across_calls() {
        let counter = TokenCounter::default();
        counter.update(&Usage {
            prompt_tokens: 1_000,
            completion_tokens: 200,
            cached_prompt_tokens: 400,
            ..Usage::default()
        });
        counter.update(&Usage {
            prompt_tokens: 2_000,
            completion_tokens: 300,
            cached_prompt_tokens: 1_500,
            ..Usage::default()
        });

        let summary = counter.summary();
        assert_eq!(summary.input_tokens, 3_000);
        assert_eq!(summary.output_tokens, 500);
        assert_eq!(summary.cached_input_tokens, 1_900);
        assert_eq!(summary.total_tokens, 3_500);
    }

    // ── middleware auto-continuation (session.continue) ──

    fn user_submission(id: &str, text: &str, client_message_id: &str) -> Submission {
        Submission::new(
            id,
            UserInputPayload::new(text).with_client_message_id(client_message_id),
        )
    }

    /// A record of an attached image; these tests never open the file.
    fn attachment() -> Attachment {
        Attachment {
            name: "shot.png".to_owned(),
            mime: "image/png".to_owned(),
            size: 8,
            sha256: "ab".repeat(32),
            path: Some(".sakana/sessions/s.files/abababab-shot.png".to_owned()),
            data_url: String::new(),
        }
    }

    fn queued_texts(session: &Session) -> Vec<String> {
        session
            .queue
            .lock()
            .unwrap()
            .iter()
            .filter_map(|submission| match &submission.op {
                Op::UserInput(input) => Some(input.text().to_owned()),
                Op::StartSteering { .. }
                | Op::StopSteering { .. }
                | Op::Interrupt
                | Op::Compact
                | Op::Error { .. }
                | Op::End
                | Op::TurnEnd
                | Op::RunQueue => None,
            })
            .collect()
    }

    fn test_session_with_channels() -> (
        Arc<Session>,
        client::Submitter,
        mpsc::UnboundedReceiver<Submission>,
        mpsc::UnboundedReceiver<Event>,
    ) {
        let (agent_state, rx_event) = AgentState::test_default_with_event_rx(LlmClient::new_null());
        let (tx_sub, rx_sub) = mpsc::unbounded_channel();
        let submitter = client::Submitter::new(tx_sub);
        let session =
            Arc::new(Session::new("s".to_owned(), agent_state).with_submitter(submitter.clone()));
        (session, submitter, rx_sub, rx_event)
    }

    fn propose(session: &Session, content: &str) {
        session.accept_or_reject_continuation(
            "turn-1",
            SessionContinuation {
                module_id: "@test/goal".to_owned(),
                content: content.to_owned(),
            },
        );
    }

    /// An accepted proposal is announced, taken as a synthetic submission,
    /// and counted against the ceiling.
    #[tokio::test]
    async fn accepted_continuation_is_announced_and_taken_as_a_submission() {
        let (session, _submitter, _rx_sub, mut rx_event) = test_session_with_channels();
        propose(&session, "keep going");

        let announced = rx_event.recv().await.unwrap();
        let EventMsg::AutoContinuation {
            submission_id,
            module_id,
            content,
        } = &announced.msg
        else {
            panic!("expected AutoContinuation, got {:?}", announced.msg);
        };
        assert_eq!(module_id, "@test/goal");
        assert_eq!(content, "keep going");

        let submission = session
            .take_continuation_submission()
            .expect("the slot holds it");
        assert_eq!(submission.id, *submission_id);
        let Op::UserInput(input) = &submission.op else {
            panic!("expected UserInput, got {:?}", submission.op);
        };
        assert_eq!(input.text(), "keep going");
        assert!(input.origin().is_synthetic());
        assert_eq!(session.autonomy.consecutive.load(Ordering::Relaxed), 1);
        assert!(
            session.take_continuation_submission().is_none(),
            "the slot is single-shot"
        );
    }

    /// Queued user work vetoes the proposal: no announcement, an audited
    /// rejection, an empty slot.
    #[tokio::test]
    async fn queued_user_work_vetoes_the_proposal() {
        let (session, _submitter, _rx_sub, mut rx_event) = test_session_with_channels();
        session.enqueue_submission(user_submission("sub-u", "user says", "q1"));
        while rx_event.try_recv().is_ok() {} // drain queue-state events

        propose(&session, "keep going");

        assert!(session.take_continuation_submission().is_none());
        while let Ok(event) = rx_event.try_recv() {
            assert!(
                !matches!(event.msg, EventMsg::AutoContinuation { .. }),
                "a vetoed proposal is never announced"
            );
        }
        assert_eq!(queued_texts(&session), vec!["user says"]);
    }

    /// Interrupt clears the slot and announces the drop.
    #[tokio::test]
    async fn interrupt_clears_the_slot_and_announces_the_drop() {
        let (session, _submitter, _rx_sub, mut rx_event) = test_session_with_channels();
        propose(&session, "keep going");
        let _announce = rx_event.recv().await.unwrap();

        session.interrupt_turn();

        let dropped = rx_event.recv().await.unwrap();
        let EventMsg::AutoContinuationDropped {
            interrupted,
            module_id,
            ..
        } = &dropped.msg
        else {
            panic!("expected AutoContinuationDropped, got {:?}", dropped.msg);
        };
        assert!(interrupted, "the user stopped it");
        assert_eq!(module_id, "@test/goal");
        assert!(session.take_continuation_submission().is_none());
    }

    /// The loop ending closes out the slot.
    #[tokio::test]
    async fn the_loop_ending_closes_out_the_slot() {
        let (session, submitter, rx_sub, mut rx_event) = test_session_with_channels();
        propose(&session, "keep going");
        submitter.submit(Op::End);

        crate::engine::EngineImpl::Builtin
            .main_loop(Arc::clone(&session), rx_sub)
            .await;

        let mut dropped = false;
        while let Ok(event) = rx_event.try_recv() {
            if let EventMsg::AutoContinuationDropped { interrupted, .. } = event.msg {
                assert!(!interrupted, "the session ended; the user did not stop it");
                dropped = true;
            }
        }
        assert!(dropped, "announced continuations are always closed out");
    }

    /// An interrupted task that ignores cancellation is aborted once the grace
    /// runs out, so the loop still ends and nothing it started outlives it.
    #[tokio::test(start_paused = true)]
    async fn the_loop_ending_aborts_an_interrupted_task_that_keeps_running() {
        let (session, submitter, rx_sub, _rx_event) = test_session_with_channels();
        assert!(!session.set_busy());
        let (alive_tx, mut alive_rx) = tokio::sync::oneshot::channel::<()>();
        Arc::clone(&session).spawn_task("stuck", |_session, _cancel| async move {
            let _alive = alive_tx;
            std::future::pending::<()>().await;
        });
        submitter.interrupt();
        submitter.submit(Op::End);

        crate::engine::EngineImpl::Builtin
            .main_loop(Arc::clone(&session), rx_sub)
            .await;

        assert!(
            matches!(
                alive_rx.try_recv(),
                Err(tokio::sync::oneshot::error::TryRecvError::Closed)
            ),
            "the stuck task must be gone when the loop returns"
        );
    }

    /// With a store, a spawned session gets a row, what it records reaches
    /// the row, and a resume finds the same row.
    #[tokio::test]
    async fn a_session_with_a_store_is_indexed() {
        let cwd = tempfile::tempdir().unwrap();
        let store = Arc::new(SessionStore::open(&cwd.path().join("sessions.db")).unwrap());
        let state = || {
            AgentState::default_with_client(LlmClient::new_null())
                .with_cwd(cwd.path())
                .with_session_store(Arc::clone(&store))
        };
        let mut first = client::Conversation::spawn_unchecked(state());
        let id = first.session_id().to_owned();
        let row = store
            .get(&id)
            .unwrap()
            .expect("spawn registers the session");
        assert_eq!(row.project, cwd.path().canonicalize().unwrap());
        assert_eq!(row.turns, 0);
        first.shutdown().await;

        let session = Session::resume(id.clone(), Arc::new(state()));
        session.record(Message::user("fix the flaky test"));
        session.record(Message::assistant("found it"));
        let row = store.get(&id).unwrap().unwrap();
        assert_eq!(row.turns, 1);
        assert_eq!(row.title, "fix the flaky test");
        assert_eq!(store.list(Some(cwd.path())).unwrap().len(), 1);
    }

    /// Other files are named in the text at intake; the records, images
    /// included, stay with the message across a resume.
    #[test]
    fn kept_attachments_stay_with_the_message_across_a_resume() {
        let cwd = tempfile::tempdir().unwrap();
        let state = || {
            Arc::new(AgentState::default_with_client(LlmClient::new_null()).with_cwd(cwd.path()))
        };
        let id = transcript::new_session_id();
        std::fs::write(cwd.path().join("shot.png"), b"\x89PNG\r\n\x1a\n").unwrap();
        std::fs::write(cwd.path().join("notes.txt"), b"notes").unwrap();
        let inspect = |name: &str| crate::attachments::inspect(&cwd.path().join(name)).unwrap();
        let kept = crate::attachments::keep(
            cwd.path(),
            &id,
            vec![inspect("shot.png"), inspect("notes.txt")],
        )
        .unwrap();
        let user_attachments = |session: &Session| {
            session
                .messages()
                .into_iter()
                .find(|message| message.role == "user")
                .unwrap()
                .attachments
        };

        let session = Session::new(id.clone(), state());
        let input = UserInputPayload::new("look").with_attachments(kept.clone());
        let Some(Submission {
            op: Op::UserInput(input),
            ..
        }) = session.intake(Submission::new("s1", input))
        else {
            panic!("a first input is dispatched");
        };
        assert!(
            input.text().ends_with(kept[1].path.as_deref().unwrap()),
            "{}",
            input.text()
        );
        assert_eq!(
            input.text().matches("\n- ").count(),
            1,
            "only the text file"
        );
        session.record(Message::user_from_input(&input));
        assert_eq!(user_attachments(&session), kept);
        drop(session);

        assert_eq!(user_attachments(&Session::resume(id, state())), kept);
    }

    /// A session held by one conversation can't be resumed by another until
    /// the first has shut down.
    #[tokio::test]
    async fn a_held_session_resumes_only_after_shutdown() {
        let cwd = tempfile::tempdir().unwrap();
        let state = || AgentState::default_with_client(LlmClient::new_null()).with_cwd(cwd.path());
        let mut first = client::Conversation::spawn_unchecked(state());
        let id = first.session_id().to_owned();

        let refused = client::Conversation::resume_unchecked(&id, state());
        assert!(
            matches!(refused, Err(OpenSessionError::SessionInUse { session_id }) if session_id == id)
        );

        first.shutdown().await;
        assert!(client::Conversation::resume_unchecked(&id, state()).is_ok());
    }

    /// A project whose prompts the user has not trusted cannot be opened,
    /// either fresh or resumed.
    #[tokio::test]
    async fn untrusted_repository_prompts_block_opening_a_session() {
        let cwd = tempfile::tempdir().unwrap();
        std::fs::write(cwd.path().join("AGENTS.md"), "be nice").unwrap();
        let state = || AgentState::default_with_client(LlmClient::new_null()).with_cwd(cwd.path());

        assert!(matches!(
            client::Conversation::spawn(state()),
            Err(OpenSessionError::TrustRequired { .. })
        ));
        assert!(matches!(
            client::Conversation::resume("s", state()),
            Err(OpenSessionError::TrustRequired { .. })
        ));
    }

    /// An accepted input is echoed to listeners before its turn starts, under
    /// the submission id that turn carries.
    #[tokio::test]
    async fn accepted_input_is_announced_before_its_turn() {
        let (session, submitter, rx_sub, mut rx_event) = test_session_with_channels();
        let id = submitter.user_input_with_options(
            "hi",
            UserInputOptions {
                client_message_id: "c1".to_owned(),
                ..Default::default()
            },
        );
        submitter.submit(Op::End);

        crate::engine::EngineImpl::Builtin
            .main_loop(Arc::clone(&session), rx_sub)
            .await;

        let mut events = Vec::new();
        while let Ok(event) = rx_event.try_recv() {
            events.push(event);
        }
        let announced = events
            .iter()
            .position(|event| {
                event.id == id
                    && matches!(&event.msg, EventMsg::UserMessage(input)
                        if input.text() == "hi" && input.client_message_id() == "c1")
            })
            .expect("the input is announced");
        let started = events
            .iter()
            .position(|event| event.id == id && event.msg == EventMsg::TurnStarted)
            .expect("its turn starts");
        assert!(announced < started);
    }

    /// Shutdown cancels a turn waiting on the model instead of waiting for it.
    #[tokio::test]
    async fn shutdown_stops_a_running_turn() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer};

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/responses"))
            .respond_with(
                crate::client::mock::completion_response("late").set_delay(Duration::from_secs(60)),
            )
            .mount(&server)
            .await;
        let cwd = tempfile::tempdir().unwrap();
        let agent_state =
            AgentState::default_with_client(LlmClient::new_http(server.uri(), "key", "model"))
                .with_cwd(cwd.path());
        let mut conversation = client::Conversation::spawn_unchecked(agent_state);
        conversation.submitter().user_input("hi");
        while conversation.next_event().await.unwrap().msg != EventMsg::TurnStarted {}

        tokio::time::timeout(Duration::from_secs(2), conversation.shutdown())
            .await
            .expect("shutdown must not wait for the model");
        // Every holder of the session is gone, so the event stream ends.
        tokio::time::timeout(Duration::from_secs(1), async {
            while conversation.next_event().await.is_some() {}
        })
        .await
        .expect("the turn must not outlive shutdown");
    }

    /// A user message queued before TurnEnd runs first; the stale slot is
    /// dropped.
    #[tokio::test]
    async fn turn_end_starts_the_continuation_only_when_idle() {
        let (session, submitter, rx_sub, mut rx_event) = test_session_with_channels();
        // A user message slips into the queue before TurnEnd is processed.
        assert!(!session.set_busy());
        propose(&session, "keep going");
        session.enqueue_submission(user_submission("sub-u", "user says", "q1"));
        submitter.submit(Op::TurnEnd);
        submitter.submit(Op::End);

        crate::engine::EngineImpl::Builtin
            .main_loop(Arc::clone(&session), rx_sub)
            .await;

        let mut saw_drop = false;
        while let Ok(event) = rx_event.try_recv() {
            if let EventMsg::AutoContinuationDropped { interrupted, .. } = event.msg {
                assert!(!interrupted);
                saw_drop = true;
            }
        }
        assert!(saw_drop, "user work first; the stale proposal is dropped");
    }

    /// User input during a synthetic turn steers; during a user turn it
    /// queues.
    #[tokio::test]
    async fn user_input_steers_into_a_synthetic_turn_and_queues_otherwise() {
        let (session, _submitter, _rx_sub, _rx_event) = test_session_with_channels();
        session.agent_state().open_mailbox();
        session.note_turn_provenance(true);
        assert!(session.current_turn_synthetic());
        let input = UserInputPayload::new("change course").with_attachments(vec![attachment()]);
        let steered = session.steer_user_input("sub-s", &input);
        assert!(steered, "input steers into the autonomous turn");
        let mail = session.agent_state().peek_mail();
        assert_eq!(mail.len(), 1);
        assert_eq!(
            mail[0].1.attachments,
            [attachment()],
            "a steered message keeps its attachments"
        );

        session.note_turn_provenance(false);
        assert!(!session.current_turn_synthetic());
    }

    /// Continuations taken at engine turn ends count up to the ceiling,
    /// which then stops the loop; typed input resets it.
    #[tokio::test]
    async fn ceiling_stops_the_loop_and_typed_input_resets_it() {
        let (session, _submitter, _rx_sub, _rx_event) = test_session_with_channels();
        let turn_end = || {
            let _ = crate::engine::builtin::handle_submission(
                Arc::clone(&session),
                Submission::new("end", Op::TurnEnd),
            );
        };
        assert_ne!(session.autonomy.limit, 0, "this test needs a ceiling");
        for _ in 0..session.autonomy.limit {
            assert!(session.allow_auto_continuation());
            propose(&session, "keep going");
            turn_end();
            assert!(session.current_turn_synthetic(), "the continuation runs");
        }
        assert!(!session.allow_auto_continuation(), "the ceiling stops it");

        let typed = session.intake(user_submission("sub-u", "user says", "u1"));
        let _ = crate::engine::builtin::handle_submission(Arc::clone(&session), typed.unwrap());
        assert!(session.allow_auto_continuation(), "typed input resets it");
        turn_end();
        assert!(!session.current_turn_synthetic(), "the typed turn runs");
    }

    /// A proposal arriving after the turn was cancelled is rejected.
    #[tokio::test]
    async fn a_cancelled_turn_rejects_a_late_proposal() {
        let (session, _submitter, _rx_sub, mut rx_event) = test_session_with_channels();
        assert!(!session.set_busy());
        session.interrupt_turn();

        propose(&session, "keep going");

        assert!(session.take_continuation_submission().is_none());
        while let Ok(event) = rx_event.try_recv() {
            assert!(!matches!(event.msg, EventMsg::AutoContinuation { .. }));
        }
    }

    /// A closed slot (loop exit) refuses later proposals.
    #[tokio::test]
    async fn a_closed_slot_refuses_proposals() {
        let (session, _submitter, _rx_sub, mut rx_event) = test_session_with_channels();
        session.close_continuation_slot();

        propose(&session, "keep going");

        assert!(session.take_continuation_submission().is_none());
        while let Ok(event) = rx_event.try_recv() {
            assert!(!matches!(event.msg, EventMsg::AutoContinuation { .. }));
        }
    }

    /// Claiming the slot rechecks the listener: a departed frontend drops
    /// the continuation instead of starting an unobserved turn.
    #[tokio::test]
    async fn a_departed_listener_drops_the_claim() {
        let (session, _submitter, _rx_sub, rx_event) = test_session_with_channels();
        propose(&session, "keep going");
        drop(rx_event);

        assert!(session.take_continuation_submission().is_none());
        assert!(
            session.autonomy.slot.lock().unwrap().pending.is_none(),
            "the slot is settled, not left dangling"
        );
    }

    /// A session that cannot start turns rejects proposals.
    #[tokio::test]
    async fn no_submitter_means_no_continuation() {
        let (agent_state, mut rx_event) =
            AgentState::test_default_with_event_rx(LlmClient::new_null());
        let session = Arc::new(Session::new("s".to_owned(), agent_state));
        assert!(!session.allow_auto_continuation());
        propose(&session, "keep going");
        assert!(session.take_continuation_submission().is_none());
        while let Ok(event) = rx_event.try_recv() {
            assert!(!matches!(event.msg, EventMsg::AutoContinuation { .. }));
        }
    }

    #[tokio::test]
    async fn call_llm_forwards_reasoning_summary_deltas() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/responses"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(
                concat!(
                    "data: {\"type\":\"response.reasoning_summary_text.delta\",\"item_id\":\"rs_1\",\"summary_index\":1,\"delta\":\"checking\"}\n\n",
                    "data: {\"type\":\"response.output_text.delta\",\"delta\":\"done\"}\n\n",
                    "data: {\"type\":\"response.completed\",\"response\":{\"usage\":{}}}\n\n"
                ),
                "text/event-stream",
            ))
            .mount(&server)
            .await;
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let state =
            AgentState::default_with_client(LlmClient::new_http(server.uri(), "key", "model"))
                .with_event_sender(tx);
        let session = Session::new("s".to_owned(), Arc::new(state));

        session
            .call_llm("sub-1", &CancellationToken::new())
            .await
            .unwrap();

        let events: Vec<EventMsg> =
            std::iter::from_fn(|| rx.try_recv().ok().map(|event| event.msg)).collect();
        assert!(events.iter().any(|event| matches!(
            event,
            EventMsg::ReasoningSummaryDelta {
                item_id,
                summary_index: 1,
                delta
            } if item_id == "rs_1" && delta == "checking"
        )));
    }

    #[tokio::test]
    #[allow(clippy::wildcard_enum_match_arm, reason = "for readability of test")]
    async fn call_llm_forwards_interleaved_web_search_updates() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/responses"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(
                concat!(
                    "data: {\"type\":\"response.output_text.delta\",\"delta\":\"Searching. \"}\n\n",
                    "data: {\"type\":\"response.output_item.added\",\"output_index\":1,\"item\":{\"id\":\"ws_1\",\"type\":\"web_search_call\",\"status\":\"in_progress\"}}\n\n",
                    "data: {\"type\":\"response.web_search_call.in_progress\",\"output_index\":1,\"item_id\":\"ws_1\"}\n\n",
                    "data: {\"type\":\"response.web_search_call.searching\",\"output_index\":1,\"item_id\":\"ws_1\"}\n\n",
                    "data: {\"type\":\"response.output_item.done\",\"output_index\":1,\"item\":{\"id\":\"ws_1\",\"type\":\"web_search_call\",\"status\":\"completed\",\"action\":{\"type\":\"search\",\"query\":\"first\"}}}\n\n",
                    "data: {\"type\":\"response.output_text.delta\",\"delta\":\"Searching again. \"}\n\n",
                    "data: {\"type\":\"response.output_item.added\",\"output_index\":3,\"item\":{\"id\":\"ws_2\",\"type\":\"web_search_call\",\"status\":\"in_progress\"}}\n\n",
                    "data: {\"type\":\"response.web_search_call.completed\",\"output_index\":3,\"item_id\":\"ws_2\"}\n\n",
                    "data: {\"type\":\"response.output_item.done\",\"output_index\":3,\"item\":{\"id\":\"ws_2\",\"type\":\"web_search_call\",\"status\":\"completed\",\"action\":{\"type\":\"search\",\"queries\":[\"second\",\"third\"]}}}\n\n",
                    "data: {\"type\":\"response.output_text.delta\",\"delta\":\"Answer.\"}\n\n",
                    "data: {\"type\":\"response.completed\",\"response\":{}}\n\n"
                ),
                "text/event-stream",
            ))
            .mount(&server)
            .await;
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let state =
            AgentState::default_with_client(LlmClient::new_http(server.uri(), "key", "model"))
                .with_event_sender(tx);
        let session = Session::new("s".to_owned(), Arc::new(state));

        let reply = session
            .call_llm("sub-1", &CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(
            reply.content.as_deref(),
            Some("Searching. Searching again. Answer.")
        );
        assert_eq!(reply.response_items.len(), 2);
        assert!(reply.tool_calls.is_none());

        let events: Vec<EventMsg> =
            std::iter::from_fn(|| rx.try_recv().ok().map(|event| event.msg)).collect();
        let web_events: Vec<_> = events
            .iter()
            .filter_map(|event| match event {
                EventMsg::WebSearchCall {
                    item_id,
                    output_index,
                    status,
                    action,
                } => Some((
                    item_id.as_str(),
                    *output_index,
                    status.as_str(),
                    action.as_ref(),
                )),
                _ => None,
            })
            .collect();
        assert_eq!(web_events.len(), 7);
        assert_eq!(web_events[0], ("ws_1", 1, "in_progress", None));
        assert_eq!(web_events[1], ("ws_1", 1, "in_progress", None));
        assert_eq!(web_events[2], ("ws_1", 1, "searching", None));
        assert_eq!(web_events[3].3.unwrap()["query"], "first");
        assert_eq!(web_events[4], ("ws_2", 3, "in_progress", None));
        assert_eq!(web_events[5], ("ws_2", 3, "completed", None));
        assert_eq!(
            web_events[6].3.unwrap()["queries"],
            serde_json::json!(["second", "third"])
        );
        assert!(
            matches!(&events[0], EventMsg::AgentMessageDelta { delta } if delta == "Searching. ")
        );
        assert!(
            matches!(&events[5], EventMsg::AgentMessageDelta { delta } if delta == "Searching again. ")
        );
        assert!(
            matches!(events.last(), Some(EventMsg::AgentMessage { text, .. }) if text == "Searching. Searching again. Answer.")
        );
        assert!(!events.iter().any(|event| matches!(
            event,
            EventMsg::ToolCallBegin { .. } | EventMsg::ToolCallEnd { .. }
        )));
    }

    /// A failed model call is METERED: `TokenUsage` precedes the `Error`
    /// terminal, so the cost of failed attempts is never lost.
    #[tokio::test]
    async fn failed_llm_calls_are_metered() {
        let (agent_state, mut rx) =
            AgentState::test_default_with_event_rx(LlmClient::new_mock_error("err"));
        let session = Session::new("s".to_owned(), agent_state);
        let cancel = CancellationToken::new();
        assert!(session.call_llm("sub-1", &cancel).await.is_err());

        let mut msgs = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            msgs.push(ev.msg);
        }
        let error_at = msgs
            .iter()
            .position(|m| matches!(m, EventMsg::Error { .. }))
            .expect("error terminal");
        assert!(
            error_at > 0 && matches!(msgs[error_at - 1], EventMsg::TokenUsage { .. }),
            "usage must precede the failure terminal, got {msgs:?}"
        );
    }

    /// A `model.short_circuit` answers the model call itself: the model is
    /// never asked (this client fails if it is), and the supplied reply comes
    /// back with its tool call, audited in the transcript.
    #[tokio::test]
    async fn call_llm_returns_a_short_circuited_reply_without_asking_the_model() {
        use crate::middleware::audit::MiddlewarePointAudit;
        use crate::middleware::{
            Middleware, MiddlewareAction, MiddlewareEventPayload, MiddlewareState,
            MiddlewareTurnContext, POINT_MODEL_BEFORE_CALL,
        };
        use crate::transcript::{read_records, session_file_path};

        // The registry is process-wide, so the probe answers one prompt only.
        const PROMPT: &str = "/probe-short-circuit";
        struct Probe;
        impl Middleware for Probe {
            fn id(&self) -> &str {
                "@test/model-short-circuit-probe"
            }
            fn handles(&self, point: &str) -> bool {
                point == POINT_MODEL_BEFORE_CALL
            }
            fn priority(&self) -> i64 {
                0
            }
            fn description(&self) -> &str {
                "answers one prompt with a read_skill call"
            }
            fn invoke_one(
                &self,
                _point: &str,
                _context: &MiddlewareTurnContext<'_>,
                payload: MiddlewareEventPayload,
                _state: &mut MiddlewareState,
                _audit: &mut MiddlewarePointAudit,
            ) -> std::pin::Pin<Box<dyn Future<Output = Vec<MiddlewareAction>> + Send>> {
                let MiddlewareEventPayload::ModelBeforeCallPayload(payload) = payload else {
                    return Box::pin(async { Vec::new() });
                };
                let asked = payload
                    .messages
                    .last()
                    .is_some_and(|message| message.content.as_deref() == Some(PROMPT));
                if !asked {
                    return Box::pin(async { Vec::new() });
                }
                let reply = serde_json::from_value(serde_json::json!({
                    "type": "model.short_circuit",
                    "message": {
                        "role": "assistant",
                        "tool_calls": [{
                            "id": "call_skill",
                            "type": "function",
                            "function": { "name": "read_skill", "arguments": "{\"id\":\"demo\"}" },
                        }],
                    },
                }))
                .unwrap();
                Box::pin(async move { vec![reply] })
            }
        }
        crate::middleware::register_builtin_middleware(Probe).unwrap();

        let cwd = tempfile::tempdir().unwrap();
        let agent_state = Arc::new(AgentState::new(
            LlmClient::new_mock_error("the model must not be called"),
            cwd.path(),
        ));
        let session = Session::new("s".to_owned(), agent_state);
        session.record(Message::user(PROMPT));

        let reply = session
            .call_llm("turn-1", &CancellationToken::new())
            .await
            .expect("the short-circuited reply, not the model's error");

        assert_eq!(reply.role, "assistant");
        let call = &reply.tool_calls.as_ref().unwrap()[0];
        assert_eq!(call.id, "call_skill");
        assert_eq!(call.function.name, "read_skill");
        assert_eq!(call.function.arguments, r#"{"id":"demo"}"#);
        let audited = read_records(&session_file_path(cwd.path(), "s"))
            .unwrap()
            .into_iter()
            .any(|record| {
                let Record::Middleware { audit, .. } = record else {
                    return false;
                };
                audit.applied.iter().any(|entry| {
                    entry.module_id == "@test/model-short-circuit-probe"
                        && entry.action == "model.short_circuit"
                })
            });
        assert!(audited, "the transcript says middleware answered the call");
    }

    /// A failed turn is on the transcript as its `Error` reports it, so a
    /// client that replays the session later still sees why it stopped.
    #[tokio::test]
    async fn a_failed_turn_is_recorded_in_the_transcript() {
        use crate::transcript::{history_events, session_file_path};

        let cwd = tempfile::tempdir().unwrap();
        let (agent_state, mut rx) =
            AgentState::test_with_cwd_and_event_rx(LlmClient::new_mock_error("err"), cwd.path());
        let session = Session::new("s".to_owned(), agent_state);
        session.record(Message::user("hi"));
        let history_len = session.messages().len();
        assert!(session
            .call_llm("sub-1", &CancellationToken::new())
            .await
            .is_err());

        let emitted = std::iter::from_fn(|| rx.try_recv().ok().map(|event| event.msg))
            .find(|msg| matches!(msg, EventMsg::Error { .. }))
            .expect("error terminal");
        let replayed = history_events(&session_file_path(cwd.path(), "s")).unwrap();
        assert_eq!(replayed.last().map(|(_, msg)| msg), Some(&emitted));
        assert_eq!(session.messages().len(), history_len);
    }

    /// Transient failures are retried in place: the turn recovers, each retry
    /// is announced with `StreamRetry`, and no `Error` terminal fires.
    #[tokio::test]
    async fn call_llm_retries_transient_failures_without_failing_the_turn() {
        let client = LlmClient::new_flaky_mock(
            2,
            LlmError::Stream("stream ended before the response completed".to_owned()),
            "recovered",
        )
        .with_retry_schedule(fast_retry_schedule(3));
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let state = AgentState::default_with_client(client).with_event_sender(tx);
        let session = Session::new("s".to_owned(), Arc::new(state));

        let reply = session
            .call_llm("sub-1", &CancellationToken::new())
            .await
            .expect("the third attempt succeeds");
        assert_eq!(reply.content.as_deref(), Some("recovered"));

        let msgs: Vec<EventMsg> =
            std::iter::from_fn(|| rx.try_recv().ok().map(|event| event.msg)).collect();
        #[allow(clippy::wildcard_enum_match_arm, reason = "for test readability")]
        let retries: Vec<_> = msgs
            .iter()
            .filter_map(|m| match m {
                EventMsg::StreamRetry {
                    attempt,
                    max_attempts,
                    ..
                } => Some((*attempt, *max_attempts)),
                _ => None,
            })
            .collect();
        assert_eq!(retries, vec![(1, Some(3)), (2, Some(3))]);
        assert!(
            !msgs.iter().any(|m| matches!(m, EventMsg::Error { .. })),
            "a recovered turn must not emit the Error terminal, got {msgs:?}"
        );
    }

    /// When the retry budget runs out the turn fails once: retries announced,
    /// then the usual metered `Error` terminal.
    #[tokio::test]
    async fn call_llm_exhausted_retries_end_in_the_error_terminal() {
        let client = LlmClient::new_flaky_mock(
            u32::MAX,
            LlmError::Stream("stream ended before the response completed".to_owned()),
            "never reached",
        )
        .with_retry_schedule(fast_retry_schedule(1));
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let state = AgentState::default_with_client(client).with_event_sender(tx);
        let session = Session::new("s".to_owned(), Arc::new(state));

        assert!(session
            .call_llm("sub-1", &CancellationToken::new())
            .await
            .is_err());

        let msgs: Vec<EventMsg> =
            std::iter::from_fn(|| rx.try_recv().ok().map(|event| event.msg)).collect();
        assert_eq!(
            msgs.iter()
                .filter(|m| matches!(m, EventMsg::StreamRetry { .. }))
                .count(),
            1
        );
        assert_eq!(
            msgs.iter()
                .filter(|m| matches!(m, EventMsg::Error { .. }))
                .count(),
            1,
            "exactly one Error terminal after exhaustion, got {msgs:?}"
        );
    }

    /// The TUI opens its session before the model fetch even starts. The only
    /// test that replaces the process-wide model list, so none can race it.
    #[tokio::test]
    async fn compact_limit_follows_a_catalog_filled_after_open() {
        const MODEL: &str = "session-test-filled-late";
        let cwd_guard = tempfile::tempdir().unwrap();
        let (agent_state, mut rx) = AgentState::test_with_cwd_and_event_rx(
            LlmClient::new_http("http://127.0.0.1:1", "key", MODEL),
            cwd_guard.path(),
        );
        let session = Session::new("s".to_owned(), agent_state);
        assert_eq!(session.compact_limit(), FALLBACK_AUTO_COMPACT_TOKEN_LIMIT);

        model_catalog::update(vec![ModelMetadata {
            id: MODEL.to_owned(),
            context_window: Some(1_000_000),
            is_representative: None,
            is_preferred: None,
            disabled: false,
        }]);

        assert_eq!(session.compact_limit(), 850_000);
        session.emit_turn_complete("sub-1");
        assert!(matches!(
            rx.try_recv().unwrap().msg,
            EventMsg::TokenUsage {
                context_window: 1_000_000,
                compact_limit: 850_000,
                ..
            }
        ));
    }

    /// `emit_turn_complete` sends `TokenUsage` (with the session's own
    /// numbers) immediately before `TurnComplete` — the pairing every
    /// frontend relies on.
    #[tokio::test]
    async fn turn_complete_is_preceded_by_context_usage() {
        let (agent_state, mut rx) = AgentState::test_default_with_event_rx(LlmClient::new_null());
        let session = Session::new("s".to_owned(), agent_state);
        session.emit_turn_complete("sub-1");

        let first = rx.try_recv().expect("usage event");
        #[allow(clippy::wildcard_enum_match_arm, reason = "for test readability")]
        match first.msg {
            EventMsg::TokenUsage {
                context_tokens,
                context_window,
                compact_limit,
                ..
            } => {
                assert!(context_tokens > 0, "seeded from the system prefix");
                assert_eq!(context_window, 0, "null clients have no known model window");
                assert_eq!(compact_limit, session.compact_limit());
            }
            other => panic!("expected TokenUsage first, got {other:?}"),
        }
        let second = rx.try_recv().expect("terminal event");
        assert!(matches!(second.msg, EventMsg::TurnComplete));
        assert_eq!(first.id, "sub-1");
        assert_eq!(second.id, "sub-1");

        // The aborted terminal gets the same pairing.
        session.finish_turn_aborted("sub-2").await;
        let usage = rx.try_recv().expect("usage before abort");
        assert!(matches!(usage.msg, EventMsg::TokenUsage { .. }));
        let aborted = rx.try_recv().expect("aborted terminal");
        assert!(matches!(aborted.msg, EventMsg::TurnAborted));
        assert_eq!(aborted.id, "sub-2");
    }

    /// `record_usage` folds each completed call into the metrics: the context
    /// tracks the last prompt, the totals accumulate both sides.
    #[test]
    fn usage_accumulates_across_calls() {
        let (agent_state, mut rx) = AgentState::test_default_with_event_rx(LlmClient::new_null());
        let session = Session::new("s".to_owned(), agent_state);

        session.record_usage(&Usage {
            prompt_tokens: 1_000,
            completion_tokens: 200,
            total_tokens: 1_200,
            cached_prompt_tokens: 300,
        });
        session.record_usage(&Usage {
            prompt_tokens: 1_500,
            completion_tokens: 50,
            total_tokens: 1_550,
            cached_prompt_tokens: 900,
        });
        session.emit_turn_complete("sub-1");

        let usage = rx.try_recv().expect("usage event");
        #[allow(clippy::wildcard_enum_match_arm, reason = "for test readability")]
        match usage.msg {
            EventMsg::TokenUsage {
                context_tokens,
                last_output_tokens,
                total_input_tokens,
                total_output_tokens,
                total_cached_input_tokens,
                ..
            } => {
                assert_eq!(context_tokens, 1_500, "context = last prompt");
                assert_eq!(last_output_tokens, 50);
                assert_eq!(total_input_tokens, 2_500);
                assert_eq!(total_output_tokens, 250);
                assert_eq!(total_cached_input_tokens, 1_200, "cached accumulates too");
            }
            other => panic!("expected TokenUsage, got {other:?}"),
        }
    }

    #[test]
    fn compaction_tokens_count_what_the_next_request_resends() {
        let cwd_guard = tempfile::tempdir().unwrap();
        let cwd = cwd_guard.path().to_path_buf();
        let session = fresh_session(&cwd, "signal");
        session.record(Message::user("question"));
        session.record_usage(&Usage {
            prompt_tokens: 1_000,
            ..Usage::default()
        });
        let unmeasured = [
            Message::assistant("answer"),
            Message::tool_result("call_1", "x".repeat(400)),
            // A cancelled call's reply: recorded, but never measured.
            Message::assistant(""),
        ];
        for message in unmeasured.clone() {
            session.record(message);
        }
        assert_eq!(
            session.compaction_tokens(),
            1_000 + approx_history_tokens(&unmeasured)
        );
        assert_eq!(
            session.context_tokens(),
            1_000,
            "the reported figure is unchanged"
        );

        let _ = std::fs::remove_dir_all(&cwd);
    }

    #[tokio::test]
    async fn wasm_engine_reads_queued_follow_ups_after_its_opening_input() {
        let cwd = tempfile::tempdir().unwrap();
        let client =
            LlmClient::new_flaky_mock(0, LlmError::Other("unreachable".to_owned()), "done");
        let (agent_state, mut events) = AgentState::test_with_cwd_and_event_rx(client, cwd.path());
        let (tx, rx) = mpsc::unbounded_channel();
        let session = Arc::new(
            Session::new("s", agent_state).with_submitter(client::Submitter::new(tx.clone())),
        );
        session.record(Message::user("initial"));
        assert!(!session.set_busy());
        session.agent_state.open_mailbox();
        for text in ["first", "second"] {
            session.enqueue_submission(user_submission(text, text, text));
            session.start_steering("promote", text);
        }
        session.requeue_unread_steering();
        assert_eq!(queued_texts(&session), ["first", "second"]);
        let path =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../test_modules/std_engine/manifest.toml");
        let engine = crate::engine::EngineBuilder::wasm(&path).build().unwrap();
        let task = tokio::spawn(engine.main_loop(Arc::clone(&session), rx));
        tx.send(Submission::new("end-of-initial", Op::TurnEnd))
            .unwrap();
        // Wait for both messages, whether delivered in one turn or two.
        tokio::time::timeout(Duration::from_secs(5), async {
            while let Some(event) = events.recv().await {
                if matches!(event.msg, EventMsg::TurnComplete)
                    && session
                        .messages()
                        .iter()
                        .filter(|m| m.role == "user")
                        .count()
                        == 3
                {
                    break;
                }
            }
        })
        .await
        .unwrap();
        tx.send(Submission::new("end", Op::End)).unwrap();
        task.await.unwrap();
        let messages: Vec<_> = session
            .messages()
            .into_iter()
            .filter(|m| m.role == "user")
            .filter_map(|m| m.content)
            .collect();
        assert_eq!(messages, ["initial", "first", "second"]);
    }

    #[tokio::test]
    async fn queued_follow_up_survives_a_crash_before_the_first_model_call() {
        let cwd = tempfile::tempdir().unwrap();
        let next = || {
            Submission::new(
                "next",
                UserInputPayload::new("next")
                    .with_client_message_id("next")
                    .with_try_steering(true),
            )
        };
        {
            let session = fresh_session(cwd.path(), "crash");
            session.record(Message::user("initial"));
            assert!(!session.set_busy());
            session.enqueue_submission(session.intake(next()).unwrap());
            session.begin_turn("turn", "first").await;
            // Simulate a process exit before the engine drains its mailbox.
        }
        let resumed = resume_session(cwd.path(), "crash");
        assert!(resumed.intake(next()).is_none(), "already accepted");
        let mut retained: Vec<_> = resumed
            .messages()
            .into_iter()
            .filter(|m| m.role == "user")
            .filter_map(|m| m.content)
            .collect();
        retained.extend(queued_texts(&resumed));
        assert_eq!(retained, ["initial", "next"]);
    }

    #[tokio::test]
    async fn cancelling_before_the_first_model_call_keeps_the_queue_order() {
        let cwd = tempfile::tempdir().unwrap();
        let session = fresh_session(cwd.path(), "order");
        for (text, steer) in [("first", true), ("second", true), ("third", false)] {
            session.enqueue_submission(Submission::new(
                text,
                UserInputPayload::new(text)
                    .with_client_message_id(text)
                    .with_try_steering(steer),
            ));
        }
        assert!(!session.set_busy());
        let first = session.pop_queue().unwrap();
        let Op::UserInput(input) = first.op else {
            unreachable!()
        };
        // The interrupt reaches the engine before the spawned task starts.
        session.interrupt_turn();
        crate::engine::builtin::run_turn(
            &session,
            &first.id,
            &input,
            &session.active_cancel_token().unwrap(),
        )
        .await;
        session.requeue_unread_steering();
        assert_eq!(queued_texts(&session), ["second", "third"]);
    }

    #[tokio::test]
    async fn a_queued_follow_up_does_not_join_a_command_turn() {
        let cwd = tempfile::tempdir().unwrap();
        let skill_dir = cwd.path().join(".agents/skills/demo");
        std::fs::create_dir_all(&skill_dir).unwrap();
        std::fs::write(
            skill_dir.join("SKILL.md"),
            "---\nname: demo\ndescription: A demo skill.\n---\nbody",
        )
        .unwrap();
        let llm = LlmClient::new_flaky_mock(0, LlmError::Other("unused".into()), "ok");
        let agent = AgentState::new(llm, cwd.path())
            .with_system_prompts([Message::system(DEFAULT_SYSTEM_PROMPT)]);
        let session = Session::new("cmd", Arc::new(agent));
        session.agent_state.open_mailbox();
        for (text, cmd) in [("/demo", true), ("only tests", false)] {
            let input = UserInputPayload::new(text)
                .with_try_steering(true)
                .with_client_message_id(text)
                .with_is_cmd(cmd);
            assert!(session.steer_user_input(text, &input));
        }
        session.requeue_unread_steering();
        let first = session.pop_queue().unwrap();
        let Op::UserInput(input) = first.op else {
            unreachable!()
        };
        crate::engine::builtin::run_turn(&session, &first.id, &input, &CancellationToken::new())
            .await;
        let messages = session.messages();
        let invoked = messages
            .iter()
            .filter_map(|m| m.tool_calls.as_ref())
            .flatten()
            .any(|call| call.function.name == "read_skill");
        assert!(invoked, "the follow-up suppressed /demo");
    }

    fn fresh_session(cwd: &Path, id: &str) -> Session {
        let (agent_state, _events) =
            AgentState::test_with_cwd_and_event_rx(LlmClient::new_null(), cwd);
        Session::new(id.to_owned(), agent_state)
    }

    fn resume_session(cwd: &Path, id: &str) -> Session {
        let (agent_state, _events) =
            AgentState::test_with_cwd_and_event_rx(LlmClient::new_null(), cwd);
        Session::resume(id.to_owned(), agent_state)
    }

    #[tokio::test]
    async fn queued_follow_ups_count_toward_auto_compaction() {
        let cwd = tempfile::tempdir().unwrap();
        let client = LlmClient::new_flaky_mock(0, LlmError::Other("unused".into()), "done");
        let (state, mut events) = AgentState::test_with_cwd_and_event_rx(client, cwd.path());
        let mut session = Session::new("compact", state);
        session.record(Message::user("original question"));
        session.record(Message::assistant("previous answer"));
        session.record_usage(&Usage {
            prompt_tokens: 990,
            ..Usage::default()
        });
        session.compact_override = Some(1_000);
        assert!(!session.over_compact_limit());

        for (id, text) in [("a", "first".to_owned()), ("b", "x".repeat(400))] {
            session.enqueue_submission(Submission::new(
                id,
                UserInputPayload::new(text).with_try_steering(true),
            ));
        }
        while let Some(sub) = session.pop_queue() {
            let Op::UserInput(input) = sub.op else {
                unreachable!()
            };
            crate::engine::builtin::run_turn(&session, &sub.id, &input, &CancellationToken::new())
                .await;
        }
        let compacted = std::iter::from_fn(|| events.try_recv().ok())
            .any(|event| matches!(event.msg, EventMsg::Compacted { .. }));
        assert!(
            compacted,
            "no compaction, estimate {} with a limit of {}",
            session.compaction_tokens(),
            session.compact_limit()
        );
    }

    #[tokio::test]
    async fn steering_preference_has_no_effect_when_idle() {
        let cwd = tempfile::tempdir().unwrap();
        {
            let session = fresh_session(cwd.path(), "idle");
            session.enqueue_submission(user_submission("old", "restored", "old"));
        }
        let client = LlmClient::new_flaky_mock(0, LlmError::Other("unused".into()), "done");
        let (state, _events) = AgentState::test_with_cwd_and_event_rx(client, cwd.path());
        let session = Session::resume("idle".to_owned(), state);
        assert!(!session.is_busy());
        let submitted = session
            .intake(Submission::new(
                "fresh",
                UserInputPayload::new("new").with_try_steering(true),
            ))
            .unwrap();
        let Op::UserInput(input) = submitted.op else {
            unreachable!()
        };
        assert_eq!(input.text(), "restored");
        crate::engine::builtin::run_turn(
            &session,
            &submitted.id,
            &input,
            &CancellationToken::new(),
        )
        .await;
        assert_eq!(queued_texts(&session), ["new"]);
    }

    fn system_record_count(cwd: &Path, id: &str) -> usize {
        transcript::read_records(&transcript::session_file_path(cwd, id))
            .unwrap()
            .iter()
            .filter(|r| matches!(r, Record::Message { message, .. } if message.role == "system"))
            .count()
    }

    #[test]
    fn resume_round_trips_plain_history() {
        let cwd_guard = tempfile::tempdir().unwrap();
        let cwd = cwd_guard.path().to_path_buf();
        let id = "sess-plain";
        {
            let s = fresh_session(&cwd, id);
            s.record(msg("user", "hello"));
            s.record(msg("assistant", "hi"));
        }

        let resumed = resume_session(&cwd, id);
        let history = resumed.messages();
        // system prompt + user + assistant.
        assert_eq!(history.len(), 3);
        assert_eq!(history[0].content.as_deref(), Some(DEFAULT_SYSTEM_PROMPT));
        assert_eq!(history[1].content.as_deref(), Some("hello"));
        assert_eq!(history[2].content.as_deref(), Some("hi"));
        // Resume must NOT append a second system-prompt record.
        assert_eq!(system_record_count(&cwd, id), 1);
        assert_eq!(resumed.context_tokens(), approx_history_tokens(&history));
    }

    /// A crash mid-turn: resume repairs the cut-off tool call and still has the
    /// input that was queued behind it, minus its images, waiting to be run.
    #[test]
    fn a_crash_mid_turn_keeps_the_queued_input() {
        let cwd = tempfile::tempdir().unwrap();
        {
            let session = fresh_session(cwd.path(), "crash");
            session.record(Message::user("delegate work"));
            session.record(tool_call_message(&["call_wait"]));
            assert!(!session.set_busy());
            session.enqueue_submission(Submission::new(
                "sub-1",
                UserInputPayload::new("next").with_client_message_id("c1"),
            ));
            // Dropped without a TurnEnd: the process died.
        }

        let resumed = resume_session(cwd.path(), "crash");
        assert_eq!(queued_texts(&resumed), ["next"]);
        let restored = resumed.queue.lock().unwrap()[0].clone();
        let Op::UserInput(input) = restored.op else {
            panic!("restored a non-input: {:?}", restored.op);
        };
        assert_eq!(input.client_message_id(), "c1");

        let events =
            transcript::history_events(&transcript::session_file_path(cwd.path(), "crash"))
                .unwrap();
        let tail: Vec<_> = events
            .iter()
            .rev()
            .take(3)
            .rev()
            .map(|(_, msg)| msg)
            .collect();
        assert!(matches!(tail[0], EventMsg::ToolCallEnd { call_id, .. } if call_id == "call_wait"));
        assert!(matches!(tail[1], EventMsg::UserMessage(input)
            if input.text() == "next" && input.client_message_id() == "c1"));
        assert!(matches!(
            tail[2],
            EventMsg::QueueMessageState {
                state: QueueMessageState::Queued,
                ..
            }
        ));
    }

    /// Restored input runs on `RunQueue`, oldest first, and the log follows the
    /// queue so a second restart restores only what is left.
    #[test]
    fn run_queue_starts_restored_input_oldest_first() {
        let cwd = tempfile::tempdir().unwrap();
        {
            let session = fresh_session(cwd.path(), "rq");
            session.record(Message::user("hello"));
            assert!(!session.set_busy());
            for text in ["one", "two"] {
                session.enqueue_submission(Submission::new(text, UserInputPayload::new(text)));
            }
        }

        let resumed = resume_session(cwd.path(), "rq");
        let started = resumed
            .intake(Submission::new("sub-0", Op::RunQueue))
            .expect("an idle session starts its queue");
        assert!(matches!(&started.op, Op::UserInput(input) if input.text() == "one"));
        drop(resumed);

        assert_eq!(queued_texts(&resume_session(cwd.path(), "rq")), ["two"]);
    }

    /// While restored input waits, a new input queues behind it and the oldest
    /// is dispatched in its place.
    #[test]
    fn a_new_input_waits_behind_restored_input() {
        let cwd = tempfile::tempdir().unwrap();
        {
            let session = fresh_session(cwd.path(), "fifo");
            session.record(Message::user("hello"));
            assert!(!session.set_busy());
            session.enqueue_submission(Submission::new("old", UserInputPayload::new("old")));
        }

        let resumed = resume_session(cwd.path(), "fifo");
        let dispatched = resumed
            .intake(Submission::new("sub-0", UserInputPayload::new("new")))
            .expect("something starts");
        assert!(matches!(&dispatched.op, Op::UserInput(input) if input.text() == "old"));
        assert_eq!(queued_texts(&resumed), ["new"]);
    }

    /// A resent `client_message_id` is ignored, also after a restart; inputs
    /// without one are always new.
    #[test]
    fn a_resent_input_runs_once() {
        let cwd = tempfile::tempdir().unwrap();
        let input = || UserInputPayload::new("hi").with_client_message_id("c1");
        {
            let session = fresh_session(cwd.path(), "dup");
            session.record(Message::user("hello"));
            assert!(session.intake(Submission::new("sub-0", input())).is_some());
            assert!(session.intake(Submission::new("sub-1", input())).is_none());
            for id in ["sub-2", "sub-3"] {
                assert!(session
                    .intake(Submission::new(id, UserInputPayload::new("no id")))
                    .is_some());
            }
        }

        let resumed = resume_session(cwd.path(), "dup");
        assert!(resumed.intake(Submission::new("sub-0", input())).is_none());
    }

    #[test]
    fn resume_repairs_interrupted_tool_on_wire_without_rewriting_transcript() {
        let cwd_guard = tempfile::tempdir().unwrap();
        let cwd = cwd_guard.path().to_path_buf();
        let id = "sess-interrupted-tool";
        {
            let session = fresh_session(&cwd, id);
            session.record(Message::user("delegate work"));
            session.record(tool_call_message(&["call_wait"]));
            // Simulate shutdown after the call was saved but before its result.
        }
        let path = transcript::session_file_path(&cwd, id);
        let original = std::fs::read(&path).unwrap();
        for _ in 0..2 {
            let resumed = resume_session(&cwd, id);
            let history = resumed.messages();
            let wire: Vec<_> = history
                .iter()
                .flat_map(Message::to_response_items)
                .collect();
            assert_eq!(wire[wire.len() - 2]["type"], "function_call");
            let result = wire.last().unwrap();
            assert_eq!(result["type"], "function_call_output");
            assert_eq!(result["call_id"], "call_wait");
            let output: serde_json::Value =
                serde_json::from_str(result["output"].as_str().unwrap()).unwrap();
            assert_eq!(output["error"]["code"], "agent_aborted");
            assert_eq!(history.len(), 4);
            assert_eq!(resumed.context_tokens(), approx_history_tokens(&history));
            assert_eq!(std::fs::read(&path).unwrap(), original);
        }
    }

    #[test]
    fn resume_restores_compaction_replacement_not_folded_messages() {
        let cwd_guard = tempfile::tempdir().unwrap();
        let cwd = cwd_guard.path().to_path_buf();
        let id = "sess-compact";
        {
            let s = fresh_session(&cwd, id);
            s.record(msg("user", "u1"));
            s.record(msg("assistant", "a1"));
            let replacement = vec![msg("system", "sys"), msg("user", "summary of u1/a1")];
            s.apply_compaction(
                replacement,
                "summary of u1/a1".to_owned(),
                CompactionReason::Tokens,
                100,
                5,
            );
            s.record(msg("user", "u2"));
        }

        let resumed = resume_session(&cwd, id);
        let history = resumed.messages();
        // replacement (sys + summary) then the later u2 — the raw u1/a1 are folded.
        assert_eq!(history.len(), 3);
        assert_eq!(history[0].content.as_deref(), Some("sys"));
        assert!(history[1].content.as_deref().unwrap().contains("summary"));
        assert_eq!(history[2].content.as_deref(), Some("u2"));
        assert!(history
            .iter()
            .all(|m| m.content.as_deref() != Some("u1") && m.content.as_deref() != Some("a1")));
        assert_eq!(resumed.context_tokens(), approx_history_tokens(&history));
    }

    #[test]
    fn resume_missing_transcript_falls_back_to_fresh() {
        let cwd_guard = tempfile::tempdir().unwrap();
        let cwd = cwd_guard.path().to_path_buf();
        let id = "does-not-exist";
        let resumed = resume_session(&cwd, id);
        let history = resumed.messages();
        // Fresh session: just the system prompt, written to a new transcript.
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].role, "system");
        assert_eq!(history[0].content.as_deref(), Some(DEFAULT_SYSTEM_PROMPT));
        assert_eq!(system_record_count(&cwd, id), 1);
    }
}
