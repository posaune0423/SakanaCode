//! Convert the conversation's turn events to ACP updates.

use std::collections::HashMap;
use std::path::Path;

use agent_client_protocol::v1::schema as acp;
use agent_client_protocol::{Error, ErrorCode, Result};
use sakanacode_core::protocol::EventMsg;

use crate::headless::{without_pragmas, PragmaStream};
use crate::tui::{lead_field, one_line_clip};

use super::search::SearchUpdates;

/// Report an invalid ACP parameter with its user-facing explanation.
pub(super) fn invalid_params(message: &str) -> Error {
    Error::new(ErrorCode::INVALID_PARAMS, message)
}

/// Convert text and resource links to core input without opening resources.
pub(super) fn prompt_text(blocks: Vec<acp::ContentBlock>) -> Result<String> {
    let mut parts = Vec::with_capacity(blocks.len());
    for block in blocks {
        parts.push(match block {
            acp::ContentBlock::Text(text) => text.text,
            acp::ContentBlock::ResourceLink(link) => format!("{}: {}", link.name, link.uri),
            _ => {
                return Err(invalid_params(
                    "Only text and resource links are supported in ACP prompts",
                ))
            }
        });
    }
    let text = parts.join("\n");
    if text.trim().is_empty() {
        return Err(invalid_params("The prompt is empty"));
    }
    Ok(text)
}

/// Map the text and tool updates for one prompt.
pub(super) struct TurnUpdates<'a> {
    cwd: &'a Path,
    streamed: String,
    answer: PragmaStream,
    thought: Option<(String, u32, PragmaStream)>,
    edits: HashMap<String, acp::Diff>,
    pub(super) searches: SearchUpdates,
}

impl<'a> TurnUpdates<'a> {
    /// Map updates relative to the session's working directory.
    pub(super) fn new(cwd: &'a Path) -> Self {
        Self {
            cwd,
            streamed: String::new(),
            answer: PragmaStream::default(),
            thought: None,
            edits: HashMap::new(),
            searches: SearchUpdates::default(),
        }
    }

    /// Flush text held at a message or turn boundary.
    pub(super) fn finish(&mut self) -> impl Iterator<Item = acp::SessionUpdate> {
        self.finish_text().into_iter().flatten()
    }

    fn finish_text(&mut self) -> [Option<acp::SessionUpdate>; 2] {
        self.streamed.clear();
        [self.finish_thought(), message_chunk(self.answer.finish())]
    }

    fn finish_thought(&mut self) -> Option<acp::SessionUpdate> {
        let (_, _, mut thought) = self.thought.take()?;
        let tail = thought.finish();
        (!tail.is_empty()).then(|| thought_chunk(tail))
    }

    /// Announce a model retry and separate any partial text from the next attempt.
    pub(super) fn retry(
        &mut self,
        attempt: u32,
        max_attempts: Option<u32>,
    ) -> impl Iterator<Item = acp::SessionUpdate> {
        let progress = match max_attempts {
            Some(max) => format!("Model request failed. Retrying ({attempt} of {max}).\n\n"),
            None => format!("Model request failed. Retrying (retry {attempt}).\n\n"),
        };
        let streamed = !self.streamed.is_empty();
        let [thought, answer] = self.finish_text();
        let separator = (streamed || answer.is_some())
            .then(|| "\n\n[The model response was interrupted. Retrying.]\n\n".to_owned())
            .and_then(message_chunk);
        [thought, answer, Some(thought_chunk(progress)), separator]
            .into_iter()
            .flatten()
    }

    /// Emit visible deltas, reconciling the settled message with those already sent.
    pub(super) fn map(
        &mut self,
        turn_id: &str,
        event: EventMsg,
    ) -> impl Iterator<Item = acp::SessionUpdate> {
        let earlier = match &event {
            EventMsg::ToolCallBegin { .. } => self.finish_text(),
            EventMsg::AgentMessage { .. } => [self.finish_thought(), None],
            EventMsg::ReasoningSummaryDelta {
                item_id,
                summary_index,
                ..
            } if self
                .thought
                .as_ref()
                .is_some_and(|(id, part, _)| id != item_id || part != summary_index) =>
            {
                [self.finish_thought(), None]
            }
            _ => [None, None],
        };
        let searches = match &event {
            EventMsg::AgentMessageDelta { .. }
            | EventMsg::AgentMessage { .. }
            | EventMsg::ToolCallBegin { .. } => self.searches.on_text(turn_id),
            EventMsg::WebSearchCall {
                item_id,
                status,
                action,
                ..
            } => self
                .searches
                .on_event(turn_id, item_id, status, action.as_ref()),
            _ => Vec::new(),
        };
        let update = match event {
            EventMsg::AgentMessageDelta { delta } => {
                let visible = self.answer.push(&delta);
                self.streamed.push_str(&visible);
                message_chunk(visible)
            }
            EventMsg::AgentMessage { text, .. } => {
                let streamed = std::mem::take(&mut self.streamed);
                let tail = self.answer.finish();
                let visible = without_pragmas(&text);
                // ACP chunks append. A middleware rewrite can only add text
                // when the visible prefix still matches what the client saw.
                let suffix = (!visible.is_empty())
                    .then(|| visible.strip_prefix(&streamed))
                    .flatten();
                message_chunk(suffix.map_or(tail, str::to_owned))
            }
            EventMsg::ReasoningSummaryDelta {
                item_id,
                summary_index,
                delta,
            } => {
                let (_, _, thought) = self
                    .thought
                    .get_or_insert_with(|| (item_id, summary_index, PragmaStream::default()));
                let visible = thought.push(&delta);
                (!visible.is_empty()).then(|| thought_chunk(visible))
            }
            EventMsg::ToolCallBegin {
                call_id,
                tool,
                args,
            } => {
                let input = serde_json::from_str(&args).unwrap_or(serde_json::Value::String(args));
                let id = format!("{turn_id}/{call_id}");
                if tool == "edit_file" {
                    if let Some(diff) = edit_diff(self.cwd, &input) {
                        self.edits.insert(id.clone(), diff);
                    }
                }
                let kind = match tool.as_str() {
                    "read_file" | "read_image" => acp::ToolKind::Read,
                    "edit_file" | "write_file" | "apply_patch" => acp::ToolKind::Edit,
                    "bash" | "powershell" => acp::ToolKind::Execute,
                    _ => acp::ToolKind::Other,
                };
                let locations = match tool.as_str() {
                    "read_file" | "read_image" | "write_file" => input["path"].as_str(),
                    "edit_file" => input["file_path"].as_str(),
                    _ => None,
                }
                .filter(|path| !path.is_empty())
                .map(|path| acp::ToolCallLocation::new(self.cwd.join(path)))
                .into_iter()
                .collect();
                Some(acp::SessionUpdate::ToolCall(
                    acp::ToolCall::new(id, tool_title(&tool, &input))
                        .name(tool)
                        .kind(kind)
                        .status(acp::ToolCallStatus::InProgress)
                        .locations(locations)
                        .raw_input(input),
                ))
            }
            EventMsg::ToolCallEnd {
                call_id,
                output,
                exit_code,
                ..
            } => {
                let status = if exit_code.is_none_or(|code| code == 0) {
                    acp::ToolCallStatus::Completed
                } else {
                    acp::ToolCallStatus::Failed
                };
                let id = format!("{turn_id}/{call_id}");
                let mut content = vec![acp::ToolCallContent::Content(acp::Content::new(
                    text_block(output),
                ))];
                if let Some(diff) = self.edits.remove(&id) {
                    if status == acp::ToolCallStatus::Completed {
                        content.push(acp::ToolCallContent::Diff(diff));
                    }
                }
                let mut fields = acp::ToolCallUpdateFields::new()
                    .status(status)
                    .content(content);
                if let Some(code) = exit_code {
                    fields = fields.raw_output(serde_json::json!({"exitCode": code}));
                }
                Some(acp::SessionUpdate::ToolCallUpdate(
                    acp::ToolCallUpdate::new(id, fields),
                ))
            }
            _ => None,
        };
        earlier.into_iter().flatten().chain(searches).chain(update)
    }
}

fn tool_title(tool: &str, input: &serde_json::Value) -> String {
    let Some((key, value)) = input.as_object().and_then(lead_field) else {
        return tool.to_owned();
    };
    match (tool, key) {
        ("bash" | "powershell", "command" | "cmd") if !value.trim().is_empty() => {
            one_line_clip(value, 80)
        }
        ("read_file" | "read_image" | "edit_file" | "write_file", "path" | "file_path") => {
            one_line_clip(&format!("{tool} {value}"), 80)
        }
        _ => tool.to_owned(),
    }
}

fn edit_diff(cwd: &Path, args: &serde_json::Value) -> Option<acp::Diff> {
    let path = args["file_path"].as_str().filter(|path| !path.is_empty())?;
    let old = args["old_string"].as_str()?;
    let new = args["new_string"].as_str()?;
    Some(acp::Diff::new(cwd.join(path), new).old_text(old.to_owned()))
}

/// Display status alongside a reply without appending to its text.
pub(super) fn thought_chunk(text: String) -> acp::SessionUpdate {
    acp::SessionUpdate::AgentThoughtChunk(acp::ContentChunk::new(text_block(text)))
}

fn text_block(text: String) -> acp::ContentBlock {
    acp::ContentBlock::Text(acp::TextContent::new(text))
}

fn message_chunk(text: String) -> Option<acp::SessionUpdate> {
    (!text.is_empty())
        .then(|| acp::SessionUpdate::AgentMessageChunk(acp::ContentChunk::new(text_block(text))))
}

#[cfg(test)]
mod tests {
    use super::*;

    const PRAGMA: &str = r#"<!--pragma[@std/session-title] {"title":"Internal"}-->"#;

    fn visible(updates: impl IntoIterator<Item = acp::SessionUpdate>) -> String {
        updates
            .into_iter()
            .map(|update| {
                serde_json::to_value(update).unwrap()["content"]["text"]
                    .as_str()
                    .unwrap()
                    .to_owned()
            })
            .collect()
    }

    fn delta(text: &str) -> EventMsg {
        EventMsg::AgentMessageDelta { delta: text.into() }
    }

    fn message(text: &str) -> EventMsg {
        EventMsg::AgentMessage {
            text: text.into(),
            response_id: None,
        }
    }

    #[test]
    fn never_streams_a_partial_pragma_regardless_of_where_it_is_split() {
        let cases = [
            (format!("First {PRAGMA} second"), "First second"),
            (format!("First\n\n{PRAGMA}"), "First"),
            (
                "café\u{202f}<!-- pragma[x] 1 --> second".to_owned(),
                "café second",
            ),
            (
                "First <!-- comment --> second".to_owned(),
                "First <!-- comment --> second",
            ),
            ("First <".to_owned(), "First <"),
            (
                "First <!--pragma[@std/session-title] {".to_owned(),
                "First <!--pragma[@std/session-title] {",
            ),
        ];
        for (raw, expected) in cases {
            for split in (0..=raw.len()).filter(|&split| raw.is_char_boundary(split)) {
                let mut updates = TurnUpdates::new(Path::new("/project"));
                let first = visible(updates.map("turn", delta(&raw[..split])));
                let second = visible(updates.map("turn", delta(&raw[split..])));
                assert!(
                    expected.starts_with(&first),
                    "{split}: {first:?} vs {expected:?}"
                );
                assert!(
                    expected.starts_with(&format!("{first}{second}")),
                    "{split}: {first:?} + {second:?} vs {expected:?}"
                );
                let settled = visible(updates.map("turn", message(&raw)));
                assert_eq!(
                    format!("{first}{second}{settled}"),
                    expected,
                    "split {split}"
                );
            }
        }
    }

    #[test]
    fn settled_suffix_is_compared_to_the_visible_prefix() {
        let mut updates = TurnUpdates::new(Path::new("/project"));
        assert_eq!(
            visible(updates.map("turn", delta(&format!("Hello {PRAGMA}")))),
            "Hello"
        );
        assert_eq!(
            visible(updates.map("turn", message("Hello world."))),
            " world."
        );
    }

    #[test]
    fn a_cut_flushes_unfinished_text_and_retry_notices_have_separators() {
        let mut updates = TurnUpdates::new(Path::new("/project"));
        assert_eq!(
            visible(updates.map("turn", delta("Partial <!--prag"))),
            "Partial"
        );
        let retry: Vec<_> = updates
            .retry(1, Some(10))
            .map(|u| serde_json::to_value(u).unwrap())
            .collect();
        assert_eq!(retry[0]["content"]["text"], " <!--prag");
        assert_eq!(
            retry[1]["content"]["text"],
            "Model request failed. Retrying (1 of 10).\n\n"
        );
        assert!(retry[2]["content"]["text"]
            .as_str()
            .unwrap()
            .contains("interrupted"));
        assert_eq!(visible(updates.map("turn", delta("Fresh."))), "Fresh.");
        assert!(visible(updates.map("turn", message("Fresh."))).is_empty());
    }

    #[test]
    fn reasoning_uses_the_same_filter_and_flushes_at_a_message_boundary() {
        let mut updates = TurnUpdates::new(Path::new("/project"));
        let reasoning = |delta: &str| EventMsg::ReasoningSummaryDelta {
            item_id: "reasoning".into(),
            summary_index: 0,
            delta: delta.into(),
        };
        assert_eq!(
            visible(updates.map("turn", reasoning("Thinking <!--prag"))),
            "Thinking"
        );
        assert_eq!(
            visible(updates.map("turn", reasoning("ma[id] {}--> aloud <"))),
            " aloud"
        );
        assert_eq!(visible(updates.map("turn", delta("Answer"))), "Answer");
        let at_boundary: Vec<_> = updates
            .map("turn", message("Answer"))
            .map(|update| serde_json::to_value(update).unwrap())
            .collect();
        assert_eq!(at_boundary[0]["sessionUpdate"], "agent_thought_chunk");
        assert_eq!(at_boundary[0]["content"]["text"], " <");
        assert_eq!(at_boundary.len(), 1);
    }

    #[test]
    fn search_uses_provider_statuses_and_waits_for_details_or_following_text() {
        let mut updates = TurnUpdates::new(Path::new("/project"));
        let search = |status: &str, action| EventMsg::WebSearchCall {
            item_id: "web-item".into(),
            output_index: 0,
            status: status.into(),
            action,
        };
        let mut send = |event| {
            updates
                .map("turn", event)
                .map(|update| serde_json::to_value(update).unwrap())
                .collect::<Vec<_>>()
        };
        let started = send(search(
            "in_progress",
            Some(serde_json::json!({
                "type": "open_page", "url": "https://example.test"
            })),
        ));
        assert_eq!(started[0]["title"], "Open page https://example.test");
        assert_eq!(started[0]["kind"], "fetch");
        assert_eq!(started[0]["status"], "in_progress");
        assert!(send(search("failed", None)).is_empty());
        let with_text = send(delta("Following text"));
        assert_eq!(with_text[0]["toolCallId"], started[0]["toolCallId"]);
        assert_eq!(with_text[0]["status"], "failed");
        assert_eq!(with_text[1]["content"]["text"], "Following text");
        assert!(send(search("failed", None)).is_empty());
    }

    #[test]
    fn streamed_text_is_not_repeated_by_the_settled_message() {
        let mut updates = TurnUpdates::new(Path::new("/project"));
        let delta = updates
            .map(
                "turn",
                EventMsg::AgentMessageDelta {
                    delta: "Look".into(),
                },
            )
            .next()
            .unwrap();
        let settled = updates
            .map(
                "turn",
                EventMsg::AgentMessage {
                    text: "Look here".into(),
                    response_id: None,
                },
            )
            .next()
            .unwrap();
        assert_eq!(
            serde_json::to_value(delta).unwrap()["content"]["text"],
            "Look"
        );
        assert_eq!(
            serde_json::to_value(settled).unwrap()["content"]["text"],
            " here"
        );
        assert!(updates
            .map(
                "turn",
                EventMsg::AgentMessageDelta {
                    delta: "Done.".into()
                }
            )
            .next()
            .is_some());
        assert!(updates
            .map(
                "turn",
                EventMsg::AgentMessage {
                    text: "Done.".into(),
                    response_id: None
                }
            )
            .next()
            .is_none());
    }

    #[test]
    fn retries_separate_partial_attempts_and_deduplicate_the_final_answer() {
        let mut updates = TurnUpdates::new(Path::new("/project"));
        for attempt in 1..=3 {
            let _ = updates.map(
                "turn",
                EventMsg::AgentMessageDelta {
                    delta: "Partial".into(),
                },
            );
            let messages: Vec<_> = updates
                .retry(attempt, Some(3))
                .map(|update| serde_json::to_value(update).unwrap())
                .collect();
            assert_eq!(messages[0]["sessionUpdate"], "agent_thought_chunk");
            assert_eq!(messages[1]["sessionUpdate"], "agent_message_chunk");
            assert!(messages[1]["content"]["text"]
                .as_str()
                .unwrap()
                .ends_with("\n\n"));
        }
        let _ = updates.map(
            "turn",
            EventMsg::AgentMessageDelta {
                delta: "Recovered".into(),
            },
        );
        let suffix = updates
            .map(
                "turn",
                EventMsg::AgentMessage {
                    text: "Recovered.".into(),
                    response_id: None,
                },
            )
            .next()
            .unwrap();
        assert_eq!(
            serde_json::to_value(suffix).unwrap()["content"]["text"],
            "."
        );
    }

    #[test]
    fn tool_begin_and_failure_share_an_id_and_keep_structured_input() {
        let mut updates = TurnUpdates::new(Path::new("/project"));
        let begin = updates
            .map(
                "turn",
                EventMsg::ToolCallBegin {
                    call_id: "call".into(),
                    tool: "bash".into(),
                    args: r#"{"command":"false\n  && true"}"#.into(),
                },
            )
            .next()
            .unwrap();
        let end = updates
            .map(
                "turn",
                EventMsg::ToolCallEnd {
                    call_id: "call".into(),
                    output: "exit code 1".into(),
                    exit_code: Some(1),
                    images: Vec::new(),
                },
            )
            .next()
            .unwrap();
        let begin = serde_json::to_value(begin).unwrap();
        let end = serde_json::to_value(end).unwrap();
        assert_eq!(begin["sessionUpdate"], "tool_call");
        assert_eq!(begin["kind"], "execute");
        assert_eq!(begin["name"], "bash");
        assert_eq!(begin["title"], "false && true");
        assert_eq!(begin["status"], "in_progress");
        assert_eq!(begin["rawInput"]["command"], "false\n  && true");
        assert_eq!(end["sessionUpdate"], "tool_call_update");
        assert_eq!(end["toolCallId"], begin["toolCallId"]);
        assert_eq!(end["status"], "failed");
        assert_eq!(end["rawOutput"]["exitCode"], 1);
        assert_eq!(end["content"][0]["content"]["text"], "exit code 1");
    }
}
