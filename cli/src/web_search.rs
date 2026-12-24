//! Provider-run web searches, in the words the TUI and `exec` print.

use std::collections::HashSet;
use std::time::{Duration, Instant};

use serde_json::Value;

/// One provider web search, from its first event to its report.
pub struct Search {
    item_id: String,
    started: Instant,
    /// Set by the first `completed`/`failed` status.
    pub took: Option<Duration>,
    pub action: Option<Value>,
    pub failed: bool,
}

impl Search {
    /// Identify the provider item associated with this search.
    pub fn item_id(&self) -> &str {
        &self.item_id
    }
}

/// The web searches of a turn, keyed by the provider's item id.
///
/// One search reports several times: its item is added, bare statuses
/// follow, and the finished item closes it with the action. A search is
/// reported when an ended status brings an action; without one it is
/// reported when the reply moves on, with any action seen earlier.
#[derive(Default)]
pub struct Searches {
    /// Seen and not yet reported.
    live: Vec<Search>,
    /// Already reported: a later event for one of these says nothing new.
    reported: HashSet<String>,
}

impl Searches {
    pub fn live(&self) -> &[Search] {
        &self.live
    }

    /// Fold one event. Returns whether it is the search's first, and the
    /// search itself when this event is its finished item.
    pub fn on_event(
        &mut self,
        item_id: &str,
        status: &str,
        action: Option<Value>,
    ) -> (bool, Option<Search>) {
        if self.reported.contains(item_id) {
            return (false, None);
        }
        let known = self.live.iter().position(|s| s.item_id == item_id);
        let at = known.unwrap_or(self.live.len());
        if known.is_none() {
            self.live.push(Search {
                item_id: item_id.to_owned(),
                started: Instant::now(),
                took: None,
                action: None,
                failed: false,
            });
        }
        let search = &mut self.live[at];
        let ended = matches!(status, "completed" | "failed");
        if ended && search.took.is_none() {
            search.took = Some(search.started.elapsed());
        }
        search.failed |= status == "failed";
        // The finished item carries the action and closes the search. An
        // earlier event can carry one too; a later one replaces it.
        let closes = ended && action.is_some();
        if action.is_some() {
            search.action = action;
        }
        if !closes {
            return (known.is_none(), None);
        }
        let search = self.live.remove(at);
        self.reported.insert(search.item_id.clone());
        (known.is_none(), Some(search))
    }

    /// Text follows: the searches that ended are over, action or not. One
    /// still running stays.
    pub fn on_text(&mut self) -> Vec<Search> {
        let (ended, running) = std::mem::take(&mut self.live)
            .into_iter()
            .partition(|s| s.took.is_some());
        self.live = running;
        self.reported
            .extend(ended.iter().map(|s: &Search| s.item_id.clone()));
        ended
    }

    /// The reply ended: the searches that ended, as [`Searches::on_text`];
    /// one that never did is dropped, as the session log drops it.
    pub fn finish(&mut self) -> Vec<Search> {
        let ended = self.on_text();
        self.live.clear();
        ended
    }

    /// A stream retry replays the reply: searches in flight start over.
    pub fn retry(&mut self) {
        self.live.clear();
    }
}

fn field<'a>(action: Option<&'a Value>, key: &str) -> &'a str {
    action
        .and_then(|action| action.get(key))
        .and_then(Value::as_str)
        .unwrap_or_default()
}

/// The name and input of a provider web action (`search`, `open_page`,
/// `find_in_page`): what was searched for, opened, or looked up in a page.
/// The input is empty when the provider reported no details.
pub fn describe(action: Option<&Value>) -> (&'static str, String) {
    let (name, input) = match field(action, "type") {
        "open_page" => ("Open page", field(action, "url").to_owned()),
        "find_in_page" => ("Find in page", field(action, "pattern").to_owned()),
        _ => {
            let queries: Vec<&str> = action
                .and_then(|action| action.get("queries"))
                .and_then(Value::as_array)
                .map(|queries| queries.iter().filter_map(Value::as_str).collect())
                .unwrap_or_default();
            let input = if queries.is_empty() {
                field(action, "query").to_owned()
            } else {
                queries.join(" · ")
            };
            ("Web search", input)
        }
    };
    // The input is the provider's text, printed to a terminal: one line, and
    // no control character (an escape sequence would repaint the screen).
    let input = input.replace(char::is_control, " ");
    (name, input.split_whitespace().collect::<Vec<_>>().join(" "))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// Each action names itself and the one input that identifies it.
    #[test]
    fn each_action_has_a_name_and_an_input() {
        let row = |action: Value| describe(Some(&action));
        assert_eq!(
            row(json!({"type": "search", "query": "rust  2024\nedition"})),
            ("Web search", "rust 2024 edition".to_owned())
        );
        assert_eq!(
            row(json!({"type": "search", "query": "a", "queries": ["a", "b"]})),
            ("Web search", "a · b".to_owned())
        );
        assert_eq!(
            row(json!({"type": "open_page", "url": "https://example.org/a"})),
            ("Open page", "https://example.org/a".to_owned())
        );
        assert_eq!(
            row(json!({"type": "find_in_page", "url": "https://example.org", "pattern": "fugu"})),
            ("Find in page", "fugu".to_owned())
        );
        assert_eq!(describe(None), ("Web search", String::new()));
        // An escape sequence in a query never reaches the terminal.
        assert_eq!(
            row(json!({"type": "search", "query": "a\u{1b}[2Jb\u{7}"})).1,
            "a [2Jb"
        );
    }

    fn action(query: &str) -> Option<Value> {
        Some(json!({"type": "search", "query": query}))
    }

    fn query(search: &Search) -> &str {
        field(search.action.as_ref(), "query")
    }

    /// The provider's real order: a placeholder action on the added item,
    /// bare statuses, then the finished item with the action. The search is
    /// reported once, by the finished item, whatever follows it.
    #[test]
    fn a_search_is_reported_once_by_its_finished_item() {
        let mut searches = Searches::default();
        let placeholder = Some(json!({"type": ""}));
        assert!(matches!(
            searches.on_event("a", "in_progress", placeholder),
            (true, None)
        ));
        assert!(matches!(
            searches.on_event("a", "searching", None),
            (false, None)
        ));
        assert!(matches!(
            searches.on_event("a", "completed", None),
            (false, None)
        ));
        assert!(searches.live()[0].took.is_some());
        let (first, done) = searches.on_event("a", "completed", action("one"));
        assert!(!first);
        assert_eq!(done.as_ref().map(query), Some("one"));
        // A status repeated after the report is not a new search.
        assert!(matches!(
            searches.on_event("a", "completed", None),
            (false, None)
        ));
        assert!(searches.live().is_empty());
    }

    /// An action is kept as the provider sent it, even one with nothing to
    /// display, and overlapping searches each report when they finish.
    #[test]
    fn each_search_reports_when_it_finishes() {
        let mut searches = Searches::default();
        searches.on_event("a", "in_progress", None);
        searches.on_event("b", "in_progress", None);
        let find = json!({"type": "find_in_page", "url": "https://example.org"});
        let done = searches.on_event("b", "completed", Some(find.clone())).1;
        assert_eq!(done.and_then(|s| s.action), Some(find));
        assert_eq!(searches.live().len(), 1, "a is still running");
        // Text does not end a search that is still running.
        assert!(searches.on_text().is_empty());
        let done = searches.on_event("a", "completed", action("one")).1;
        assert_eq!(done.as_ref().map(query), Some("one"));
    }

    /// A search that ended without an action is reported when the reply
    /// moves on or ends. One that never ended is dropped with the reply.
    #[test]
    fn a_search_without_an_action_reports_when_the_reply_moves_on() {
        let mut searches = Searches::default();
        assert!(matches!(
            searches.on_event("a", "completed", None),
            (true, None)
        ));
        assert!(matches!(
            &searches.on_text()[..],
            [Search {
                action: None,
                failed: false,
                ..
            }]
        ));

        // An action sent before the search ended is kept.
        searches.on_event("early", "in_progress", action("fugu"));
        searches.on_event("early", "completed", None);
        assert_eq!(
            searches.on_text().iter().map(query).collect::<Vec<_>>(),
            ["fugu"]
        );

        searches.on_event("b", "failed", None);
        searches.on_event("c", "in_progress", None);
        assert!(matches!(
            &searches.finish()[..],
            [Search { failed: true, .. }]
        ));
        assert!(searches.live().is_empty());
        assert!(matches!(
            searches.on_event("b", "failed", None),
            (false, None)
        ));
    }
}
