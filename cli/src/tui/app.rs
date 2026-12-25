//! `App` — the TUI state machine hub.
//!
//! Holds ALL the state (child modules are `impl App` extensions that see the
//! private fields) and the small public surface `tui::run` drives. Each
//! concern lives in its own file: input in `keys`/`composer`, protocol
//! folding in `events`, painting in `transcript`/`chrome`, permission modes
//! in `modes`, slash commands in `slash`, the Ctrl+O view in `tool_view`, the
//! Ctrl+R search in `history_search`.

mod chrome;
mod composer;
mod events;
mod history_search;
mod keys;
mod modal;
mod modes;
mod op;
mod picker;
mod replay;
mod slash;
mod stream;
mod tool;
mod tool_view;
mod transcript;

pub(crate) use transcript::{lead_field, one_line_clip};
mod usage;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use sakanacode_core::middleware::ExtCmd;
use sakanacode_core::model_catalog;
use sakanacode_core::providers::{self, Quota};
use sakanacode_core::session::client::Submitter;
use sakanacode_core::session::store::SessionStore;

use super::fish;
use super::session_picker;
use super::status::Status;
use crate::cli::PermissionMode;
use crate::spawn::ClientSettings;
use chrome::cwd_label;
use composer::Composer;
use modal::Modal;
pub use transcript::Block;

/// An in-flight tool call: recorded on `ToolCallBegin`, committed to a `Tool`
/// block on the matching `ToolCallEnd`.
struct LiveTool {
    call_id: String,
    tool: String,
    args: String,
    /// Its place in start order (see [`Block::Tool`]).
    seq: usize,
    started: Instant,
}

/// Work the app hands to `tui::run`, which owns the terminal and the
/// conversation.
#[derive(Debug, PartialEq, Eq)]
pub enum Request {
    /// Respawn the session on the same id, under the current mode and model.
    Restart,
    /// Run the sign-in picker, which takes the whole screen.
    Login,
    /// Hard-wipe the terminal and start a new chat (`/clear`).
    Clear,
    /// Run the session selector, which takes the whole screen.
    Resume,
    /// Copy the conversation into a new session and continue there (`/fork`).
    Fork,
    /// Suspend the TUI and open `$VISUAL` / `$EDITOR` on this draft.
    Edit(String),
    /// Fetch the quota for the `/usage` panel.
    Usage,
}

/// The TUI state: composer, transcript, and the live turn.
pub struct App {
    // ── seam ──
    submitter: Submitter,

    // ── committed transcript ──
    /// The committed blocks, their paint cache, and the inline flush
    /// watermark (see [`transcript::Transcript`]).
    transcript: transcript::Transcript,

    // ── live (current operation) ──
    /// What the session is doing right now (see [`op::Operation`]).
    op: op::Operation,

    /// Animation frame for the running tool's pulse and the working-line
    /// sweep; bumped every tick.
    anim_frame: u64,
    /// The fish's position (swimming while an operation runs, still idle).
    swim: fish::Swim,
    /// Last rendered width; sizes the fish's at-rest roam on the next tick.
    last_width: u16,
    /// Active model label for the banner and status line.
    model: String,
    /// Whether the flag or the environment named the model (see
    /// [`ClientSettings::model_named`]).
    model_named: bool,
    /// Reasoning effort sent with every request; `None` only when the model
    /// offers none. Changed with `/model`.
    effort: Option<String>,
    /// Whether the provider's web-search tool rides each request (shown in
    /// the status line when off).
    web_search: bool,
    /// The session id (shown, shortened, by `/status`).
    session_id: String,
    /// Whether the session has a user turn on record, which is what `resume`
    /// can reopen. A new session has none until the engine records a prompt.
    has_turns: bool,
    /// False under `--deny-network` (shown by `/status`).
    allow_network: bool,
    /// The live permission mode, shown in the status line and cycled with
    /// Shift+Tab. `tui::run` reads it on a restart to rebuild the policy.
    mode: PermissionMode,
    /// The workspace, kept whole (not just its label) because `/resume` lists
    /// the transcripts under it.
    cwd: PathBuf,
    /// What the app last asked `tui::run` to do. Consumed by
    /// [`App::take_request`].
    request: Option<Request>,
    /// Lines `tui::run` prints on the plain terminal after the TUI exits
    /// (`/logout` closes the app; its outcome must outlive the alt screen).
    exit_notes: Vec<String>,
    /// The context size the core last reported (`TokenUsage`), if any turn
    /// has settled yet. The exact number that drives auto-compaction.
    context_tokens: Option<u64>,
    /// The latest reply in the transcript, as the model wrote it (`/copy`).
    last_reply: Option<String>,
    /// The submission id of a continuation the host announced but has not
    /// started. Between turns but NOT idle: commands that replace the
    /// conversation (`/clear`, a mode respawn) are refused here. The host
    /// closes the gap with `TurnStarted` or `AutoContinuationDropped`.
    continuation_pending: Option<String>,
    /// Messages sent mid-turn that the model has not read yet, as
    /// `(client message id, text)`. Each becomes a User block when the core
    /// reports it `Steered` into the running turn or `Submitted` as its own.
    steering: Vec<(String, String)>,
    /// `dir (branch)` label for the status line.
    cwd_label: String,
    /// The workspace's latest other sessions as `(title, age)`, for the banner.
    /// Re-read only when the session changes, so repaints of one banner agree.
    recent_sessions: Vec<(String, String)>,

    // ── input ──
    /// The composer buffer and cursor (see [`composer::Composer`]).
    composer: Composer,
    /// First composer row on screen, once the text outgrows the visible rows.
    composer_top: usize,
    /// This workspace's past prompts and the `Up`/`Down` walk through them.
    history: crate::history::History,

    // ── lifecycle ──
    pub should_quit: bool,
    /// Ctrl+C with an empty composer arms a quit; a second press within the
    /// window confirms. Any other key disarms.
    exit_armed: bool,
    /// Esc on an idle draft arms a clear; a second press confirms. Any other
    /// key disarms.
    clear_armed: bool,
    /// What a command just did, shown on the words line at rest (`/copy`).
    /// Any key clears it, so it never reaches the transcript.
    transient_note: Option<&'static str>,
    /// Selected row in the slash palette (only meaningful while it is open).
    palette_selected: usize,
    /// Additional slash commands published by this conversation's middleware.
    ext_cmds: Vec<ExtCmd>,
    /// The bottom modal (`/usage`, `/status`, `/help`, `/model`). While open it owns
    /// the keyboard and paints in place of the composer and status line.
    modal: Option<Modal>,
    /// The Ctrl+O tool call view. While open it owns the keyboard and the
    /// whole screen (see [`tool_view`]).
    tool_view: Option<tool_view::ToolView>,
    /// The Ctrl+R prompt history search. While open it owns the keyboard, and
    /// its match paints in place of the draft (see [`history_search`]).
    history_search: Option<history_search::HistorySearch>,
    /// Models the endpoint offers, fetched once at startup. `None` until
    /// discovery answers; the picker falls back to its static list meanwhile.
    known_models: Option<Vec<String>>,
    /// The model the discovered list gave this session, until it is idle and
    /// moves to it.
    model_due: Option<String>,
    /// The latest self-update report, shown at the status line's right end.
    update: Option<crate::update::Status>,
    /// Where `/rename` writes and `/status` reads the session's name.
    store: Arc<SessionStore>,
}

impl App {
    pub fn new(
        submitter: Submitter,
        cwd: PathBuf,
        mode: PermissionMode,
        session_id: String,
        allow_network: bool,
        client: ClientSettings,
        store: Arc<SessionStore>,
    ) -> Self {
        let ClientSettings {
            model,
            model_named,
            effort,
            web_search,
        } = client;
        let recent_sessions = session_picker::recent(&store, &cwd, &session_id);
        Self {
            submitter,
            model,
            model_named,
            effort,
            web_search,
            session_id,
            has_turns: false,
            allow_network,
            mode,
            request: None,
            exit_notes: Vec::new(),
            context_tokens: None,
            last_reply: None,
            continuation_pending: None,
            steering: Vec::new(),
            cwd_label: cwd_label(&cwd),
            recent_sessions,
            history: crate::history::History::load(&cwd),
            cwd,
            transcript: transcript::Transcript::new(),
            op: op::Operation::Idle(None),
            anim_frame: 0,
            swim: fish::Swim::default(),
            last_width: 80,
            composer: Composer::new(),
            composer_top: 0,
            should_quit: false,
            exit_armed: false,
            clear_armed: false,
            transient_note: None,
            palette_selected: 0,
            ext_cmds: Vec::new(),
            modal: None,
            tool_view: None,
            history_search: None,
            known_models: None,
            model_due: None,
            update: None,
            store,
        }
    }

    /// Hand over the discovered model list; an already-open picker keeps the
    /// list it opened with. A session whose model nobody named moves to what
    /// `saved` (the saved `/model` pick) and the list give, once idle; a named
    /// model the list lacks is only noted.
    pub fn set_known_models(&mut self, models: Vec<String>, saved: Option<&str>) {
        if models.is_empty() {
            return;
        }
        if !self.model_named {
            self.model_due = Some(crate::unnamed_model(saved, &models));
        } else if !models.contains(&self.model) {
            self.note(format!(
                "· {} is no longer available — run /model to pick another",
                self.model
            ));
        }
        self.known_models = Some(models);
        self.follow_model_list();
    }

    /// Move an idle session to the model the discovered list gave it.
    fn follow_model_list(&mut self) {
        if self.is_busy() {
            return;
        }
        let Some(model) = self.model_due.take().filter(|m| *m != self.model) else {
            return;
        };
        let listed = |known: &Vec<String>| known.contains(&self.model);
        if !self.known_models.as_ref().is_some_and(listed) {
            self.note(format!("· {} is no longer available", self.model));
        }
        let offered = model_catalog::reasoning_efforts(&model);
        let effort = self.effort.take().filter(|e| offered.contains(e));
        self.switch_model(model, effort.or_else(|| offered.first().cloned()));
    }

    /// Take the background updater's latest report.
    pub fn set_update(&mut self, status: crate::update::Status) {
        self.update = Some(status);
    }

    /// The live permission mode (read by `tui::run` on a restart).
    pub fn mode(&self) -> PermissionMode {
        self.mode
    }

    /// What the app asked `tui::run` to do since the last call, if anything.
    pub fn take_request(&mut self) -> Option<Request> {
        self.request.take()
    }

    /// Hand the quota to the `/usage` modal that asked for it (when it
    /// opened, or for a refresh), if it is still open.
    pub fn show_usage(&mut self, quota: Quota) {
        if let Some(modal) = &mut self.modal {
            modal.usage_arrived(quota);
        }
    }

    /// Commit a block to the transcript (see [`transcript::Transcript::commit`]).
    pub(super) fn commit(&mut self, block: Block) {
        self.transcript.commit(block);
    }

    /// Drop the transcript back to just the banner (`/clear`).
    pub(super) fn reset_transcript(&mut self) {
        self.transcript.reset();
        self.last_reply = None;
    }

    /// Push a quiet notice line into the transcript (used by `tui::run` to
    /// report the outcome of flows it owns, like login).
    pub fn note(&mut self, text: String) {
        self.commit(Block::Raw(text));
    }

    /// What the next client is built with: the launch settings, with the
    /// latest `/model` pick.
    pub fn client_settings(&self) -> ClientSettings {
        ClientSettings {
            model: self.model.clone(),
            model_named: self.model_named,
            effort: self.effort.clone(),
            web_search: self.web_search,
        }
    }

    /// Point the app at the submitter of a freshly respawned session.
    pub fn rebind(&mut self, submitter: Submitter) {
        self.submitter = submitter;
        self.ext_cmds.clear();
        // The new session inherits no continuation from the old one.
        self.continuation_pending = None;
    }

    /// Replace the middleware commands offered by the current conversation.
    pub fn set_ext_cmds(&mut self, ext_cmds: Vec<ExtCmd>) {
        let unchanged = self.ext_cmds.len() == ext_cmds.len()
            && self.ext_cmds.iter().zip(&ext_cmds).all(|(current, next)| {
                current.module_id == next.module_id
                    && current.name == next.name
                    && current.descriptions == next.descriptions
            });
        if !unchanged {
            self.ext_cmds = ext_cmds;
        }
    }

    /// Point the app at a fresh session id (`/clear` starts a new chat).
    pub fn set_session_id(&mut self, id: String) {
        self.session_id = id;
        self.ext_cmds.clear();
        self.has_turns = false;
        self.recent_sessions = session_picker::recent(&self.store, &self.cwd, &self.session_id);
    }

    /// The session `resume` can reopen, once it has a turn to come back to.
    pub fn resumable_session(&self) -> Option<&str> {
        self.has_turns.then_some(&self.session_id)
    }

    // ───────────────────────── terminal events ─────────────────────────

    /// Whether a turn or compaction is running, or a continuation or a
    /// message sent mid-turn is about to start one.
    pub fn is_busy(&self) -> bool {
        self.op.is_active() || self.continuation_pending.is_some() || !self.steering.is_empty()
    }

    /// What the terminal is told the session is doing (OSC 7501). A finished
    /// or failed operation shows as such until the user's next key.
    pub fn status(&self) -> Status {
        if self.is_busy() {
            return Status::Working;
        }
        match self.op {
            op::Operation::Idle(Some(op::Finish::Complete)) => Status::Done,
            op::Operation::Idle(Some(op::Finish::Error)) => Status::Error,
            _ => Status::Idle,
        }
    }

    /// Time tick from the event loop: advances the animation frame and, while
    /// an operation runs, the swimming fish.
    pub fn on_tick(&mut self) {
        self.anim_frame = self.anim_frame.wrapping_add(1);
        self.swim
            .tick(self.op.is_active(), fish::roam_bound(self.last_width));
        if let Some(modal) = &mut self.modal {
            if modal.usage_due(Instant::now()) {
                self.request = Some(Request::Usage);
            }
        }
    }

    /// The workspace this session runs in — what the selector lists.
    pub fn cwd(&self) -> &std::path::Path {
        &self.cwd
    }

    /// Show a resumed session: drop the current view and replay the
    /// transcript the core just reopened, so the conversation on screen is
    /// everything that was said in it.
    ///
    /// The view resets to the banner: at launch nothing has been printed
    /// yet, and a mid-session resume wipes the terminal first, so there is
    /// never an older banner left above this one.
    ///
    /// Called by `tui::run` right after the respawn, since only it knows the
    /// respawn succeeded.
    pub fn show_resumed_session(&mut self, session_id: String) {
        self.set_session_id(session_id);
        // Only a session with a turn is listed, or accepted by `resume`.
        self.has_turns = true;
        self.reset_transcript();
        let replayed = self.replay_session();
        // Says which session, and nothing more. The conversation is on the
        // screen above; narrating that it is back reads as an apology for
        // having worked.
        let label = self.session_label();
        self.commit(Block::Raw(if replayed == 0 {
            // The one case worth a second clause: an empty screen otherwise
            // looks like the replay failed.
            format!("· Resumed {label} — no messages yet")
        } else {
            format!("· Resumed {label}")
        }));
    }

    /// Carry on in `session_id`, a fork of the conversation on screen, which
    /// stays as it is: the fork holds the same messages.
    ///
    /// Called by `tui::run` right after the respawn, like
    /// [`Self::show_resumed_session`].
    pub fn show_forked_session(&mut self, session_id: String) {
        let source = self.session_label();
        self.set_session_id(session_id);
        self.has_turns = true;
        self.note(format!(
            "· Forked from {source} — /resume reopens the original"
        ));
    }

    /// What a note calls the current session: its name, else its short id.
    fn session_label(&self) -> String {
        match crate::sessions::read_name(&self.store, &self.session_id) {
            Some(name) => format!("{name:?}"),
            None => transcript::short_id(&self.session_id),
        }
    }

    /// Lines to print on the plain terminal after the TUI exits (see
    /// `/logout`); clears them. An installed update says it runs from
    /// the next launch — the status line that said so is gone.
    pub fn take_exit_notes(&mut self) -> Vec<String> {
        let mut notes = std::mem::take(&mut self.exit_notes);
        if notes.is_empty() {
            if let Some(id) = self.resumable_session() {
                let handle = resume_handle(&self.store, id);
                notes.push(format!(
                    "Resume this session with:\n  sakana resume {handle}"
                ));
            }
        }
        if let Some(crate::update::Status::Installed(version)) = &self.update {
            notes.push(format!(
                "Sakana Code {version} is installed and runs from the next launch"
            ));
        }
        notes
    }

    // ───────────────────────── render ─────────────────────────
}

/// The handle `sakana resume <handle>` takes on the command line: the name
/// chosen with `/rename` (quoted when whitespace or quotes would split it in
/// the shell), or the distinguishing half of the session id.
fn resume_handle(store: &SessionStore, id: &str) -> String {
    match crate::sessions::read_name(store, id) {
        Some(name)
            if name
                .chars()
                .any(|c| c.is_whitespace() || matches!(c, '"' | '\'')) =>
        {
            format!("{name:?}")
        }
        Some(name) => name,
        None => transcript::short_id(id),
    }
}

/// `dir (branch)` for a workspace — the label the banner, the status line,
/// and the session selector's title row all show.
pub fn workspace_label(cwd: &std::path::Path) -> String {
    cwd_label(cwd)
}

/// A notice when an environment key shadows the stored key: `HttpClient::from_env`
/// prefers `SAKANA_API_KEY` over the stored key, so login and logout do not change
/// what sessions actually use until it is unset.
pub fn env_key_note() -> Option<String> {
    providers::active().api_key_from_env().map(|_| {
        "Note: the environment variable for the API key is set and takes precedence over the stored key".to_string()
    })
}

#[cfg(test)]
pub(crate) mod test_support {
    //! Shared helpers for the app modules' tests.

    pub(crate) use super::Request;
    use super::*;
    use crossterm::event::{Event as CtEvent, KeyCode, KeyEvent, KeyModifiers};
    use sakanacode_core::agent::{AgentState, UiKind};
    use sakanacode_core::policy::Policy;
    use sakanacode_core::protocol::{Event, EventMsg};
    use sakanacode_core::session::client::Conversation;

    /// Serializes tests that point `SAKANA_HOME` elsewhere and restores it on
    /// drop: an unguarded `set_var` races every parallel test. Take it BEFORE
    /// the mutation.
    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    pub(crate) struct EnvGuard {
        home: Option<String>,
        _lock: std::sync::MutexGuard<'static, ()>,
    }

    pub(crate) fn env_guard() -> EnvGuard {
        // A poisoned lock only means an earlier test panicked mid-guard; its
        // Drop already restored the env, so the state is still consistent.
        let lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        EnvGuard {
            home: std::env::var("SAKANA_HOME").ok(),
            _lock: lock,
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            match &self.home {
                Some(home) => std::env::set_var("SAKANA_HOME", home),
                None => std::env::remove_var("SAKANA_HOME"),
            }
        }
    }

    /// An `App` over a throwaway in-process conversation. Its submission loop
    /// spawns onto the test runtime; the bogus base URL never fires because
    /// these tests only assert UI state (or drive events by hand).
    pub(crate) fn mk() -> App {
        // One scratch workspace per test process, so prompt history and
        // anything else the app writes under its cwd stays out of $TMPDIR.
        // A fixed leaf name: the banner shows it, and tests count characters
        // across whole rows.
        static SCRATCH: std::sync::LazyLock<tempfile::TempDir> =
            std::sync::LazyLock::new(|| tempfile::tempdir().unwrap());
        let ws = SCRATCH.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        mk_in(ws)
    }

    /// [`mk`] over a chosen workspace — what the `/resume` tests need, since
    /// the picker lists the transcripts under the app's own cwd.
    pub(crate) fn mk_in(cwd: PathBuf) -> App {
        let client =
            sakanacode_core::client::LlmClient::new_http("http://127.0.0.1:1", "test-key", "fugu");
        let agent_state = AgentState::default_with_client(client)
            .with_ui_kind(&UiKind::Cli)
            .with_cwd(&cwd)
            .with_policy(Policy::full_access());
        let convo = Conversation::spawn_unchecked(agent_state);
        App::new(
            convo.submitter(),
            cwd,
            PermissionMode::WorkspaceWrite,
            "test-session-id".to_string(),
            true,
            ClientSettings {
                model: "fugu".to_string(),
                model_named: false,
                effort: None,
                web_search: true,
            },
            Arc::new(SessionStore::in_memory()),
        )
    }

    pub(crate) fn ev(id: &str, msg: EventMsg) -> Event {
        Event {
            id: id.to_string(),
            sender_id: "test-agent".to_owned(),
            msg,
        }
    }

    pub(crate) fn k(code: KeyCode) -> CtEvent {
        CtEvent::Key(KeyEvent::new(code, KeyModifiers::NONE))
    }
    pub(crate) fn kmod(code: KeyCode, m: KeyModifiers) -> CtEvent {
        CtEvent::Key(KeyEvent::new(code, m))
    }
    pub(crate) fn ctrl(c: char) -> CtEvent {
        kmod(KeyCode::Char(c), KeyModifiers::CONTROL)
    }
    pub(crate) fn typ(app: &mut App, s: &str) {
        for c in s.chars() {
            app.on_term_event(k(KeyCode::Char(c)));
        }
    }
    /// The in-flight submission id — tests outside the `app` module need it
    /// to address terminal events at the real turn.
    pub(crate) fn turn_id(app: &App) -> Option<String> {
        match &app.op {
            op::Operation::Idle(_) => None,
            op::Operation::Turn(t) => Some(t.id.clone()),
            op::Operation::Compact(c) => Some(c.id.clone()),
        }
    }
}
