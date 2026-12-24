//! Map provider-managed web searches to ACP tool calls.

use std::collections::HashSet;

use agent_client_protocol::v1::schema as acp;
use serde_json::Value;

use crate::web_search::{describe, Search, Searches};

#[derive(Default)]
pub(super) struct SearchUpdates {
    searches: Searches,
    awaiting_details: HashSet<String>,
    attempt: usize,
}

impl SearchUpdates {
    /// Report a new search and any completion carried by the same provider event.
    pub(super) fn on_event(
        &mut self,
        turn_id: &str,
        item_id: &str,
        status: &str,
        action: Option<&Value>,
    ) -> Vec<acp::SessionUpdate> {
        let terminal = matches!(status, "completed" | "failed");
        if let Some(action) = action.filter(|_| terminal && self.awaiting_details.remove(item_id)) {
            let details = acp::ToolCallUpdateFields::new()
                .title(title(Some(action)))
                .kind(kind(Some(action)))
                .raw_input(action.clone());
            return vec![acp::SessionUpdate::ToolCallUpdate(
                acp::ToolCallUpdate::new(self.tool_id(turn_id, item_id), details),
            )];
        }
        let (first, done) = self.searches.on_event(item_id, status, action.cloned());
        let (started, ended) = (
            first.then(|| {
                acp::SessionUpdate::ToolCall(
                    acp::ToolCall::new(self.tool_id(turn_id, item_id), title(action))
                        .name("web_search")
                        .kind(kind(action))
                        .raw_input(action.cloned())
                        .status(acp::ToolCallStatus::InProgress),
                )
            }),
            done.as_ref()
                .map(|search| self.settle(turn_id, search, None)),
        );
        started.into_iter().chain(ended).collect()
    }

    /// Close finished searches before displaying the text that follows them.
    pub(super) fn on_text(&mut self, turn_id: &str) -> Vec<acp::SessionUpdate> {
        self.searches
            .on_text()
            .iter()
            .map(|search| {
                self.awaiting_details.insert(search.item_id().to_owned());
                self.settle(turn_id, search, None)
            })
            .collect()
    }

    /// Settle remaining searches when the provider attempt or turn ends.
    pub(super) fn finish(&mut self, turn_id: &str, unfinished: &str) -> Vec<acp::SessionUpdate> {
        let searches = std::mem::take(&mut self.searches);
        let updates = searches
            .live()
            .iter()
            .map(|search| self.settle(turn_id, search, Some(unfinished)))
            .collect();
        self.awaiting_details.clear();
        self.attempt += 1;
        updates
    }

    fn tool_id(&self, turn_id: &str, item_id: &str) -> String {
        format!("web-search/{turn_id}/{}/{item_id}", self.attempt)
    }

    fn settle(
        &self,
        turn_id: &str,
        search: &Search,
        unfinished: Option<&str>,
    ) -> acp::SessionUpdate {
        let action = search.action.as_ref();
        let failed = search.failed || search.took.is_none();
        let mut fields = acp::ToolCallUpdateFields::new()
            .status(if failed {
                acp::ToolCallStatus::Failed
            } else {
                acp::ToolCallStatus::Completed
            })
            .kind(kind(action))
            .title(title(action))
            .raw_input(action.cloned());
        if let Some(reason) = unfinished.filter(|_| search.took.is_none()) {
            fields = fields.content(vec![reason.into()]);
        }
        acp::SessionUpdate::ToolCallUpdate(acp::ToolCallUpdate::new(
            self.tool_id(turn_id, search.item_id()),
            fields,
        ))
    }
}

fn title(action: Option<&Value>) -> String {
    let (name, input) = describe(action);
    if input.is_empty() {
        name.to_owned()
    } else {
        format!("{name} {input}")
    }
}

fn kind(action: Option<&Value>) -> acp::ToolKind {
    if action.and_then(|value| value["type"].as_str()) == Some("open_page") {
        acp::ToolKind::Fetch
    } else {
        acp::ToolKind::Search
    }
}
