//! Terminal input: the keymap, the submit path, and the palette selection.
//!
//! Key events route here from the hub; editing operations delegate to the
//! [`Composer`](super::composer::Composer), and slash lines run through the
//! `slash` module.

use crossterm::event::{Event as CtEvent, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use sakanacode_core::session::client::UserInputOptions;
use sakanacode_core::transcript::new_session_id;

use super::composer::Edit;
use super::modal::Panel;
use super::op::{Operation, TurnState};
use super::slash;
use super::{App, Block};

impl Edit {
    /// The editing keymap: every chord that edits the composer, and nothing
    /// else. Aliases exist because terminals disagree about what they send —
    /// Option+Left arrives as Alt+Left, Ctrl+Left or `ESC b` (Alt+B), and a
    /// modified Enter only where the kitty keyboard protocol is on, which is
    /// why Ctrl+J is a newline too.
    pub(super) fn from_key(key: &KeyEvent) -> Option<Edit> {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        // Windows reports AltGr, which types text, as Ctrl+Alt.
        let altgr = cfg!(windows) && ctrl && alt;
        Some(match key.code {
            KeyCode::Enter if shift || alt || ctrl => Edit::Insert('\n'),
            KeyCode::Char('j') if ctrl && !alt => Edit::Insert('\n'),

            KeyCode::Left if alt || ctrl => Edit::WordLeft,
            KeyCode::Right if alt || ctrl => Edit::WordRight,
            KeyCode::Char('b') if alt && !ctrl => Edit::WordLeft,
            KeyCode::Char('f') if alt && !ctrl => Edit::WordRight,
            KeyCode::Left => Edit::Left,
            KeyCode::Right => Edit::Right,
            KeyCode::Home => Edit::Home,
            KeyCode::End => Edit::End,
            KeyCode::Char('a') if ctrl && !alt => Edit::Home,
            KeyCode::Char('e') if ctrl && !alt => Edit::End,

            KeyCode::Backspace if alt || ctrl => Edit::DeleteWordBack,
            KeyCode::Char('w') if ctrl && !alt => Edit::DeleteWordBack,
            KeyCode::Char('h') if ctrl && alt && !altgr => Edit::DeleteWordBack,
            KeyCode::Backspace => Edit::Backspace,
            KeyCode::Delete => Edit::DeleteForward,
            KeyCode::Char('u') if ctrl && !alt => Edit::KillToLineStart,
            KeyCode::Char('k') if ctrl && !alt => Edit::KillToLineEnd,
            // Raw mode delivers Ctrl+Z as a key, not a suspend signal, so the
            // chord everyone reaches for is free to mean what they expect.
            KeyCode::Char('z') if ctrl && !alt => Edit::Undo,

            KeyCode::Char(c) if altgr || !(ctrl || alt) => Edit::Insert(c),
            _ => return None,
        })
    }
}

/// Ctrl+I, Ctrl+M and Ctrl+[ as the Tab, Enter and Esc they have always
/// been. With the kitty keyboard protocol on, the terminal reports them as
/// their own keys.
fn control_key(key: KeyEvent) -> KeyEvent {
    if key.modifiers != KeyModifiers::CONTROL {
        return key;
    }
    let code = match key.code {
        KeyCode::Char('i') => KeyCode::Tab,
        KeyCode::Char('m') => KeyCode::Enter,
        KeyCode::Char('[') => KeyCode::Esc,
        _ => return key,
    };
    KeyEvent::new(code, KeyModifiers::NONE)
}

impl App {
    pub fn on_term_event(&mut self, ev: CtEvent) {
        match ev {
            // Only act on key PRESS: Kitty-protocol terminals also deliver
            // Release/Repeat, which would double-fire every keystroke.
            CtEvent::Key(k) if k.kind == KeyEventKind::Press => self.on_key(control_key(k)),
            CtEvent::Key(_) => {}
            // The modal and the tool view own the input while open.
            CtEvent::Paste(_) if self.modal.is_some() || self.tool_view.is_some() => {}
            CtEvent::Paste(s) if self.history_search.is_some() => self.on_history_search_paste(&s),
            CtEvent::Paste(s) => {
                // An edit like any other: it ends the history walk.
                self.history.end_walk();
                self.clear_armed = false;
                self.transient_note = None;
                // Terminals send a pasted line break as `\r` (or `\r\n`);
                // the composer's line break is `\n`.
                self.composer
                    .paste(&s.replace("\r\n", "\n").replace('\r', "\n"));
                self.palette_selected = 0;
            }
            CtEvent::Resize(_, _) => {} // re-render falls out of the next draw
            _ => {}
        }
    }

    fn on_key(&mut self, key: KeyEvent) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);

        // A key means the user has seen how the last operation ended.
        if let Operation::Idle(outcome) = &mut self.op {
            *outcome = None;
        }

        // Only the Esc that confirms a clear reads this; every key disarms.
        let clear_armed = std::mem::take(&mut self.clear_armed);
        self.transient_note = None;

        // The Ctrl+O view owns the keyboard, history walk included.
        if self.tool_view.is_some() {
            self.on_tool_view_key(key);
            return;
        }

        // Anything that is not a walk step ends the history walk — before the
        // early returns below, so Ctrl+C and the picker end it too.
        if !matches!(key.code, KeyCode::Up | KeyCode::Down) {
            self.history.end_walk();
        }

        // While the modal is open it owns the keyboard.
        if self.modal.is_some() {
            self.on_modal_key(key.code, ctrl);
            self.exit_armed = false;
            return;
        }

        // So does the Ctrl+R search.
        if self.history_search.is_some() {
            self.on_history_search_key(&key);
            return;
        }

        // Editing chords first; what is left below is the app's own keys.
        if let Some(edit) = Edit::from_key(&key) {
            self.edit(edit);
            self.exit_armed = false;
            return;
        }

        match key.code {
            KeyCode::Char('c') if ctrl => {
                self.on_ctrl_c();
                return; // keep the armed state this key set
            }
            KeyCode::Char('d') if ctrl => {
                if self.is_busy() {
                    self.submitter.interrupt();
                } else if self.composer.is_empty() {
                    self.should_quit = true;
                }
            }
            // The external editor on the current draft — the same
            // suspend-and-edit flow as `/edit`, seeded with what is in the
            // composer.
            KeyCode::Char('g') if ctrl => self.request_edit(),
            // Not Ctrl+Alt: Windows reports AltGr, which types text, that way.
            KeyCode::Char('o') if ctrl && !key.modifiers.contains(KeyModifiers::ALT) => {
                self.open_tool_view()
            }
            KeyCode::Char('r') if ctrl && !key.modifiers.contains(KeyModifiers::ALT) => {
                self.open_history_search()
            }
            // While the slash palette is open, the arrow keys and Tab/Enter drive
            // the selection instead of the composer or a turn — unless a
            // history walk recalled the slash line, in which case the arrows
            // keep walking rather than trapping it in the palette.
            KeyCode::Up if self.palette_is_open() && !self.history.walking() => {
                self.palette_move(-1)
            }
            KeyCode::Down if self.palette_is_open() && !self.history.walking() => {
                self.palette_move(1)
            }
            // Up/Down move within a multi-line draft first; only at the buffer's
            // top or bottom edge do they reach the prompt history, so a
            // Shift+Enter draft stays navigable.
            KeyCode::Up => {
                if !self.composer.move_up(&self.composer_rows(self.last_width)) {
                    self.history_prev();
                }
            }
            KeyCode::Down => {
                if !self
                    .composer
                    .move_down(&self.composer_rows(self.last_width))
                {
                    self.history_next();
                }
            }
            KeyCode::Tab if self.palette_is_open() => self.palette_complete(),
            // Shift+Tab cycles the permission mode. crossterm reports it as
            // BackTab (some terminals send Tab with SHIFT).
            KeyCode::BackTab => self.cycle_mode(),
            KeyCode::Tab if key.modifiers.contains(KeyModifiers::SHIFT) => self.cycle_mode(),
            KeyCode::Esc => {
                // A pending continuation counts as work in flight: the press
                // must reach the core, which drops it and answers with
                // AutoContinuationDropped. Clearing the flag here instead
                // would silently let the autonomous turn start.
                if self.is_busy() {
                    // Interrupt; the core answers with a terminal event. A
                    // cancelled compaction ends with TurnComplete instead of
                    // TurnAborted, so remember the intent for the outcome
                    // note.
                    if let Operation::Compact(c) = &mut self.op {
                        c.interrupted = true;
                    }
                    self.submitter.interrupt();
                } else if clear_armed {
                    self.composer.reset();
                } else {
                    // Esc is easy to hit by accident (it also cancels an IME
                    // conversion), so a draft takes two presses to clear.
                    self.clear_armed = !self.composer.is_empty();
                }
            }
            // Plain Enter (a modified one is a newline edit): run the palette
            // selection, continue the line after a trailing backslash, or
            // submit.
            KeyCode::Enter if self.palette_is_open() => {
                self.palette_complete();
                self.submit();
            }
            KeyCode::Enter => {
                if self.composer.text.ends_with('\\')
                    && self.composer.cursor == self.composer.text.len()
                {
                    self.edit(Edit::Backspace); // drop the trailing '\'
                    self.edit(Edit::Insert('\n'));
                } else {
                    self.submit();
                }
            }
            _ => {}
        }
        // Any key other than the arming Ctrl+C disarms the quit window.
        self.exit_armed = false;
    }

    /// Apply an edit to the composer. One that changes the text restarts the
    /// palette selection: the match set may have changed.
    fn edit(&mut self, edit: Edit) {
        self.composer.apply(edit);
        if !edit.is_motion() {
            self.palette_selected = 0;
        }
    }

    /// Ctrl+C: interrupt a running turn; else clear a non-empty composer; on an
    /// empty one, arm-then-quit (two presses), so a stray Ctrl+C never drops
    /// the session.
    fn on_ctrl_c(&mut self) {
        if self.is_busy() {
            self.submitter.interrupt();
            self.exit_armed = false;
            return;
        }
        if !self.composer.is_empty() {
            self.composer.reset();
            self.exit_armed = false;
            return;
        }
        if self.exit_armed {
            self.should_quit = true;
        } else {
            self.exit_armed = true;
        }
    }

    /// Send the composer's text: a prompt to the session, or a slash command.
    /// Blank text is not sent.
    pub fn submit(&mut self) {
        let text = self.composer.expanded().trim().to_string();
        if text.is_empty() {
            return;
        }
        // Built-ins run locally; middleware commands go to the session marked
        // as commands so middleware can handle them instead of treating them
        // as ordinary prompts.
        if let Some((name, args)) = slash::parse(&text) {
            if slash::extension_command(&name, &self.ext_cmds).is_some() {
                self.composer.clear_submitted();
                self.submit_prompt_with_options(text, true);
                return;
            }
            // Recorded like any other line: a shell's history keeps its
            // commands too, and `/model` is as worth recalling as a prompt.
            self.remember(&text);
            self.composer.clear_submitted();
            self.run_slash(&name, &args);
            return;
        }
        self.composer.clear_submitted();
        self.submit_prompt(text);
    }

    /// Record `text` in prompt history and submit it to the session.
    pub fn submit_prompt(&mut self, text: String) {
        self.submit_prompt_with_options(text, false);
    }

    /// Record and submit a prompt, optionally marking it as a middleware command.
    fn submit_prompt_with_options(&mut self, text: String, is_cmd: bool) {
        self.remember(&text);
        if self.is_busy() {
            // A running turn reads it before its next model call; otherwise
            // the core queues it behind the work already in line. Held until
            // the core says which, so it shows where the model reads it.
            // Unique across launches: the core keeps accepted ids through a
            // resume and silently drops a repeat.
            let client_message_id = format!("cli-{}", new_session_id());
            self.submitter.user_input_with_options(
                text.clone(),
                UserInputOptions {
                    attachments: Vec::new(),
                    client_message_id: client_message_id.clone(),
                    try_steering: true,
                    is_cmd,
                },
            );
            self.steering.push((client_message_id, text));
            return;
        }
        // The core does not echo user input back, so commit it immediately,
        // then submit and remember the id its events will carry.
        self.commit(Block::User(text.clone()));
        let sub_id = self.submitter.user_input_with_options(
            text,
            UserInputOptions {
                is_cmd,
                ..UserInputOptions::default()
            },
        );
        // Optimistic; TurnStarted confirms and refreshes the state.
        self.op = Operation::Turn(TurnState::new(sub_id));
    }

    /// Write the external editor's text back into the composer, ready to edit
    /// and send with Enter.
    pub fn set_composer(&mut self, text: String) {
        self.composer.set(text);
        self.palette_selected = 0;
    }

    /// Ctrl+G: `/edit` seeded with the draft, refused mid-turn the same way.
    fn request_edit(&mut self) {
        let draft = self.composer.expanded();
        self.run_slash("edit", &draft);
    }

    /// Keys while the modal is open: Esc/Ctrl+C closes it; a read-only
    /// panel scrolls with the arrows and Enter closes it too, while the
    /// `/model` picker browses with them and Enter advances (model → effort
    /// → apply). Everything else is swallowed so no keystroke leaks into the
    /// composer underneath.
    fn on_modal_key(&mut self, code: KeyCode, ctrl: bool) {
        let Some(modal) = self.modal.as_mut() else {
            return;
        };
        let mut close = false;
        let mut pick = None;
        match (&mut modal.panel, code) {
            (_, KeyCode::Esc) => close = true,
            (_, KeyCode::Char('c')) if ctrl => close = true,
            (Panel::Model(picker), KeyCode::Up) => picker.move_sel(-1),
            (Panel::Model(picker), KeyCode::Down) => picker.move_sel(1),
            (Panel::Model(picker), KeyCode::Enter) => pick = picker.advance(),
            (Panel::Model(_), _) => {}
            (_, KeyCode::Enter) => close = true,
            (_, KeyCode::Up) => modal.scroll(-1),
            (_, KeyCode::Down) => modal.scroll(1),
            (_, KeyCode::PageUp) => modal.scroll(-10),
            (_, KeyCode::PageDown) => modal.scroll(10),
            _ => {}
        }
        if close || pick.is_some() {
            self.modal = None;
        }
        if let Some((model, effort)) = pick {
            self.apply_model_pick(model, effort);
        }
    }

    /// Whether the slash palette is currently open for the composer buffer.
    fn palette_is_open(&self) -> bool {
        slash::is_open(&self.composer.text, &self.ext_cmds)
    }

    /// Move the palette selection by `delta`, wrapping within the matches.
    fn palette_move(&mut self, delta: isize) {
        let count = slash::match_count(&self.composer.text, &self.ext_cmds);
        if count == 0 {
            return;
        }
        let cur = self.palette_selected.min(count - 1) as isize;
        self.palette_selected = (cur + delta).rem_euclid(count as isize) as usize;
    }

    /// Replace the composer with the selected command name, ready to run or to
    /// take an argument.
    fn palette_complete(&mut self) {
        if let Some(name) =
            slash::selected_name(&self.composer.text, self.palette_selected, &self.ext_cmds)
        {
            self.composer.set(format!("/{name}"));
            self.palette_selected = 0;
        }
    }

    /// Record a submitted prompt for `Up`, here and in the next session. A
    /// read-only workspace still gets a working session; it is told once.
    fn remember(&mut self, text: &str) {
        if let Some(e) = self.history.remember(text) {
            self.commit(Block::Raw(format!("· Prompt history not saved: {e}")));
        }
    }

    /// `Up` at the buffer's top line: the previous matching prompt.
    fn history_prev(&mut self) {
        if let Some(entry) = self.history.prev(&self.composer.text) {
            self.composer.set(entry.to_string());
            self.palette_selected = 0;
        }
    }

    /// `Down` at the buffer's bottom line: the next matching prompt, or the
    /// draft the walk interrupted.
    fn history_next(&mut self) {
        if let Some(entry) = self.history.next() {
            self.composer.set(entry);
            self.palette_selected = 0;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::modal::{Modal, Panel};
    use super::super::slash;
    use super::super::test_support::*;
    use super::*;

    #[tokio::test]
    async fn typing_builds_buffer_and_moves_cursor() {
        let mut app = mk();
        typ(&mut app, "hello");
        assert_eq!(app.composer.text, "hello");
        assert_eq!(app.composer.cursor, 5);
    }

    #[tokio::test]
    async fn insert_mid_line() {
        let mut app = mk();
        typ(&mut app, "ac");
        app.on_term_event(k(KeyCode::Left));
        typ(&mut app, "b");
        assert_eq!(app.composer.text, "abc");
        assert_eq!(app.composer.cursor, 2);
    }

    // ── readline chords ──

    /// Ctrl+W takes a whole whitespace-delimited word, and Alt+Backspace is
    /// the same key under the name some terminals send instead.
    #[tokio::test]
    async fn word_delete_answers_to_both_chords() {
        let mut app = mk();
        typ(&mut app, "cat src/tui/app.rs");
        app.on_term_event(ctrl('w'));
        assert_eq!(app.composer.text, "cat ");
        typ(&mut app, "other.rs");
        app.on_term_event(kmod(KeyCode::Backspace, KeyModifiers::ALT));
        assert_eq!(app.composer.text, "cat ");
    }

    #[tokio::test]
    async fn kill_and_jump_chords_work_on_the_line() {
        let mut app = mk();
        typ(&mut app, "keep this");
        app.on_term_event(ctrl('a'));
        assert_eq!(app.composer.cursor, 0);
        app.on_term_event(ctrl('e'));
        assert_eq!(app.composer.cursor, 9);
        app.on_term_event(ctrl('u'));
        assert_eq!(app.composer.text, "");

        typ(&mut app, "head tail");
        app.on_term_event(ctrl('a'));
        for _ in 0..5 {
            app.on_term_event(k(KeyCode::Right));
        }
        app.on_term_event(ctrl('k'));
        assert_eq!(app.composer.text, "head ");
    }

    /// Alt+arrows move by word without editing.
    #[tokio::test]
    async fn alt_arrows_move_by_word() {
        let mut app = mk();
        typ(&mut app, "one two three");
        app.on_term_event(kmod(KeyCode::Left, KeyModifiers::ALT));
        assert_eq!(app.composer.cursor, 8);
        app.on_term_event(kmod(KeyCode::Right, KeyModifiers::ALT));
        assert_eq!(app.composer.cursor, 13);
        assert_eq!(app.composer.text, "one two three");
    }

    /// Under the kitty protocol Ctrl+I/M/[ arrive as themselves; they still
    /// act as Tab, Enter and Esc.
    #[tokio::test]
    async fn control_aliases_still_act_as_tab_enter_and_esc() {
        let mut app = mk();
        typ(&mut app, "/mod");
        app.on_term_event(ctrl('i'));
        assert_eq!(app.composer.text, "/model");

        app.on_term_event(ctrl('['));
        app.on_term_event(ctrl('['));
        assert_eq!(app.composer.text, "");

        typ(&mut app, "hello");
        app.on_term_event(ctrl('m'));
        assert_eq!(app.composer.text, "", "Ctrl+M submits, not a newline");
        assert!(matches!(app.transcript.blocks().last(), Some(Block::User(t)) if t == "hello"));
    }

    /// Each action answers to every alias a terminal might send for it.
    #[test]
    fn the_editing_keymap_covers_the_terminal_aliases() {
        use KeyModifiers as M;
        let edit = |code, m| Edit::from_key(&KeyEvent::new(code, m));
        for m in [M::SHIFT, M::ALT, M::CONTROL] {
            assert_eq!(edit(KeyCode::Enter, m), Some(Edit::Insert('\n')));
        }
        assert_eq!(
            edit(KeyCode::Char('j'), M::CONTROL),
            Some(Edit::Insert('\n'))
        );
        assert_eq!(edit(KeyCode::Enter, M::NONE), None);

        for (code, m) in [
            (KeyCode::Left, M::ALT),
            (KeyCode::Left, M::CONTROL),
            (KeyCode::Char('b'), M::ALT),
        ] {
            assert_eq!(edit(code, m), Some(Edit::WordLeft));
        }
        for (code, m) in [
            (KeyCode::Right, M::ALT),
            (KeyCode::Right, M::CONTROL),
            (KeyCode::Char('f'), M::ALT),
        ] {
            assert_eq!(edit(code, m), Some(Edit::WordRight));
        }
        for (code, m) in [
            (KeyCode::Backspace, M::ALT),
            (KeyCode::Backspace, M::CONTROL),
            (KeyCode::Char('w'), M::CONTROL),
        ] {
            assert_eq!(edit(code, m), Some(Edit::DeleteWordBack));
        }

        // An unbound chord is not text, and the app's own keys are not edits.
        assert_eq!(edit(KeyCode::Char('x'), M::ALT), None);
        assert_eq!(edit(KeyCode::Char('c'), M::CONTROL), None);
        assert_eq!(edit(KeyCode::Char('X'), M::SHIFT), Some(Edit::Insert('X')));
    }

    /// Option+arrows reach the app as Alt+B/F on macOS terminals.
    #[tokio::test]
    async fn alt_b_f_move_by_word() {
        let mut app = mk();
        typ(&mut app, "one two three");
        app.on_term_event(kmod(KeyCode::Char('b'), KeyModifiers::ALT));
        assert_eq!(app.composer.cursor, 8);
        app.on_term_event(kmod(KeyCode::Char('f'), KeyModifiers::ALT));
        assert_eq!(app.composer.cursor, 13);
        assert_eq!(app.composer.text, "one two three");
    }

    /// Ctrl+Z takes back the last edit — including the Esc pair that cleared
    /// a draft, which is the mis-hit worth being able to undo.
    #[tokio::test]
    async fn undo_takes_back_a_cleared_draft() {
        let mut app = mk();
        typ(&mut app, "a long prompt");
        app.on_term_event(k(KeyCode::Esc));
        app.on_term_event(k(KeyCode::Esc));
        assert_eq!(app.composer.text, "");
        app.on_term_event(ctrl('z'));
        assert_eq!(app.composer.text, "a long prompt");
    }

    // ── prompt history ──

    /// An app over a workspace of this test's own, so history files never
    /// collide. The directory lives as long as the returned guard.
    fn mk_ws() -> (App, tempfile::TempDir) {
        let ws = tempfile::tempdir().unwrap();
        (mk_in(ws.path().to_path_buf()), ws)
    }

    /// Submit `text` and settle the turn, so the next submit is not refused.
    fn send(app: &mut App, text: &str) {
        typ(app, text);
        app.on_term_event(k(KeyCode::Enter));
        app.op = Operation::Idle(None);
    }

    #[tokio::test]
    async fn up_walks_back_and_down_restores_the_draft() {
        let (mut app, _ws) = mk_ws();
        send(&mut app, "first prompt");
        send(&mut app, "second prompt");

        typ(&mut app, "draft");
        app.on_term_event(k(KeyCode::Up));
        assert_eq!(app.composer.text, "draft");
        // "draft" matches nothing, so the walk never started; clear and retry.
        app.on_term_event(ctrl('u'));
        app.on_term_event(k(KeyCode::Up));
        assert_eq!(app.composer.text, "second prompt");
        app.on_term_event(k(KeyCode::Up));
        assert_eq!(app.composer.text, "first prompt");
        // Nothing older: the walk holds rather than emptying the composer.
        app.on_term_event(k(KeyCode::Up));
        assert_eq!(app.composer.text, "first prompt");
        app.on_term_event(k(KeyCode::Down));
        assert_eq!(app.composer.text, "second prompt");
        // Past the newest is the draft the walk interrupted — here, empty.
        app.on_term_event(k(KeyCode::Down));
        assert_eq!(app.composer.text, "");
    }

    /// What was typed filters the walk, so Up after `cargo` finds cargo lines.
    #[tokio::test]
    async fn the_walk_is_filtered_by_what_was_typed() {
        let (mut app, _ws) = mk_ws();
        send(&mut app, "cargo test");
        send(&mut app, "explain the policy module");
        send(&mut app, "cargo clippy");

        typ(&mut app, "cargo");
        app.on_term_event(k(KeyCode::Up));
        assert_eq!(app.composer.text, "cargo clippy");
        app.on_term_event(k(KeyCode::Up));
        assert_eq!(app.composer.text, "cargo test");
        // The unrelated prompt between them was skipped, not visited.
        app.on_term_event(k(KeyCode::Down));
        assert_eq!(app.composer.text, "cargo clippy");
    }

    /// Editing ends the walk: the next Up starts from what is on screen.
    #[tokio::test]
    async fn an_edit_ends_the_walk() {
        let (mut app, _ws) = mk_ws();
        send(&mut app, "alpha");
        send(&mut app, "beta");

        app.on_term_event(k(KeyCode::Up));
        assert_eq!(app.composer.text, "beta");
        typ(&mut app, "!");
        assert_eq!(app.composer.text, "beta!");
        // The walk restarted, and "beta!" matches nothing, so Up holds.
        app.on_term_event(k(KeyCode::Up));
        assert_eq!(app.composer.text, "beta!");
    }

    /// A recalled slash line opens the palette, but the arrows keep walking
    /// the history instead of the palette's matches.
    #[tokio::test]
    async fn a_recalled_slash_line_does_not_trap_the_walk() {
        let (mut app, _ws) = mk_ws();
        send(&mut app, "older prompt");
        send(&mut app, "/help");
        // `/help` opened its modal, which owns the keys until it closes.
        app.on_term_event(k(KeyCode::Esc));

        app.on_term_event(k(KeyCode::Up));
        assert_eq!(app.composer.text, "/help");
        assert!(app.palette_is_open());
        app.on_term_event(k(KeyCode::Up));
        assert_eq!(app.composer.text, "older prompt");
        app.on_term_event(k(KeyCode::Down));
        assert_eq!(app.composer.text, "/help");
        app.on_term_event(k(KeyCode::Down));
        assert_eq!(app.composer.text, "");
    }

    /// A paste is an edit: it ends the walk, so Down afterwards does not
    /// throw the pasted text away for the old draft.
    #[tokio::test]
    async fn a_paste_ends_the_walk() {
        let (mut app, _ws) = mk_ws();
        send(&mut app, "alpha");

        app.on_term_event(k(KeyCode::Up));
        assert_eq!(app.composer.text, "alpha");
        app.on_term_event(CtEvent::Paste(" beta".to_string()));
        assert_eq!(app.composer.text, "alpha beta");
        app.on_term_event(k(KeyCode::Down));
        assert_eq!(app.composer.text, "alpha beta");
    }

    /// Ctrl+C clears the composer AND ends the walk, so the next Up starts
    /// from the newest prompt again instead of continuing mid-walk.
    #[tokio::test]
    async fn ctrl_c_ends_the_walk() {
        let (mut app, _ws) = mk_ws();
        send(&mut app, "alpha");
        send(&mut app, "beta");

        app.on_term_event(k(KeyCode::Up));
        app.on_term_event(k(KeyCode::Up));
        assert_eq!(app.composer.text, "alpha");
        app.on_term_event(ctrl('c'));
        assert_eq!(app.composer.text, "");
        app.on_term_event(k(KeyCode::Up));
        assert_eq!(app.composer.text, "beta");
    }

    /// In a multi-line draft Up is a cursor move; only the top line reaches
    /// the history.
    #[tokio::test]
    async fn up_moves_by_line_before_it_reaches_history() {
        let (mut app, _ws) = mk_ws();
        send(&mut app, "earlier prompt");

        typ(&mut app, "one");
        app.on_term_event(kmod(KeyCode::Enter, KeyModifiers::SHIFT));
        typ(&mut app, "two");
        assert_eq!(app.composer.text, "one\ntwo");
        // First Up moves onto the first line, leaving the draft intact.
        app.on_term_event(k(KeyCode::Up));
        assert_eq!(app.composer.text, "one\ntwo");
        assert_eq!(app.composer.cursor, 3);
        // At the top, the next Up reaches the history — but "one\ntwo" is the
        // prefix and matches nothing, so it holds.
        app.on_term_event(k(KeyCode::Up));
        assert_eq!(app.composer.text, "one\ntwo");
    }

    /// Prompts outlive the session: a fresh app loading the same workspace
    /// walks back through them.
    #[tokio::test]
    async fn history_survives_the_session() {
        let (mut app, ws) = mk_ws();
        send(&mut app, "remembered prompt");

        let mut next = mk_in(ws.path().to_path_buf());
        next.on_term_event(k(KeyCode::Up));
        assert_eq!(next.composer.text, "remembered prompt");
    }

    #[tokio::test]
    async fn backspace_and_delete_are_utf8_safe() {
        let mut app = mk();
        typ(&mut app, "café"); // 'é' is 2 bytes
        app.on_term_event(k(KeyCode::Backspace));
        assert_eq!(app.composer.text, "caf");
        // Forward delete from the start removes one full char.
        app.on_term_event(k(KeyCode::Home));
        app.on_term_event(k(KeyCode::Delete));
        assert_eq!(app.composer.text, "af");
        // Edge no-ops: backspace at start, delete at end.
        app.on_term_event(k(KeyCode::Backspace));
        app.on_term_event(k(KeyCode::End));
        app.on_term_event(k(KeyCode::Delete));
        assert_eq!(app.composer.text, "af");
    }

    #[tokio::test]
    async fn home_end_move_within_the_current_line() {
        let mut app = mk();
        typ(&mut app, "hello world");
        app.on_term_event(k(KeyCode::Home));
        assert_eq!(app.composer.cursor, 0);
        app.on_term_event(k(KeyCode::End));
        assert_eq!(app.composer.cursor, 11);
    }

    #[tokio::test]
    async fn submit_trims_echoes_and_clears() {
        let mut app = mk();
        typ(&mut app, "  hi  ");
        app.on_term_event(k(KeyCode::Enter));
        assert_eq!(app.composer.text, "");
        assert_eq!(app.composer.cursor, 0);
        assert!(matches!(app.transcript.blocks(), [Block::Banner, Block::User(t)] if t == "hi"));
    }

    #[tokio::test]
    async fn empty_or_whitespace_submit_is_a_noop() {
        let mut app = mk();
        app.on_term_event(k(KeyCode::Enter));
        typ(&mut app, "   ");
        app.on_term_event(k(KeyCode::Enter));
        assert!(matches!(app.transcript.blocks(), [Block::Banner]));
    }

    #[tokio::test]
    async fn shift_alt_enter_and_backslash_make_multiline() {
        for m in [
            KeyModifiers::SHIFT,
            KeyModifiers::ALT,
            KeyModifiers::CONTROL,
        ] {
            let mut app = mk();
            typ(&mut app, "one");
            app.on_term_event(kmod(KeyCode::Enter, m));
            typ(&mut app, "two");
            assert_eq!(app.composer.text, "one\ntwo");
        }
        let mut app = mk();
        typ(&mut app, "one");
        app.on_term_event(ctrl('j'));
        typ(&mut app, "two");
        assert_eq!(app.composer.text, "one\ntwo");
        // Trailing backslash + Enter continues the line instead of submitting.
        let mut app = mk();
        typ(&mut app, "one\\");
        app.on_term_event(k(KeyCode::Enter));
        assert_eq!(app.composer.text, "one\n");
        assert!(matches!(app.transcript.blocks(), [Block::Banner]));
    }

    /// A large paste shows as a label; submitting sends what was pasted.
    #[tokio::test]
    async fn a_large_paste_submits_its_content() {
        let mut app = mk();
        let pasted = ["line"; 12].join("\r\n");
        app.on_term_event(CtEvent::Paste(pasted));
        assert_eq!(app.composer.text, "[Pasted text #1 +12 lines]");
        app.submit();
        let sent = ["line"; 12].join("\n");
        assert!(matches!(app.transcript.blocks(), [.., Block::User(t)] if *t == sent));
        assert!(app.composer.is_empty());
    }

    /// A pasted line break arrives as `\r` or `\r\n`; both become the
    /// composer's `\n`, so the paste shows as separate rows.
    #[tokio::test]
    async fn paste_line_breaks_become_newlines() {
        let mut app = mk();
        app.on_term_event(CtEvent::Paste("one\rtwo\r\nthree\nfour".into()));
        assert_eq!(app.composer.text, "one\ntwo\nthree\nfour");
    }

    #[tokio::test]
    async fn paste_inserts_at_cursor() {
        let mut app = mk();
        typ(&mut app, "ab");
        app.on_term_event(k(KeyCode::Left));
        app.on_term_event(CtEvent::Paste("XY".into()));
        assert_eq!(app.composer.text, "aXYb");
    }

    /// The first Esc only arms and says so above the composer; the second
    /// clears.
    #[tokio::test]
    async fn esc_twice_clears_the_composer() {
        let mut app = mk();
        typ(&mut app, "draft");
        app.on_term_event(k(KeyCode::Esc));
        assert_eq!(app.composer.text, "draft");
        assert!(words_row(&mut app).ends_with("esc again to clear "));

        app.on_term_event(k(KeyCode::Esc));
        assert_eq!(app.composer.text, "");
        assert!(words_row(&mut app).trim().is_empty());
        assert!(!app.should_quit);
    }

    /// The painted row right above the composer's top rule, where the
    /// working words go.
    fn words_row(app: &mut App) -> String {
        let (w, h) = (40, app.tail_height(40, u16::MAX));
        let mut buf = ratatui::buffer::Buffer::empty(ratatui::layout::Rect::new(0, 0, w, h));
        app.render_tail_into(&mut buf);
        let row = |y: u16| -> String {
            (0..w)
                .map(|x| buf.cell((x, y)).unwrap().symbol().to_string())
                .collect()
        };
        let rule = (0..h).find(|&y| row(y).starts_with('─')).unwrap();
        row(rule - 1)
    }

    /// A transient note sits on the words line until the next key.
    #[tokio::test]
    async fn a_transient_note_shows_on_the_words_line_until_a_key() {
        let mut app = mk();
        app.transient_note = Some("✓ Copied last response to clipboard");
        assert!(words_row(&mut app).ends_with("✓ Copied last response to clipboard "));
        app.on_term_event(k(KeyCode::Char('x')));
        assert_eq!(words_row(&mut app).trim(), "");
    }

    /// A key or a paste between the two presses keeps the draft: the second
    /// Esc starts over.
    #[tokio::test]
    async fn anything_between_two_escs_disarms_the_clear() {
        let mut app = mk();
        typ(&mut app, "draft");
        app.on_term_event(k(KeyCode::Esc));
        app.on_term_event(k(KeyCode::Left));
        assert!(words_row(&mut app).trim().is_empty());
        app.on_term_event(k(KeyCode::Esc));
        assert_eq!(app.composer.text, "draft");

        app.on_term_event(CtEvent::Paste("!".into()));
        app.on_term_event(k(KeyCode::Esc));
        assert_eq!(app.composer.text, "draf!t");
    }

    /// Nothing to clear, nothing to arm: the hint never shows over an empty
    /// composer.
    #[tokio::test]
    async fn esc_on_an_empty_composer_does_not_arm() {
        let mut app = mk();
        app.on_term_event(k(KeyCode::Esc));
        assert!(!app.clear_armed);
        assert!(words_row(&mut app).trim().is_empty());
    }

    /// Mid-turn Esc interrupts and never arms; the hint stays off while the
    /// working words own the row.
    #[tokio::test]
    async fn esc_during_a_turn_does_not_arm_a_clear() {
        let mut app = mk();
        app.op = Operation::Turn(TurnState::new("t".into()));
        typ(&mut app, "draft");
        app.on_term_event(k(KeyCode::Esc));
        assert!(!app.clear_armed);
        assert_eq!(app.composer.text, "draft");
        assert!(!words_row(&mut app).contains("esc again to clear"));
    }

    #[tokio::test]
    async fn ctrl_c_clears_then_arms_then_quits() {
        let mut app = mk();
        typ(&mut app, "draft");
        app.on_term_event(ctrl('c'));
        assert_eq!(app.composer.text, "");
        assert!(!app.should_quit, "first Ctrl+C only clears");
        app.on_term_event(ctrl('c'));
        assert!(!app.should_quit, "second arms");
        app.on_term_event(ctrl('c'));
        assert!(app.should_quit, "third (armed) quits");
    }

    #[tokio::test]
    async fn any_key_disarms_the_quit_window() {
        let mut app = mk();
        app.on_term_event(ctrl('c')); // arm (composer empty)
        typ(&mut app, "x");
        app.on_term_event(k(KeyCode::Backspace));
        app.on_term_event(ctrl('c')); // composer empty again → re-arm, not quit
        assert!(!app.should_quit);
    }

    #[tokio::test]
    async fn ctrl_d_quits_only_on_empty_composer() {
        let mut app = mk();
        typ(&mut app, "x");
        app.on_term_event(ctrl('d'));
        assert!(!app.should_quit);
        app.on_term_event(k(KeyCode::Backspace));
        app.on_term_event(ctrl('d'));
        assert!(app.should_quit);
    }

    #[tokio::test]
    async fn release_events_are_ignored() {
        let mut app = mk();
        let mut key = KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE);
        key.kind = KeyEventKind::Release;
        app.on_term_event(CtEvent::Key(key));
        assert_eq!(app.composer.text, "");
    }

    // ── slash palette ──

    /// Down/Up move the palette selection; Tab completes to the selected name.
    #[tokio::test]
    async fn palette_navigates_and_tab_completes() {
        let mut app = mk();
        for ch in "/".chars() {
            app.on_term_event(k(KeyCode::Char(ch)));
        }
        assert!(app.palette_is_open());
        assert_eq!(app.palette_selected, 0);
        app.on_term_event(k(KeyCode::Down));
        assert_eq!(app.palette_selected, 1);
        app.on_term_event(k(KeyCode::Tab));
        assert_eq!(app.composer.text, format!("/{}", slash::COMMANDS[1].name));
    }

    /// Typing a character resets the selection to the top.
    #[tokio::test]
    async fn typing_resets_palette_selection() {
        let mut app = mk();
        app.on_term_event(k(KeyCode::Char('/')));
        app.on_term_event(k(KeyCode::Down));
        assert_eq!(app.palette_selected, 1);
        app.on_term_event(k(KeyCode::Char('h')));
        assert_eq!(app.palette_selected, 0);
    }

    /// Enter while the palette is open completes AND runs the selection.
    #[tokio::test]
    async fn palette_enter_runs_the_selected_command() {
        let mut app = mk();
        // Type "/ex" so the only match is /exit, then Enter.
        app.on_term_event(k(KeyCode::Char('/')));
        app.on_term_event(k(KeyCode::Char('e')));
        app.on_term_event(k(KeyCode::Char('x')));
        assert!(app.palette_is_open());
        app.on_term_event(k(KeyCode::Enter));
        assert!(app.should_quit, "/exit ran via palette Enter");
    }

    /// The palette is inert once the buffer stops being a slash line, so Enter
    /// submits a normal turn.
    #[tokio::test]
    async fn plain_text_enter_is_unaffected_by_palette() {
        let mut app = mk();
        for ch in "hello".chars() {
            app.on_term_event(k(KeyCode::Char(ch)));
        }
        assert!(!app.palette_is_open());
        app.on_term_event(k(KeyCode::Enter));
        assert!(app.op.is_active());
    }

    // ── slash command dispatch ──

    /// Typing a slash line runs a command instead of submitting a turn.
    #[tokio::test]
    async fn slash_help_lists_commands_without_a_turn() {
        let mut app = mk();
        app.composer.text = "/help".to_string();
        app.submit();
        assert!(!app.op.is_active(), "a slash line never starts a turn");
        assert!(app.composer.is_empty());
        assert!(
            matches!(
                app.modal,
                Some(Modal {
                    panel: Panel::Help(_),
                    ..
                })
            ),
            "/help opens the help modal"
        );
    }

    #[tokio::test]
    async fn middleware_slash_commands_appear_in_the_palette_and_start_a_marked_turn() {
        let mut app = mk();
        app.set_ext_cmds(vec![sakanacode_core::middleware::ExtCmd {
            module_id: "@test/commands".to_string(),
            name: "deploy".to_string(),
            descriptions: std::collections::HashMap::from([(
                String::new(),
                "Deploy this project".to_string(),
            )]),
        }]);

        typ(&mut app, "/dep");
        assert!(app.palette_is_open());
        app.palette_complete();
        assert_eq!(app.composer.text, "/deploy");

        typ(&mut app, " now");
        app.submit();
        assert!(matches!(app.op, Operation::Turn(_)));
        assert!(matches!(
            app.transcript.blocks().last(),
            Some(Block::User(text)) if text == "/deploy now"
        ));
    }

    /// /clear drops the transcript to the banner, resets the context gate,
    /// and raises the flag `tui::run` consumes to wipe the terminal and
    /// spawn the new chat (Codex semantics).
    #[tokio::test]
    async fn slash_clear_resets_and_requests_a_new_chat() {
        let mut app = mk();
        app.commit(Block::User("hi".to_string()));
        app.context_tokens = Some(5_000);
        app.composer.text = "/clear".to_string();
        app.submit();
        assert!(matches!(app.transcript.blocks()[..], [Block::Banner]));
        assert_eq!(app.context_tokens, None);
        assert_eq!(app.take_request(), Some(Request::Clear));
        assert_eq!(app.take_request(), None, "the flag is consumed");
    }

    /// /login raises the flag `tui::run` consumes to run the suspend flow —
    /// only when idle (the flow respawns the session, which would kill a
    /// running turn). No test drives /logout end-to-end: its effect handler
    /// touches the real credential vault.
    #[tokio::test]
    async fn slash_login_requests_the_suspend_flow_only_when_idle() {
        let mut app = mk();
        app.composer.set("/login".to_string());
        app.submit();
        assert_eq!(app.take_request(), Some(Request::Login));

        let mut app = mk();
        app.op = Operation::Turn(TurnState::new("t".into()));
        app.composer.set("/login".to_string());
        app.submit();
        assert_eq!(app.take_request(), None);
        assert!(app
            .transcript
            .blocks()
            .iter()
            .any(|b| matches!(b, Block::Raw(t) if t.contains("is running")),));
    }

    /// /exit quits; an unknown command hints instead of submitting.
    #[tokio::test]
    async fn slash_status_opens_the_status_modal() {
        let mut app = mk();
        app.composer.set("/status".to_string());
        app.submit();
        assert!(!app.op.is_active());
        assert!(matches!(
            app.modal,
            Some(Modal {
                panel: Panel::Status(_),
                ..
            })
        ));
    }

    /// An open modal owns the keyboard: nothing typed reaches the composer
    /// or the transcript, and Esc closes it.
    #[tokio::test]
    async fn a_modal_swallows_keys_until_esc_closes_it() {
        let mut app = mk();
        typ(&mut app, "/help");
        app.on_term_event(k(KeyCode::Enter));
        let blocks = app.transcript.blocks().len();
        typ(&mut app, "x");
        app.on_term_event(CtEvent::Paste("pasted".to_string()));
        app.on_term_event(k(KeyCode::Down));
        assert!(app.modal.is_some());
        assert!(app.composer.is_empty());

        app.on_term_event(k(KeyCode::Esc));
        assert!(app.modal.is_none());
        assert_eq!(
            app.transcript.blocks().len(),
            blocks,
            "nothing was committed"
        );
        assert!(!app.should_quit);
    }

    #[tokio::test]
    async fn slash_exit_quits_and_unknown_hints() {
        let mut app = mk();
        app.composer.text = "/nope".to_string();
        app.submit();
        assert!(!app.should_quit && !app.op.is_active());
        assert!(app
            .transcript
            .blocks()
            .iter()
            .any(|b| matches!(b, Block::Raw(t) if t.contains("Unknown command /nope"))));
        app.composer.text = "/exit".to_string();
        app.submit();
        assert!(app.should_quit);
    }

    // ── /model picker ──

    /// `/model` opens the picker; arrows + Enter walk model → effort → apply.
    #[tokio::test]
    async fn slash_model_picks_model_then_effort_and_requests_respawn() {
        // The apply writes `$SAKANA_HOME/state.json` — point it at a scratch
        // dir so the test never touches ~/.sakana.
        let _env = env_guard();
        let home =
            std::env::temp_dir().join(format!("sakanacode-keys-test-home-{}", std::process::id()));
        std::env::set_var("SAKANA_HOME", &home);
        let mut app = mk();
        app.composer.set("/model".to_string());
        app.submit();
        assert!(
            matches!(
                app.modal,
                Some(Modal {
                    panel: Panel::Model(_),
                    ..
                })
            ),
            "picker opened"
        );

        // While open, ordinary typing is swallowed, not composed.
        typ(&mut app, "x");
        assert!(app.composer.is_empty());

        // Down to the second model, Enter; Down to the second effort, Enter.
        app.on_term_event(k(KeyCode::Down));
        app.on_term_event(k(KeyCode::Enter));
        app.on_term_event(k(KeyCode::Down));
        app.on_term_event(k(KeyCode::Enter));

        assert!(app.modal.is_none(), "picker closed on apply");
        assert_eq!(app.model, "fugu-ultra");
        let offered = sakanacode_core::model_catalog::reasoning_efforts("fugu-ultra");
        let second = offered[1].as_str();
        assert_eq!(app.effort.as_deref(), Some(second));
        // The respawn builds its client from these.
        let settings = app.client_settings();
        assert_eq!(settings.model, "fugu-ultra");
        assert_eq!(settings.effort.as_deref(), Some(second));
        assert_eq!(
            app.take_request(),
            Some(Request::Restart),
            "a pick requests a respawn"
        );
        assert!(app
            .transcript
            .blocks()
            .iter()
            .any(|b| matches!(b, Block::Raw(t) if t.contains("Model → fugu-ultra"))));
        // The pick was persisted as the default for future runs.
        let saved = crate::prefs::load();
        assert_eq!(saved.model.as_deref(), Some("fugu-ultra"));
        assert_eq!(saved.reasoning_effort.as_deref(), Some(second));
        let _ = std::fs::remove_dir_all(home);
    }

    /// A live list without a named model points the user at `/model`.
    #[tokio::test]
    async fn live_list_without_a_named_model_notes_it() {
        let mut app = mk();
        app.model_named = true;
        let retired = |app: &App| {
            app.transcript
                .blocks()
                .iter()
                .any(|b| matches!(b, Block::Raw(t) if t.contains("run /model")))
        };
        app.set_known_models(vec![app.model.clone()], None);
        assert!(!retired(&app));
        app.set_known_models(vec!["other-model".to_owned()], None);
        assert!(retired(&app));
        assert_eq!(app.model, "fugu");
        assert!(app.take_request().is_none());
    }

    /// A model nobody named moves to what the live list and the saved pick
    /// give, without saving it.
    #[tokio::test]
    async fn live_list_moves_an_unnamed_model() {
        let list = |ids: &[&str]| ids.iter().map(|m| m.to_string()).collect::<Vec<_>>();

        // The saved pick is still listed: nothing changes.
        let mut app = mk();
        app.set_known_models(list(&["other-model", "fugu"]), Some("fugu"));
        assert_eq!(app.model, "fugu");
        assert!(app.take_request().is_none());

        // The list lacks the model: the session restarts on a listed one.
        app.set_known_models(list(&["other-model"]), Some("fugu"));
        assert_eq!(app.model, "other-model");
        assert!(matches!(app.take_request(), Some(Request::Restart)));
        let efforts = sakanacode_core::model_catalog::reasoning_efforts("other-model");
        assert_eq!(app.effort.as_ref(), efforts.first());

        // A stale list picked the model: the live list's default replaces it.
        let default = sakanacode_core::client::DEFAULT_MODEL;
        let mut app = mk();
        app.set_known_models(list(&["fugu", default]), None);
        assert_eq!(app.model, default);
    }

    /// A list that arrives mid-turn moves the model once the turn ends.
    #[tokio::test]
    async fn live_list_waits_for_a_running_turn() {
        let mut app = mk();
        app.on_core_event(ev("s", sakanacode_core::protocol::EventMsg::TurnStarted));
        app.set_known_models(vec!["other-model".to_owned()], None);
        assert_eq!(app.model, "fugu");
        assert!(app.take_request().is_none());
        app.on_core_event(ev("s", sakanacode_core::protocol::EventMsg::TurnComplete));
        assert_eq!(app.model, "other-model");
        assert!(matches!(app.take_request(), Some(Request::Restart)));
    }

    /// A prompt queued behind the turn runs on the old model to its end: the
    /// move waits for it too.
    #[tokio::test]
    async fn live_list_waits_for_a_queued_prompt() {
        use sakanacode_core::protocol::{EventMsg, QueueMessageState};
        let mut app = mk();
        app.on_core_event(ev("s1", EventMsg::TurnStarted));
        app.steering.push(("m1".to_owned(), "next".to_owned()));
        app.set_known_models(vec!["other-model".to_owned()], None);
        app.on_core_event(ev("s1", EventMsg::TurnComplete));
        app.on_core_event(ev(
            "s2",
            EventMsg::QueueMessageState {
                client_message_id: "m1".to_owned(),
                state: QueueMessageState::Submitted,
            },
        ));
        app.on_core_event(ev("s2", EventMsg::TurnStarted));
        assert_eq!(app.model, "fugu");
        assert!(app.take_request().is_none());
        app.on_core_event(ev("s2", EventMsg::TurnComplete));
        assert_eq!(app.model, "other-model");
        assert!(matches!(app.take_request(), Some(Request::Restart)));
    }

    /// Esc cancels the picker without changing anything.
    #[tokio::test]
    async fn model_picker_esc_cancels_without_changes() {
        let mut app = mk();
        let (model, effort) = (app.model.clone(), app.effort.clone());
        app.composer.set("/model".to_string());
        app.submit();
        app.on_term_event(k(KeyCode::Down));
        app.on_term_event(k(KeyCode::Esc));
        assert!(app.modal.is_none());
        assert_eq!(app.model, model);
        assert_eq!(app.effort, effort);
        assert_eq!(app.take_request(), None, "cancel never respawns");
    }

    /// Mid-turn, `/model` is refused with a hint instead of opening.
    #[tokio::test]
    async fn slash_model_refused_while_running() {
        let mut app = mk();
        app.op = Operation::Turn(TurnState::new("t".into()));
        app.composer.set("/model".to_string());
        app.submit();
        assert!(app.modal.is_none());
        assert!(app
            .transcript
            .blocks()
            .iter()
            .any(|b| matches!(b, Block::Raw(t) if t.contains("is running"))));
    }

    // ── /effort ──────────────────────────────────────────────────────────

    /// `/effort` opens the picker on the effort list; one Enter applies.
    #[tokio::test]
    async fn slash_effort_picks_an_effort_for_the_live_model() {
        let _env = env_guard();
        let home = tempfile::tempdir().unwrap();
        std::env::set_var("SAKANA_HOME", home.path());
        let mut app = mk();
        let model = app.model.clone();
        app.composer.set("/effort".to_string());
        app.submit();
        let rows = app.modal.as_ref().expect("picker opened").lines(60, 20);
        let title: String = rows[0].spans.iter().map(|s| s.content.as_ref()).collect();
        assert!(title.contains(&format!("Reasoning effort for {model}")));

        // Down from the preselected first effort to the second.
        app.on_term_event(k(KeyCode::Down));
        app.on_term_event(k(KeyCode::Enter));

        let offered = sakanacode_core::model_catalog::reasoning_efforts(&model);
        let second = offered[1].as_str();
        assert!(app.modal.is_none(), "picker closed on apply");
        assert_eq!(app.model, model, "the model is kept");
        assert_eq!(app.effort.as_deref(), Some(second));
        assert_eq!(app.take_request(), Some(Request::Restart));
        let note = format!("· Model → {model} · effort {second}");
        assert!(app
            .transcript
            .blocks()
            .iter()
            .any(|b| matches!(b, Block::Raw(t) if *t == note)));
        let saved = crate::prefs::load();
        assert_eq!(saved.model.as_deref(), Some(model.as_str()));
        assert_eq!(saved.reasoning_effort.as_deref(), Some(second));
    }

    /// `/effort <level>` applies without a picker; a level the model doesn't
    /// take, or the live one, changes nothing.
    #[tokio::test]
    async fn slash_effort_with_a_level_applies_it_directly() {
        let _env = env_guard();
        let home = tempfile::tempdir().unwrap();
        std::env::set_var("SAKANA_HOME", home.path());
        let mut app = mk();
        let offered = sakanacode_core::model_catalog::reasoning_efforts(&app.model);
        let last = offered.last().unwrap().as_str();
        let last_note = |app: &App| match app.transcript.blocks().last() {
            Some(Block::Raw(text)) => text.clone(),
            _ => String::new(),
        };

        app.run_slash("effort", &last.to_uppercase());
        assert!(app.modal.is_none());
        assert_eq!(app.effort.as_deref(), Some(last));
        assert_eq!(app.take_request(), Some(Request::Restart));
        assert_eq!(crate::prefs::load().reasoning_effort.as_deref(), Some(last));

        app.run_slash("effort", last);
        assert_eq!(app.take_request(), None, "the live effort never respawns");
        assert!(last_note(&app).contains(&format!("already {last}")));

        app.run_slash("effort", "turbo");
        assert_eq!(app.effort.as_deref(), Some(last));
        assert_eq!(app.take_request(), None);
        assert!(last_note(&app).contains("doesn't take reasoning effort turbo"));
        assert!(last_note(&app).contains(&format!("try {}", offered.join(", "))));

        // "default" is no longer a level.
        app.run_slash("effort", "default");
        assert_eq!(app.effort.as_deref(), Some(last));
        assert_eq!(app.take_request(), None);
        assert!(last_note(&app).contains("doesn't take reasoning effort default"));
    }

    // ── /resume ──────────────────────────────────────────────────────────

    /// A workspace with two finished sessions in it.
    fn workspace_with_sessions(tag: &str) -> std::path::PathBuf {
        use crate::sessions::fixture::{message, write};

        let cwd = std::env::temp_dir().join(format!(
            "sakanacode_resume_keys_{tag}_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&cwd);
        for (id, prompt, reply) in [
            ("0000000001000-aaaaaaaa", "fix the flaky test", "fixed"),
            ("0000000002000-bbbbbbbb", "port the picker", "ported"),
        ] {
            write(
                &cwd,
                id,
                &[
                    message("system", "you are sakanacode"),
                    message("user", prompt),
                    message("assistant", reply),
                ],
            );
        }
        cwd
    }

    /// `/resume` raises the selector request; the selector itself owns the
    /// screen, so `tui::run` — not the app — runs it.
    #[tokio::test]
    async fn slash_resume_asks_for_the_selector() {
        let cwd = workspace_with_sessions("pick");
        let mut app = mk_in(cwd.clone());
        app.composer.set("/resume".to_string());
        app.submit();

        assert_eq!(
            app.take_request(),
            Some(Request::Resume),
            "the request is raised"
        );
        assert_eq!(app.take_request(), None, "and cleared when taken");
        assert_eq!(app.composer.text, "");
        let _ = std::fs::remove_dir_all(&cwd);
    }

    /// `/fork` raises its request once there is a conversation to copy: the
    /// respawn onto the copy is `tui::run`'s.
    #[tokio::test]
    async fn slash_fork_asks_for_a_fork_once_the_session_has_turns() {
        let mut app = mk();
        app.composer.set("/fork".to_string());
        app.submit();
        assert_eq!(app.take_request(), None);
        assert!(app
            .transcript
            .blocks()
            .iter()
            .any(|b| matches!(b, Block::Raw(t) if t.contains("Nothing to fork"))));

        app.has_turns = true;
        app.composer.set("/fork".to_string());
        app.submit();
        assert_eq!(app.take_request(), Some(Request::Fork));
    }

    /// The fork takes over under a new id while the screen stays: it holds
    /// the same conversation, so only a note is added.
    #[tokio::test]
    async fn a_forked_session_keeps_the_screen_and_names_its_source() {
        let mut app = mk();
        app.note("· earlier".to_string());
        let before = app.transcript.blocks().len();

        app.show_forked_session("0000000002000-bbbbbbbb".to_string());

        assert_eq!(app.resumable_session(), Some("0000000002000-bbbbbbbb"));
        assert_eq!(app.transcript.blocks().len(), before + 1);
        assert!(matches!(
            app.transcript.blocks().last(),
            Some(Block::Raw(t)) if t.starts_with("· Forked from ")
        ));
    }

    /// Mid-turn it is refused, like `/model`: resuming respawns the session.
    #[tokio::test]
    async fn slash_resume_refused_while_running() {
        let mut app = mk();
        app.op = Operation::Turn(TurnState::new("t".into()));
        app.composer.set("/resume".to_string());
        app.submit();

        assert_eq!(app.take_request(), None);
        assert!(app
            .transcript
            .blocks()
            .iter()
            .any(|b| matches!(b, Block::Raw(t) if t.contains("is running"))));
    }

    #[tokio::test]
    async fn slash_edit_requests_editor_when_idle_and_refuses_while_running() {
        let mut app = mk();
        app.composer.set("/edit draft instruction".to_string());
        app.submit();
        assert_eq!(
            app.take_request(),
            Some(Request::Edit("draft instruction".to_string()))
        );
        assert_eq!(app.take_request(), None);

        let mut app = mk();
        app.op = Operation::Turn(TurnState::new("t".into()));
        app.composer.set("/edit".to_string());
        app.submit();
        assert_eq!(app.take_request(), None);
        assert!(app
            .transcript
            .blocks()
            .iter()
            .any(|b| matches!(b, Block::Raw(t) if t.contains("is running"))));
    }

    /// Ctrl+G is `/edit` on the draft: the composer is the seed, and it is
    /// left alone until the editor answers.
    #[tokio::test]
    async fn ctrl_g_requests_the_editor_with_the_draft() {
        let mut app = mk();
        app.composer
            .set("draft line one\ndraft line two".to_string());
        app.on_term_event(ctrl('g'));
        assert_eq!(
            app.take_request(),
            Some(Request::Edit("draft line one\ndraft line two".to_string()))
        );
        assert_eq!(app.composer.text, "draft line one\ndraft line two");
        assert!(!app.op.is_active());

        // Refused mid-turn, with the same hint as `/edit`.
        app.op = Operation::Turn(TurnState::new("t".into()));
        app.on_term_event(ctrl('g'));
        assert_eq!(app.take_request(), None);
        assert!(app
            .transcript
            .blocks()
            .iter()
            .any(|b| matches!(b, Block::Raw(t) if t.contains("is running"))));
    }

    /// The editor's text goes back into the composer; Enter is still the only
    /// thing that sends it.
    #[tokio::test]
    async fn edited_text_lands_in_the_composer_unsent() {
        let mut app = mk();
        app.set_composer("edited prompt".to_string());
        assert_eq!(app.composer.text, "edited prompt");
        assert!(!app.op.is_active(), "nothing is sent until Enter");

        app.on_term_event(k(KeyCode::Enter));
        assert!(app.op.is_active(), "Enter sends the edited prompt");
        assert!(app
            .transcript
            .blocks()
            .iter()
            .any(|b| matches!(b, Block::User(t) if t == "edited prompt")));
    }

    /// Resuming replaces the view with the chosen session's conversation, so
    /// what is on screen is what the model has.
    #[tokio::test]
    async fn showing_a_resumed_session_replays_its_transcript() {
        let cwd = workspace_with_sessions("show");
        let mut app = mk_in(cwd.clone());
        app.commit(Block::Raw("· stale line from the old session".to_string()));
        app.show_resumed_session("0000000002000-bbbbbbbb".to_string());

        let blocks = app.transcript.blocks();
        assert!(
            !blocks
                .iter()
                .any(|b| matches!(b, Block::Raw(t) if t.contains("stale"))),
            "the old view is dropped"
        );
        assert!(blocks
            .iter()
            .any(|b| matches!(b, Block::User(t) if t == "port the picker")));
        assert!(blocks
            .iter()
            .any(|b| matches!(b, Block::Assistant(t) if t == "ported")));
        // The note names the session and stops there — the conversation is
        // on screen above it.
        let note = blocks
            .iter()
            .find_map(|b| match b {
                Block::Raw(t) if t.contains("Resumed") => Some(t.clone()),
                _ => None,
            })
            .expect("a resumed note");
        assert_eq!(note, "· Resumed bbbbbbbb", "{note:?}");
        let _ = std::fs::remove_dir_all(&cwd);
    }

    /// A named session is announced by its name — the id is what a name
    /// exists to replace.
    #[tokio::test]
    async fn the_resumed_note_prefers_the_name() {
        let cwd = workspace_with_sessions("named");
        let mut app = mk_in(cwd.clone());
        crate::sessions::list_sessions(&app.store, &cwd);
        app.store
            .rename("0000000002000-bbbbbbbb", "the picker port")
            .unwrap();
        app.show_resumed_session("0000000002000-bbbbbbbb".to_string());

        let note = app
            .transcript
            .blocks()
            .iter()
            .find_map(|b| match b {
                Block::Raw(t) if t.contains("Resumed") => Some(t.clone()),
                _ => None,
            })
            .expect("a resumed note");
        assert_eq!(note, "· Resumed \"the picker port\"", "{note:?}");
        let _ = std::fs::remove_dir_all(&cwd);
    }

    /// A replay opens with exactly one banner and nothing of the session it
    /// replaced — the view IS the resumed conversation. (Mid-session the
    /// terminal is wiped first, by `render`, so this banner is the only one
    /// on screen.)
    #[tokio::test]
    async fn a_replay_opens_with_one_banner_and_nothing_older() {
        let cwd = workspace_with_sessions("banner");
        let mut app = mk_in(cwd.clone());

        app.show_resumed_session("0000000002000-bbbbbbbb".to_string());
        let banners = |app: &App| {
            app.transcript
                .blocks()
                .iter()
                .filter(|b| matches!(b, Block::Banner))
                .count()
        };
        assert_eq!(banners(&app), 1);

        // Replaying again does not accumulate: the previous view is dropped
        // whole, flushed or not.
        let batch = app.peek_unflushed(80);
        app.mark_flushed(batch.cursor);
        app.show_resumed_session("0000000001000-aaaaaaaa".to_string());
        assert_eq!(banners(&app), 1, "one banner per replayed view");
        assert!(
            app.transcript
                .blocks()
                .iter()
                .all(|b| !matches!(b, Block::User(t) if t == "port the picker")),
            "the session it replaced is gone from the view"
        );
        let _ = std::fs::remove_dir_all(&cwd);
    }

    /// A normal prompt is unaffected — it still starts a turn.
    #[tokio::test]
    async fn plain_text_still_submits_a_turn() {
        let mut app = mk();
        app.composer.text = "hello there".to_string();
        app.submit();
        assert!(app.op.is_active());
        assert!(app
            .transcript
            .blocks()
            .iter()
            .any(|b| matches!(b, Block::User(t) if t == "hello there")));
    }
}
