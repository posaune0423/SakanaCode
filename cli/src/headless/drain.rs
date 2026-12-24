//! The per-turn event pump: drain ONE submitted turn to its terminal event,
//! rendering the two output modes ([`Options::json`] decides) and appending
//! every native event to the [`EventLog`]. Returns plain values — no process
//! exit, no `Conversation` teardown — so the orchestration in `headless` (and
//! a future batch mode) can reuse it per prompt.

use std::collections::HashMap;

use sakanacode_core::protocol::EventMsg;
use sakanacode_core::session::client::Conversation;
use serde_json::{json, Value};
use tokio::io::{AsyncWriteExt, Stdout};

use super::event_log::EventLog;
use super::schema::{command_execution, oneline, turn_failed, web_search, ItemIds, Metrics};
use super::Options;
use crate::web_search::{describe, Search, Searches};

/// Drain ONE submitted turn to its terminal event: `--json` emits the
/// codex-aligned lines; otherwise each settled assistant step prints to
/// stdout as one block (deltas are buffered — stdout cannot retract a
/// failed attempt) and tool notices go to stderr. Every native event is
/// appended to `log` in both modes. Returns `(exit_code, last_message,
/// metrics)` without touching the process or `convo`, so batch mode can
/// reuse it per prompt.
pub async fn drain_turn(
    convo: &mut Conversation,
    sub_id: &str,
    opts: &Options,
    out: &mut Stdout,
    log: &mut EventLog,
) -> (i32, String, Metrics) {
    let mut exit_code = 0;
    let mut saw_terminal = false;
    // The in-flight model step's streamed text; committed to stdout only
    // when the step settles, discarded when a retry abandons the attempt.
    let mut step_buffer = String::new();
    // Offsets in `step_buffer` where a web search fell between two pieces of
    // text: the final message joins the pieces with nothing between them.
    let mut breaks: Vec<usize> = Vec::new();
    let mut searches = Searches::default();
    let mut last_message = String::new();
    let mut metrics = Metrics::default();
    let mut items = ItemIds::default();
    // call_id → (item id, tool, args): the started/completed pair of a
    // command shares one item id, like codex.
    let mut open_tools: HashMap<String, (String, String, String)> = HashMap::new();

    // A continuation runs under a NEW submission id, so the chain is followed
    // by adopting that id.
    let mut current_id = sub_id.to_string();
    // The continuation the host announced, until it starts or is dropped.
    let mut awaiting_continuation: Option<String> = None;

    while let Some(ev) = convo.next_event().await {
        log.append(&ev);
        // The host abandoned the continuation it announced: the run is over.
        if let EventMsg::AutoContinuationDropped {
            submission_id,
            interrupted,
            detail,
            ..
        } = &ev.msg
        {
            if awaiting_continuation.as_deref() == Some(submission_id.as_str()) {
                // The chain stopped before completing: a failure, whatever
                // the predecessor turn did. 130 is the interrupt convention.
                exit_code = if *interrupted { 130 } else { 1 };
                let note = if *interrupted {
                    "interrupted".to_string()
                } else {
                    format!("continuation stopped: {detail}")
                };
                emit_terminal(out, opts, turn_failed(&note), &note).await;
                saw_terminal = true;
                break;
            }
            continue;
        }
        // The awaited continuation can fail before starting a turn, under an
        // id `current_id` has not adopted yet.
        if awaiting_continuation.as_deref() == Some(ev.id.as_str()) {
            if let EventMsg::Error { message, .. } = &ev.msg {
                exit_code = 1;
                emit_terminal(
                    out,
                    opts,
                    turn_failed(message),
                    &format!("error: {message}"),
                )
                .await;
                saw_terminal = true;
                break;
            }
        }
        // Only the announced continuation's own turn: a user message queued
        // ahead of it starts first, and is not the chain.
        if awaiting_continuation.as_deref() == Some(ev.id.as_str())
            && matches!(ev.msg, EventMsg::TurnStarted)
        {
            current_id = ev.id.clone();
            awaiting_continuation = None;
        }
        // Only OUR submission's events reach the payload streams. Foreign
        // ids (module-spawned subtasks, busy rejections) are recorded in the
        // log above but never rendered as this turn's output.
        if ev.id != current_id {
            continue;
        }
        // A web search is reported once: when its finished item arrives,
        // when text follows it, or when the reply or the turn ends.
        let settled = match &ev.msg {
            EventMsg::WebSearchCall {
                item_id,
                status,
                action,
                ..
            } => {
                let (first, done) = searches.on_event(item_id, status, action.clone());
                // Back-to-back searches share one break.
                if first && !step_buffer.is_empty() && breaks.last() != Some(&step_buffer.len()) {
                    breaks.push(step_buffer.len());
                }
                done.into_iter().collect()
            }
            EventMsg::AgentMessageDelta { .. } => searches.on_text(),
            EventMsg::AgentMessage { .. } | EventMsg::TurnAborted | EventMsg::Error { .. } => {
                searches.finish()
            }
            _ => Vec::new(),
        };
        report_searches(out, opts, &mut items, settled).await;
        let json_line: Option<Value> = match &ev.msg {
            EventMsg::TurnStarted => Some(json!({"type": "turn.started"})),
            // Tool-call-only steps carry an EMPTY message — skip them, or
            // they would pollute the item stream and clobber `-o`.
            EventMsg::AgentMessage { text, .. } if text.is_empty() => None,
            // The JSON item stays as stored.
            EventMsg::AgentMessage { text, .. } => Some(json!({
                "type": "item.completed",
                "item": {"id": items.next(), "type": "agent_message", "text": text},
            })),
            EventMsg::ToolCallBegin {
                call_id,
                tool,
                args,
            } => {
                let id = items.next();
                let started = json!({
                    "type": "item.started",
                    "item": command_execution(&id, tool, args, "", None),
                });
                open_tools.insert(call_id.clone(), (id, tool.clone(), args.clone()));
                Some(started)
            }
            EventMsg::ToolCallEnd {
                call_id,
                output,
                exit_code: code,
                ..
            } => {
                let (id, tool, args) = open_tools
                    .remove(call_id)
                    .unwrap_or_else(|| (items.next(), String::new(), String::new()));
                Some(json!({
                    "type": "item.completed",
                    "item": command_execution(&id, &tool, &args, output, *code),
                }))
            }
            // Informational: the core is retrying a transient API failure.
            // Not a terminal — the exit code is unaffected.
            EventMsg::StreamRetry {
                attempt,
                max_attempts,
                message,
            } => Some(json!({
                "type": "turn.retrying",
                "attempt": attempt,
                "max_attempts": max_attempts,
                "message": message,
            })),
            // The chain emits one terminal, when it settles.
            EventMsg::TurnComplete if awaiting_continuation.is_some() => None,
            EventMsg::TurnComplete => Some(metrics.turn_completed()),
            EventMsg::TurnAborted => Some(turn_failed("interrupted")),
            EventMsg::Error { message, .. } => Some(turn_failed(message)),
            _ => None,
        };
        if opts.json {
            if let Some(line) = &json_line {
                let _ = out.write_all(line.to_string().as_bytes()).await;
                let _ = out.write_all(b"\n").await;
                let _ = out.flush().await;
            }
        }
        match ev.msg {
            EventMsg::AgentMessageDelta { delta } => {
                step_buffer.push_str(&delta);
            }
            EventMsg::AgentMessage { text, .. } => {
                // Prefer the final text; fall back to the buffered deltas when
                // it is empty (e.g. a middleware rewrote the reply away). A
                // rewritten reply has no known break points.
                let streamed = std::mem::take(&mut step_buffer);
                let breaks = std::mem::take(&mut breaks);
                let stored = !text.is_empty();
                let settled = without_pragmas(&if text.trim().is_empty() || text == streamed {
                    with_breaks(streamed, &breaks)
                } else {
                    text
                });
                if !opts.json && !settled.trim().is_empty() {
                    let _ = out.write_all(settled.as_bytes()).await;
                    finish_line(out).await;
                }
                // `-o` saves what a script reads.
                if stored {
                    last_message = settled;
                }
            }
            EventMsg::ToolCallBegin { tool, args, .. } if !opts.json => {
                eprintln!("  · {tool}({})", oneline(&args));
            }
            EventMsg::ToolCallEnd {
                exit_code: Some(code),
                ..
            } if !opts.json => {
                eprintln!("  · exit {code}");
            }
            EventMsg::Compacted {
                tokens_before,
                tokens_after,
            } if !opts.json => {
                eprintln!("  · compacted {tokens_before} → {tokens_after} tokens");
            }
            EventMsg::StreamRetry {
                attempt,
                max_attempts,
                ..
            } => {
                // Drop the failed attempt's text; the retry re-streams it.
                step_buffer.clear();
                breaks.clear();
                searches.retry();
                match max_attempts {
                    _ if opts.json => {}
                    Some(max_attempts) => eprintln!("  · reconnecting {attempt}/{max_attempts}"),
                    None => eprintln!("  · reconnecting {attempt}"),
                }
            }
            EventMsg::TokenUsage {
                context_tokens,
                total_input_tokens,
                total_output_tokens,
                total_cached_input_tokens,
                ..
            } => {
                metrics.context_tokens = context_tokens;
                metrics.total_input_tokens = total_input_tokens;
                metrics.total_output_tokens = total_output_tokens;
                metrics.total_cached_input_tokens = total_cached_input_tokens;
            }
            // A module scheduled the next turn: this turn's terminal is not
            // the run's terminal.
            EventMsg::AutoContinuation { submission_id, .. } => {
                awaiting_continuation = Some(submission_id);
            }
            EventMsg::TurnComplete => {
                if awaiting_continuation.is_some() {
                    continue;
                }
                saw_terminal = true;
                break;
            }
            EventMsg::TurnAborted => {
                saw_terminal = true;
                if !opts.json {
                    // An interrupt is not a retry: whatever streamed before
                    // Esc is the reply the user saw — keep it.
                    let partial =
                        without_pragmas(&with_breaks(std::mem::take(&mut step_buffer), &breaks));
                    if !partial.trim().is_empty() {
                        let _ = out.write_all(partial.as_bytes()).await;
                        finish_line(out).await;
                    }
                    eprintln!("[interrupted]");
                }
                exit_code = 130;
                break;
            }
            EventMsg::Error { message, .. } => {
                saw_terminal = true;
                if !opts.json {
                    // The buffer belongs to the failed attempt; drop it.
                    eprintln!("error: {message}");
                }
                exit_code = 1;
                break;
            }
            _ => {}
        }
    }

    // A stream that ends without OUR terminal event is a failure, never a
    // success: exit 1 so a harness cannot score a dead run as complete.
    if !saw_terminal {
        if opts.json {
            let line = turn_failed("event stream ended without a terminal event");
            let _ = out.write_all(line.to_string().as_bytes()).await;
            let _ = out.write_all(b"\n").await;
            let _ = out.flush().await;
        } else {
            eprintln!("error: event stream ended without a terminal event");
        }
        exit_code = 1;
    }

    (exit_code, last_message, metrics)
}

/// Emit the run's one terminal: a JSON line under `--json`, else a stderr
/// note. For the chain-settling paths, which end the run outside the match.
async fn emit_terminal(out: &mut Stdout, opts: &Options, line: Value, note: &str) {
    if opts.json {
        let _ = out.write_all(line.to_string().as_bytes()).await;
        let _ = out.write_all(b"\n").await;
        let _ = out.flush().await;
    } else {
        eprintln!("[{note}]");
    }
}

/// `text` without the pragma comments a module asked the model to append
/// (`@std/session-title`): directives for the host, not output for a script.
/// Any other HTML comment is the model's own text and passes through.
pub(crate) fn without_pragmas(text: &str) -> String {
    filter_pragmas(text, true).0
}

/// Buffer the tail of a streamed message while it could become a pragma.
#[derive(Default)]
pub(crate) struct PragmaStream(String);

impl PragmaStream {
    /// Return the visible part of a new delta.
    pub(crate) fn push(&mut self, delta: &str) -> String {
        self.0.push_str(delta);
        let (visible, pending) = filter_pragmas(&self.0, false);
        let consumed = self.0.len() - pending.len();
        self.0.drain(..consumed);
        visible
    }

    /// Return any trailing text once the message cannot receive more deltas.
    pub(crate) fn finish(&mut self) -> String {
        std::mem::take(&mut self.0)
    }
}

fn filter_pragmas(text: &str, complete: bool) -> (String, &str) {
    const OPEN: &str = "<!--";
    const CLOSE: &str = "-->";
    const MARKER: &str = "pragma[";

    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some((before, comment)) = rest.split_once(OPEN) {
        let Some((body, after)) = comment.split_once(CLOSE) else {
            if !complete {
                let body = comment.trim_start();
                let visible = if MARKER.starts_with(body) || body.starts_with(MARKER) {
                    before.trim_end()
                } else {
                    before
                };
                out.push_str(visible);
                return (out, &rest[visible.len()..]);
            }
            break;
        };
        if body.trim_start().starts_with(MARKER) {
            out.push_str(before.trim_end());
        } else {
            out.push_str(&rest[..rest.len() - after.len()]);
        }
        rest = after;
    }
    if complete {
        out.push_str(rest);
        return (out, "");
    }
    // Trailing whitespace may belong to the next pragma, including when the
    // opener itself is split across deltas.
    let suffix = (1..OPEN.len())
        .rev()
        .find(|&len| rest.ends_with(&OPEN[..len]))
        .unwrap_or_default();
    let visible = rest[..rest.len() - suffix].trim_end();
    out.push_str(visible);
    (out, &rest[visible.len()..])
}

/// `text` with a paragraph break at each of `breaks` (ascending byte
/// offsets). A break with no text after it separates nothing and is dropped.
fn with_breaks(mut text: String, breaks: &[usize]) -> String {
    let end = text.len();
    for &at in breaks.iter().rev().filter(|&&at| at < end) {
        text.insert_str(at, "\n\n");
    }
    text
}

/// Report settled web searches: codex `web_search` items under `--json`,
/// else notes on stderr.
async fn report_searches(
    out: &mut Stdout,
    opts: &Options,
    items: &mut ItemIds,
    searches: Vec<Search>,
) {
    for search in searches {
        if opts.json {
            let line = json!({
                "type": "item.completed",
                "item": web_search(&items.next(), &search),
            });
            let _ = out.write_all(line.to_string().as_bytes()).await;
            let _ = out.write_all(b"\n").await;
            let _ = out.flush().await;
        } else {
            let query = describe(search.action.as_ref()).1;
            let failed = if search.failed { " failed" } else { "" };
            eprintln!("  · web_search({query}){failed}");
        }
    }
}

/// Terminate the stdout payload with a trailing newline.
async fn finish_line(out: &mut Stdout) {
    let _ = out.write_all(b"\n").await;
    let _ = out.flush().await;
}

#[cfg(test)]
mod tests {
    use super::{with_breaks, without_pragmas};

    /// The pieces of a reply around its web searches read as paragraphs.
    #[test]
    fn breaks_separate_the_text_around_a_search() {
        let joined = "Searching.Searching again.Answer.".to_string();
        assert_eq!(
            with_breaks(joined.clone(), &[10, 26]),
            "Searching.\n\nSearching again.\n\nAnswer."
        );
        assert_eq!(with_breaks(joined.clone(), &[]), joined);
        // A search with no text after it leaves no trailing blank lines.
        assert_eq!(with_breaks("Searching.".to_string(), &[10]), "Searching.");
    }

    #[test]
    fn pragma_comments_leave_the_text_output() {
        let pragma = r#"<!--pragma[@std/session-title] {"title":"Rust errors"}-->"#;
        assert_eq!(without_pragmas(&format!("Done.\n\n{pragma}")), "Done.");
        assert_eq!(without_pragmas(&format!("a {pragma} b")), "a b");
        assert_eq!(without_pragmas(pragma), "");
        // Spelled with padding or over two lines, as the module's parser accepts.
        let padded = "Done.\n<!-- pragma[@std/session-title]\n{\"title\":\"Rust\"} -->";
        assert_eq!(without_pragmas(padded), "Done.");
        assert_eq!(
            without_pragmas("<!-- a --> x <!--pragma[y] 1-->"),
            "<!-- a --> x"
        );
        // The model's own comments, and an unclosed pragma, are its text.
        let html = "<!-- header -->\n<p>hi</p>";
        assert_eq!(without_pragmas(html), html);
        assert_eq!(without_pragmas("x <!--pragma[y] {"), "x <!--pragma[y] {");
    }
}
