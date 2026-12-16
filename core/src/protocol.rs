//! Wire protocol between the core and any frontend (CLI, Tauri webview).
//!
//! Duplex, modeled on codex: the frontend submits `Op`s and receives a stream
//! of `Event`s. Each `Event` carries the `id` of the submission that caused it.
//! Enums are internally tagged (`{"type": "...", ...}`) and snake_cased so the
//! webview can `switch (ev.type)`. TypeScript frontend bindings are generated
//! from these Rust types via ts-rs. JSON shared with Wasm plugins is specified
//! independently by the language-neutral schemas in `protocol/`.

use serde::{Deserialize, Serialize};
use ts_rs::TS;

/// Frontend → core. An op plus the id that identifies its submission.
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct Submission {
    pub(crate) id: String,
    pub(crate) op: Op,
}

impl Submission {
    pub(crate) fn new<S, T>(id: S, op: T) -> Self
    where
        S: Into<String>,
        T: Into<Op>,
    {
        Self {
            id: id.into(),
            op: op.into(),
        }
    }
}

/// The action a submission requests.
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(tag = "type", rename_all = "snake_case")]
#[ts(export)]
pub enum Op {
    /// Start a turn with the given user text and attached files. An
    /// attachment is a file kept with the session (see [`crate::attachments`]).
    ///
    /// When a turn is already active this input is normally queued. Synthetic
    /// turns accept steering automatically; `try_steering` opts into trying
    /// the mailbox even during an ordinary user turn.
    /// A non-empty `client_message_id` is the caller's stable id for queued and
    /// steering state changes; an empty id disables that correlation.
    UserInput(UserInputPayload),
    /// Move one queued item by id to the agent's steering mailbox.
    ///
    /// The engine decides when to drain the mailbox into conversation history.
    StartSteering { client_message_id: String },
    /// Return unread steering mail to the ordinary input queue.
    StopSteering { client_message_id: String },
    /// Cancel the in-flight turn.
    Interrupt,
    /// Start the oldest queued input if nothing is running. A resumed session
    /// keeps the input it had queued and waits for this, or for the next
    /// input, instead of running it by itself.
    RunQueue,
    /// Compact the conversation now (manual checkpoint).
    Compact,
    /// Error op that is only used when something happens while propagating Op.
    Error { reason: String },
    /// End the session: later submissions are ignored and the event loop
    /// returns once a running turn has finished. Interrupt first to stop it.
    End,
    /// Internal notification that a spawned foreground task has ended.
    TurnEnd,
}

impl From<UserInputPayload> for Op {
    fn from(payload: UserInputPayload) -> Self {
        Self::UserInput(payload)
    }
}

/// Who authored a user input submission.
///
/// The distinction is host/frontend metadata: the model sees a plain
/// user-role message either way. It exists so autonomous continuations are
/// attributable (never rendered as words the user typed), sweepable on
/// interrupt, and countable against the auto-continuation ceiling.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize, TS)]
#[serde(tag = "by", rename_all = "snake_case")]
#[ts(export)]
pub enum UserInputOrigin {
    /// Typed by the user (or an embedding frontend on their behalf).
    #[default]
    User,
    /// Synthesized by a middleware module via a `session.continue` action.
    Middleware { module_id: String },
}

impl UserInputOrigin {
    /// True when this input was synthesized by a middleware module.
    pub const fn is_synthetic(&self) -> bool {
        matches!(self, Self::Middleware { .. })
    }
}

/// `origin` is provenance, defaulting to [`UserInputOrigin::User`] so
/// payloads written before it existed (and frontends that never set it) are
/// real user input.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize, TS)]
#[ts(export)]
pub struct UserInputPayload {
    text: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    attachments: Vec<Attachment>,
    #[serde(default)]
    client_message_id: String,
    // Delivery preference, not a message state: try the active turn's mailbox
    // when busy. If it has closed, keep the input queued; a turn that starts
    // while it leads the queue reads it along with its own input.
    // Older clients omit this field and retain their previous behavior.
    #[serde(default, skip_serializing_if = "is_false")]
    try_steering: bool,
    #[serde(default, skip_serializing_if = "is_user_origin")]
    origin: UserInputOrigin,
    /// Whether this user input is a normal instruction or a command.
    #[serde(default, skip_serializing_if = "is_false")]
    is_cmd: bool,
}

/// A file the user attached to an input (see [`crate::attachments`]).
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize, TS)]
#[ts(export)]
pub struct Attachment {
    pub name: String,
    pub mime: String,
    /// Narrowed to a JS `number`; an attachment never nears the `u32` limit.
    pub size: u32,
    /// Lowercase hex SHA-256 of the bytes: a stable id for frontends.
    pub sha256: String,
    /// The file: the path a frontend names while composing, the kept copy
    /// (relative to the working directory) once submitted. `None` on old
    /// records.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub path: Option<String>,
    /// An image's bytes as a `data:` URL, loaded for a model request.
    /// Live-only: never persisted or sent to a client or a plugin.
    #[serde(skip)]
    #[ts(skip)]
    pub data_url: String,
}

impl Attachment {
    pub fn is_image(&self) -> bool {
        self.mime.starts_with("image/")
    }
}

const fn is_user_origin(origin: &UserInputOrigin) -> bool {
    !origin.is_synthetic()
}

const fn is_false(value: &bool) -> bool {
    !*value
}

impl UserInputPayload {
    pub(crate) fn new<S>(text: S) -> Self
    where
        S: Into<String>,
    {
        Self {
            text: text.into(),
            ..Self::default()
        }
    }

    pub(crate) fn with_attachments(mut self, attachments: Vec<Attachment>) -> Self {
        self.attachments = attachments;
        self
    }

    pub(crate) fn with_client_message_id<T>(mut self, id: T) -> Self
    where
        T: Into<String>,
    {
        self.client_message_id = id.into();
        self
    }

    /// Request steering when a turn is busy, falling back to the ordinary queue.
    pub(crate) fn with_try_steering(mut self, enabled: bool) -> Self {
        self.try_steering = enabled;
        self
    }

    /// Check whether the caller prefers steering during an active turn.
    pub(crate) fn try_steering(&self) -> bool {
        self.try_steering
    }

    pub(crate) fn with_is_cmd(mut self, flag: bool) -> Self {
        self.is_cmd = flag;
        self
    }

    /// Whether the user sent this as a slash command rather than an instruction.
    pub(crate) const fn is_cmd(&self) -> bool {
        self.is_cmd
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn attachments(&self) -> &[Attachment] {
        &self.attachments
    }

    /// Name the kept non-image files to the agent by path in `text`. Images
    /// are loaded from the message's attachments when a request is built.
    pub(crate) fn name_attached_files(&mut self, cwd: &std::path::Path, session_id: &str) {
        self.text.push_str(&crate::attachments::describe_files(
            cwd,
            session_id,
            &self.attachments,
        ));
    }

    pub(crate) fn client_message_id(&self) -> &str {
        &self.client_message_id
    }

    /// Build a middleware-authored continuation input.
    pub(crate) fn synthetic<S, M>(text: S, module_id: M) -> Self
    where
        S: Into<String>,
        M: Into<String>,
    {
        Self {
            text: text.into(),
            origin: UserInputOrigin::Middleware {
                module_id: module_id.into(),
            },
            ..Self::default()
        }
    }

    pub(crate) const fn origin(&self) -> &UserInputOrigin {
        &self.origin
    }
}

/// A question a tool asks the user instead of returning a result.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize, TS)]
#[ts(export)]
pub struct ApprovalQuestion {
    /// The asker's own name for this type of question; a frontend may choose
    /// how to show it by this.
    #[serde(default)]
    pub kind: String,
    pub title: String,
    #[serde(default)]
    pub body: String,
    /// The answers offered. A question without any is refused.
    pub options: Vec<ApprovalOption>,
    /// The option that lets the call go ahead, when the asker names one: what
    /// a host with no one to ask may answer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub proceed: Option<String>,
    /// The asker's own data for a frontend that knows `kind`.
    #[serde(default)]
    pub details: serde_json::Value,
}

/// One answer an [`ApprovalQuestion`] offers. Only the asker knows what `id` means.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize, TS)]
#[ts(export)]
pub struct ApprovalOption {
    pub id: String,
    pub label: String,
}

/// A tool call waiting for the user's answer.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize, TS)]
#[ts(export)]
pub struct ApprovalRequest {
    /// Names this question and no other.
    pub approval_id: String,
    /// The call that asked.
    pub call_id: String,
    pub tool: String,
    pub args: String,
    pub question: ApprovalQuestion,
}

/// Core → frontend. A payload tagged with the engine-selected correlation id.
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct Event {
    /// Submission id this event belongs to.
    pub id: String,
    /// Agent that emitted this event.
    pub sender_id: String,
    pub msg: EventMsg,
}

/// State reported to frontends for a queued user message.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export)]
pub enum QueueMessageState {
    Queued,
    Steering,
    Submitted,
    Steered,
}

/// Core → frontend payloads.
///
/// Invariant: every turn emits exactly one `TurnStarted` followed by exactly
/// one terminal event — `TurnComplete` (done), `TurnAborted` (interrupted), or
/// `Error` (failed). Frontends can pair on this to track in-flight turns.
#[derive(Debug, Clone, Eq, PartialEq, Serialize, Deserialize, TS)]
#[serde(tag = "type", rename_all = "snake_case")]
#[ts(export)]
pub enum EventMsg {
    /// A turn began processing.
    TurnStarted,
    /// Incremental assistant text as it streams in.
    AgentMessageDelta { delta: String },
    /// The assistant's complete message for this step (after deltas).
    AgentMessage {
        text: String,
        /// The provider's id for the response this message came from.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        response_id: Option<String>,
    },
    /// Incremental reasoning-summary text from the model.
    ReasoningSummaryDelta {
        item_id: String,
        summary_index: u32,
        delta: String,
    },
    /// Report a provider-managed web search state change.
    ///
    /// `action` carries the provider's data when available; search result
    /// details are not guaranteed to be included.
    WebSearchCall {
        item_id: String,
        output_index: u32,
        status: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        action: Option<serde_json::Value>,
    },
    /// A tool call is about to run.
    ToolCallBegin {
        call_id: String,
        tool: String,
        args: String,
    },
    /// A tool call finished; `exit_code` carries a process status, or a
    /// nonzero value when the call was denied or could not run.
    ///
    /// `images` carries any images the tool produced, already validated and
    /// count-bounded by [`validate_all`], so a frontend can show what the model
    /// saw and the transcript audits them alongside the text.
    ///
    /// [`validate_all`]: crate::tools::media::validate_all
    ToolCallEnd {
        call_id: String,
        output: String,
        exit_code: Option<i32>,
        #[serde(default)]
        images: Vec<String>,
    },
    /// A queued user message changed state.
    QueueMessageState {
        client_message_id: String,
        state: QueueMessageState,
    },
    /// The engine accepted a user input: it starts a turn now or waits in the
    /// queue. Every listener gets it, so a client can show messages that other
    /// clients sent, and its `origin` tells a person's input from a module's
    /// continuation. The event `id` is the submission id the input's turn
    /// starts with.
    UserMessage(UserInputPayload),
    /// The conversation was compacted: history replaced with a smaller one.
    /// `tokens_before`/`tokens_after` bracket it. Narrowed from `u64` to a JS
    /// `number` (saturating); the transcript keeps the full `u64`.
    Compacted {
        tokens_before: u32,
        tokens_after: u32,
    },
    /// The session index accepted an automatically generated name.
    TitleUpdated { title: String },
    /// Token usage metrics, after a task settled.
    ///
    /// [`u64`] is not round-trip safe, i.e. "u64" deserialized from json may
    /// be inaccurate. However, this is not real issue here because we don't
    /// expect round-trip for this data type, and even if we do so, it is
    /// supported as long as we use [`serde_json`] for both serializer and
    /// deserializer.
    TokenUsage {
        context_tokens: u64,
        /// Model's reported maximum context window; zero when it is unknown.
        #[serde(default)]
        context_window: u64,
        compact_limit: u64,
        last_output_tokens: u64,
        total_input_tokens: u64,
        total_output_tokens: u64,
        /// Of `total_input_tokens`, how many were served from the provider's
        /// prompt cache. `#[serde(default)]` keeps event logs written before
        /// this field existed deserializable.
        #[serde(default)]
        total_cached_input_tokens: u64,
    },
    /// A transient API/stream failure.
    StreamRetry {
        /// 1-based number of the retry about to run.
        attempt: u32,
        /// Total retries that will be attempted before the turn fails.
        ///
        /// This can be `None` when infinite retry is allowed.
        max_attempts: Option<u32>,
        /// Human-readable description of the failure being retried.
        message: String,
    },
    /// A middleware module scheduled a continuation: a new turn starts with
    /// `content` after this turn's terminal event, unless user input arrives
    /// first and drops it. Emitted before the terminal event, and always
    /// resolved by a `TurnStarted` or `AutoContinuationDropped` with the same
    /// `submission_id`.
    /// `submission_id` names the submission the host queued for the
    /// continuation; pair it with [`EventMsg::AutoContinuationDropped`] to
    /// tell which continuation a drop refers to.
    AutoContinuation {
        submission_id: String,
        module_id: String,
        content: String,
    },
    /// An announced continuation will NOT run after all. `interrupted` marks
    /// the one distinction a consumer acts on — the user stopped it, rather
    /// than it simply not happening; `detail` is free text for display.
    ///
    /// Emitted for every announced continuation that does not go on to start
    /// a turn, so a frontend never has to guess whether one is still coming:
    /// exactly one of this or a `TurnStarted` carrying the same
    /// `submission_id` follows each [`EventMsg::AutoContinuation`].
    AutoContinuationDropped {
        submission_id: String,
        module_id: String,
        interrupted: bool,
        detail: String,
    },
    /// A tool asked the user a question instead of answering. Its call ends
    /// with a placeholder result and the turn goes on; the question stays
    /// pending, across turns.
    /// Boxed: it is several times the size of any other event.
    ApprovalRequested(Box<ApprovalRequest>),
    /// Terminal: the turn finished with no further work.
    TurnComplete,
    /// Terminal: the turn was interrupted before finishing.
    TurnAborted,
    /// Terminal: the turn failed.
    Error {
        message: String,
        error_code: String,
        params: serde_json::Value,
    },
}

impl EventMsg {
    /// Whether this event ends a turn: it completed, was aborted, or failed.
    pub const fn ends_turn(&self) -> bool {
        matches!(
            self,
            Self::TurnComplete | Self::TurnAborted | Self::Error { .. }
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn op_deserializes_from_tagged_json() {
        let op: Op = serde_json::from_value(json!({"type": "user_input", "text": "hi"})).unwrap();
        assert!(
            matches!(op, Op::UserInput(input) if input.text() == "hi" && input.client_message_id().is_empty())
        );
        let op: Op =
            serde_json::from_value(json!({"type": "start_steering", "client_message_id": "q1"}))
                .unwrap();
        assert!(matches!(op, Op::StartSteering { client_message_id } if client_message_id == "q1"));
        let op: Op = serde_json::from_value(json!({"type": "interrupt"})).unwrap();
        assert!(matches!(op, Op::Interrupt));
    }

    /// Payloads written before `origin` existed (and frontends that never set
    /// it) deserialize as real user input; synthetic provenance round-trips.
    #[test]
    fn user_input_origin_defaults_to_user_and_round_trips() {
        let op: Op = serde_json::from_value(json!({"type": "user_input", "text": "hi"})).unwrap();
        assert!(matches!(op, Op::UserInput(input) if !input.origin().is_synthetic()));

        let payload = UserInputPayload::synthetic("go on", "@test/goal");
        let v = serde_json::to_value(&payload).unwrap();
        assert_eq!(v["origin"]["by"], "middleware");
        assert_eq!(v["origin"]["module_id"], "@test/goal");
        let back: UserInputPayload = serde_json::from_value(v).unwrap();
        assert!(back.origin().is_synthetic());

        // Plain user payloads keep the wire shape they had before the field.
        let plain = serde_json::to_value(UserInputPayload::new("hi")).unwrap();
        assert!(plain.get("origin").is_none());
    }

    #[test]
    fn event_msg_serializes_with_snake_case_type_tag() {
        let v = serde_json::to_value(EventMsg::ToolCallEnd {
            call_id: "c1".into(),
            output: "ok".into(),
            exit_code: Some(0),
            images: Vec::new(),
        })
        .unwrap();
        assert_eq!(v["type"], "tool_call_end");
        assert_eq!(v["call_id"], "c1");
        assert_eq!(v["exit_code"], 0);

        let reasoning = serde_json::to_value(EventMsg::ReasoningSummaryDelta {
            item_id: "rs-1".into(),
            summary_index: 2,
            delta: "checking".into(),
        })
        .unwrap();
        assert_eq!(reasoning["type"], "reasoning_summary_delta");
        assert_eq!(reasoning["item_id"], "rs-1");
        assert_eq!(reasoning["summary_index"], 2);

        let search = serde_json::to_value(EventMsg::WebSearchCall {
            item_id: "ws-1".into(),
            output_index: 1,
            status: "completed".into(),
            action: Some(json!({"type": "search", "query": "example"})),
        })
        .unwrap();
        assert_eq!(search["type"], "web_search_call");
        assert_eq!(search["action"]["query"], "example");
        assert_eq!(search["output_index"], 1);
        assert_eq!(
            serde_json::from_value::<EventMsg>(search).unwrap(),
            EventMsg::WebSearchCall {
                item_id: "ws-1".into(),
                output_index: 1,
                status: "completed".into(),
                action: Some(json!({"type": "search", "query": "example"})),
            }
        );

        assert_eq!(
            serde_json::to_value(EventMsg::TurnAborted).unwrap()["type"],
            "turn_aborted"
        );
    }

    #[test]
    fn user_message_serializes_with_optional_fields_defaulted() {
        let v = serde_json::to_value(EventMsg::UserMessage(
            UserInputPayload::new("hi").with_client_message_id("c1"),
        ))
        .unwrap();
        assert_eq!(v["type"], "user_message");
        assert_eq!(v["client_message_id"], "c1");

        let back: EventMsg =
            serde_json::from_value(json!({"type": "user_message", "text": "hi"})).unwrap();
        assert_eq!(back, EventMsg::UserMessage(UserInputPayload::new("hi")));
    }

    #[test]
    fn submission_round_trips() {
        let sub = Submission::new("sub-7", UserInputPayload::new("go"));
        let wire = serde_json::to_string(&sub).unwrap();
        let back: Submission = serde_json::from_str(&wire).unwrap();
        assert_eq!(back.id, "sub-7");
        assert!(matches!(back.op, Op::UserInput(input) if input.text() == "go"));
    }
}
