//! Append-only JSONL transcript.
//!
//! One file per session under `<cwd>/.sakana/sessions/<id>.jsonl`. Every
//! message the model sees is appended as one line, in order; resume and
//! replay reconstruct history from this log alone (ARCHITECTURE §6 —
//! "trajectory == messages").
//!
//! Writes are best-effort: a disk failure logs and degrades the session to
//! in-memory only, it never aborts a turn ("errors are results", §3). The log
//! is append-only — compaction (§4) appends a record (raw messages stay), it
//! never rewrites earlier lines. Resume folds at the latest compaction.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::client::message::Message;
use crate::constants::path::{SAKANA_DIR, SESSIONS_SUBDIR};
use crate::constants::session_store::{PREVIEW_LINES, SUMMARY_CHARS};
use crate::middleware::audit::MiddlewarePointAudit;
use crate::protocol::{EventMsg, QueueMessageState, UserInputPayload};

/// Compaction format version stamped on every compaction record, so old
/// transcripts stay replayable under the compaction logic that wrote them.
pub const COMPACTION_FORMAT_VERSION: u32 = 1;

/// Why a compaction step was taken. Recorded for audit and training credit
/// assignment; not surfaced to frontends.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompactionReason {
    /// The model-facing view crossed the auto-compaction token limit.
    Tokens,
    /// A frontend explicitly requested compaction.
    Manual,
}

impl std::str::FromStr for CompactionReason {
    type Err = ();

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        if s.eq_ignore_ascii_case("tokens") {
            Ok(Self::Tokens)
        } else if s.eq_ignore_ascii_case("manual") {
            Ok(Self::Manual)
        } else {
            Err(())
        }
    }
}

/// One line in the transcript. Internally tagged so non-message records
/// (compaction steps, §4) share the same append-only log.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Record {
    /// A message in the model-facing history.
    Message {
        /// Unix epoch millis when appended.
        ts: u64,
        #[serde(flatten)]
        message: Message,
    },
    /// A compaction step (ARCHITECTURE §4), like codex: the folded raw messages
    /// stay above it in the log; this stores the `replacement` the live history
    /// was reset to. Resume restores `replacement`, then replays later messages.
    Compaction {
        /// Unix epoch millis when appended.
        ts: u64,
        /// Handoff summary (suffix only, without the framing prefix).
        summary: String,
        /// The history the live conversation was replaced with.
        replacement: Vec<Message>,
        /// Why compaction ran.
        reason: CompactionReason,
        /// Context tokens just before compaction (signal for training/analytics).
        tokens_before: u64,
        /// Approximate context tokens just after compaction.
        tokens_after: u64,
        /// Compaction format version this marker was produced under.
        compaction_version: u32,
    },
    /// A middleware audit step: what modules changed (or proposed and lost) at
    /// one hook-point invocation, appended in sequence with the messages it
    /// affected. Together with the adjacent messages this keeps the trajectory
    /// reconstructable — each entry stores the side the message log lacks.
    /// Replay ignores it: it never enters model-facing history.
    Middleware {
        /// Unix epoch millis when appended.
        ts: u64,
        /// The turn this invocation belonged to.
        turn_id: String,
        /// The affected tool call, for `tool.*` points.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        call_id: Option<String>,
        #[serde(flatten)]
        audit: MiddlewarePointAudit,
    },
    /// The user inputs waiting in the queue, written whenever it changes.
    /// Resume restores the last one, so a crash does not lose queued input.
    /// Images are dropped, as they are for every message in the log.
    Queue {
        /// Unix epoch millis when appended.
        ts: u64,
        pending: Vec<UserInputPayload>,
    },
    /// A user input carrying this `client_message_id` was accepted. Resume
    /// rebuilds the ids, so resending one after a restart is still a no-op.
    Accepted {
        /// Unix epoch millis when appended.
        ts: u64,
        client_message_id: String,
    },
    /// A turn ended in failure: the `Error` event its clients received.
    /// Replay shows it; it never enters model-facing history.
    TurnFailed {
        /// Unix epoch millis when appended.
        ts: u64,
        /// The turn that failed.
        turn_id: String,
        message: String,
        error_code: String,
        params: serde_json::Value,
    },
    /// Token usage metrics at each turn end.
    TokenUsage {
        /// Unix epoch millis when appended.
        ts: u64,
        context_tokens: u64,
        #[serde(default)]
        context_window: u64,
        #[serde(default)]
        compact_limit: u64,
        #[serde(default)]
        last_output_tokens: u64,
        #[serde(default)]
        total_input_tokens: u64,
        #[serde(default)]
        total_output_tokens: u64,
        #[serde(default)]
        total_cached_input_tokens: u64,
    },
}

impl Record {
    /// When the record was appended, epoch millis.
    pub fn ts(&self) -> u64 {
        match self {
            Self::Message { ts, .. }
            | Self::Compaction { ts, .. }
            | Self::Middleware { ts, .. }
            | Self::Queue { ts, .. }
            | Self::Accepted { ts, .. }
            | Self::TurnFailed { ts, .. }
            | Self::TokenUsage { ts, .. } => *ts,
        }
    }

    /// Wrap a message as a record, stamping the current time.
    pub fn message(message: Message) -> Self {
        Self::Message {
            ts: now_millis(),
            message,
        }
    }

    /// Wrap a middleware point audit as a record, stamping the current time.
    pub fn middleware(turn_id: &str, call_id: Option<String>, audit: MiddlewarePointAudit) -> Self {
        Self::Middleware {
            ts: now_millis(),
            turn_id: turn_id.to_owned(),
            call_id,
            audit,
        }
    }

    /// Snapshot the queued user inputs.
    pub fn queue<'a, I>(pending: I) -> Self
    where
        I: IntoIterator<Item = &'a UserInputPayload>,
    {
        Self::Queue {
            ts: now_millis(),
            pending: pending.into_iter().cloned().collect(),
        }
    }

    /// Note an accepted input's `client_message_id`.
    pub fn accepted(client_message_id: &str) -> Self {
        Self::Accepted {
            ts: now_millis(),
            client_message_id: client_message_id.to_owned(),
        }
    }

    /// Note a turn's failure, as its `Error` event reports it.
    pub fn turn_failed(
        turn_id: &str,
        message: String,
        error_code: String,
        params: serde_json::Value,
    ) -> Self {
        Self::TurnFailed {
            ts: now_millis(),
            turn_id: turn_id.to_owned(),
            message,
            error_code,
            params,
        }
    }

    /// Note a task's settled token usage, as its `TokenUsage` event reports it.
    pub fn token_usage(
        context_tokens: u64,
        context_window: u64,
        compact_limit: u64,
        last_output_tokens: u64,
        total_input_tokens: u64,
        total_output_tokens: u64,
        total_cached_input_tokens: u64,
    ) -> Self {
        Self::TokenUsage {
            ts: now_millis(),
            context_tokens,
            context_window,
            compact_limit,
            last_output_tokens,
            total_input_tokens,
            total_output_tokens,
            total_cached_input_tokens,
        }
    }

    /// Build a compaction record (stamps time + format version). Panics if
    /// `replacement` is empty — that would wipe history on resume.
    pub fn compaction(
        summary: String,
        replacement: Vec<Message>,
        reason: CompactionReason,
        tokens_before: u64,
        tokens_after: u64,
    ) -> Self {
        assert!(
            !replacement.is_empty(),
            "compaction replacement must not be empty"
        );
        Self::Compaction {
            ts: now_millis(),
            summary,
            replacement,
            reason,
            tokens_before,
            tokens_after,
            compaction_version: COMPACTION_FORMAT_VERSION,
        }
    }
}

/// Append-only writer for one session's transcript.
///
/// The open handle holds an exclusive lock on the file until it is dropped,
/// so two processes never append to one session.
pub struct Transcript {
    /// Open append handle, or `None` if the file could not be created or is
    /// locked by another handle — in which case appends are silently dropped
    /// (the session still runs in memory).
    file: Mutex<Option<File>>,
    path: PathBuf,
    /// Another handle holds the lock: this one never writes.
    in_use: bool,
}

impl Transcript {
    /// Open (creating) the JSONL file for `session_id` under `cwd/.sakana/sessions/`.
    pub fn open(cwd: &Path, session_id: &str) -> Self {
        let path = session_file_path(cwd, session_id);
        let mut in_use = false;
        let file = init_file(&path).and_then(|file| match file.try_lock() {
            Ok(()) => Some(file),
            Err(std::fs::TryLockError::WouldBlock) => {
                in_use = true;
                None
            }
            // No lock to be had (an odd filesystem): write unlocked, as before.
            Err(std::fs::TryLockError::Error(e)) => {
                eprintln!("sakanacode: transcript lock {}: {e}", path.display());
                Some(file)
            }
        });
        Self {
            file: Mutex::new(file),
            path,
            in_use,
        }
    }

    /// Whether another handle, in this or another process, holds the session.
    pub const fn in_use(&self) -> bool {
        self.in_use
    }

    /// Append one record as a JSON line.
    ///
    /// Best-effort: failures log to stderr. Returns whether it was written —
    /// compaction checks this to avoid desync; message appends ignore it.
    pub fn append(&self, record: &Record) -> bool {
        let mut line = match serde_json::to_string(record) {
            Ok(line) => line,
            Err(e) => {
                eprintln!("sakanacode: transcript encode failed: {e}");
                return false;
            }
        };
        line.push('\n');

        self.file.lock().unwrap().as_mut().is_some_and(|file| {
            match file.write_all(line.as_bytes()) {
                Ok(()) => true,
                Err(e) => {
                    eprintln!("sakanacode: transcript write {}: {e}", self.path.display());
                    false
                }
            }
        })
    }

    /// Force appended records to disk, so a power loss costs at most what was
    /// written after the last sync. Best-effort, like `append`.
    pub fn sync(&self) -> bool {
        self.file.lock().unwrap().as_ref().is_some_and(|file| {
            file.sync_data()
                .inspect_err(|e| {
                    eprintln!("sakanacode: transcript sync {}: {e}", self.path.display());
                })
                .is_ok()
        })
    }

    /// Path of the on-disk transcript (whether or not it opened successfully).
    pub fn path(&self) -> &Path {
        &self.path
    }
}

/// Where `cwd`'s transcripts live.
pub fn sessions_dir(cwd: &Path) -> PathBuf {
    cwd.join(SAKANA_DIR).join(SESSIONS_SUBDIR)
}

/// Path of the transcript file for `session_id` under `cwd`.
pub fn session_file_path(cwd: &Path, session_id: &str) -> PathBuf {
    sessions_dir(cwd).join(format!("{session_id}.jsonl"))
}

/// Remove the transcript and everything beside it under the session's id,
/// the `<id>.files` directory included.
pub fn remove_session_files(cwd: &Path, session_id: &str) -> std::io::Result<()> {
    let Ok(entries) = std::fs::read_dir(sessions_dir(cwd)) else {
        return Ok(());
    };
    let prefix = format!("{session_id}.");
    for entry in entries.flatten() {
        if !entry.file_name().to_string_lossy().starts_with(&prefix) {
            continue;
        }
        if entry.file_type()?.is_dir() {
            std::fs::remove_dir_all(entry.path())?;
        } else {
            std::fs::remove_file(entry.path())?;
        }
    }
    Ok(())
}

/// A fresh session id: epoch millis (sortable) plus random suffix (collision-safe).
pub fn new_session_id() -> String {
    format!("{:013}-{:08x}", now_millis(), rand::random::<u32>())
}

/// Whether `id` is a single, safe session file stem.
///
/// A session id becomes a file name under the workspace's session directory,
/// so it allows only ASCII letters, digits, `-` and `_`.
pub fn is_valid_session_id(id: &str) -> bool {
    !id.is_empty()
        && id
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
}

/// The epoch millis a core session id (`<millis>-<rand>`) carries.
pub fn id_millis(id: &str) -> Option<u64> {
    id.split('-').next()?.parse().ok()
}

/// One line of a session's tail, for a conversation preview.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreviewLine {
    /// `user` or `assistant`, the only roles worth showing back.
    pub role: String,
    /// One line of that message's text, flattened and clipped.
    pub text: String,
}

/// A transcript summarized in one streaming pass: what it was about, when it
/// ran, how far it got.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TranscriptSummary {
    pub id: String,
    /// Epoch millis the session started: the id's millis, else the first record's.
    pub created_ms: u64,
    /// Epoch millis of the last record.
    pub updated_ms: u64,
    /// User messages.
    pub turns: usize,
    /// The first user message, one line.
    pub title: String,
    /// The last few user/assistant lines, oldest first.
    pub preview: Vec<PreviewLine>,
    pub compacted: bool,
    /// A line will not parse. [`read_records`] is strict, so a resume would
    /// start over with an empty context; callers list it and refuse it.
    pub damaged: bool,
}

/// Summarize the transcript at `path`. `None` when the file cannot be opened;
/// unparsable lines inside it are skipped and flagged.
pub fn summarize(path: &Path) -> Option<TranscriptSummary> {
    use std::io::BufRead;

    let id = path.file_stem()?.to_str()?.to_owned();
    let reader = std::io::BufReader::new(File::open(path).ok()?);

    let mut created = id_millis(&id);
    let mut updated = None;
    let mut turns = 0usize;
    let mut title = String::new();
    let mut preview = std::collections::VecDeque::new();
    let mut compacted = false;
    let mut damaged = false;

    for line in reader.lines().map_while(std::result::Result::ok) {
        if line.trim().is_empty() {
            continue;
        }
        let Ok(record) = serde_json::from_str::<Record>(&line) else {
            damaged = true;
            continue;
        };
        let ts = record.ts();
        created.get_or_insert(ts);
        updated = Some(ts);
        match record {
            Record::Message { message, .. } => {
                if message.role == "user" && !message.is_user_input() {
                    continue;
                }
                let text = one_line(message.content.as_deref().unwrap_or_default());
                match message.role.as_str() {
                    // A turn even when it is attachments alone.
                    "user" => {
                        turns += 1;
                        if title.is_empty() {
                            title.clone_from(&text);
                        }
                    }
                    "assistant" => {}
                    // System prompts and tool results are plumbing.
                    _ => continue,
                }
                if text.is_empty() {
                    continue;
                }
                if preview.len() == PREVIEW_LINES {
                    preview.pop_front();
                }
                preview.push_back(PreviewLine {
                    role: message.role,
                    text,
                });
            }
            Record::Compaction { .. } => compacted = true,
            Record::Middleware { .. }
            | Record::Queue { .. }
            | Record::Accepted { .. }
            | Record::TurnFailed { .. }
            | Record::TokenUsage { .. } => {}
        }
    }

    let created_ms = created.unwrap_or(0);
    Some(TranscriptSummary {
        id,
        created_ms,
        updated_ms: updated.unwrap_or(created_ms),
        turns,
        title,
        preview: preview.into(),
        compacted,
        damaged,
    })
}

/// Flatten a message to one clipped line: whitespace runs collapse and the
/// result is capped, so a pasted file never becomes a list row.
pub fn one_line(text: &str) -> String {
    let mut out = String::new();
    for word in text.split_whitespace() {
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(word);
        if out.len() >= SUMMARY_CHARS {
            break;
        }
    }
    out.chars().take(SUMMARY_CHARS).collect()
}

/// Read a transcript back into the raw, append-only record sequence.
///
/// Resume and offline replay call [`crate::session::rebuild`] on this
/// to reconstruct the live history (folding at the latest compaction).
pub fn read_records(path: &Path) -> Result<Vec<Record>> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("read transcript {}", path.display()))?;
    let mut records = Vec::new();
    for line in text.lines().filter(|l| !l.trim().is_empty()) {
        let record: Record =
            serde_json::from_str(line).with_context(|| format!("parse transcript line: {line}"))?;
        records.push(record);
    }
    Ok(records)
}

/// Failed turns and compactions as events, with their log position and time.
fn conversation_marks(records: &[Record]) -> Vec<(usize, u64, EventMsg)> {
    let mut marks = Vec::new();
    for (position, record) in records.iter().enumerate() {
        match record {
            Record::TurnFailed {
                ts,
                message,
                error_code,
                params,
                ..
            } => marks.push((
                position,
                *ts,
                EventMsg::Error {
                    message: message.clone(),
                    error_code: error_code.clone(),
                    params: params.clone(),
                },
            )),
            Record::Compaction {
                ts,
                tokens_before,
                tokens_after,
                ..
            } => marks.push((
                position,
                *ts,
                EventMsg::Compacted {
                    tokens_before: u32::try_from(*tokens_before).unwrap_or(u32::MAX),
                    tokens_after: u32::try_from(*tokens_after).unwrap_or(u32::MAX),
                },
            )),
            Record::TokenUsage {
                ts,
                context_tokens,
                context_window,
                compact_limit,
                last_output_tokens,
                total_input_tokens,
                total_output_tokens,
                total_cached_input_tokens,
            } => marks.push((
                position,
                *ts,
                EventMsg::TokenUsage {
                    context_tokens: *context_tokens,
                    context_window: *context_window,
                    compact_limit: *compact_limit,
                    last_output_tokens: *last_output_tokens,
                    total_input_tokens: *total_input_tokens,
                    total_output_tokens: *total_output_tokens,
                    total_cached_input_tokens: *total_cached_input_tokens,
                },
            )),
            Record::Message { .. }
            | Record::Middleware { .. }
            | Record::Queue { .. }
            | Record::Accepted { .. } => {}
        }
    }
    marks
}

/// A session as events, each with the time its record was written, for a
/// client that did not watch it live.
///
/// Every message as written, not folded at compactions: those only change
/// what the model sees.
pub fn history_events(path: &Path) -> Result<Vec<(u64, EventMsg)>> {
    let records = read_records(path)?;
    let queued = records.iter().rev().find_map(|record| {
        if let Record::Queue { ts, pending } = record {
            Some((*ts, pending.clone()))
        } else {
            None
        }
    });

    let mut marks = conversation_marks(&records).into_iter().peekable();

    let mut events = Vec::new();
    for ((position, ts), message) in crate::session::replay_timed(records) {
        // Log order, not time: a failure and the next input can share a millisecond.
        while let Some((_, marked_at, mark)) = marks.next_if(|(mark, ..)| *mark < position) {
            events.push((marked_at, mark));
        }
        if message.role == "user" && !message.is_user_input() {
            continue;
        }
        let text = message.content.filter(|text| !text.trim().is_empty());
        match message.role.as_str() {
            // A message may be attachments alone.
            "user" if text.is_some() || !message.attachments.is_empty() => {
                let input = UserInputPayload::new(text.unwrap_or_default())
                    .with_attachments(message.attachments);
                events.push((ts, EventMsg::UserMessage(input)));
            }
            "assistant" => {
                // Provider searches are not function calls. Their completed
                // output items are the durable record for the Activity list;
                // the original wire indexes and text interleaving are not kept.
                for (index, item) in message.response_items.iter().enumerate() {
                    if item["type"] != "web_search_call" {
                        continue;
                    }
                    let Some(item_id) = item.get("id").and_then(serde_json::Value::as_str) else {
                        continue;
                    };
                    events.push((
                        ts,
                        EventMsg::WebSearchCall {
                            item_id: item_id.to_owned(),
                            output_index: u32::try_from(index).unwrap_or(u32::MAX),
                            status: item
                                .get("status")
                                .and_then(serde_json::Value::as_str)
                                .unwrap_or("completed")
                                .to_owned(),
                            action: item.get("action").cloned(),
                        },
                    ));
                }
                let response_id = message.response_id;
                events.extend(text.map(|text| (ts, EventMsg::AgentMessage { text, response_id })));
                events.extend(message.tool_calls.into_iter().flatten().map(|call| {
                    (
                        ts,
                        EventMsg::ToolCallBegin {
                            call_id: call.id,
                            tool: call.function.name,
                            args: call.function.arguments,
                        },
                    )
                }));
            }
            "tool" => events.push((
                ts,
                EventMsg::ToolCallEnd {
                    call_id: message.tool_call_id.unwrap_or_default(),
                    output: text.unwrap_or_default(),
                    exit_code: message.exit_code,
                    images: Vec::new(),
                },
            )),
            // System prompts are setup, not conversation.
            _ => {}
        }
    }
    events.extend(marks.map(|(_, marked_at, mark)| (marked_at, mark)));
    if let Some((ts, pending)) = queued {
        for input in pending {
            let client_message_id = input.client_message_id().to_owned();
            events.push((ts, EventMsg::UserMessage(input)));
            if !client_message_id.is_empty() {
                events.push((
                    ts,
                    EventMsg::QueueMessageState {
                        client_message_id,
                        state: QueueMessageState::Queued,
                    },
                ));
            }
        }
    }
    Ok(events)
}

/// Read a transcript back into the raw model-facing message history.
///
/// Non-message records (compaction steps) are skipped — this is the full
/// lossless trajectory, not the compacted view. Use [`read_records`] to also
/// recover compaction steps.
pub fn read_messages(path: &Path) -> Result<Vec<Message>> {
    Ok(read_records(path)?
        .into_iter()
        .filter_map(|record| match record {
            Record::Message { message, .. } => Some(message),
            Record::Middleware { .. }
            | Record::Compaction { .. }
            | Record::Queue { .. }
            | Record::Accepted { .. }
            | Record::TurnFailed { .. }
            | Record::TokenUsage { .. } => None,
        })
        .collect())
}

/// Open the file in append mode, creating parent dirs. `None` on any IO error,
/// after logging — the session then runs without a transcript rather than failing.
fn init_file(path: &Path) -> Option<File> {
    if let Some(dir) = path.parent() {
        if let Err(e) = std::fs::create_dir_all(dir) {
            eprintln!("sakanacode: transcript dir {}: {e}", dir.display());
            return None;
        }
    }
    match OpenOptions::new().create(true).append(true).open(path) {
        Ok(file) => Some(file),
        Err(e) => {
            eprintln!("sakanacode: transcript open {}: {e}", path.display());
            None
        }
    }
}

pub(crate) fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A second handle on a held session never writes, so two processes can
    /// not interleave one log; the lock goes with the first handle.
    fn attachment() -> crate::protocol::Attachment {
        crate::protocol::Attachment {
            name: "notes.txt".to_owned(),
            mime: "text/plain".to_owned(),
            size: 12,
            sha256: "ab".repeat(32),
            path: None,
            data_url: String::new(),
        }
    }

    /// The conversation as the events a live client would have received,
    /// each at its record's time; system prompts and queue bookkeeping drop
    /// out.
    #[test]
    fn history_events_replays_the_conversation() {
        use crate::client::protocol::{FunctionCall, ToolCall};

        let before = now_millis();
        let cwd = tempfile::tempdir().unwrap();
        let tx = Transcript::open(cwd.path(), "h");
        let attachment = attachment();
        let mut asked = Message::user("list files");
        asked.attachments = vec![attachment.clone()];
        let mut listed = Message::tool_result("call_1", "a.txt");
        listed.exit_code = Some(0);
        tx.append(&Record::message(Message::system("be helpful")));
        tx.append(&Record::message(asked));
        tx.append(&Record::message(
            Message::assistant("looking").with_tool_calls([ToolCall {
                id: "call_1".to_owned(),
                kind: "function".to_owned(),
                function: FunctionCall {
                    name: "bash".to_owned(),
                    arguments: r#"{"cmd":"ls"}"#.to_owned(),
                },
            }]),
        ));
        tx.append(&Record::message(listed));
        tx.append(&Record::accepted("c1"));
        tx.append(&Record::message(
            Message::assistant("one file").with_response_id(Some("resp_1".to_owned())),
        ));

        let events = history_events(&session_file_path(cwd.path(), "h")).unwrap();
        assert!(events.iter().all(|(ts, _)| *ts >= before));
        assert_eq!(
            events.into_iter().map(|(_, msg)| msg).collect::<Vec<_>>(),
            [
                EventMsg::UserMessage(
                    UserInputPayload::new("list files").with_attachments(vec![attachment])
                ),
                EventMsg::AgentMessage {
                    text: "looking".to_owned(),
                    response_id: None,
                },
                EventMsg::ToolCallBegin {
                    call_id: "call_1".to_owned(),
                    tool: "bash".to_owned(),
                    args: r#"{"cmd":"ls"}"#.to_owned(),
                },
                EventMsg::ToolCallEnd {
                    call_id: "call_1".to_owned(),
                    output: "a.txt".to_owned(),
                    exit_code: Some(0),
                    images: Vec::new(),
                },
                EventMsg::AgentMessage {
                    text: "one file".to_owned(),
                    response_id: Some("resp_1".to_owned()),
                },
            ]
        );
    }

    /// A failed turn replays as its `Error`, between the input that failed
    /// and the next one even when all share a millisecond, and stays out of
    /// the model's history.
    #[test]
    fn history_events_replays_a_failed_turn_in_place() {
        let cwd = tempfile::tempdir().unwrap();
        let tx = Transcript::open(cwd.path(), "f");
        let params = serde_json::json!({ "status": 401 });
        let message = |message| Record::Message { ts: 7, message };
        tx.append(&message(Message::user("first")));
        tx.append(&Record::TurnFailed {
            ts: 7,
            turn_id: "turn-1".to_owned(),
            message: "api error 401".to_owned(),
            error_code: "llm.http.401".to_owned(),
            params: params.clone(),
        });
        tx.append(&message(Message::user("again")));
        tx.append(&message(Message::assistant("done")));

        let path = session_file_path(cwd.path(), "f");
        let events: Vec<_> = history_events(&path)
            .unwrap()
            .into_iter()
            .map(|(_, msg)| msg)
            .collect();
        assert_eq!(
            events,
            [
                EventMsg::UserMessage(UserInputPayload::new("first")),
                EventMsg::Error {
                    message: "api error 401".to_owned(),
                    error_code: "llm.http.401".to_owned(),
                    params,
                },
                EventMsg::UserMessage(UserInputPayload::new("again")),
                EventMsg::AgentMessage {
                    text: "done".to_owned(),
                    response_id: None,
                },
            ]
        );
        assert_eq!(read_messages(&path).unwrap().len(), 3);
    }

    #[test]
    fn sub_agent_reports_stay_in_model_history_but_not_in_chat_history() {
        let cwd = tempfile::tempdir().unwrap();
        let tx = Transcript::open(cwd.path(), "h");
        tx.append(&Record::message(Message::user("question")));
        tx.append(&Record::message(Message {
            author: Some("agent-child".to_owned()),
            ..Message::user("child report")
        }));
        tx.append(&Record::message(Message::assistant("answer")));

        let path = session_file_path(cwd.path(), "h");
        let stored = read_messages(&path).unwrap();
        assert_eq!(stored[1].author.as_deref(), Some("agent-child"));
        assert_eq!(stored[1].content.as_deref(), Some("child report"));
        assert_eq!(summarize(&path).unwrap().turns, 1);
        assert_eq!(
            history_events(&path)
                .unwrap()
                .into_iter()
                .map(|(_, msg)| msg)
                .collect::<Vec<_>>(),
            [
                EventMsg::UserMessage(UserInputPayload::new("question")),
                EventMsg::AgentMessage {
                    text: "answer".to_owned(),
                    response_id: None,
                }
            ]
        );
    }

    /// A compaction changes what the model keeps, not what was said: the
    /// replay shows the original messages. A message of attachments alone is
    /// still a message.
    #[test]
    fn history_events_keeps_what_was_said_across_compaction() {
        let cwd = tempfile::tempdir().unwrap();
        let tx = Transcript::open(cwd.path(), "h");
        let mut picture = Message::user("");
        picture.attachments = vec![attachment()];
        tx.append(&Record::message(Message::user("first")));
        tx.append(&Record::message(Message::assistant("one")));
        tx.append(&Record::compaction(
            "so far".to_owned(),
            vec![Message::assistant("summary")],
            CompactionReason::Tokens,
            100,
            10,
        ));
        tx.append(&Record::message(picture));
        tx.append(&Record::message(Message::assistant("two")));

        let events = history_events(&session_file_path(cwd.path(), "h")).unwrap();
        assert_eq!(
            events.into_iter().map(|(_, msg)| msg).collect::<Vec<_>>(),
            [
                EventMsg::UserMessage(UserInputPayload::new("first")),
                EventMsg::AgentMessage {
                    text: "one".to_owned(),
                    response_id: None,
                },
                EventMsg::Compacted {
                    tokens_before: 100,
                    tokens_after: 10,
                },
                EventMsg::UserMessage(
                    UserInputPayload::new("").with_attachments(vec![attachment()])
                ),
                EventMsg::AgentMessage {
                    text: "two".to_owned(),
                    response_id: None,
                },
            ]
        );
    }

    #[test]
    fn history_events_restores_provider_web_searches_from_output_items() {
        let cwd = tempfile::tempdir().unwrap();
        let tx = Transcript::open(cwd.path(), "search");
        tx.append(&Record::message(Message::user("find it")));
        tx.append(&Record::message(Message::assistant("Found it.").with_response_items([
            serde_json::json!({ "id": "msg_1", "type": "message" }),
            serde_json::json!({ "id": "ws_1", "type": "web_search_call", "status": "completed", "action": { "type": "search", "query": "first" } }),
            serde_json::json!({ "id": "ws_2", "type": "web_search_call", "status": "completed", "action": { "type": "search", "queries": ["second", "third"] } }),
        ])));

        let events = history_events(&session_file_path(cwd.path(), "search")).unwrap();
        assert_eq!(
            events.into_iter().map(|(_, msg)| msg).collect::<Vec<_>>(),
            [
                EventMsg::UserMessage(UserInputPayload::new("find it")),
                EventMsg::WebSearchCall {
                    item_id: "ws_1".to_owned(),
                    output_index: 1,
                    status: "completed".to_owned(),
                    action: Some(serde_json::json!({ "type": "search", "query": "first" })),
                },
                EventMsg::WebSearchCall {
                    item_id: "ws_2".to_owned(),
                    output_index: 2,
                    status: "completed".to_owned(),
                    action: Some(
                        serde_json::json!({ "type": "search", "queries": ["second", "third"] })
                    ),
                },
                EventMsg::AgentMessage {
                    text: "Found it.".to_owned(),
                    response_id: None
                },
            ]
        );
    }

    #[test]
    fn a_held_transcript_is_not_written_by_a_second_handle() {
        let cwd = tempfile::tempdir().unwrap();
        let first = Transcript::open(cwd.path(), "held");
        assert!(!first.in_use());
        let second = Transcript::open(cwd.path(), "held");
        assert!(second.in_use());
        assert!(!second.append(&Record::message(Message::user("from the second"))));
        assert!(first.append(&Record::message(Message::user("from the first"))));

        drop(first);
        drop(second);
        assert!(!Transcript::open(cwd.path(), "held").in_use());
        let messages = read_messages(&session_file_path(cwd.path(), "held")).unwrap();
        assert_eq!(messages.len(), 1);
    }

    #[test]
    fn sync_reports_whether_the_log_is_on_disk() {
        let cwd = tempfile::tempdir().unwrap();
        let tx = Transcript::open(cwd.path(), "sess-sync");
        tx.append(&Record::message(Message::user("hi")));
        assert!(tx.sync());

        // A log that could not be opened has nothing to sync.
        let blocked = cwd.path().join("blocked");
        std::fs::write(&blocked, "a file where the .sakana dir would go").unwrap();
        assert!(!Transcript::open(&blocked, "sess-sync").sync());
    }

    /// Flattened, clipped title; user turns only; the tail without plumbing;
    /// a torn line flagged, not hidden.
    #[test]
    fn summarize_reads_title_turns_tail_and_damage() {
        let cwd = tempfile::tempdir().unwrap();
        let id = "0000000007000-eeeeeeee";
        let long = "x".repeat(400);
        {
            let tx = Transcript::open(cwd.path(), id);
            tx.append(&Record::Message {
                ts: 7001,
                message: Message::system("be helpful"),
            });
            tx.append(&Record::Message {
                ts: 7002,
                message: Message::user("first line\n\nsecond   line"),
            });
            tx.append(&Record::Message {
                ts: 7003,
                message: Message::assistant(&long),
            });
            tx.append(&Record::Message {
                ts: 7004,
                message: Message::tool_result("call_1", "plumbing"),
            });
            let mut picture = Message::user("");
            picture.attachments = vec![attachment()];
            tx.append(&Record::Message {
                ts: 7005,
                message: picture,
            });
        }
        let path = session_file_path(cwd.path(), id);
        let summary = summarize(&path).unwrap();
        assert_eq!(summary.title, "first line second line");
        assert_eq!(
            (summary.created_ms, summary.updated_ms, summary.turns),
            (7000, 7005, 2)
        );
        assert_eq!(
            summary.preview.len(),
            2,
            "no system prompt, tool result or wordless message"
        );
        assert_eq!(summary.preview[1].text.chars().count(), 200);
        assert!(!summary.compacted && !summary.damaged);

        let mut text = std::fs::read_to_string(&path).unwrap();
        text.push_str("{\"type\":\"messa\n");
        std::fs::write(&path, text).unwrap();
        let summary = summarize(&path).unwrap();
        assert!(summary.damaged);
        assert_eq!(summary.turns, 2, "the rest of the log still counts");

        let files = sessions_dir(cwd.path()).join(format!("{id}.files"));
        std::fs::create_dir_all(&files).unwrap();
        std::fs::write(files.join("shot.png"), b"png").unwrap();
        remove_session_files(cwd.path(), id).unwrap();
        assert!(!path.exists() && !files.exists());
        remove_session_files(cwd.path(), id).unwrap();
    }

    #[test]
    fn middleware_record_round_trips_and_is_not_a_message() {
        use crate::middleware::audit::{AppliedMiddlewareAction, RejectedMiddlewareAction};

        let cwd_guard = tempfile::tempdir().unwrap();
        let cwd = cwd_guard.path().to_path_buf();
        let id = "sess-mw";
        let tx = Transcript::open(&cwd, id);
        tx.append(&Record::message(Message::tool_result(
            "call_1",
            "compressed",
        )));
        tx.append(&Record::middleware(
            "turn-1",
            Some("call_1".to_owned()),
            MiddlewarePointAudit {
                point: "tool.after_execute".to_owned(),
                applied: vec![AppliedMiddlewareAction {
                    module_id: "@test/compress".to_owned(),
                    action: "tool.result.rewrite".to_owned(),
                    before: Some("the original giant output".to_owned()),
                    after: None,
                }],
                rejected: vec![RejectedMiddlewareAction {
                    module_id: "@test/other".to_owned(),
                    action: "tool.short_circuit".to_owned(),
                    bytes: 42,
                }],
            },
        ));

        // Fully round-trips through the jsonl, flattened fields intact.
        let path = session_file_path(&cwd, id);
        let records = read_records(&path).unwrap();
        assert_eq!(records.len(), 2);
        match &records[1] {
            Record::Middleware {
                turn_id,
                call_id,
                audit,
                ..
            } => {
                assert_eq!(turn_id, "turn-1");
                assert_eq!(call_id.as_deref(), Some("call_1"));
                assert_eq!(audit.point, "tool.after_execute");
                assert_eq!(
                    audit.applied[0].before.as_deref(),
                    Some("the original giant output")
                );
                assert_eq!(audit.rejected[0].bytes, 42);
            }
            other @ (Record::Message { .. }
            | Record::Compaction { .. }
            | Record::Queue { .. }
            | Record::Accepted { .. }
            | Record::TurnFailed { .. }
            | Record::TokenUsage { .. }) => {
                panic!("expected middleware record, got {other:?}")
            }
        }

        // Audit-only: never surfaces as a model-facing message.
        let msgs = read_messages(&path).unwrap();
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].role, "tool");
    }

    #[test]
    fn append_then_read_round_trips_messages() {
        let cwd_guard = tempfile::tempdir().unwrap();
        let cwd = cwd_guard.path().to_path_buf();
        let id = "sess-1";
        let tx = Transcript::open(&cwd, id);
        tx.append(&Record::message(Message::system("sys")));
        tx.append(&Record::message(Message::user("hi")));
        tx.append(&Record::message(Message::tool_result("call_1", "ok")));

        let msgs = read_messages(&session_file_path(&cwd, id)).unwrap();
        assert_eq!(msgs.len(), 3);
        assert_eq!(msgs[0].role, "system");
        assert_eq!(msgs[1].role, "user");
        assert_eq!(msgs[1].content.as_deref(), Some("hi"));
        assert_eq!(msgs[2].role, "tool");
        assert_eq!(msgs[2].tool_call_id.as_deref(), Some("call_1"));
    }

    #[test]
    fn file_lands_under_sakanacode_sessions() {
        let cwd_guard = tempfile::tempdir().unwrap();
        let cwd = cwd_guard.path().to_path_buf();
        let tx = Transcript::open(&cwd, "abc");
        assert_eq!(tx.path(), cwd.join(".sakana/sessions/abc.jsonl").as_path());
        assert!(tx.path().exists());
    }

    #[test]
    fn line_is_tagged_and_timestamped() {
        let cwd_guard = tempfile::tempdir().unwrap();
        let cwd = cwd_guard.path().to_path_buf();
        let tx = Transcript::open(&cwd, "s");
        tx.append(&Record::message(Message::user("yo")));
        let raw = std::fs::read_to_string(session_file_path(&cwd, "s")).unwrap();
        let line = raw.lines().next().unwrap();
        let v: serde_json::Value = serde_json::from_str(line).unwrap();
        assert_eq!(v["type"], "message");
        assert_eq!(v["role"], "user");
        assert_eq!(v["content"], "yo");
        assert!(v["ts"].is_number());
    }

    #[test]
    fn appends_accumulate_across_reopen() {
        let cwd_guard = tempfile::tempdir().unwrap();
        let cwd = cwd_guard.path().to_path_buf();
        let id = "k";
        Transcript::open(&cwd, id).append(&Record::message(Message::user("one")));
        // A second handle (e.g. a respawned conversation) appends, never truncates.
        Transcript::open(&cwd, id).append(&Record::message(Message::user("two")));
        let msgs = read_messages(&session_file_path(&cwd, id)).unwrap();
        assert_eq!(msgs.len(), 2);
        assert_eq!(msgs[0].content.as_deref(), Some("one"));
        assert_eq!(msgs[1].content.as_deref(), Some("two"));
    }

    #[test]
    fn compaction_record_round_trips_and_is_skipped_by_read_messages() {
        let cwd_guard = tempfile::tempdir().unwrap();
        let cwd = cwd_guard.path().to_path_buf();
        let id = "c";
        let tx = Transcript::open(&cwd, id);
        tx.append(&Record::message(Message::system("sys")));
        tx.append(&Record::message(Message::user("u1")));
        let replacement = vec![Message::system("sys"), Message::user("did the work")];
        tx.append(&Record::compaction(
            "did the work".to_owned(),
            replacement,
            CompactionReason::Tokens,
            1234,
            56,
        ));

        // read_records keeps the compaction step verbatim.
        let records = read_records(&session_file_path(&cwd, id)).unwrap();
        assert_eq!(records.len(), 3);
        match &records[2] {
            Record::Compaction {
                summary,
                replacement,
                reason,
                tokens_before,
                tokens_after,
                compaction_version,
                ..
            } => {
                assert_eq!(summary, "did the work");
                assert_eq!(replacement.len(), 2);
                assert_eq!(replacement[1].content.as_deref(), Some("did the work"));
                assert_eq!(*reason, CompactionReason::Tokens);
                assert_eq!(*tokens_before, 1234);
                assert_eq!(*tokens_after, 56);
                assert_eq!(*compaction_version, COMPACTION_FORMAT_VERSION);
            }
            other @ (Record::Message { .. }
            | Record::Middleware { .. }
            | Record::Queue { .. }
            | Record::Accepted { .. }
            | Record::TurnFailed { .. }
            | Record::TokenUsage { .. }) => {
                panic!("expected compaction, got {other:?}")
            }
        }

        // read_messages drops it: the raw trajectory is messages only.
        let msgs = read_messages(&session_file_path(&cwd, id)).unwrap();
        assert_eq!(msgs.len(), 2);
        assert_eq!(msgs[1].content.as_deref(), Some("u1"));
    }

    #[test]
    fn token_usage_record_replays_in_history_events_and_is_not_a_message() {
        let cwd = tempfile::tempdir().unwrap();
        let id = "u";
        let tx = Transcript::open(cwd.path(), id);
        tx.append(&Record::message(Message::user("hi")));
        tx.append(&Record::message(Message::assistant("hello")));
        tx.append(&Record::token_usage(
            1_500, 128_000, 108_800, 50, 2_500, 250, 1_200,
        ));

        let path = session_file_path(cwd.path(), id);
        let events: Vec<_> = history_events(&path)
            .unwrap()
            .into_iter()
            .map(|(_, msg)| msg)
            .collect();
        assert_eq!(
            events,
            [
                EventMsg::UserMessage(UserInputPayload::new("hi")),
                EventMsg::AgentMessage {
                    text: "hello".to_owned(),
                    response_id: None,
                },
                EventMsg::TokenUsage {
                    context_tokens: 1_500,
                    context_window: 128_000,
                    compact_limit: 108_800,
                    last_output_tokens: 50,
                    total_input_tokens: 2_500,
                    total_output_tokens: 250,
                    total_cached_input_tokens: 1_200,
                },
            ]
        );
        assert_eq!(read_messages(&path).unwrap().len(), 2);
    }

    #[test]
    fn new_session_id_is_unique_and_sortable() {
        let a = new_session_id();
        let b = new_session_id();
        assert_ne!(a, b);
        // Millis prefix keeps ids lexicographically time-ordered.
        assert!(a.len() >= 13 && a.contains('-'));
    }

    #[test]
    fn session_ids_are_single_safe_file_stems() {
        for id in ["a", "0", "chat-1", "0000000001000-abcdef01", "a_b-c"] {
            assert!(is_valid_session_id(id), "{id}");
        }
        for id in ["", ".", "..", "a/b", "a\\b", "a b", "a.b", "a:b", "あ"] {
            assert!(!is_valid_session_id(id), "{id}");
        }
    }
}
