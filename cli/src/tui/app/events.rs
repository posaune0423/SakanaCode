//! Core-event folding: protocol events become transcript blocks and state.

use std::time::Instant;

use sakanacode_core::protocol::{Event, EventMsg, QueueMessageState};

use super::op::{Finish, Operation, TurnState};
use super::{usage, App, Block, LiveTool};
use crate::web_search::Search;

/// The note for a failed turn, live or replayed: a usage limit says when it
/// resets; any other failure shows the core's message.
pub(super) fn error_note(message: &str, error_code: &str, params: &serde_json::Value) -> String {
    if error_code == "llm.usage_limit_reached" {
        return usage::limit_note(
            params,
            &jiff::tz::TimeZone::system(),
            jiff::Timestamp::now(),
        );
    }
    format!("Error: {message}")
}

impl App {
    /// Fold a core `Event` into state. Terminal events settle the operation
    /// ONLY when their `ev.id` matches (see [`Operation::matches`]), so a
    /// busy-rejection Error for a stray second submission can't reset a
    /// running turn.
    pub fn on_core_event(&mut self, ev: Event) {
        // The core counts a turn when the engine records the prompt, and no
        // event says so: ask on each event until it has.
        if !self.has_turns {
            let row = self.store.get(&self.session_id).ok().flatten();
            self.has_turns = row.is_some_and(|row| row.turns > 0);
        }
        let matches_active = self.op.matches(&ev.id);
        match ev.msg {
            // Only the continuation's own turn closes the gap: a user message
            // queued ahead of it starts first.
            EventMsg::TurnStarted
                if self.continuation_pending.as_deref() == Some(ev.id.as_str()) =>
            {
                self.continuation_pending = None;
                self.op = Operation::Turn(TurnState::new(ev.id.clone()));
            }
            EventMsg::TurnStarted => match &mut self.op {
                // A compaction is its own operation; the core's TurnStarted
                // for it must not demote it to a plain turn.
                Operation::Compact(_) => {}
                // The optimistic submit already created the turn — refresh.
                Operation::Turn(t) => t.restart(),
                Operation::Idle(_) => self.op = Operation::Turn(TurnState::new(ev.id.clone())),
            },
            EventMsg::AgentMessageDelta { delta } => {
                if let Some(t) = self.op.turn_mut() {
                    t.on_stream_delivered();
                    // Text follows: a search that ended without its action
                    // is over, and its row goes above the text.
                    let searches = t.searches.on_text();
                    let block = t.stream.push(&delta);
                    self.commit_searches(searches);
                    if let Some(block) = block {
                        self.commit(Block::Assistant(block));
                    }
                }
            }
            EventMsg::AgentMessage { text, .. } => {
                let (searches, whole, remainder) = match self.op.turn_mut() {
                    Some(t) => (
                        t.searches.finish(),
                        t.stream.whole(&text),
                        t.stream.finalize(text),
                    ),
                    // No live turn (e.g. an injected message): commit as-is.
                    None => {
                        let block = text.trim().to_string();
                        (Vec::new(), text, (!block.is_empty()).then_some(block))
                    }
                };
                self.commit_searches(searches);
                self.keep_reply(whole);
                if let Some(remainder) = remainder {
                    self.commit(Block::Assistant(remainder));
                }
            }
            EventMsg::ReasoningSummaryDelta { .. } => {
                if let Some(t) = self.op.turn_mut() {
                    t.on_stream_delivered();
                }
            }
            EventMsg::WebSearchCall {
                item_id,
                status,
                action,
                ..
            } => {
                if let Some(t) = self.op.turn_mut() {
                    t.on_stream_delivered();
                    let (first, done) = t.searches.on_event(&item_id, &status, action);
                    // The text before a search is its own paragraph: the
                    // final message joins it to what follows with no break.
                    if let Some(text) = first.then(|| t.stream.seal()).flatten() {
                        self.commit(Block::Assistant(text));
                    }
                    self.commit_searches(done);
                }
            }
            // The core's own numbers: the context signal gates /compact, so
            // the CLI never re-derives sizes from UI state (which diverges
            // from the history after /clear, respawns, and resumes).
            EventMsg::TokenUsage { context_tokens, .. } => {
                self.context_tokens = Some(context_tokens);
            }
            // Names are persisted in the shared index; the picker reads them when opened.
            EventMsg::TitleUpdated { .. } => {}
            EventMsg::TurnComplete if matches_active => self.finish(Finish::Complete),
            EventMsg::TurnAborted if matches_active => self.finish(Finish::Aborted),
            EventMsg::Error {
                message,
                error_code,
                params,
            } => {
                // Always surface the error; settle only what is ours. The
                // error note is the whole outcome — no compaction note after.
                // A pending continuation ends only on its own error.
                if self.continuation_pending.as_deref() == Some(ev.id.as_str()) {
                    self.continuation_pending = None;
                }
                // Only an error that ends our operation stopped a turn; a
                // stray rejection is a notice beside the one still running.
                let note = error_note(&message, &error_code, &params);
                if matches_active {
                    self.finish(Finish::Error);
                    self.commit(Block::Stopped(note));
                } else {
                    self.commit(Block::Raw(note));
                }
            }
            // Non-matching terminal events belong to a submission we never
            // tracked; nothing of ours to settle.
            EventMsg::TurnComplete | EventMsg::TurnAborted => {}
            EventMsg::ToolCallBegin {
                call_id,
                tool,
                args,
            } => {
                if let Some(t) = self.op.turn_mut() {
                    t.on_tool_begin(LiveTool {
                        call_id,
                        tool,
                        args,
                        seq: self.transcript.next_call_seq(),
                        started: Instant::now(),
                    });
                }
            }
            EventMsg::ToolCallEnd {
                call_id,
                output,
                exit_code,
                ..
            } => {
                let done = self.op.turn_mut().and_then(|t| t.on_tool_end(&call_id));
                if let Some(lt) = done {
                    let is_error = matches!(exit_code, Some(code) if code != 0);
                    self.commit(Block::Tool {
                        tool: lt.tool,
                        args: lt.args,
                        output,
                        is_error,
                        duration: Some(lt.started.elapsed()),
                        seq: lt.seq,
                    });
                }
            }
            // A held message lands where the model reads it: in the running
            // turn, or ahead of the turn it starts.
            EventMsg::QueueMessageState {
                client_message_id,
                state: state @ (QueueMessageState::Steered | QueueMessageState::Submitted),
            } => {
                if let Some(i) = self
                    .steering
                    .iter()
                    .position(|(id, _)| *id == client_message_id)
                {
                    let (_, text) = self.steering.remove(i);
                    self.commit(Block::User(text));
                    // Its turn is accepted: busy from here, not from its
                    // `TurnStarted`.
                    if state == QueueMessageState::Submitted && !self.op.is_active() {
                        self.op = Operation::Turn(TurnState::new(ev.id.clone()));
                    }
                }
            }
            // Queued and Steering are steps on the way.
            EventMsg::QueueMessageState { .. } => {}
            EventMsg::Compacted {
                tokens_before,
                tokens_after,
            } => {
                if let Operation::Compact(c) = &mut self.op {
                    c.saw_result = true;
                }
                self.commit(Block::Raw(format!(
                    "· Compacted {tokens_before} → {tokens_after} tokens"
                )));
            }
            EventMsg::StreamRetry {
                attempt,
                max_attempts,
                ..
            } => {
                // Drop the partial text (the retry re-streams it); progress
                // shows on the working line. Paragraphs already committed are
                // immutable — mark the discontinuity so the reader knows the
                // partial above was abandoned by a reconnect.
                let abandoned = self
                    .op
                    .turn_mut()
                    .is_some_and(|t| t.on_retry(attempt, max_attempts));
                if abandoned {
                    self.commit(Block::Raw(
                        "· Connection dropped — the reply restarts below".to_string(),
                    ));
                }
            }
            // Attributed to the module, never rendered as user-typed text.
            EventMsg::AutoContinuation {
                submission_id,
                module_id,
                content,
            } => {
                // Not idle once this turn settles: the next one is queued.
                self.continuation_pending = Some(submission_id);
                self.commit(Block::Raw(format!("↻ {module_id} continues: {content}")));
            }
            // Abandoned by the host: settle back to idle. Matched by id, so a
            // notice for an older proposal leaves a newer gap open.
            EventMsg::AutoContinuationDropped {
                submission_id,
                module_id,
                detail,
                ..
            } => {
                if self.continuation_pending.as_deref() == Some(submission_id.as_str()) {
                    self.continuation_pending = None;
                    self.commit(Block::Raw(format!("↻ {module_id} stopped: {detail}")));
                }
            }
            // The only sender is this terminal, which already shows what it sent.
            EventMsg::UserMessage(_) => {}
            // This terminal cannot answer a tool's question yet.
            EventMsg::ApprovalRequested(_) => {}
        }
        self.follow_model_list();
    }

    /// Commit finished web searches as rows, oldest first.
    fn commit_searches(&mut self, searches: impl IntoIterator<Item = Search>) {
        for search in searches {
            self.commit(Block::WebSearch {
                action: search.action,
                failed: search.failed,
                duration: search.took,
            });
        }
    }

    /// Record `whole` as the latest reply, unless it says nothing (a step
    /// that only called tools).
    fn keep_reply(&mut self, whole: String) {
        if !whole.trim().is_empty() {
            self.last_reply = Some(whole);
        }
    }

    /// Settle the current operation. The enum's states carry their own
    /// data, so nothing is reset field-by-field.
    fn finish(&mut self, how: Finish) {
        match std::mem::replace(&mut self.op, Operation::Idle(Some(how))) {
            // Nothing of ours in flight. A failure is still the outcome the
            // transcript shows last (a continuation that never started);
            // any other event leaves the one on record.
            idle @ Operation::Idle(_) => {
                if !matches!(how, Finish::Error) {
                    self.op = idle;
                }
            }
            Operation::Turn(mut t) => {
                // A search that ended stays on the record; one cut short
                // goes with the turn, like a running tool.
                let ended = t.searches.finish();
                self.commit_searches(ended);
                // Flush any streamed text that never got a final message.
                self.keep_reply(t.stream.whole(""));
                if let Some(leftover) = t.stream.finalize(String::new()) {
                    self.commit(Block::Assistant(leftover));
                }
                if matches!(how, Finish::Aborted) {
                    self.commit(Block::Stopped("· Interrupted".to_string()));
                }
            }
            // A settled compaction reports its outcome: the `Compacted`
            // notice already covers success, an error note is its own
            // outcome, and the silent endings get a line of their own.
            Operation::Compact(c) => match how {
                Finish::Error => {}
                _ if c.interrupted => {
                    // Cancelled, whichever event the core settled it with.
                    self.op = Operation::Idle(Some(Finish::Aborted));
                    self.commit(Block::Raw("· Compaction cancelled".to_string()));
                }
                _ if !c.saw_result => {
                    self.commit(Block::Raw("· Nothing to compact yet".to_string()));
                }
                _ => {}
            },
        }
    }

    /// Exit cuts a running turn short and no settling event follows: commit
    /// what it streamed, so the last frame prints it before the tail goes.
    pub(in crate::tui) fn settle_for_exit(&mut self) {
        if matches!(self.op, Operation::Turn(_)) {
            self.finish(Finish::Aborted);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::test_support::*;
    use super::super::Status;
    use super::Operation;
    use super::*;
    use crossterm::event::KeyCode;

    // ── core-event folding ──

    /// A usage limit commits our own note, not the server's sentence.
    #[tokio::test]
    async fn a_usage_limit_error_commits_the_limit_note() {
        let mut app = mk();
        app.on_core_event(ev(
            "x",
            EventMsg::Error {
                message: "usage limit reached: Subscription weekly limit is exhausted.".into(),
                error_code: "llm.usage_limit_reached".into(),
                params: serde_json::json!({ "resets_at": null }),
            },
        ));
        assert!(matches!(
            app.transcript.blocks().last(),
            Some(Block::Stopped(t)) if t.starts_with("You've reached your usage limit.")
        ));
    }

    /// A submitted prompt commits a User block, marks the turn running, and the
    /// streamed reply commits an Assistant block on TurnComplete.
    #[tokio::test]
    async fn submit_streams_and_commits_a_reply() {
        let mut app = mk();
        typ(&mut app, "hello");
        app.on_term_event(k(KeyCode::Enter));
        assert!(app.op.is_active());
        assert!(matches!(app.transcript.blocks(), [Block::Banner, Block::User(t)] if t == "hello"));
        let id = turn_id(&app).expect("turn id tracked");

        app.on_core_event(ev(&id, EventMsg::TurnStarted));
        app.on_core_event(ev(
            &id,
            EventMsg::AgentMessageDelta {
                delta: "hi ".into(),
            },
        ));
        app.on_core_event(ev(
            &id,
            EventMsg::AgentMessageDelta {
                delta: "there".into(),
            },
        ));
        app.on_core_event(ev(
            &id,
            EventMsg::AgentMessage {
                text: "hi there".into(),
                response_id: None,
            },
        ));
        app.on_core_event(ev(&id, EventMsg::TurnComplete));
        assert!(!app.op.is_active());
        assert!(app
            .transcript
            .blocks()
            .iter()
            .any(|b| matches!(b, Block::Assistant(t) if t == "hi there")));
    }

    /// The pending messages' text, as the live region paints it.
    fn live_text(app: &App) -> String {
        app.live_lines_capped(80, usize::MAX)
            .iter()
            .flat_map(|l| l.spans.iter().map(|s| s.content.to_string()))
            .collect()
    }

    /// One event of the provider web search `item`.
    fn search(item: &str, status: &str, action: Option<serde_json::Value>) -> EventMsg {
        EventMsg::WebSearchCall {
            item_id: item.into(),
            output_index: 0,
            status: status.into(),
            action,
        }
    }

    fn delta(text: &str) -> EventMsg {
        EventMsg::AgentMessageDelta { delta: text.into() }
    }

    /// A web search splits the reply where it fell: the text before it is
    /// its own paragraph, the search is one row however often it reported,
    /// and the final message (the pieces joined with nothing between them)
    /// adds only the text after it.
    #[tokio::test]
    async fn a_web_search_lands_between_the_text_around_it() {
        let mut app = mk();
        typ(&mut app, "who");
        app.on_term_event(k(KeyCode::Enter));
        let id = turn_id(&app).expect("turn id tracked");
        app.on_core_event(ev(&id, delta("Searching.")));

        app.on_core_event(ev(&id, search("ws_1", "in_progress", None)));
        app.on_core_event(ev(&id, search("ws_1", "searching", None)));
        assert!(matches!(
            app.transcript.blocks().last(),
            Some(Block::Assistant(t)) if t == "Searching."
        ));
        let live = live_text(&app);
        assert!(live.contains("○ Web search"), "running row: {live:?}");
        assert!(
            live.contains("Searching the web…"),
            "working line: {live:?}"
        );

        // A bare `completed` precedes the finished item: the row waits for
        // what it looked for, but no longer reads as searching.
        app.on_core_event(ev(&id, search("ws_1", "completed", None)));
        let live = live_text(&app);
        assert!(live.contains("● Web search") && live.contains("Working…"));
        let action = serde_json::json!({"type": "search", "query": "michael telloyan"});
        app.on_core_event(ev(&id, search("ws_1", "completed", Some(action.clone()))));
        // Repeated after the item, it adds nothing.
        app.on_core_event(ev(&id, search("ws_1", "completed", None)));
        assert!(!live_text(&app).contains("Web search"));

        app.on_core_event(ev(&id, delta("**Answer.**")));
        app.on_core_event(ev(
            &id,
            EventMsg::AgentMessage {
                text: "Searching.**Answer.**".into(),
                response_id: None,
            },
        ));
        app.on_core_event(ev(&id, EventMsg::TurnComplete));
        match app.transcript.blocks() {
            [Block::Banner, Block::User(_), Block::Assistant(before), Block::WebSearch {
                action: found,
                failed: false,
                duration: Some(_),
            }, Block::Assistant(after)] => {
                assert_eq!(before, "Searching.");
                assert_eq!(found.as_ref(), Some(&action));
                assert_eq!(after, "**Answer.**");
            }
            other => panic!("unexpected transcript: {} blocks", other.len()),
        }
    }

    /// A provider that reports no action, and only the finished item, still
    /// gets its row, above the text that follows it. A search cut short by
    /// an interrupt leaves none.
    #[tokio::test]
    async fn a_search_without_details_settles_when_the_reply_moves_on() {
        let mut app = mk();
        typ(&mut app, "who");
        app.on_term_event(k(KeyCode::Enter));
        let id = turn_id(&app).expect("turn id tracked");
        app.on_core_event(ev(&id, search("ws_1", "completed", None)));
        assert!(live_text(&app).contains("● Web search"));
        app.on_core_event(ev(&id, delta("Answer.")));
        assert!(matches!(
            app.transcript.blocks().last(),
            Some(Block::WebSearch {
                action: None,
                failed: false,
                ..
            })
        ));

        app.on_core_event(ev(&id, search("ws_2", "in_progress", None)));
        app.on_core_event(ev(&id, EventMsg::TurnAborted));
        match app.transcript.blocks() {
            [.., Block::WebSearch { .. }, Block::Assistant(text), Block::Stopped(note)] => {
                assert_eq!(text, "Answer.");
                assert_eq!(note, "· Interrupted");
            }
            other => panic!("unexpected transcript: {} blocks", other.len()),
        }
    }

    /// A message sent mid-turn waits in the live region and lands after the
    /// tool the turn was running, where the model reads it. The turn keeps
    /// its id, so its own terminal event still settles it.
    #[tokio::test]
    async fn a_steered_message_lands_where_the_turn_reads_it() {
        let mut app = mk();
        typ(&mut app, "first");
        app.on_term_event(k(KeyCode::Enter));
        let turn_id = app.op.turn().unwrap().id.clone();
        app.on_core_event(ev(
            &turn_id,
            EventMsg::ToolCallBegin {
                call_id: "c1".into(),
                tool: "bash".into(),
                args: r#"{"command":"sleep 5"}"#.into(),
            },
        ));

        typ(&mut app, "second");
        app.on_term_event(k(KeyCode::Enter));
        assert!(app.composer.text.is_empty());
        assert!(matches!(app.transcript.blocks().last(), Some(Block::User(t)) if t == "first"));
        assert!(live_text(&app).contains("second"));

        app.on_core_event(ev(
            &turn_id,
            EventMsg::ToolCallEnd {
                call_id: "c1".into(),
                output: "exit code 0".into(),
                exit_code: Some(0),
                images: Vec::new(),
            },
        ));
        let id = app.steering[0].0.clone();
        app.on_core_event(ev(
            &turn_id,
            EventMsg::QueueMessageState {
                client_message_id: id,
                state: QueueMessageState::Steered,
            },
        ));
        let blocks = app.transcript.blocks();
        assert!(matches!(&blocks[blocks.len() - 2], Block::Tool { .. }));
        assert!(matches!(blocks.last(), Some(Block::User(t)) if t == "second"));
        assert!(!live_text(&app).contains("second"));
        assert_eq!(app.op.turn().unwrap().id, turn_id);

        app.on_core_event(ev(&turn_id, EventMsg::TurnComplete));
        assert!(!app.op.is_active());
    }

    /// A message the finishing turn could not take waits through `Queued`
    /// and lands ahead of the turn it starts.
    #[tokio::test]
    async fn a_queued_message_lands_ahead_of_its_own_turn() {
        let mut app = mk();
        typ(&mut app, "first");
        app.on_term_event(k(KeyCode::Enter));
        let turn_id = app.op.turn().unwrap().id.clone();
        typ(&mut app, "second");
        app.on_term_event(k(KeyCode::Enter));
        let id = app.steering[0].0.clone();
        let queue = |state| {
            ev(
                "next",
                EventMsg::QueueMessageState {
                    client_message_id: id.clone(),
                    state,
                },
            )
        };

        app.on_core_event(queue(QueueMessageState::Queued));
        app.on_core_event(ev(&turn_id, EventMsg::TurnComplete));
        assert!(matches!(app.transcript.blocks().last(), Some(Block::User(t)) if t == "first"));
        assert!(live_text(&app).contains("second"));

        // Still busy while it waits: a respawn would drop it, and a new
        // prompt must wait behind it rather than become the tracked turn.
        app.composer.set("/clear".to_string());
        app.submit();
        assert_eq!(app.take_request(), None);
        typ(&mut app, "third");
        app.on_term_event(k(KeyCode::Enter));
        assert_eq!(app.steering.len(), 2);
        assert!(!app.op.is_active());

        app.on_core_event(queue(QueueMessageState::Submitted));
        app.on_core_event(ev("next", EventMsg::TurnStarted));
        assert!(matches!(app.transcript.blocks().last(), Some(Block::User(t)) if t == "second"));
        assert_eq!(app.steering.len(), 1, "third waits for its own outcome");
        assert_eq!(app.op.turn().unwrap().id, "next");
    }

    /// A relaunch resuming the session must not resend an id the core already
    /// accepted: it would drop the message and leave it waiting forever.
    #[tokio::test]
    async fn mid_turn_ids_differ_across_launches() {
        let ids: Vec<String> = (0..2)
            .map(|_| {
                let mut app = mk();
                typ(&mut app, "first");
                app.on_term_event(k(KeyCode::Enter));
                typ(&mut app, "second");
                app.on_term_event(k(KeyCode::Enter));
                app.steering[0].0.clone()
            })
            .collect();
        assert_ne!(ids[0], ids[1]);
    }

    /// Streamed paragraphs commit incrementally at blank-line boundaries;
    /// the final message commits only the remainder — nothing lands twice.
    #[tokio::test]
    async fn stream_commits_paragraphs_incrementally_without_duplication() {
        let mut app = mk();
        app.on_core_event(ev("s", EventMsg::TurnStarted));
        app.on_core_event(ev(
            "s",
            EventMsg::AgentMessageDelta {
                delta: "first para\n\nsecond ".into(),
            },
        ));
        assert!(
            app.transcript
                .blocks()
                .iter()
                .any(|b| matches!(b, Block::Assistant(t) if t == "first para")),
            "finished paragraph committed mid-stream"
        );
        assert_eq!(
            app.op.turn().unwrap().stream.live,
            "second ",
            "unfinished tail stays live"
        );

        app.on_core_event(ev(
            "s",
            EventMsg::AgentMessageDelta {
                delta: "half\n\ntail".into(),
            },
        ));
        app.on_core_event(ev(
            "s",
            EventMsg::AgentMessage {
                text: "first para\n\nsecond half\n\ntail".into(),
                response_id: None,
            },
        ));
        app.on_core_event(ev("s", EventMsg::TurnComplete));

        let texts: Vec<&String> = app
            .transcript
            .blocks()
            .iter()
            .filter_map(|b| match b {
                Block::Assistant(t) => Some(t),
                _ => None,
            })
            .collect();
        assert_eq!(texts, ["first para", "second half", "tail"]);
    }

    /// A busy-rejection Error carries the REJECTED submission id: it must
    /// surface but must NOT settle the in-flight turn.
    #[tokio::test]
    async fn foreign_error_does_not_finish_active_turn() {
        let mut app = mk();
        typ(&mut app, "prompt");
        app.on_term_event(k(KeyCode::Enter));
        let id = turn_id(&app).unwrap();
        app.on_core_event(ev(&id, EventMsg::TurnStarted));

        app.on_core_event(ev(
            &format!("{id}-other"),
            EventMsg::Error {
                message: "busy: a turn is already running".into(),
                error_code: "turn_busy".into(),
                params: serde_json::json!({}),
            },
        ));
        assert!(app.op.is_active(), "foreign error must not reset the turn");
        assert!(app
            .transcript
            .blocks()
            .iter()
            .any(|b| matches!(b, Block::Raw(t) if t.contains("busy"))));

        app.on_core_event(ev(&id, EventMsg::TurnComplete));
        assert!(!app.op.is_active());
    }

    /// An empty final AgentMessage after non-empty deltas commits the streamed
    /// text instead of discarding it.
    #[tokio::test]
    async fn empty_final_message_flushes_streamed_text() {
        let mut app = mk();
        app.on_core_event(ev("s", EventMsg::TurnStarted));
        app.on_core_event(ev(
            "s",
            EventMsg::AgentMessageDelta {
                delta: "streamed".into(),
            },
        ));
        app.on_core_event(ev(
            "s",
            EventMsg::AgentMessage {
                text: "  ".into(),
                response_id: None,
            },
        ));
        assert!(app
            .transcript
            .blocks()
            .iter()
            .any(|b| matches!(b, Block::Assistant(t) if t == "streamed")));
    }

    /// StreamRetry drops the partial streamed text (the retry re-streams it)
    /// and reports progress on the working line only — no scrollback noise.
    #[tokio::test]
    async fn stream_retry_clears_partial_text_and_sets_status() {
        let mut app = mk();
        app.on_core_event(ev("s", EventMsg::TurnStarted));
        app.on_core_event(ev(
            "s",
            EventMsg::AgentMessageDelta {
                delta: "partial".into(),
            },
        ));
        app.on_core_event(ev(
            "s",
            EventMsg::StreamRetry {
                attempt: 1,
                max_attempts: Some(5),
                message: "stream error".into(),
            },
        ));
        assert!(
            app.op.turn().unwrap().stream.live.is_empty(),
            "partial text must be dropped"
        );
        assert_eq!(
            app.op.turn().unwrap().activity().as_deref(),
            Some("Reconnecting 1/5")
        );
        assert!(
            matches!(app.transcript.blocks(), [Block::Banner]),
            "a recoverable hiccup adds nothing to scrollback"
        );
        assert!(app.op.is_active(), "the turn is still in flight");

        // The retried stream delivering again retracts the reconnect status.
        app.on_core_event(ev(
            "s",
            EventMsg::AgentMessageDelta {
                delta: "partial again".into(),
            },
        ));
        assert_eq!(
            app.op.turn().unwrap().activity(),
            None,
            "a recovered stream must not keep reading as reconnecting"
        );
        assert_eq!(app.op.turn().unwrap().stream.live, "partial again");
    }

    /// An auto-continuation commits an attributed notice — never a User
    /// block — so a module-authored turn can't read as user-typed text.
    #[tokio::test]
    async fn auto_continuation_commits_attributed_notice() {
        let mut app = mk();
        app.on_core_event(ev("s", EventMsg::TurnStarted));
        app.on_core_event(ev("s", EventMsg::TurnComplete));
        app.on_core_event(ev(
            "s",
            EventMsg::AutoContinuation {
                submission_id: "sub-9".into(),
                module_id: "@test/goal".into(),
                content: "keep going".into(),
            },
        ));
        assert!(app.transcript.blocks().iter().any(
            |b| matches!(b, Block::Raw(t) if t.contains("@test/goal") && t.contains("keep going"))
        ));
        assert!(
            !app.transcript
                .blocks()
                .iter()
                .any(|b| matches!(b, Block::User(_))),
            "the continuation must not render as a user message"
        );
    }

    /// The session is not idle between a completed turn and the continuation
    /// it announced: `/clear` (which would replace the conversation and leave
    /// the old one working unseen) must still be refused in that gap, and the
    /// continuation's TurnStarted closes it.
    #[tokio::test]
    async fn an_announced_continuation_keeps_the_session_non_idle() {
        let mut app = mk();
        app.on_core_event(ev("s1", EventMsg::TurnStarted));
        app.on_core_event(ev(
            "s1",
            EventMsg::AutoContinuation {
                submission_id: "sub-9".into(),
                module_id: "@test/goal".into(),
                content: "keep going".into(),
            },
        ));
        app.on_core_event(ev("s1", EventMsg::TurnComplete));

        assert!(!app.op.is_active(), "the completed turn did settle");
        assert!(
            app.continuation_pending.is_some(),
            "but the session is not idle"
        );
        app.composer.set("/clear".to_string());
        app.submit();
        assert!(
            app.transcript
                .blocks()
                .iter()
                .any(|b| matches!(b, Block::Raw(t) if t.contains("A response is running"))),
            "/clear must be refused while a continuation is pending"
        );
        assert_eq!(app.request, None, "the conversation was not replaced");

        // A user message queued ahead of the continuation runs FIRST by
        // design. Its turn must not be mistaken for the continuation's, or
        // the gap would close while the continuation is still queued.
        app.on_core_event(ev("sub-user", EventMsg::TurnStarted));
        assert!(
            app.continuation_pending.is_some(),
            "a user turn starting first does not close the continuation's gap"
        );
        app.on_core_event(ev("sub-user", EventMsg::TurnComplete));

        // Only its own turn closes it.
        app.on_core_event(ev("sub-9", EventMsg::TurnStarted));
        assert!(app.continuation_pending.is_none(), "the gap closed");
        assert!(app.op.is_active());
    }

    /// A foreign error must not make the session look idle while the
    /// continuation is still queued and about to start — only its own error
    /// ends it.
    #[tokio::test]
    async fn a_foreign_error_does_not_end_a_pending_continuation() {
        let mut app = mk();
        app.on_core_event(ev("s1", EventMsg::TurnStarted));
        app.on_core_event(ev(
            "s1",
            EventMsg::AutoContinuation {
                submission_id: "sub-9".into(),
                module_id: "@test/goal".into(),
                content: "keep going".into(),
            },
        ));
        app.on_core_event(ev("s1", EventMsg::TurnComplete));

        app.on_core_event(ev(
            "sub-other",
            EventMsg::Error {
                message: "busy: a turn is already running".into(),
                error_code: "turn_busy".into(),
                params: serde_json::json!({}),
            },
        ));
        assert!(
            app.continuation_pending.is_some(),
            "a foreign error leaves the continuation pending"
        );
        assert_eq!(app.status(), Status::Working);

        app.on_core_event(ev(
            "sub-9",
            EventMsg::Error {
                message: "engine failed to start".into(),
                error_code: "engine.wasm.start".into(),
                params: serde_json::json!({}),
            },
        ));
        assert!(app.continuation_pending.is_none(), "its own error ends it");
        assert_eq!(
            app.status(),
            Status::Error,
            "not the done of the turn before"
        );
    }

    /// A dropped continuation settles the gap, and the notice is matched by
    /// id — a supersede notice for an OLDER continuation must not clear the
    /// gap the newer one just opened.
    #[tokio::test]
    async fn a_dropped_continuation_settles_only_its_own_gap() {
        let mut app = mk();
        app.on_core_event(ev("s1", EventMsg::TurnStarted));
        app.on_core_event(ev(
            "s1",
            EventMsg::AutoContinuation {
                submission_id: "sub-9".into(),
                module_id: "@test/goal".into(),
                content: "keep going".into(),
            },
        ));
        app.on_core_event(ev("s1", EventMsg::TurnComplete));

        // A drop for a DIFFERENT (older, superseded) continuation.
        app.on_core_event(ev(
            "s0",
            EventMsg::AutoContinuationDropped {
                submission_id: "sub-1".into(),
                module_id: "@test/goal".into(),
                interrupted: false,
                detail: "superseded by a newer proposal".into(),
            },
        ));
        assert!(
            app.continuation_pending.is_some(),
            "an older drop must not close the newer gap"
        );

        app.on_core_event(ev(
            "s1",
            EventMsg::AutoContinuationDropped {
                submission_id: "sub-9".into(),
                module_id: "@test/goal".into(),
                interrupted: true,
                detail: "the turn was interrupted".into(),
            },
        ));
        assert!(
            app.continuation_pending.is_none(),
            "its own drop settles it"
        );
        assert!(app
            .transcript
            .blocks()
            .iter()
            .any(|b| matches!(b, Block::Raw(t) if t.contains("stopped"))));
    }

    /// Esc during the gap must reach the CORE — clearing the local flag alone
    /// would leave the queued continuation to start anyway. The host closes
    /// the gap in response, via `AutoContinuationDropped`.
    #[tokio::test]
    async fn interrupt_during_the_continuation_gap_returns_to_idle() {
        let mut app = mk();
        app.on_core_event(ev("s1", EventMsg::TurnStarted));
        app.on_core_event(ev(
            "s1",
            EventMsg::AutoContinuation {
                submission_id: "sub-9".into(),
                module_id: "@test/goal".into(),
                content: "keep going".into(),
            },
        ));
        app.on_core_event(ev("s1", EventMsg::TurnComplete));
        assert!(app.continuation_pending.is_some());

        // Esc must take the INTERRUPT branch. Its observable signature is
        // that the draft is not armed for a clear; the idle branch would
        // arm it (and, in the regression this pins, silently let the
        // continuation start).
        typ(&mut app, "draft I am keeping");
        app.on_term_event(k(KeyCode::Esc));
        assert!(
            !app.clear_armed,
            "Esc interrupted rather than falling through to the idle branch"
        );
        assert_eq!(app.composer.text, "draft I am keeping");
        assert!(
            app.continuation_pending.is_some(),
            "the host, not the UI, closes the gap — via AutoContinuationDropped"
        );

        // Ctrl+C likewise interrupts instead of arming a quit.
        app.composer.reset();
        app.on_term_event(ctrl('c'));
        assert!(
            !app.exit_armed,
            "Ctrl+C interrupted the continuation rather than arming an exit"
        );

        // The host answers, and only then does the UI settle.
        app.on_core_event(ev(
            "s1",
            EventMsg::AutoContinuationDropped {
                submission_id: "sub-9".into(),
                module_id: "@test/goal".into(),
                interrupted: true,
                detail: "the turn was interrupted".into(),
            },
        ));
        assert!(app.continuation_pending.is_none());
        assert!(!app.op.is_active());
    }

    /// TurnAborted settles the turn and notes the interrupt.
    #[tokio::test]
    async fn abort_settles_and_notes_interrupt() {
        let mut app = mk();
        app.on_core_event(ev("s", EventMsg::TurnStarted));
        app.on_core_event(ev("s", EventMsg::TurnAborted));
        assert!(!app.op.is_active());
        assert!(app
            .transcript
            .blocks()
            .iter()
            .any(|b| matches!(b, Block::Stopped(t) if t.contains("Interrupted"))));
    }

    // ── tool-call + compaction folding ──

    /// A begin→end pair commits ONE Tool block carrying the tool, args, and
    /// exit code; the working line names the running tool in between.
    #[tokio::test]
    async fn tool_call_pair_commits_one_block() {
        let mut app = mk();
        app.on_core_event(ev("s", EventMsg::TurnStarted));
        app.on_core_event(ev(
            "s",
            EventMsg::ToolCallBegin {
                call_id: "c1".into(),
                tool: "bash".into(),
                args: r#"{"command":"git status"}"#.into(),
            },
        ));
        assert_eq!(
            app.op.turn().unwrap().activity().as_deref(),
            Some("Running command")
        );
        assert!(
            matches!(app.transcript.blocks(), [Block::Banner]),
            "not committed until it ends"
        );

        app.on_core_event(ev(
            "s",
            EventMsg::ToolCallEnd {
                call_id: "c1".into(),
                output: "clean".into(),
                exit_code: Some(0),
                images: Vec::new(),
            },
        ));
        assert!(app.op.turn().unwrap().activity().is_none());
        match app.transcript.blocks() {
            [Block::Banner, Block::Tool {
                tool,
                args,
                output,
                is_error,
                ..
            }] => {
                assert_eq!(tool, "bash");
                assert_eq!(args, r#"{"command":"git status"}"#);
                assert_eq!(output, "clean");
                assert!(!is_error);
            }
            other => panic!("expected one Tool block, got {} blocks", other.len()),
        }
    }

    /// A nonzero exit marks the tool block as an error.
    #[tokio::test]
    async fn nonzero_exit_is_an_error_block() {
        let mut app = mk();
        app.on_core_event(ev("s", EventMsg::TurnStarted));
        app.on_core_event(ev(
            "s",
            EventMsg::ToolCallBegin {
                call_id: "c1".into(),
                tool: "bash".into(),
                args: "{}".into(),
            },
        ));
        app.on_core_event(ev(
            "s",
            EventMsg::ToolCallEnd {
                call_id: "c1".into(),
                output: "boom".into(),
                exit_code: Some(2),
                images: Vec::new(),
            },
        ));
        assert!(matches!(
            app.transcript.blocks(),
            [Block::Banner, Block::Tool { is_error: true, .. }]
        ));
    }

    /// Calls commit as they finish and are numbered as they started; a later
    /// turn's calls are numbered after them.
    #[tokio::test]
    async fn calls_are_numbered_as_they_start() {
        let mut app = mk();
        let begin = |app: &mut App, id: &str| {
            app.on_core_event(ev(
                "s",
                EventMsg::ToolCallBegin {
                    call_id: id.into(),
                    tool: "bash".into(),
                    args: "{}".into(),
                },
            ));
        };
        let end = |app: &mut App, id: &str| {
            app.on_core_event(ev(
                "s",
                EventMsg::ToolCallEnd {
                    call_id: id.into(),
                    output: id.into(),
                    exit_code: Some(0),
                    images: Vec::new(),
                },
            ));
        };
        app.on_core_event(ev("s", EventMsg::TurnStarted));
        begin(&mut app, "a");
        begin(&mut app, "b");
        end(&mut app, "b");
        end(&mut app, "a");
        app.on_core_event(ev("s", EventMsg::TurnComplete));
        app.on_core_event(ev("s", EventMsg::TurnStarted));
        begin(&mut app, "c");
        end(&mut app, "c");

        let calls: Vec<(&str, usize)> = app
            .transcript
            .blocks()
            .iter()
            .filter_map(|block| match block {
                Block::Tool { output, seq, .. } => Some((output.as_str(), *seq)),
                _ => None,
            })
            .collect();
        assert_eq!(calls, [("b", 1), ("a", 0), ("c", 2)]);
    }

    /// An unmatched ToolCallEnd (no matching begin) is ignored, not panicked.
    #[tokio::test]
    async fn unmatched_tool_end_is_ignored() {
        let mut app = mk();
        app.on_core_event(ev(
            "s",
            EventMsg::ToolCallEnd {
                call_id: "ghost".into(),
                output: "x".into(),
                exit_code: Some(0),
                images: Vec::new(),
            },
        ));
        assert!(matches!(app.transcript.blocks(), [Block::Banner]));
    }

    /// Compaction commits a quiet notice line.
    #[tokio::test]
    async fn compaction_notes_token_counts() {
        let mut app = mk();
        app.on_core_event(ev(
            "s",
            EventMsg::Compacted {
                tokens_before: 4200,
                tokens_after: 500,
            },
        ));
        assert!(app
            .transcript
            .blocks()
            .iter()
            .any(|b| matches!(b, Block::Raw(t) if t.contains("4200") && t.contains("500"))));
    }

    // ── compaction lifecycle ──

    /// A successful compaction settles with only the tokens notice.
    ///
    /// `/compact` tracks like a turn; the Compacted event plus TurnComplete
    /// end it with no extra outcome line.
    #[tokio::test]
    async fn compaction_success_settles_with_the_tokens_notice() {
        let mut app = mk();
        app.on_core_event(ev(
            "seed",
            EventMsg::TokenUsage {
                context_tokens: 5_000,
                context_window: 120_000,
                compact_limit: 100_000,
                last_output_tokens: 0,
                total_input_tokens: 5_000,
                total_output_tokens: 0,
                total_cached_input_tokens: 0,
            },
        ));
        app.composer.set("/compact".to_string());
        app.submit();
        assert!(
            matches!(app.op, Operation::Compact(_)),
            "tracked like a turn"
        );
        let id = turn_id(&app).unwrap();
        app.on_core_event(ev(
            &id,
            EventMsg::Compacted {
                tokens_before: 4000,
                tokens_after: 400,
            },
        ));
        app.on_core_event(ev(&id, EventMsg::TurnComplete));
        assert!(!app.op.is_active());
        let notes: Vec<&String> = app
            .transcript
            .blocks()
            .iter()
            .filter_map(|b| match b {
                Block::Raw(t) => Some(t),
                _ => None,
            })
            .collect();
        assert!(notes.iter().any(|t| t.contains("4000")));
        assert!(!notes.iter().any(|t| t.contains("Nothing to compact")));
        assert!(!notes.iter().any(|t| t.contains("cancelled")));
    }

    /// A fold with nothing to do says so.
    ///
    /// The core answers TurnComplete with no Compacted event; the UI reports
    /// it instead of leaving the start note dangling.
    #[tokio::test]
    async fn compaction_without_result_reports_nothing_to_compact() {
        let mut app = mk();
        app.on_core_event(ev(
            "seed",
            EventMsg::TokenUsage {
                context_tokens: 5_000,
                context_window: 120_000,
                compact_limit: 100_000,
                last_output_tokens: 0,
                total_input_tokens: 5_000,
                total_output_tokens: 0,
                total_cached_input_tokens: 0,
            },
        ));
        app.composer.set("/compact".to_string());
        app.submit();
        let id = turn_id(&app).unwrap();
        app.on_core_event(ev(&id, EventMsg::TurnComplete));
        assert!(app
            .transcript
            .blocks()
            .iter()
            .any(|b| matches!(b, Block::Raw(t) if t.contains("Nothing to compact"))));
    }

    /// Esc during compaction reports the cancel.
    ///
    /// The core answers TurnComplete (not TurnAborted) for a cancelled
    /// compaction; the outcome note says cancelled.
    #[tokio::test]
    async fn compaction_cancel_reports_cancelled() {
        let mut app = mk();
        app.on_core_event(ev(
            "seed",
            EventMsg::TokenUsage {
                context_tokens: 5_000,
                context_window: 120_000,
                compact_limit: 100_000,
                last_output_tokens: 0,
                total_input_tokens: 5_000,
                total_output_tokens: 0,
                total_cached_input_tokens: 0,
            },
        ));
        app.composer.set("/compact".to_string());
        app.submit();
        let id = turn_id(&app).unwrap();
        app.on_term_event(k(KeyCode::Esc));
        app.on_core_event(ev(&id, EventMsg::TurnComplete));
        assert!(app
            .transcript
            .blocks()
            .iter()
            .any(|b| matches!(b, Block::Raw(t) if t.contains("Compaction cancelled"))));
        assert!(!app
            .transcript
            .blocks()
            .iter()
            .any(|b| matches!(b, Block::Raw(t) if t.contains("Nothing to compact"))));
        assert_eq!(app.status(), Status::Idle);
    }

    /// A compaction error surfaces as the error note alone.
    ///
    /// No misleading "Nothing to compact" tail follows it.
    #[tokio::test]
    async fn compaction_error_reports_only_the_error() {
        let mut app = mk();
        app.on_core_event(ev(
            "seed",
            EventMsg::TokenUsage {
                context_tokens: 5_000,
                context_window: 120_000,
                compact_limit: 100_000,
                last_output_tokens: 0,
                total_input_tokens: 5_000,
                total_output_tokens: 0,
                total_cached_input_tokens: 0,
            },
        ));
        app.composer.set("/compact".to_string());
        app.submit();
        let id = turn_id(&app).unwrap();
        app.on_core_event(ev(
            &id,
            EventMsg::Error {
                message: "compaction produced an empty summary".into(),
                error_code: "compaction".into(),
                params: serde_json::json!({}),
            },
        ));
        assert!(!app.op.is_active());
        assert!(app
            .transcript
            .blocks()
            .iter()
            .any(|b| matches!(b, Block::Stopped(t) if t.contains("empty summary"))));
        assert!(!app
            .transcript
            .blocks()
            .iter()
            .any(|b| matches!(b, Block::Raw(t) if t.contains("Nothing to compact"))));
    }

    /// A prompt sent during a compaction is sent (the core queues it) and
    /// waits in the live region; the compaction stays the running operation.
    #[tokio::test]
    async fn submit_during_compaction_is_sent_and_keeps_the_compaction() {
        let mut app = mk();
        app.on_core_event(ev(
            "seed",
            EventMsg::TokenUsage {
                context_tokens: 5_000,
                context_window: 120_000,
                compact_limit: 100_000,
                last_output_tokens: 0,
                total_input_tokens: 5_000,
                total_output_tokens: 0,
                total_cached_input_tokens: 0,
            },
        ));
        app.composer.set("/compact".to_string());
        app.submit();
        app.composer.set("another prompt".to_string());
        app.submit();
        assert!(app.composer.text.is_empty());
        assert!(matches!(app.op, Operation::Compact(_)));
        assert!(live_text(&app).contains("another prompt"));
    }

    /// The TokenUsage event records the core's context signal on the app.
    #[tokio::test]
    async fn token_usage_updates_the_context_signal() {
        let mut app = mk();
        assert_eq!(app.context_tokens, None);
        app.on_core_event(ev(
            "s",
            EventMsg::TokenUsage {
                context_tokens: 42_000,
                context_window: 120_000,
                compact_limit: 100_000,
                last_output_tokens: 10,
                total_input_tokens: 42_000,
                total_output_tokens: 10,
                total_cached_input_tokens: 0,
            },
        ));
        assert_eq!(app.context_tokens, Some(42_000));
    }

    /// If the core settles a cancelled compaction with TurnAborted, the
    /// outcome note stands alone — no generic "[interrupted]" tag doubles it.
    #[tokio::test]
    async fn aborted_compaction_reports_only_the_cancel_note() {
        let mut app = mk();
        app.on_core_event(ev(
            "seed",
            EventMsg::TokenUsage {
                context_tokens: 5_000,
                context_window: 120_000,
                compact_limit: 100_000,
                last_output_tokens: 0,
                total_input_tokens: 5_000,
                total_output_tokens: 0,
                total_cached_input_tokens: 0,
            },
        ));
        app.composer.set("/compact".to_string());
        app.submit();
        let id = turn_id(&app).unwrap();
        app.on_term_event(k(KeyCode::Esc));
        app.on_core_event(ev(&id, EventMsg::TurnAborted));
        assert!(app
            .transcript
            .blocks()
            .iter()
            .any(|b| matches!(b, Block::Raw(t) if t.contains("Compaction cancelled"))));
        assert!(!app
            .transcript
            .blocks()
            .iter()
            .any(|b| matches!(b, Block::Stopped(t) if t.contains("· Interrupted"))));
    }

    // ── status report ──

    fn failed(id: &str) -> Event {
        ev(
            id,
            EventMsg::Error {
                message: "boom".into(),
                error_code: "internal".into(),
                params: serde_json::Value::Null,
            },
        )
    }

    /// A finished turn reads as done until the user's next key.
    #[tokio::test]
    async fn the_status_follows_a_turn_to_its_outcome() {
        let mut app = mk();
        assert_eq!(app.status(), Status::Idle);
        app.on_core_event(ev("t", EventMsg::TurnStarted));
        assert_eq!(app.status(), Status::Working);
        app.on_core_event(ev("t", EventMsg::TurnComplete));
        assert_eq!(app.status(), Status::Done);
        app.on_term_event(k(KeyCode::Char('h')));
        assert_eq!(app.status(), Status::Idle);
    }

    #[tokio::test]
    async fn a_failed_turn_reads_as_error_and_a_cancelled_one_as_idle() {
        let mut app = mk();
        app.on_core_event(ev("t", EventMsg::TurnStarted));
        app.on_core_event(failed("t"));
        assert_eq!(app.status(), Status::Error);
        app.on_term_event(k(KeyCode::Char('h')));
        assert_eq!(app.status(), Status::Idle);

        app.on_core_event(ev("u", EventMsg::TurnStarted));
        app.on_core_event(ev("u", EventMsg::TurnAborted));
        assert_eq!(app.status(), Status::Idle);
    }

    /// A queued continuation is more work, so the turn before it is not done.
    #[tokio::test]
    async fn a_pending_continuation_reads_as_working() {
        let mut app = mk();
        app.on_core_event(ev("s1", EventMsg::TurnStarted));
        app.on_core_event(ev(
            "s1",
            EventMsg::AutoContinuation {
                submission_id: "sub-9".into(),
                module_id: "@test/goal".into(),
                content: "keep going".into(),
            },
        ));
        app.on_core_event(ev("s1", EventMsg::TurnComplete));
        assert_eq!(app.status(), Status::Working);
    }

    /// The transcript shows every error, so the status does too; a stray
    /// completion is not an outcome.
    #[tokio::test]
    async fn only_an_error_changes_the_outcome_with_nothing_in_flight() {
        let mut app = mk();
        app.on_core_event(ev("stray", EventMsg::TurnComplete));
        assert_eq!(app.status(), Status::Idle);

        app.on_core_event(failed("stray"));
        assert_eq!(app.status(), Status::Error);
        app.on_core_event(ev("stray", EventMsg::TurnComplete));
        assert_eq!(app.status(), Status::Error);
    }

    // ── resumable session ──

    /// `resume` lists only sessions with a user turn, so a new session is
    /// not one to come back to until the core has recorded its first prompt.
    #[tokio::test]
    async fn a_session_is_resumable_once_a_turn_is_on_record() {
        use crate::sessions::fixture;

        let ws = tempfile::tempdir().unwrap();
        let mut app = mk_in(ws.path().to_path_buf());
        app.on_core_event(ev("t", EventMsg::TurnStarted));
        assert_eq!(app.resumable_session(), None);

        // The engine records the prompt; the index counts the turn.
        fixture::write(
            ws.path(),
            "test-session-id",
            &[fixture::message("user", "fix the flaky test")],
        );
        app.store.backfill(ws.path()).unwrap();
        app.on_core_event(ev("t", EventMsg::TurnComplete));
        assert_eq!(app.resumable_session(), Some("test-session-id"));

        // `/clear` starts a session with nothing in it yet.
        app.set_session_id("fresh-session-id".to_string());
        assert_eq!(app.resumable_session(), None);
    }

    #[tokio::test]
    async fn a_resumed_session_is_resumable_at_once() {
        let mut app = mk();
        app.show_resumed_session("reopened-session-id".to_string());
        assert_eq!(app.resumable_session(), Some("reopened-session-id"));
    }

    #[tokio::test]
    async fn exit_notes_print_resume_command_only_when_session_has_turns() {
        use sakanacode_core::agent::UiKind;

        let mut app = mk();
        assert!(app.take_exit_notes().is_empty());

        app.show_resumed_session("1786500123456-a7c3f10e".to_string());
        assert_eq!(
            app.take_exit_notes(),
            vec!["Resume this session with:\n  sakana resume a7c3f10e"]
        );

        app.store
            .opened(&app.session_id, &app.cwd, &UiKind::Cli, None, None)
            .unwrap();
        app.store.rename(&app.session_id, "bugfix").unwrap();
        assert_eq!(
            app.take_exit_notes(),
            vec!["Resume this session with:\n  sakana resume bugfix"]
        );

        app.store
            .rename(&app.session_id, "the flaky wasm hunt")
            .unwrap();
        assert_eq!(
            app.take_exit_notes(),
            vec!["Resume this session with:\n  sakana resume \"the flaky wasm hunt\""]
        );

        // Sign-out (`/logout`) populates exit_notes ahead of shutdown and
        // does not advertise resuming while signed out.
        app.exit_notes
            .push("Logged out. Key removed from this machine.".to_string());
        assert_eq!(
            app.take_exit_notes(),
            vec!["Logged out. Key removed from this machine."]
        );
    }
}
