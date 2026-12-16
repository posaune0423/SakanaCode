#![doc = include_str!("../README.md")]
#![warn(clippy::all, clippy::nursery)]
// Some of clippy::restriction lints imported for higher coding standard
#![warn(
    clippy::clone_on_ref_ptr,
    clippy::create_dir,
    clippy::dbg_macro,
    clippy::empty_structs_with_brackets,
    clippy::exit,
    clippy::if_then_some_else_none,
    clippy::impl_trait_in_params,
    clippy::implicit_clone,
    clippy::lossy_float_literal,
    clippy::multiple_inherent_impl,
    clippy::print_stdout,
    clippy::rc_buffer,
    clippy::rc_mutex,
    clippy::rest_pat_in_fully_bound_structs,
    clippy::separated_literal_suffix,
    clippy::str_to_string,
    clippy::string_add,
    clippy::try_err,
    clippy::unnecessary_self_imports,
    clippy::wildcard_enum_match_arm
)]
#![allow(
    clippy::missing_const_for_fn,
    reason = "Constness is part of the contract with users, so making a function `const` whenever possible is not necessarily a good practice."
)]
// Some of clippy::pedantic lints imported for higher coding standard
#![warn(
    clippy::semicolon_if_nothing_returned,
    clippy::manual_let_else,
    clippy::manual_string_new,
    clippy::too_many_lines,
    clippy::redundant_closure_for_method_calls,
    clippy::format_push_string,
    clippy::single_match,
    clippy::single_match_else,
    clippy::unnecessary_semicolon,
    clippy::map_unwrap_or
)]
#![allow(unknown_lints)]

pub mod agent;
pub mod attachments;
pub mod client;
pub mod constants;
pub mod credentials;
pub mod engine;
pub(crate) mod error;
pub(crate) mod ioutils;
pub mod login;
pub mod middleware;
pub mod model_catalog;
pub(crate) mod pathutils;
pub mod policy;
pub(crate) mod process_tree;
pub mod project_config;
pub mod protocol;
pub mod providers;
pub(crate) mod retry;
pub mod sandbox;
pub mod session;
pub(crate) mod sliceutils;
pub mod tools;
pub mod transcript;
pub(crate) mod wasm_runtime;

pub use error::CodedError;
pub use wasm_runtime::WasmManifest;

include!(concat!(env!("OUT_DIR"), "/std_modules.rs"));

#[cfg(test)]
mod std_modules_tests {
    use crate::tools::wasm::WasmToolManifest;
    use crate::wasm_runtime::WasmManifest;

    /// Runtime registration logs and skips a broken embedded module. Keep a
    /// stale plugin API version from silently removing a bundled std module.
    #[test]
    fn embedded_std_modules_use_the_current_api_version() {
        for embedded in crate::std_modules::MIDDLEWARE {
            embedded.manifest().unwrap_or_else(|error| {
                panic!(
                    "embedded middleware {} has an invalid manifest: {error}",
                    embedded.locator()
                )
            });
        }

        for (index, embedded) in crate::std_modules::TOOLS.iter().enumerate() {
            WasmToolManifest::from_toml_str(embedded.manifest_toml).unwrap_or_else(|error| {
                panic!("embedded tool module #{index} has an invalid manifest: {error:#}")
            });
        }
    }
}

#[cfg(test)]
mod e2e_tests {
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::time::Duration;

    use serde_json::Value;
    use tokio_util::sync::CancellationToken;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, Request};

    use crate::agent::AgentState;
    use crate::client::message::Message;
    use crate::client::mock::{
        completion_response, request_has_message, request_has_message_containing,
    };
    use crate::client::LlmClient;
    use crate::constants::agent::DEFAULT_SYSTEM_PROMPT;
    use crate::engine::{builtin::run_turn, EngineImpl};
    use crate::policy::Policy;
    use crate::protocol::{EventMsg, QueueMessageState};
    use crate::session::client::{Conversation, Submitter, UserInputOptions};
    use crate::session::Session;

    fn init_test_logger() {
        let _ = env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info"))
            .is_test(true)
            .try_init();
    }

    fn write_project_config(cwd: &Path, middleware_id: &str) {
        let sakanacode_dir = cwd.join(".sakana");
        std::fs::create_dir_all(&sakanacode_dir).unwrap();
        std::fs::write(
            sakanacode_dir.join("config.toml"),
            format!(
                r#"[runtime.middleware_activation]
enabled = true

[runtime.middleware_activation.modules]
"{middleware_id}" = true
# Appends to the end of the system prompt after other modules.
"@std/session-title" = false
"#
            ),
        )
        .unwrap();
    }

    fn test_session(
        client: LlmClient,
        cwd: PathBuf,
        id: &str,
        tx: tokio::sync::mpsc::UnboundedSender<crate::protocol::Event>,
    ) -> Session {
        let agent_state = AgentState::new(client, &cwd)
            .with_policy(Policy::full_access())
            .with_system_prompts([Message::system(DEFAULT_SYSTEM_PROMPT)])
            .with_event_sender(tx);
        Session::new(id.to_owned(), Arc::new(agent_state))
    }

    #[tokio::test]
    async fn gui_session_title_middleware_persists_and_notifies_without_overriding_manual_names() {
        use crate::agent::UiKind;
        use crate::session::store::SessionStore;

        init_test_logger();
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/responses"))
            .and(|request: &Request| {
                request_has_message_containing(request, "system", "pragma[@std/session-title]")
                    && !request_has_message_containing(request, "user", "more")
            })
            .respond_with(completion_response(
                "Done. <!--pragma[@std/session-title] {\"title\":\"Rust build errors\"}-->",
            ))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/responses"))
            .and(|request: &Request| request_has_message_containing(request, "user", "more"))
            .respond_with(completion_response(
                "Done. <!--pragma[@std/session-title] {\"title\":\"Ignored\"}-->",
            ))
            .expect(1)
            .mount(&server)
            .await;

        let cwd_guard = tempfile::tempdir().unwrap();
        let cwd = cwd_guard.path();
        let store = Arc::new(SessionStore::in_memory());
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let state = AgentState::new(
            LlmClient::new_http(server.uri(), "test-key", "test-model"),
            cwd,
        )
        .with_policy(Policy::full_access())
        .with_system_prompts([Message::system(DEFAULT_SYSTEM_PROMPT)])
        .with_ui_kind(&UiKind::Gui)
        .with_session_store(Arc::clone(&store))
        .with_event_sender(tx);
        let session = Session::new("title-e2e-session".to_owned(), Arc::new(state));

        run_turn(
            &session,
            "turn-1",
            &crate::protocol::UserInputPayload::new("help"),
            &CancellationToken::new(),
        )
        .await;
        assert_eq!(
            store.get(session.id()).unwrap().unwrap().label(),
            "Rust build errors"
        );
        let mut saw_title = false;
        while let Ok(event) = rx.try_recv() {
            saw_title |= matches!(event.msg, EventMsg::TitleUpdated { title } if title == "Rust build errors");
        }
        assert!(saw_title);

        store.rename(session.id(), "My project").unwrap();
        run_turn(
            &session,
            "turn-2",
            &crate::protocol::UserInputPayload::new("more"),
            &CancellationToken::new(),
        )
        .await;
        assert_eq!(
            store.get(session.id()).unwrap().unwrap().label(),
            "My project"
        );
        while let Ok(event) = rx.try_recv() {
            assert!(!matches!(event.msg, EventMsg::TitleUpdated { .. }));
        }
    }

    /// `@std/output-limit` shortens an oversized read, and cuts a result over
    /// the hard limit once.
    #[tokio::test]
    async fn output_limit_shortens_an_oversized_result() {
        use crate::client::protocol::{FunctionCall, ToolCall};

        init_test_logger();
        let cwd_guard = tempfile::tempdir().unwrap();
        let cwd = cwd_guard.path().to_path_buf();
        let file = cwd.join("big.txt");
        // 100 KB in 1000 lines: within read_file's line window, over max_bytes.
        let original = format!("{}\n", "x".repeat(99)).repeat(1000);
        std::fs::write(&file, &original).unwrap();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let session = test_session(LlmClient::new_null(), cwd, "output-limit", tx);
        let cancel = CancellationToken::new();
        let path = file.display().to_string();
        let run = |id: &str, name: &str, args: Value| {
            session.call_tool(
                "turn-1",
                ToolCall {
                    id: id.to_owned(),
                    kind: "function".to_owned(),
                    function: FunctionCall {
                        name: name.to_owned(),
                        arguments: args.to_string(),
                    },
                },
                &cancel,
            )
        };

        let (read, _) = run("c1", "read_file", serde_json::json!({"path": path}))
            .await
            .unwrap();
        assert!(
            read.starts_with("Warning: tool output truncated (original 100000 bytes, 1000 lines)"),
            "{}",
            &read[..read.len().min(200)]
        );
        assert!(read.len() <= 40_000, "{}", read.len());

        // Over the hard limit too: the module sees it whole and cuts it once,
        // keeping the last line.
        let log = serde_json::json!({"command": "yes | head -c 600000; echo FINAL-BUILD-ERROR"});
        let (log, _) = run("c2", "bash", log).await.unwrap();
        assert!(log.len() <= 40_000, "{}", log.len());
        assert_eq!(log.matches("Warning: tool output truncated").count(), 1);
        assert!(
            log.ends_with("FINAL-BUILD-ERROR\n"),
            "{}",
            &log[log.len() - 80..]
        );
    }

    /// With `@std/output-limit` off, the hard limit still shortens an oversized
    /// read.
    #[tokio::test]
    async fn hard_limit_cuts_an_oversized_read_with_output_limit_off() {
        use crate::client::protocol::{FunctionCall, ToolCall};

        init_test_logger();
        let cwd_guard = tempfile::tempdir().unwrap();
        let cwd = cwd_guard.path().to_path_buf();
        std::fs::create_dir_all(cwd.join(".sakana")).unwrap();
        std::fs::write(
            cwd.join(".sakana/config.toml"),
            "[runtime.middleware_activation.modules]\n\"@std/output-limit\" = false\n",
        )
        .unwrap();
        let file = cwd.join("big.txt");
        // 300 KB in 2000 lines: one read_file window, over the fallback
        // window's hard limit (the null client's model is uncataloged).
        let original = format!("{}\n", "x".repeat(149)).repeat(2000);
        std::fs::write(&file, &original).unwrap();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let session = test_session(LlmClient::new_null(), cwd, "hard-limit", tx);
        let cancel = CancellationToken::new();
        let path = file.display().to_string();
        let run = |id: &str, name: &str, args: Value| {
            session.call_tool(
                "turn-1",
                ToolCall {
                    id: id.to_owned(),
                    kind: "function".to_owned(),
                    function: FunctionCall {
                        name: name.to_owned(),
                        arguments: args.to_string(),
                    },
                },
                &cancel,
            )
        };

        let (read, _) = run("c1", "read_file", serde_json::json!({"path": path}))
            .await
            .unwrap();
        assert!(
            read.starts_with(
                "Warning: tool output truncated (original 300000 bytes, middle removed)"
            ),
            "{}",
            &read[..read.len().min(200)]
        );
        assert!(read.len() <= 272_000, "{}", read.len());
    }

    #[tokio::test]
    async fn wasm_counter_component_appends_to_system_prompt() {
        init_test_logger();
        let manifest =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../test_modules/counter/manifest.toml");

        let server = MockServer::start().await;
        for i in 1..=3 {
            mount_completion_mock(&server, format!("The current counter value is: {i}")).await;
        }

        let cwd_guard = tempfile::tempdir().unwrap();
        let cwd = cwd_guard.path().to_path_buf();
        let report = crate::middleware::register_middleware(&manifest);
        assert!(report.error.is_none(), "counter middleware should register");
        write_project_config(&cwd, "@test/counter");

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let session = test_session(
            LlmClient::new_http(server.uri(), "test-key", "test-model"),
            cwd,
            "counter-e2e-session",
            tx,
        );

        for i in 1..=3 {
            run_turn(
                &session,
                &format!("turn-{i}"),
                &crate::protocol::UserInputPayload::new("hello"),
                &CancellationToken::new(),
            )
            .await;

            // assert turn completed without error
            let mut completed = false;
            while let Ok(event) = rx.try_recv() {
                match event.msg {
                    EventMsg::Error { message, .. } => panic!("turn failed: {message}"),
                    EventMsg::TurnComplete => completed = true,
                    EventMsg::TurnStarted
                    | EventMsg::AgentMessageDelta { .. }
                    | EventMsg::AgentMessage { .. }
                    | EventMsg::ReasoningSummaryDelta { .. }
                    | EventMsg::WebSearchCall { .. }
                    | EventMsg::ToolCallBegin { .. }
                    | EventMsg::ToolCallEnd { .. }
                    | EventMsg::QueueMessageState { .. }
                    | EventMsg::Compacted { .. }
                    | EventMsg::TitleUpdated { .. }
                    | EventMsg::TokenUsage { .. }
                    | EventMsg::StreamRetry { .. }
                    | EventMsg::AutoContinuation { .. }
                    | EventMsg::AutoContinuationDropped { .. }
                    | EventMsg::UserMessage(_)
                    | EventMsg::ApprovalRequested(_)
                    | EventMsg::TurnAborted => {}
                }
            }
            assert!(completed, "turn did not emit TurnComplete");
        }
    }

    #[tokio::test]
    async fn wasm_skills_loader_injects_skill_descriptions() {
        init_test_logger();
        // The description advertised by the fixture skill; the loader injects it
        // as a system message so the model can see the skill is available.
        let advertised = "- `demo`: A demo skill for the skills-loader e2e test.";

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/responses"))
            .and(move |request: &Request| {
                // The prompt advertises the skill and the injected tool
                // declaration reaches the provider in the same request.
                request_has_message_containing(request, "system", advertised)
                    && request_declares_tool(request, "read_skill")
            })
            .respond_with(completion_response("ok"))
            .up_to_n_times(1)
            .expect(1)
            .named("request carries the injected skills index and read_skill tool")
            .mount(&server)
            .await;

        // The embedded skills_loader scans `{cwd}/.agents/skills`. No project
        // config is written, so middleware defaults to enabled and the embedded
        // module loads; `AgentState::new` builds its host for this cwd.
        let cwd_guard = tempfile::tempdir().unwrap();
        let cwd = cwd_guard.path().to_path_buf();
        let skill_dir = cwd.join(".agents/skills/demo");
        std::fs::create_dir_all(&skill_dir).unwrap();
        std::fs::write(
            skill_dir.join("SKILL.md"),
            "---\nname: demo\ndescription: A demo skill for the skills-loader e2e test.\n---\nbody",
        )
        .unwrap();

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let session = test_session(
            LlmClient::new_http(server.uri(), "test-key", "test-model"),
            cwd.clone(),
            "skills-loader-e2e-session",
            tx,
        );

        run_turn(
            &session,
            "turn-1",
            &crate::protocol::UserInputPayload::new("hello"),
            &CancellationToken::new(),
        )
        .await;

        let mut completed = false;
        while let Ok(event) = rx.try_recv() {
            match event.msg {
                EventMsg::Error { message, .. } => panic!("turn failed: {message}"),
                EventMsg::TurnComplete => completed = true,
                EventMsg::TurnStarted
                | EventMsg::AgentMessageDelta { .. }
                | EventMsg::AgentMessage { .. }
                | EventMsg::ReasoningSummaryDelta { .. }
                | EventMsg::WebSearchCall { .. }
                | EventMsg::ToolCallBegin { .. }
                | EventMsg::ToolCallEnd { .. }
                | EventMsg::QueueMessageState { .. }
                | EventMsg::Compacted { .. }
                | EventMsg::TitleUpdated { .. }
                | EventMsg::TokenUsage { .. }
                | EventMsg::StreamRetry { .. }
                | EventMsg::AutoContinuation { .. }
                | EventMsg::AutoContinuationDropped { .. }
                | EventMsg::UserMessage(_)
                | EventMsg::ApprovalRequested(_)
                | EventMsg::TurnAborted => {}
            }
        }
        assert!(completed, "turn did not emit TurnComplete");
    }

    async fn mount_completion_mock(server: &MockServer, expected_context: String) {
        let mock_name = format!("chat completion with {expected_context}");
        Mock::given(method("POST"))
            .and(path("/responses"))
            .and(move |request: &Request| {
                request_includes_system_message(request, &expected_context)
            })
            .respond_with(completion_response("ok"))
            .up_to_n_times(1)
            .expect(1)
            .named(mock_name)
            .mount(server)
            .await;
    }

    /// True when the request declares a function tool named `name`.
    fn request_declares_tool(request: &Request, name: &str) -> bool {
        let Ok(body) = request.body_json::<Value>() else {
            return false;
        };
        body["tools"].as_array().is_some_and(|tools| {
            tools
                .iter()
                .any(|tool| tool["type"] == "function" && tool["name"] == name)
        })
    }

    fn request_includes_system_message(request: &Request, expected_content: &str) -> bool {
        let Ok(body) = request.body_json::<Value>() else {
            return false;
        };
        let Some(messages) = body["input"].as_array() else {
            return false;
        };
        messages.iter().any(|message| {
            message["role"] == "system"
                && message["content"].as_str().is_some_and(|content| {
                    content != expected_content && content.ends_with(expected_content)
                })
        })
    }

    #[tokio::test]
    #[allow(
        clippy::wildcard_enum_match_arm,
        reason = "it's better than allowing clippy::too_many_lines"
    )]
    async fn queued_input_auto_submits_after_turn_complete() {
        init_test_logger();
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/responses"))
            .and(|request: &Request| {
                request_has_message(request, "user", "initial")
                    && !request_has_message(request, "user", "queued next")
            })
            .respond_with(completion_response("first").set_delay(Duration::from_millis(120)))
            .up_to_n_times(1)
            .expect(1)
            .named("first request before queued follow-up")
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/responses"))
            .and(|request: &Request| request_has_message(request, "user", "queued next"))
            .respond_with(completion_response("second"))
            .up_to_n_times(1)
            .expect(1)
            .named("second request from queued follow-up")
            .mount(&server)
            .await;

        let cwd_guard = tempfile::tempdir().unwrap();
        let cwd = cwd_guard.path().to_path_buf();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let session = test_session(
            LlmClient::new_http(server.uri(), "test-key", "test-model"),
            cwd.clone(),
            "steering-e2e-session",
            tx,
        );
        let (tx_sub, rx_sub) = tokio::sync::mpsc::unbounded_channel();
        let submitter = Submitter::new(tx_sub);
        let session = Arc::new(session.with_submitter(submitter.clone()));
        tokio::spawn(EngineImpl::Builtin.main_loop(Arc::clone(&session), rx_sub));
        submitter.user_input("initial");

        tokio::time::sleep(Duration::from_millis(40)).await;
        submitter.user_input_with_options(
            "queued next",
            UserInputOptions {
                client_message_id: "queue-1".to_owned(),
                ..UserInputOptions::default()
            },
        );

        let mut queue_states = Vec::new();
        let mut completed = 0;
        let deadline = tokio::time::sleep(Duration::from_secs(3));
        tokio::pin!(deadline);
        loop {
            tokio::select! {
                _ = &mut deadline => panic!("timed out waiting for queued turn"),
                event = rx.recv() => {
                    let event = event.expect("event stream should stay open");
                    match event.msg {
                        EventMsg::QueueMessageState {
                            client_message_id,
                            state,
                        } => {
                            queue_states.push((client_message_id, state));
                        }
                        EventMsg::TurnComplete => {
                            completed += 1;
                            if completed == 2 {
                                break;
                            }
                        }
                        EventMsg::Error { message, .. } => panic!("turn failed: {message}"),
                        _ => {}
                    }
                }
            }
        }

        assert_eq!(
            queue_states,
            vec![
                ("queue-1".to_owned(), QueueMessageState::Queued),
                ("queue-1".to_owned(), QueueMessageState::Submitted),
            ]
        );
        let history = session.messages();
        let user_messages: Vec<_> = history
            .iter()
            .filter(|message| message.role == "user")
            .filter_map(|message| message.content.as_deref())
            .collect();
        assert_eq!(user_messages, vec!["initial", "queued next"]);
    }

    #[tokio::test]
    // The three deliberately-inline mock mounts push this over the line limit.
    #[allow(clippy::too_many_lines)]
    async fn multiple_queued_inputs_auto_submit_in_order() {
        init_test_logger();
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/responses"))
            .and(|request: &Request| request_has_exact_user_messages(request, &["initial"]))
            .respond_with(completion_response("first").set_delay(Duration::from_millis(120)))
            .up_to_n_times(1)
            .expect(1)
            .named("first request before queued follow-ups")
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/responses"))
            .and(|request: &Request| {
                request_has_exact_user_messages(request, &["initial", "queued one"])
            })
            .respond_with(completion_response("second"))
            .up_to_n_times(1)
            .expect(1)
            .named("second request from first queued follow-up")
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/responses"))
            .and(|request: &Request| {
                request_has_exact_user_messages(request, &["initial", "queued one", "queued two"])
            })
            .respond_with(completion_response("third"))
            .up_to_n_times(1)
            .expect(1)
            .named("third request from second queued follow-up")
            .mount(&server)
            .await;

        let cwd_guard = tempfile::tempdir().unwrap();
        let cwd = cwd_guard.path().to_path_buf();
        let agent_state = AgentState::default_with_client(LlmClient::new_http(
            server.uri(),
            "test-key",
            "test-model",
        ))
        .with_cwd(&cwd);
        let mut conversation = Conversation::spawn_unchecked(agent_state);
        let submitter = conversation.submitter();
        submitter.user_input("initial");

        tokio::time::sleep(Duration::from_millis(40)).await;
        submitter.user_input_with_options(
            "queued one",
            UserInputOptions {
                client_message_id: "queue-1".to_owned(),
                ..Default::default()
            },
        );
        submitter.user_input_with_options(
            "queued two",
            UserInputOptions {
                client_message_id: "queue-2".to_owned(),
                ..Default::default()
            },
        );

        let mut queue_states = Vec::new();
        let mut completed = 0;
        let deadline = tokio::time::sleep(Duration::from_secs(3));
        tokio::pin!(deadline);
        loop {
            tokio::select! {
                _ = &mut deadline => panic!("timed out waiting for queued turns"),
                event = conversation.next_event() => {
                    let event = event.expect("event stream should stay open");
                    match event.msg {
                        EventMsg::QueueMessageState {
                            client_message_id,
                            state,
                        } => {
                            queue_states.push((client_message_id, state));
                        }
                        EventMsg::TurnComplete => {
                            completed += 1;
                            if completed == 3 {
                                break;
                            }
                        }
                        EventMsg::Error { message, .. } => panic!("turn failed: {message}"),
                        EventMsg::TurnStarted
                        | EventMsg::AgentMessageDelta { .. }
                        | EventMsg::AgentMessage { .. }
                        | EventMsg::ReasoningSummaryDelta { .. }
                    | EventMsg::WebSearchCall { .. }
                        | EventMsg::ToolCallBegin { .. }
                        | EventMsg::ToolCallEnd { .. }
                        | EventMsg::Compacted { .. }
                        | EventMsg::TitleUpdated { .. }
                        | EventMsg::TokenUsage { .. }
                        | EventMsg::StreamRetry { .. }
                        | EventMsg::AutoContinuation { .. }
                | EventMsg::AutoContinuationDropped { .. }
                    | EventMsg::UserMessage(_)
                    | EventMsg::ApprovalRequested(_)
                        | EventMsg::TurnAborted => {}
                    }
                }
            }
        }

        assert_eq!(
            queue_states,
            vec![
                ("queue-1".to_owned(), QueueMessageState::Queued),
                ("queue-2".to_owned(), QueueMessageState::Queued),
                ("queue-1".to_owned(), QueueMessageState::Submitted),
                ("queue-2".to_owned(), QueueMessageState::Submitted),
            ]
        );
    }

    #[tokio::test]
    async fn one_interrupt_delivers_every_steered_follow_up() {
        init_test_logger();
        let server = MockServer::start().await;
        // Interrupted before it answers.
        Mock::given(method("POST"))
            .and(path("/responses"))
            .and(|request: &Request| request_has_exact_user_messages(request, &["initial"]))
            .respond_with(completion_response("first").set_delay(Duration::from_secs(5)))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/responses"))
            .and(|request: &Request| {
                request_has_exact_user_messages(request, &["initial", "follow one", "follow two"])
            })
            .respond_with(completion_response("second"))
            .expect(1)
            .named("one request carrying both follow-ups")
            .mount(&server)
            .await;

        let cwd_guard = tempfile::tempdir().unwrap();
        let agent_state = AgentState::default_with_client(LlmClient::new_http(
            server.uri(),
            "test-key",
            "test-model",
        ))
        .with_cwd(cwd_guard.path());
        let mut conversation = Conversation::spawn_unchecked(agent_state);
        let submitter = conversation.submitter();
        submitter.user_input("initial");
        tokio::time::sleep(Duration::from_millis(100)).await;
        for (client_message_id, text) in [("follow-1", "follow one"), ("follow-2", "follow two")] {
            submitter.user_input_with_options(
                text,
                UserInputOptions {
                    client_message_id: client_message_id.to_owned(),
                    try_steering: true,
                    ..Default::default()
                },
            );
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        submitter.interrupt();

        let mut queue_states = Vec::new();
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let event = conversation.next_event().await.unwrap();
                if let EventMsg::QueueMessageState {
                    client_message_id,
                    state,
                } = event.msg
                {
                    queue_states.push((client_message_id, state));
                } else if matches!(event.msg, EventMsg::TurnComplete) {
                    break;
                }
            }
        })
        .await
        .expect("the follow-up turn should complete");

        assert_eq!(
            queue_states,
            vec![
                ("follow-1".to_owned(), QueueMessageState::Steering),
                ("follow-2".to_owned(), QueueMessageState::Steering),
                ("follow-1".to_owned(), QueueMessageState::Queued),
                ("follow-2".to_owned(), QueueMessageState::Queued),
                ("follow-1".to_owned(), QueueMessageState::Submitted),
                ("follow-2".to_owned(), QueueMessageState::Steering),
                ("follow-2".to_owned(), QueueMessageState::Steered),
            ]
        );
    }

    #[tokio::test]
    async fn promoted_steering_input_is_injected_into_next_model_call() {
        init_test_logger();
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/responses"))
            .and(|request: &Request| {
                request_has_message(request, "user", "initial")
                    && !request_has_message(request, "user", "steer now")
            })
            .respond_with(completion_response("first").set_delay(Duration::from_millis(240)))
            .up_to_n_times(1)
            .expect(1)
            .named("first request before steering")
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/responses"))
            .and(|request: &Request| request_has_message(request, "user", "steer now"))
            .respond_with(completion_response("second"))
            .up_to_n_times(1)
            .expect(1)
            .named("second request with steering")
            .mount(&server)
            .await;

        let cwd_guard = tempfile::tempdir().unwrap();
        let cwd = cwd_guard.path().to_path_buf();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let session = test_session(
            LlmClient::new_http(server.uri(), "test-key", "test-model"),
            cwd.clone(),
            "steering-e2e-session",
            tx,
        );
        let (tx_sub, rx_sub) = tokio::sync::mpsc::unbounded_channel();
        let submitter = Submitter::new(tx_sub);
        let session = Arc::new(session.with_submitter(submitter.clone()));
        tokio::spawn(EngineImpl::Builtin.main_loop(Arc::clone(&session), rx_sub));
        submitter.user_input("initial");

        loop {
            let ev = rx.recv().await.expect("recv should not fail");
            if ev.msg == EventMsg::TurnStarted {
                break;
            }
        }

        submitter.user_input_with_options(
            "steer now",
            UserInputOptions {
                client_message_id: "queue-1".to_owned(),
                ..UserInputOptions::default()
            },
        );
        submitter.start_steering("queue-1");

        let mut queue_states = Vec::new();
        while let Some(event) = rx.recv().await {
            match event.msg {
                EventMsg::QueueMessageState {
                    client_message_id,
                    state,
                } => {
                    queue_states.push((client_message_id, state));
                }
                EventMsg::TurnComplete => break,
                EventMsg::Error { message, .. } => panic!("turn failed: {message}"),
                EventMsg::TurnStarted
                | EventMsg::AgentMessageDelta { .. }
                | EventMsg::AgentMessage { .. }
                | EventMsg::ReasoningSummaryDelta { .. }
                | EventMsg::WebSearchCall { .. }
                | EventMsg::ToolCallBegin { .. }
                | EventMsg::ToolCallEnd { .. }
                | EventMsg::Compacted { .. }
                | EventMsg::TitleUpdated { .. }
                | EventMsg::TokenUsage { .. }
                | EventMsg::StreamRetry { .. }
                | EventMsg::AutoContinuation { .. }
                | EventMsg::AutoContinuationDropped { .. }
                | EventMsg::UserMessage(_)
                | EventMsg::ApprovalRequested(_)
                | EventMsg::TurnAborted => {}
            }
        }
        assert_eq!(
            queue_states,
            vec![
                ("queue-1".to_owned(), QueueMessageState::Queued),
                ("queue-1".to_owned(), QueueMessageState::Steering),
                ("queue-1".to_owned(), QueueMessageState::Steered),
            ]
        );

        let history = session.messages();
        let user_messages: Vec<_> = history
            .iter()
            .filter(|message| message.role == "user")
            .filter_map(|message| message.content.as_deref())
            .collect();
        assert_eq!(user_messages, vec!["initial", "steer now"]);
    }

    fn request_has_exact_user_messages(request: &Request, expected: &[&str]) -> bool {
        let Ok(body) = request.body_json::<Value>() else {
            return false;
        };
        let Some(messages) = body["input"].as_array() else {
            return false;
        };
        let user_messages: Vec<_> = messages
            .iter()
            .filter(|message| message["role"] == "user")
            .filter_map(|message| message["content"].as_str())
            .collect();
        user_messages == expected
    }
}
