//! The session run loop: the terminal, the conversation, and the [`App`]
//! between them. Owns what the app cannot do itself — respawning the
//! session, and the flows that take the whole screen (sign-in, the session
//! selector, the external editor).

use std::io::IsTerminal;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use crossterm::event::Event as CtEvent;
use jiff::tz::TimeZone;
use sakanacode_core::client::LlmClient;
use sakanacode_core::providers::Quota;
use sakanacode_core::session::client::Conversation;
use sakanacode_core::session::store::SessionStore;
use sakanacode_core::session::OpenSessionError;
use tokio::sync::{mpsc, oneshot};

use super::app::{App, Block, Request};
use super::notice::Notice;
use super::onboarding;
use super::program_resume;
use super::progress;
use super::render::{draw_exit_frame, draw_frame, Screen};
use super::session_picker;
use super::status::{self, Status};
use super::terminal::{AltScreen, RawGuard, TerminalGuard};
use super::theme;
use crate::cli::{self, PermissionMode};
use crate::spawn::{self, ClientSettings};

/// The session's moving parts, owned in one place so the lifecycle steps
/// below are METHODS instead of a 190-line loop juggling locals. The
/// respawn sequence in particular exists once ([`Runtime::respawn_with`])
/// instead of copied into the login and mode-change arms.
struct Runtime {
    app: App,
    /// The prompt to submit on the first pass of the loop (`-i`).
    first_prompt: Option<String>,
    convo: Conversation,
    screen: Screen,
    /// The alternate screen while the Ctrl+O view is open.
    alt: Option<AltScreen>,
    guard: RawGuard,
    input: super::input::InputHandle,
    term_rx: mpsc::UnboundedReceiver<CtEvent>,
    /// Model discovery's one answer; `None` once it has arrived or failed.
    models_rx: Option<oneshot::Receiver<Vec<String>>>,
    /// Background self-update reports (see [`crate::update::spawn_background`]);
    /// `None` once the update task has ended, or never started.
    update_rx: Option<mpsc::Receiver<crate::update::Status>>,
    /// The answer to a `/usage` in flight.
    quota_rx: Option<oneshot::Receiver<Quota>>,
    tick: tokio::time::Interval,
    /// Interactive drag-resize delivers a burst of Resize events, and every
    /// intermediate width would erase-and-repaint the tail. Hold repaints
    /// until the size has been stable for a beat, so one drag costs one
    /// repaint (Codex debounces its reflow the same way).
    resize_hold: Option<std::time::Instant>,
    cwd: PathBuf,
    /// `dir (branch)` for the selector's title row.
    workspace_label: String,
    allow_network: bool,
    engine: spawn::EngineChoice,
    /// The session index every (re)spawn registers in and the selector lists.
    store: Arc<SessionStore>,
    /// The session whose resume command the terminal holds (OSC 7577), and
    /// the mode that command restores.
    advertised: Option<(String, PermissionMode)>,
    /// A message each time the process continues after a stop; `None` once
    /// the channel has closed.
    continued_rx: Option<mpsc::Receiver<()>>,
}

/// What a pick from the selector means for the running session.
#[derive(Debug, PartialEq, Eq)]
enum Resumption {
    /// The pick IS the running session. Nothing to do, and everything to
    /// lose: replaying it would print every turn a second time, under the
    /// copy already in the terminal's scrollback.
    AlreadyHere,
    /// Reopen another session.
    Switch(String),
    /// Leave the running session alone.
    Stay,
    /// Close the app.
    Quit,
}

/// Read a pick against the session already running.
fn resumption(picked: session_picker::Picked, current: &str) -> Resumption {
    match picked {
        session_picker::Picked::Session(id) if id == current => Resumption::AlreadyHere,
        session_picker::Picked::Session(id) => Resumption::Switch(id),
        session_picker::Picked::Cancelled => Resumption::Stay,
        session_picker::Picked::Quit => Resumption::Quit,
    }
}

/// How one pass of the event loop left the session.
enum Flow {
    Continue,
    Quit,
}

impl Runtime {
    const RESIZE_HOLD: Duration = Duration::from_millis(120);

    /// One frame: the Ctrl+O view on the alternate screen while it is open,
    /// else the chat.
    ///
    /// The chat's committed rows are only printed by its own frames, so the
    /// rows a turn commits under the view wait in the transcript and print,
    /// in order, on the first frame after it closes.
    fn draw(&mut self) -> Result<()> {
        match (self.app.tool_view_open(), self.alt.is_some()) {
            (true, false) => {
                // The `/resume` move: the tail leaves with the screen and is
                // repainted from the same row when the chat comes back.
                self.screen.erase_tail(&mut std::io::stdout().lock())?;
                self.alt = Some(AltScreen::enter()?);
            }
            (false, true) => self.close_alt(),
            _ => {}
        }
        match &mut self.alt {
            Some(alt) => {
                let app = &mut self.app;
                alt.draw(|frame| {
                    let area = frame.area();
                    app.render_tool_view(area, frame.buffer_mut());
                })
            }
            None => self.draw_if_ready(),
        }
    }

    /// Back to the main screen; the next chat frame repaints the tail that
    /// opening the view erased.
    fn close_alt(&mut self) {
        self.alt = None;
    }

    /// One chat frame, unless a resize debounce is holding repaints.
    fn draw_if_ready(&mut self) -> Result<()> {
        match self.resize_hold {
            Some(until) if std::time::Instant::now() < until => Ok(()),
            _ => {
                self.resize_hold = None;
                draw_frame(
                    &mut self.app,
                    &mut self.screen,
                    &mut std::io::stdout().lock(),
                )
            }
        }
    }

    /// Wait for the next event and fold it; then drain whatever the core has
    /// already queued, so a token burst costs ONE repaint instead of one per
    /// token (the flood shows as tearing mid-stream).
    async fn pump(&mut self) -> Flow {
        // Middleware publishes commands asynchronously after the session
        // starts. Refresh before handling input so a completed list is
        // available to both the palette and command dispatch.
        self.app.set_ext_cmds(self.convo.ext_cmds());
        // Taken, so nothing later in the loop can send it again. The pass ends
        // here: the next event could replace the request a `/login` made.
        if let Some(prompt) = self.first_prompt.take() {
            self.app.set_composer(prompt.trim().to_owned());
            self.app.submit();
            return Flow::Continue;
        }
        tokio::select! {
            maybe_term = self.term_rx.recv() => match maybe_term {
                Some(ev) => {
                    if let CtEvent::Resize(_, rows) = ev {
                        self.screen.resized(rows);
                        self.resize_hold =
                            Some(std::time::Instant::now() + Self::RESIZE_HOLD);
                    }
                    self.app.on_term_event(ev);
                }
                None => return Flow::Quit, // input thread ended
            },
            maybe_core = self.convo.next_event() => match maybe_core {
                Some(ev) => self.app.on_core_event(ev),
                None => return Flow::Quit, // session gone
            },
            models = async { self.models_rx.as_mut().expect("guarded").await },
                if self.models_rx.is_some() =>
            {
                self.models_rx = None;
                if let Ok(models) = models {
                    let saved = crate::prefs::load().model;
                    self.app.set_known_models(models, saved.as_deref());
                }
            },
            maybe_update = async { self.update_rx.as_mut().expect("guarded").recv().await },
                if self.update_rx.is_some() => match maybe_update {
                Some(status) => self.app.set_update(status),
                None => self.update_rx = None,
            },
            quota = async { self.quota_rx.as_mut().expect("guarded").await },
                if self.quota_rx.is_some() =>
            {
                self.quota_rx = None;
                // The task always answers; a dropped sender is a panic there.
                if let Ok(quota) = quota {
                    self.app.show_usage(quota);
                }
            },
            continued = async { self.continued_rx.as_mut().expect("guarded").recv().await },
                if self.continued_rx.is_some() => match continued {
                // Whatever the terminal holds now, it may not be ours.
                Some(()) => {
                    self.advertised = None;
                    self.screen.forget_above();
                }
                None => self.continued_rx = None,
            },
            _ = self.tick.tick() => self.app.on_tick(),
        }
        self.drain_core_events().await
    }

    /// Each `next_event()` poll acts as a try-recv — the ready() arm wins as
    /// soon as the queue is empty, and the batch is folded into one repaint
    /// at the loop top.
    async fn drain_core_events(&mut self) -> Flow {
        for _ in 0..64 {
            tokio::select! {
                biased;
                maybe_core = self.convo.next_event() => match maybe_core {
                    Some(ev) => self.app.on_core_event(ev),
                    None => return Flow::Quit,
                },
                _ = std::future::ready(()) => break,
            }
        }
        Flow::Continue
    }

    /// Do what the app asked for; each of these needs the terminal or the
    /// conversation, which this loop owns.
    async fn handle(&mut self, request: Request) -> Result<()> {
        match request {
            // A permission-mode change or a `/model` pick: rebuild the
            // conversation, keeping the session id so the transcript context
            // carries over.
            Request::Restart => {
                self.respawn_with(self.client()?).await;
            }
            Request::Login => self.login().await?,
            Request::Clear => self.clear()?,
            Request::Resume => self.resume().await?,
            Request::Fork => self.fork().await?,
            Request::Edit(seed) => self.edit(&seed)?,
            // A second `/usage` while one is in flight is answered by the first.
            Request::Usage => {
                if self.quota_rx.is_none() {
                    self.quota_rx = Some(super::spawn_quota_query());
                }
            }
        }
        Ok(())
    }

    /// `/login` takes the whole screen for the first-run sign-in picker
    /// (browser or paste), the way `/resume` does for the selector.
    async fn login(&mut self) -> Result<()> {
        self.screen.erase_tail(&mut std::io::stdout().lock())?;
        let stored = {
            // The alt-screen guard restores raw mode on drop, so the inline
            // surface has to re-enter it below.
            let mut guard = TerminalGuard::new()?;
            status::set(Status::SignIn);
            onboarding::run(
                &mut guard,
                &mut self.term_rx,
                session_picker::Context::InSession,
            )
            .await
        };
        self.guard.resume()?;
        self.screen.reset();
        // Cancelled: the stored key and the session stay as they were.
        let Some(signed_in) = stored? else {
            return Ok(());
        };
        match self.client() {
            Ok(client) => {
                self.respawn_with(client).await;
                self.app.note(format!(
                    "· Signed in — key saved to {}; the session reconnected",
                    signed_in.store
                ));
                if let Some(credit) = &signed_in.promotion_credit {
                    self.app
                        .note(format!("· {}", credit.grant_message(&TimeZone::system())));
                }
                if let Some(note) = super::app::env_key_note() {
                    self.app.note(format!("· {note}"));
                }
            }
            // Key stored but unusable (should not happen): keep the old
            // session rather than dying inside the TUI.
            Err(e) => self.app.note(format!(
                "· Sign-in saved a key, but it can't be used: {e:#}"
            )),
        }
        Ok(())
    }

    /// `/clear`, Codex semantics: hard-wipe the terminal — visible screen AND
    /// scrollback — and start a NEW chat under a fresh session id. The app
    /// already reset its transcript to the banner; the wipe homes the cursor
    /// and forgets the painted state, so the next draw flushes that banner as
    /// the fresh header from the top row.
    fn clear(&mut self) -> Result<()> {
        self.screen.hard_clear(&mut std::io::stdout().lock())?;
        self.convo = self.spawn(self.client()?);
        self.app.set_session_id(self.convo.session_id().to_string());
        self.app.rebind(self.convo.submitter());
        Ok(())
    }

    /// `/edit` and Ctrl-G: suspend the TUI, open `$VISUAL` or `$EDITOR` on a
    /// temporary file, and write the saved text back into the composer.
    ///
    /// Nothing is sent here: the composer is the user's prompt, and Enter is
    /// what sends it.
    fn edit(&mut self, seed: &str) -> Result<()> {
        self.screen.erase_tail(&mut std::io::stdout().lock())?;
        self.input.pause();
        super::terminal::restore();
        let outcome = super::editor::open_editor(seed);
        let resume_res = self.guard.resume();
        // Drain any key release that arrived before the input thread parked.
        while self.term_rx.try_recv().is_ok() {}
        self.input.resume();
        self.screen.reset();
        resume_res?;
        match outcome {
            super::editor::Outcome::Edited(text) => self.app.set_composer(text),
            super::editor::Outcome::Aborted(note) => self.app.note(note),
        }
        Ok(())
    }

    /// `/resume`: hand the whole screen to the session selector, then reopen
    /// whatever it returns.
    ///
    /// The selector is full-screen (choosing a conversation is its own task,
    /// not a dropdown over the one you are reading), so the inline surface
    /// steps aside exactly as it does for `/login` — except this flow borrows
    /// an alternate screen, so the picker never lands in real scrollback.
    async fn resume(&mut self) -> Result<()> {
        let sessions = crate::sessions::list_sessions(&self.store, self.app.cwd());
        if sessions.is_empty() {
            self.app
                .note("· No past sessions in this workspace yet".to_string());
            return Ok(());
        }
        // Wipe the tail before the alt screen takes over: left in place, the
        // composer and status line would stay behind as dead scrollback
        // under a UI that has moved on.
        self.screen.erase_tail(&mut std::io::stdout().lock())?;
        let picked = {
            // The alt-screen guard restores raw mode on drop, so the inline
            // surface has to re-enter it below.
            let mut guard = TerminalGuard::new()?;
            session_picker::run(
                &mut guard,
                &mut self.term_rx,
                sessions,
                Some(self.convo.session_id().to_string()),
                session_picker::Context::InSession,
                &self.workspace_label,
            )
            .await
        };
        self.guard.resume()?;
        self.screen.reset();
        match resumption(picked?, self.convo.session_id()) {
            Resumption::AlreadyHere => {
                self.app.note("· Already on this session".to_string());
            }
            // Switching conversations REPLACES what is on screen, so wipe the
            // terminal the way `/clear` does and let the replay flush from a
            // clean top row. Without the wipe the two conversations run
            // together in the scrollback with only a note between them.
            // Opened before the current one closes, so a session held by
            // another process leaves this one untouched.
            Resumption::Switch(id) => match self.respawn(self.client()?, id.clone()) {
                Ok(convo) => {
                    self.screen.hard_clear(&mut std::io::stdout().lock())?;
                    std::mem::replace(&mut self.convo, convo).shutdown().await;
                    self.app.rebind(self.convo.submitter());
                    self.app.show_resumed_session(id);
                }
                Err(in_use) => self.app.note(format!("· {in_use}")),
            },
            Resumption::Stay => {}
            Resumption::Quit => self.app.should_quit = true,
        }
        Ok(())
    }

    /// `/fork`: copy the conversation into a new session and carry on there.
    /// The screen already shows that conversation, so nothing is repainted.
    async fn fork(&mut self) -> Result<()> {
        let client = self.client()?;
        let forked = crate::sessions::fork_session(&self.store, &self.cwd, self.convo.session_id())
            .and_then(|id| Ok(self.respawn(client, id)?));
        match forked {
            Ok(convo) => {
                std::mem::replace(&mut self.convo, convo).shutdown().await;
                self.app.rebind(self.convo.submitter());
                self.app
                    .show_forked_session(self.convo.session_id().to_string());
            }
            Err(e) => self
                .app
                .note(format!("· Could not fork the session: {e:#}")),
        }
        Ok(())
    }

    /// The client for the next conversation, from the app's current settings.
    fn client(&self) -> Result<LlmClient> {
        super::client(&self.app.client_settings())
    }

    /// A fresh conversation under the app's current mode.
    fn spawn(&self, client: LlmClient) -> Conversation {
        spawn::spawn(
            client,
            &self.cwd,
            self.app.mode(),
            self.allow_network,
            self.engine.builder.clone(),
            Arc::clone(&self.store),
        )
    }

    /// Reopen `session_id` under the app's current mode.
    fn respawn(
        &self,
        client: LlmClient,
        session_id: String,
    ) -> Result<Conversation, OpenSessionError> {
        spawn::respawn(
            client,
            &self.cwd,
            self.app.mode(),
            self.allow_network,
            self.engine.builder.clone(),
            session_id,
            Arc::clone(&self.store),
        )
    }

    /// Rebuild the conversation (same session id, current mode) and rebind
    /// the submitter — the ONE respawn sequence, shared by login and
    /// mode-change. The old conversation holds the session until it has shut
    /// down, so that comes first.
    async fn respawn_with(&mut self, client: LlmClient) {
        self.convo.shutdown().await;
        match self.respawn(client.clone(), self.convo.session_id().to_string()) {
            Ok(convo) => self.convo = convo,
            // Another process took the session in between: carry on in a new one.
            Err(in_use) => {
                self.app
                    .note(format!("· {in_use}; continuing in a new session"));
                self.convo = self.spawn(client);
                self.app.set_session_id(self.convo.session_id().to_string());
            }
        }
        self.app.rebind(self.convo.submitter());
    }

    /// Keep the terminal's resume command on the running session and its
    /// mode: advertised once the session has a turn to come back to,
    /// withdrawn when a new session has none yet.
    fn advertise_resume(&mut self) {
        let mode = self.app.mode();
        let wanted = self.app.resumable_session().map(|id| (id, mode));
        let held = self.advertised.as_ref();
        if wanted == held.map(|(id, mode)| (id.as_str(), *mode)) {
            return;
        }
        match wanted.and_then(|(id, mode)| self.resume_command(id, mode)) {
            Some(argv) => program_resume::advertise(&argv),
            None => program_resume::withdraw(),
        }
        self.advertised = wanted.map(|(id, mode)| (id.to_owned(), mode));
    }

    /// The command that reopens `session_id` here under `mode`. Paths are
    /// absolute: the terminal runs it from wherever it restarts, with
    /// whatever `PATH` it has then.
    fn resume_command(&self, session_id: &str, mode: PermissionMode) -> Option<Vec<String>> {
        let program = std::path::absolute(crate::update::relaunch_program()?).ok()?;
        let cwd = std::path::absolute(&self.cwd).ok()?;
        let engine = match self.engine.label.as_str() {
            "builtin" => None,
            manifest => Some(std::path::absolute(manifest).ok()?),
        };
        let args = cli::resume_args(
            session_id,
            &cwd,
            engine.as_deref(),
            mode,
            self.allow_network,
            self.app.client_settings().web_search,
        );
        let mut argv = vec![program.to_str()?.to_owned()];
        argv.extend(args?);
        Some(argv)
    }

    /// The event loop, until a quit or an error.
    async fn event_loop(&mut self) -> Result<()> {
        loop {
            if self.app.should_quit {
                return Ok(());
            }
            self.draw()?;
            progress::set(self.app.is_busy());
            status::set(self.app.status());
            self.advertise_resume();
            if matches!(self.pump().await, Flow::Quit) {
                return Ok(());
            }
            if let Some(request) = self.app.take_request() {
                self.handle(request).await?;
            }
        }
    }

    /// The exit frame (the loop's draw sits at its TOP, so blocks committed
    /// on the quitting event flush here), then the terminal restore.
    /// Best-effort: a dying stdout must not skip the restore. Returns the
    /// app for the exit notes.
    fn shutdown(mut self) -> App {
        if self.alt.is_some() {
            self.close_alt();
        }
        let _ = draw_exit_frame(
            &mut self.app,
            &mut self.screen,
            &mut std::io::stdout().lock(),
        );
        drop(self.convo);
        drop(self.guard);
        self.app
    }
}

/// The session event loop.
///
/// The chat itself never touches the alternate screen — onboarding still
/// borrows one (a short, genuinely full-screen flow) and drops it before
/// this loop starts, and the Ctrl+O view borrows one the loop keeps running
/// under. Every flow that takes the screen erases the tail first.
pub(super) async fn run(
    cwd: PathBuf,
    mode: PermissionMode,
    allow_network: bool,
    settings: ClientSettings,
    engine: Option<String>,
    resume: super::Resume,
    store: Arc<SessionStore>,
) -> Result<()> {
    // The UI can start with either one redirected, and would then run a turn
    // that nobody can see or stop.
    if matches!(resume, super::Resume::Prompt(_))
        && !(std::io::stdin().is_terminal() && std::io::stdout().is_terminal())
    {
        anyhow::bail!("`-i` needs a terminal for input and output; use `-p` to pipe or redirect");
    }
    // First, so the least type-ahead is lost to the terminal query.
    theme::init();
    let ready_client = super::client(&settings).ok();
    // Before raw mode, like onboarding: a broken engine is an error in the
    // user's shell, and the wasm compile cost is paid here rather than
    // behind a repainting tail.
    let engine = spawn::resolve_engine(engine.as_deref(), &cwd)?;
    let middleware_notes = super::middleware_notes(&cwd);
    let workspace_label = super::app::workspace_label(&cwd);

    let (term_tx, mut term_rx) = mpsc::unbounded_channel::<CtEvent>();
    let mut input: Option<super::input::InputHandle> = None;

    // No key: onboarding runs on the alt screen, and the guard is dropped
    // before the inline surface starts, so the sign-in never lands in the
    // shell's scrollback.
    let (client, onboarded) = match ready_client {
        Some(client) => (client, None),
        None => {
            let mut guard = TerminalGuard::new()?;
            input = Some(super::input::spawn_thread(term_tx.clone()));
            status::set(Status::SignIn);
            match onboarding::run(&mut guard, &mut term_rx, session_picker::Context::Launch).await?
            {
                Some(signed_in) => (super::client(&settings)?, Some(signed_in)),
                None => return Ok(()),
            }
        }
    };

    // `resume` with no id: the selector runs BEFORE anything is spawned, on
    // its own screen, so the first thing the user sees is the list — not a
    // chat UI with a list stuck inside it.
    let resume = match resume {
        super::Resume::Pick => {
            let sessions = crate::sessions::list_sessions(&store, &cwd);
            if sessions.is_empty() {
                eprintln!(
                    "sakana: no past sessions in {} — starting a new one",
                    cwd.display()
                );
                super::Resume::Fresh
            } else {
                let mut picker_guard = TerminalGuard::new()?;
                input.get_or_insert_with(|| super::input::spawn_thread(term_tx.clone()));
                let picked = session_picker::run(
                    &mut picker_guard,
                    &mut term_rx,
                    sessions,
                    None,
                    session_picker::Context::Launch,
                    &workspace_label,
                )
                .await;
                drop(picker_guard);
                match picked? {
                    session_picker::Picked::Session(id) => super::Resume::Session(id),
                    session_picker::Picked::Cancelled => super::Resume::Fresh,
                    session_picker::Picked::Quit => return Ok(()),
                }
            }
        }
        other => other,
    };

    // Past the engine check and sign-in, so a launch that ends there leaves
    // no copy behind to be the next `resume --last`.
    let resume = match resume {
        super::Resume::Fork(source) => {
            super::Resume::Session(crate::sessions::fork_session(&store, &cwd, &source)?)
        }
        other => other,
    };

    // Spawn before raw mode: a trust question is ordinary terminal input, and
    // the input reader started by onboarding or the picker must not take it.
    if let Some(input) = &input {
        input.pause();
    }
    // A named resume binds its session at spawn, exactly like the respawn
    // `/resume` performs later; everything else starts fresh.
    let convo = match &resume {
        super::Resume::Session(id) => spawn::respawn_with_trust(
            client,
            &cwd,
            mode,
            allow_network,
            engine.builder.clone(),
            id,
            Arc::clone(&store),
        ),
        _ => spawn::spawn_with_trust(
            client,
            &cwd,
            mode,
            allow_network,
            engine.builder.clone(),
            Arc::clone(&store),
        ),
    };
    if let Some(input) = &input {
        input.resume();
    }
    let convo = convo?;
    let session_id = convo.session_id().to_string();

    // Raw mode WITHOUT the alternate screen; restored on drop and panic.
    let guard = RawGuard::new()?;
    // With the input thread parked, or it would take the terminal's reply.
    if let Some(input) = &input {
        input.pause();
    }
    let mut screen = Screen::new();
    // On macOS crossterm cannot read keys unless stdin is the terminal, and
    // would wait for the reply forever.
    if std::io::stdin().is_terminal() {
        if let Ok((_, row)) = crossterm::cursor::position() {
            screen.start_at(row);
        }
    }
    if let Some(input) = &input {
        input.resume();
    }
    let input = input.unwrap_or_else(|| super::input::spawn_thread(term_tx.clone()));

    let mut app = App::new(
        convo.submitter(),
        cwd.clone(),
        mode,
        session_id.clone(),
        allow_network,
        settings,
        Arc::clone(&store),
    );
    // Before the notes below: the replay resets the transcript, so anything
    // committed first would be wiped.
    if matches!(resume, super::Resume::Session(_)) {
        app.show_resumed_session(session_id);
    }
    // Once, under the banner, and for workspace-write whatever the mode:
    // Shift+Tab reaches it from any other, and the notice is not said again.
    let policy = spawn::policy_for(PermissionMode::WorkspaceWrite, &cwd, allow_network);
    if let Some(warning) = sakanacode_core::sandbox::warning(&policy) {
        app.commit(Block::Notice(Notice::sandbox(warning)));
    }
    if let Some(signed_in) = onboarded {
        app.note(format!("· Signed in — key saved to {}", signed_in.store));
        if let Some(credit) = &signed_in.promotion_credit {
            app.note(format!("· {}", credit.grant_message(&TimeZone::system())));
        }
    }
    if engine.label != "builtin" {
        app.note(format!("· Engine: {}", engine.label));
    }
    for note in &middleware_notes {
        app.note(note.clone());
    }
    let first_prompt = match resume {
        super::Resume::Prompt(prompt) => Some(prompt),
        _ => None,
    };

    let mut rt = Runtime {
        app,
        first_prompt,
        convo,
        screen,
        alt: None,
        guard,
        input,
        term_rx,
        models_rx: Some(super::spawn_model_discovery()),
        update_rx: Some(crate::update::spawn_background()),
        quota_rx: None,
        tick: tokio::time::interval(Duration::from_millis(90)),
        resize_hold: None,
        advertised: None,
        continued_rx: Some(program_resume::continued()),
        cwd,
        workspace_label,
        allow_network,
        engine,
        store,
    };

    let outcome = rt.event_loop().await;

    // A quit the user asked for retires the command. A lost terminal or a
    // signal is what it is kept for.
    if rt.app.should_quit && rt.advertised.is_some() {
        program_resume::withdraw();
    }
    // After an error too, so it prints under the transcript instead of over
    // a composer left on screen.
    let mut app = rt.shutdown();
    for note in app.take_exit_notes() {
        eprintln!("{note}");
    }
    outcome
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Re-picking the session already running is a no-op, not a replay.
    ///
    /// The current session is normally the most recently updated, so it is
    /// the picker's default selection — Enter on it used to print the whole
    /// conversation a second time, under the copy already in the terminal's
    /// scrollback, which no erase can take back.
    #[test]
    fn re_picking_the_running_session_changes_nothing() {
        use session_picker::Picked;
        assert_eq!(
            resumption(Picked::Session("live".into()), "live"),
            Resumption::AlreadyHere
        );
        assert_eq!(
            resumption(Picked::Session("other".into()), "live"),
            Resumption::Switch("other".into())
        );
        assert_eq!(resumption(Picked::Cancelled, "live"), Resumption::Stay);
        assert_eq!(resumption(Picked::Quit, "live"), Resumption::Quit);
    }
}
