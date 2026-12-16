//! Questions a tool asks the user instead of answering.
//!
//! A tool returns its question under `approval` in its output. The session
//! keeps it, tells the frontend with [`EventMsg::ApprovalRequested`], and
//! ends the call with a placeholder so the turn goes on.

use super::{cap_tool_output, Session};
use crate::client::protocol::ToolCall;
use crate::constants::tool::FAILURE_EXIT_CODE;
use crate::protocol::{ApprovalRequest, EventMsg};
use crate::tools::tooldefs::ToolApproval;

/// Keep the question a tool asked instead of answering, and return what
/// its call reports until the user answers: the text and the exit code.
pub(super) fn request(
    session: &Session,
    id: &str,
    call: &ToolCall,
    approval: ToolApproval,
) -> (String, Option<i32>) {
    // Nothing reads `resume` until a call can be answered.
    let ToolApproval {
        question,
        resume: _,
    } = approval;
    let tool = &call.function.name;
    // A question that cannot be asked is a call that could not run.
    let refused = |why: &str| (format!("error: `{tool}` {why}"), Some(FAILURE_EXIT_CODE));
    // A sub-agent ends with its task; nothing would be left to answer.
    if session.is_subagent {
        return refused("needs the user's answer, which a sub-agent cannot ask for");
    }
    if question.options.is_empty() {
        return refused("asked the user a question without options");
    }
    let offered = |id: &String| question.options.iter().any(|option| option.id == *id);
    if !question.proceed.as_ref().is_none_or(offered) {
        return refused("named a go-ahead option it does not offer");
    }
    let title = question.title.clone();
    // The title is the tool's own text: bound what quotes it like a result.
    // A waiting call has no exit code: it neither ran nor failed.
    let placeholder = |mut text: String| {
        cap_tool_output(&mut text, session.tool_output_max_bytes());
        (text, None)
    };
    let mut approvals = session.approvals.lock().unwrap();
    // The model repeating a waiting call must not ask the user twice.
    let repeated = approvals
        .iter()
        .any(|waiting| waiting.tool == *tool && waiting.args == call.function.arguments);
    if repeated {
        return placeholder(format!(
            "`{tool}` has not run: the same call is already waiting for the user to answer \
             \"{title}\". This call gets no result of its own. Do not call it again; go on \
             with other work, or finish if nothing else can be done."
        ));
    }
    let request = ApprovalRequest {
        approval_id: format!("approval-{:016x}", rand::random::<u64>()),
        call_id: call.id.clone(),
        tool: tool.clone(),
        args: call.function.arguments.clone(),
        question,
    };
    approvals.push(request.clone());
    drop(approvals);
    session.emit(id, EventMsg::ApprovalRequested(Box::new(request)));
    placeholder(format!(
        "`{tool}` has not run: it is waiting for the user to answer \"{title}\". \
         Do not call it again for this; go on with other work, or finish if nothing else \
         can be done."
    ))
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::Arc;

    use tokio::sync::mpsc;
    use tokio_util::sync::CancellationToken;

    use super::*;
    use crate::agent::AgentState;
    use crate::client::protocol::FunctionCall;
    use crate::client::LlmClient;
    use crate::project_config::ToolActivation;
    use crate::protocol::Event;
    use crate::tools::registry::{root_registry, ModuleSpec};
    use crate::tools::tooldefs::{ToolImpl, ToolOutput};

    /// What `ask_delete` asks: the shape a module returns under `approval`.
    fn delete_approval() -> ToolApproval {
        serde_json::from_value(serde_json::json!({
            "question": {
                "kind": "test.delete",
                "title": "Delete report.txt?",
                "options": [
                    {"id": "delete", "label": "Delete"},
                    {"id": "keep", "label": "Keep"},
                ],
            },
            "resume": {"rev": 7},
        }))
        .unwrap()
    }

    /// Register `ask_delete`, a tool that asks before it deletes. Returns the
    /// activation that offers it: default-off, so the stub reaches only the
    /// agent that turns it on.
    fn register_asking_tool() -> ToolActivation {
        let module = "@test/asker";
        let spec = serde_json::from_value(serde_json::json!({
            "type": "function",
            "name": "ask_delete",
            "description": "test asking tool",
            "parameters": { "type": "object", "properties": {} },
        }))
        .unwrap();
        let tool = ToolImpl::from_async_fn(|args| async move {
            let mut approval = delete_approval();
            if let Some(title) = args.args()["title"].as_str() {
                title.clone_into(&mut approval.question.title);
            }
            Ok(ToolOutput {
                approval: Some(approval),
                ..ToolOutput::text("")
            })
        });
        root_registry().register(
            &Arc::new(ModuleSpec::new(module, "Asker", "test stub", false)),
            spec,
            tool,
            Vec::new(),
        );
        let mut activation = ToolActivation::default();
        activation.set_module_enabled(module.to_owned(), true);
        activation
    }

    /// A session that offers `ask_delete`, with what it emits.
    fn asking_session(cwd: &Path) -> (Session, mpsc::UnboundedReceiver<Event>) {
        let (tx_event, rx_event) = mpsc::unbounded_channel();
        let agent_state = AgentState::new(LlmClient::new_null(), cwd)
            .with_tool_activation(&register_asking_tool())
            .with_event_sender(tx_event);
        let session = Session::new("ask".to_owned(), Arc::new(agent_state));
        (session, rx_event)
    }

    fn ask_delete_call(id: &str, arguments: &str) -> ToolCall {
        ToolCall {
            id: id.to_owned(),
            kind: "function".to_owned(),
            function: FunctionCall {
                name: "ask_delete".to_owned(),
                arguments: arguments.to_owned(),
            },
        }
    }

    /// A tool's question ends its call with a placeholder and waits; the
    /// model repeating the call does not ask the user twice.
    #[tokio::test]
    async fn a_tool_question_waits_and_is_asked_once() {
        let cwd = tempfile::tempdir().unwrap();
        let (session, mut events) = asking_session(cwd.path());
        let cancel = CancellationToken::new();

        let (output, exit_code) = session
            .call_tool("turn-1", ask_delete_call("call_1", "{}"), &cancel)
            .await
            .unwrap();
        assert!(
            output.contains("has not run") && output.contains("Delete report.txt?"),
            "{output}"
        );
        assert_eq!(exit_code, None);

        let (repeated, _) = session
            .call_tool("turn-1", ask_delete_call("call_2", "{}"), &cancel)
            .await
            .unwrap();
        assert!(repeated.contains("no result of its own"), "{repeated}");

        let asked: Vec<ApprovalRequest> = std::iter::from_fn(|| events.try_recv().ok())
            .filter_map(|event| {
                if let EventMsg::ApprovalRequested(request) = event.msg {
                    Some(*request)
                } else {
                    None
                }
            })
            .collect();
        assert_eq!(asked, *session.approvals.lock().unwrap());
        assert_eq!(asked.len(), 1);
        assert_eq!(asked[0].call_id, "call_1");
        assert_eq!(asked[0].question, delete_approval().question);
    }

    /// A question's title is the tool's own text: the messages that quote
    /// it stay within the tool output limit.
    #[tokio::test]
    async fn messages_quoting_a_long_title_stay_within_the_limit() {
        let cwd = tempfile::tempdir().unwrap();
        let (session, _events) = asking_session(cwd.path());
        let limit = session.tool_output_max_bytes();
        let args = serde_json::json!({ "title": "x".repeat(limit) }).to_string();

        for call_id in ["call_1", "call_2"] {
            let (output, _) = session
                .call_tool(
                    "turn-1",
                    ask_delete_call(call_id, &args),
                    &CancellationToken::new(),
                )
                .await
                .unwrap();
            assert!(output.len() <= limit, "{} > {limit}", output.len());
        }
        assert_eq!(session.approvals.lock().unwrap().len(), 1);
    }

    #[test]
    fn a_question_must_offer_options() {
        let cwd = tempfile::tempdir().unwrap();
        let (session, _events) = asking_session(cwd.path());
        let mut approval = delete_approval();
        approval.question.options.clear();

        let (output, exit_code) = request(
            &session,
            "turn-1",
            &ask_delete_call("call_1", "{}"),
            approval,
        );

        assert!(output.starts_with("error:"), "{output}");
        assert_eq!(exit_code, Some(FAILURE_EXIT_CODE));
        assert!(session.approvals.lock().unwrap().is_empty());
    }

    #[test]
    fn a_go_ahead_option_must_be_one_of_those_offered() {
        let cwd = tempfile::tempdir().unwrap();
        let (session, _events) = asking_session(cwd.path());
        let call = ask_delete_call("call_1", "{}");
        let mut approval = delete_approval();

        approval.question.proceed = Some("erase".to_owned());
        let (output, exit_code) = request(&session, "turn-1", &call, approval.clone());
        assert!(output.starts_with("error:"), "{output}");
        assert_eq!(exit_code, Some(FAILURE_EXIT_CODE));
        assert!(session.approvals.lock().unwrap().is_empty());

        approval.question.proceed = Some("delete".to_owned());
        request(&session, "turn-1", &call, approval);
        let approvals = session.approvals.lock().unwrap();
        assert_eq!(approvals[0].question.proceed.as_deref(), Some("delete"));
    }

    #[test]
    fn a_sub_agent_cannot_ask_the_user() {
        let cwd = tempfile::tempdir().unwrap();
        let (session, _events) = asking_session(cwd.path());
        let session = session.into_subagent();

        let (output, exit_code) = request(
            &session,
            "turn-1",
            &ask_delete_call("call_1", "{}"),
            delete_approval(),
        );

        assert!(output.starts_with("error:"), "{output}");
        assert_eq!(exit_code, Some(FAILURE_EXIT_CODE));
        assert!(session.approvals.lock().unwrap().is_empty());
    }
}
