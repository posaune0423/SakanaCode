use std::io::Write;
use std::process::Stdio;
use std::time::Duration;

use serde_json::{json, Value};
use std::path::Path;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::net::{TcpListener, TcpStream};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::time::timeout;

const DEADLINE: Duration = Duration::from_secs(30);

#[tokio::test]
async fn acp_over_stdio_checks_trust_streams_tools_and_cancels() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().join("project");
    let home = dir.path().join("home");
    std::fs::create_dir(&cwd).unwrap();
    std::fs::create_dir(&home).unwrap();
    std::fs::write(cwd.join("notes.md"), "loopback fixture").unwrap();

    let model = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut child = agent(&home, &format!("http://{}", model.local_addr().unwrap()))
        .env("SAKANA_API_KEY", "dummy")
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let mut output = BufReader::new(child.stdout.take().unwrap()).lines();

    send(
        &mut input,
        request(
            1,
            "initialize",
            json!({
                "protocolVersion": 1, "clientCapabilities": {"elicitation": {"form": {}}}
            }),
        ),
    )
    .await;
    let initialized = receive(&mut output).await;
    assert_eq!(initialized["result"]["protocolVersion"], 1, "{initialized}");

    send(
        &mut input,
        request(
            10,
            "session/new",
            json!({
                "cwd": cwd, "mcpServers": [{"type":"http", "name":"remote-fixture",
                    "url":"http://127.0.0.1:1", "headers":"private-malformed-header"}]
            }),
        ),
    )
    .await;
    let malformed = receive(&mut output).await;
    assert_eq!(malformed["id"], 10);
    assert_eq!(malformed["error"]["code"], -32602);
    assert!(!malformed.to_string().contains("private-malformed-header"));

    let new_params = json!({"cwd": cwd, "mcpServers": [
        {"name":"local-fixture", "command":"/never-run-this", "args":["private-argument"],
         "env":[{"name":"TOKEN", "value":"private-environment-value"}]},
        {"type":"http", "name":"remote-fixture", "url":"http://127.0.0.1:1/private-url",
         "headers":[{"name":"Authorization", "value":"private-header-value"}]}
    ]});
    send(&mut input, request(2, "session/new", new_params)).await;
    let opened = receive(&mut output).await;
    assert_eq!(opened["id"], 2, "{opened}");
    let session = opened["result"]["sessionId"].as_str().expect("session id");
    let transcript = cwd.join(format!(".sakana/sessions/{session}.jsonl"));
    assert!(!transcript.exists());
    std::fs::write(cwd.join("AGENTS.md"), "Workspace prompt for ACP testing.").unwrap();
    let prompt = |id, text| {
        request(
            id,
            "session/prompt",
            json!({
                "sessionId": session, "prompt": [{"type": "text", "text": text}]
            }),
        )
    };
    let cancel = json!({
        "jsonrpc": "2.0", "method": "session/cancel", "params": {"sessionId": session}
    });

    send(&mut input, prompt(3, "Decline trust")).await;
    let ask = receive(&mut output).await;
    assert_eq!(ask["method"], "elicitation/create", "{ask}");
    assert_eq!(ask["params"]["sessionId"], session);
    assert!(ask["params"].get("requestId").is_none());
    assert!(!transcript.exists());
    assert!(timeout(Duration::from_millis(75), model.accept())
        .await
        .is_err());
    send(
        &mut input,
        json!({"jsonrpc": "2.0", "id": ask["id"], "result": {"action": "decline"}}),
    )
    .await;
    let refused = response(&mut output, 3).await;
    assert!(refused["error"]["message"]
        .as_str()
        .unwrap()
        .contains("were not trusted"));
    assert!(!home.join("trusted_repos.json").exists());
    assert!(!transcript.exists());

    send(&mut input, prompt(4, "Cancel trust")).await;
    let ask = receive(&mut output).await;
    assert_eq!(ask["method"], "elicitation/create");
    assert_eq!(ask["params"]["sessionId"], session);
    send(&mut input, cancel.clone()).await;
    let cancelled = response(&mut output, 4).await;
    assert_eq!(cancelled["result"]["stopReason"], "cancelled");
    assert!(!home.join("trusted_repos.json").exists());
    assert!(!transcript.exists());

    send(&mut input, prompt(5, "Read notes")).await;
    let ask = receive(&mut output).await;
    assert_eq!(ask["method"], "elicitation/create");
    std::fs::write(cwd.join("AGENTS.md"), "Updated workspace prompt.").unwrap();
    send(&mut input, approval(&ask)).await;
    let ask = receive(&mut output).await;
    assert_eq!(ask["method"], "elicitation/create");
    assert_eq!(ask["params"]["sessionId"], session);
    assert!(!home.join("trusted_repos.json").exists());
    send(&mut input, approval(&ask)).await;
    let warning = receive(&mut output).await;
    assert_eq!(warning["params"]["sessionId"], session);
    assert_eq!(
        warning["params"]["update"]["sessionUpdate"],
        "agent_message_chunk"
    );
    let warning = warning["params"]["update"]["content"]["text"]
        .as_str()
        .unwrap();
    assert!(warning.contains("local-fixture") && warning.contains("remote-fixture"));
    assert!(warning.contains("does not support client MCP servers"));
    assert!(!warning.contains("private-") && !warning.contains("never-run-this"));
    let (first, body) = model_request(&model).await;
    assert!(home.join("trusted_repos.json").is_file());
    assert!(transcript.is_file());
    assert!(body.contains("Updated workspace prompt."), "{body}");
    assert!(!body.contains("local-fixture") && !body.contains("private-"));
    assert!(!body.contains("Cancel trust"), "{body}");
    sse(
        first,
        &[
            json!({"type": "response.output_text.delta", "delta": "Reading."}),
            json!({
                "type": "response.output_item.done", "output_index": 0,
                "item": {"type": "function_call", "call_id": "read-1", "name": "read_file",
                         "arguments": r#"{"path":"notes.md"}"#}
            }),
        ],
        true,
    )
    .await;
    let (second, body) = model_request(&model).await;
    assert!(body.contains("loopback fixture"), "{body}");
    sse(
        second,
        &[json!({"type": "response.output_text.delta", "delta": "Read it."})],
        true,
    )
    .await;
    let mut text = String::new();
    let mut call_id = None;
    let mut tool_completed = false;
    loop {
        let message = receive(&mut output).await;
        if message["id"] == 5 {
            assert_eq!(message["result"]["stopReason"], "end_turn", "{message}");
            break;
        }
        assert_eq!(message["method"], "session/update", "{message}");
        assert_eq!(message["params"]["sessionId"], session);
        let update = &message["params"]["update"];
        match update["sessionUpdate"].as_str() {
            Some("agent_message_chunk") => {
                text.push_str(update["content"]["text"].as_str().unwrap())
            }
            Some("tool_call") => {
                assert_eq!(update["name"], "read_file");
                assert_eq!(update["title"], "read_file notes.md");
                assert_eq!(update["kind"], "read");
                assert_eq!(update["rawInput"]["path"], "notes.md");
                assert_eq!(
                    update["locations"][0]["path"],
                    json!(cwd.canonicalize().unwrap().join("notes.md"))
                );
                call_id = Some(update["toolCallId"].clone());
            }
            Some("tool_call_update") => {
                assert_eq!(Some(&update["toolCallId"]), call_id.as_ref());
                assert_eq!(update["status"], "completed");
                assert!(update["content"][0]["content"]["text"]
                    .as_str()
                    .unwrap()
                    .contains("loopback fixture"));
                tool_completed = true;
            }
            _ => panic!("unexpected update: {update}"),
        }
    }
    assert_eq!(text, "Reading.Read it.");
    assert!(tool_completed);

    send(&mut input, prompt(6, "Wait")).await;
    let (pending, _) = model_request(&model).await;
    let _pending = sse(
        pending,
        &[json!({"type": "response.output_text.delta", "delta": "Waiting."})],
        false,
    )
    .await;
    let started = receive(&mut output).await;
    assert_eq!(started["params"]["update"]["content"]["text"], "Waiting.");
    send(&mut input, prompt(7, "Competing prompt")).await;
    let busy = receive(&mut output).await;
    assert_eq!(busy["id"], 7);
    assert!(busy["error"]["message"]
        .as_str()
        .unwrap()
        .contains("prompt in progress"));
    send(&mut input, cancel.clone()).await;
    let cancelled = receive(&mut output).await;
    assert_eq!(cancelled["id"], 6);
    assert_eq!(
        cancelled["result"]["stopReason"], "cancelled",
        "{cancelled}"
    );

    input
        .write_all(format!("{}\n{cancel}\n", prompt(9, "Cancel immediately")).as_bytes())
        .await
        .unwrap();
    let cancelled = response(&mut output, 9).await;
    assert_eq!(
        cancelled["result"]["stopReason"], "cancelled",
        "{cancelled}"
    );

    send(&mut input, prompt(8, "Wait again")).await;
    let body = loop {
        let (socket, body) = model_request(&model).await;
        if body.contains("Wait again") {
            break socket;
        }
        // Core may have started the cancelled request before seeing the stop.
        assert!(body.contains("Cancel immediately"), "{body}");
    };
    let _disconnect = sse(
        body,
        &[json!({"type": "response.output_text.delta", "delta": "Still waiting."})],
        false,
    )
    .await;
    let running = receive(&mut output).await;
    assert_eq!(
        running["params"]["update"]["content"]["text"],
        "Still waiting."
    );
    drop(input);
    let status = timeout(DEADLINE, child.wait())
        .await
        .expect("agent exits on EOF")
        .unwrap();
    assert!(status.success(), "{status}");
    assert!(output.next_line().await.unwrap().is_none());
}

#[tokio::test]
async fn acp_streams_searches_between_text_and_closes_an_open_search_on_cancel() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().join("project");
    let home = dir.path().join("home");
    std::fs::create_dir(&cwd).unwrap();
    std::fs::create_dir(&home).unwrap();
    let model = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", model.local_addr().unwrap());
    let mut child = agent_command(&home, &endpoint)
        .arg("acp")
        .env("SAKANA_API_KEY", "dummy")
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let mut output = BufReader::new(child.stdout.take().unwrap()).lines();
    send(
        &mut input,
        request(1, "initialize", json!({"protocolVersion": 1})),
    )
    .await;
    assert_eq!(
        response(&mut output, 1).await["result"]["protocolVersion"],
        1
    );
    send(
        &mut input,
        request(2, "session/new", json!({"cwd": cwd, "mcpServers": []})),
    )
    .await;
    let opened = response(&mut output, 2).await;
    let session = &opened["result"]["sessionId"];
    let prompt = |id| {
        request(
            id,
            "session/prompt",
            json!({
                "sessionId": session, "prompt": [{"type": "text", "text": "Search."}]
            }),
        )
    };
    let before = json!({"type": "response.output_text.delta", "delta": "Looking."});
    let start = json!({"type": "response.output_item.added", "output_index": 1, "item": {
        "type": "web_search_call", "id": "fixture", "status": "in_progress"
    }});
    let completed = json!({"type": "response.web_search_call.completed", "output_index": 1, "item_id": "fixture"});
    let details = json!({"type": "response.output_item.done", "output_index": 1, "item": {
        "type": "web_search_call", "id": "fixture", "status": "completed",
        "action": {"type": "search", "query": "loopback fixture"}
    }});
    let answer = "Found it. \u{e200}cite\u{e202}turn1search0\u{e201}";
    let after = json!({"type": "response.output_text.delta", "delta": answer});

    send(&mut input, prompt(3)).await;
    let (socket, body) = model_request(&model).await;
    assert!(body.contains("web_search"), "{body}");
    sse(
        socket,
        &[before, start.clone(), completed, after, details],
        true,
    )
    .await;
    assert_eq!(
        session_update(&mut output).await["content"]["text"],
        "Looking."
    );
    let opened = session_update(&mut output).await;
    assert_eq!(opened["sessionUpdate"], "tool_call");
    assert_eq!(opened["kind"], "search");
    assert_eq!(opened["status"], "in_progress");
    let ended = session_update(&mut output).await;
    assert_eq!(ended["sessionUpdate"], "tool_call_update");
    assert_eq!(ended["toolCallId"], opened["toolCallId"]);
    assert_eq!(ended["title"], "Web search");
    assert_eq!(ended["status"], "completed");
    assert_eq!(session_update(&mut output).await["content"]["text"], answer);
    let enriched = session_update(&mut output).await;
    assert_eq!(enriched["toolCallId"], opened["toolCallId"]);
    assert_eq!(enriched["title"], "Web search loopback fixture");
    assert_eq!(enriched["rawInput"]["query"], "loopback fixture");
    assert!(enriched.get("status").is_none());
    assert_eq!(
        response(&mut output, 3).await["result"]["stopReason"],
        "end_turn"
    );

    send(&mut input, prompt(4)).await;
    let (socket, _) = model_request(&model).await;
    let _stream = sse(socket, &[start], false).await;
    let opened_again = session_update(&mut output).await;
    assert_eq!(opened_again["status"], "in_progress");
    assert_ne!(opened_again["toolCallId"], opened["toolCallId"]);
    send(
        &mut input,
        json!({
            "jsonrpc": "2.0", "method": "session/cancel", "params": {"sessionId": session}
        }),
    )
    .await;
    let stopped = session_update(&mut output).await;
    assert_eq!(stopped["toolCallId"], opened_again["toolCallId"]);
    assert_eq!(stopped["status"], "failed");
    assert_eq!(
        stopped["content"][0]["content"]["text"],
        "Web search cancelled."
    );
    assert_eq!(
        response(&mut output, 4).await["result"]["stopReason"],
        "cancelled"
    );
    finish(child, input).await;
}

async fn session_update(output: &mut Lines<BufReader<ChildStdout>>) -> Value {
    let frame = receive(output).await;
    assert_eq!(frame["method"], "session/update", "{frame}");
    frame["params"]["update"].clone()
}

#[tokio::test]
async fn acp_tool_ids_are_unique_when_a_resumed_provider_reuses_ids() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let cwd = dir.path().join("project");
    std::fs::create_dir(&home).unwrap();
    std::fs::create_dir(&cwd).unwrap();
    std::fs::write(cwd.join("notes.md"), "Reusable fixture.").unwrap();
    let model = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", model.local_addr().unwrap());

    let mut session = None;
    let mut first_ids = None;
    for _ in 0..2 {
        let (child, mut input, mut output) = initialized_agent(&home, &endpoint).await;
        if let Some(id) = &session {
            send(
                &mut input,
                request(2, "session/resume", json!({"cwd": cwd, "sessionId": id})),
            )
            .await;
        } else {
            send(
                &mut input,
                request(2, "session/new", json!({"cwd": cwd, "mcpServers": []})),
            )
            .await;
        }
        let setup = response(&mut output, 2).await;
        assert!(setup["result"].is_object(), "{setup}");
        let id = session.get_or_insert_with(|| setup["result"]["sessionId"].clone());
        send(
            &mut input,
            request(
                3,
                "session/prompt",
                json!({
                    "sessionId": id, "prompt": [{"type": "text", "text": "Use both tools."}]
                }),
            ),
        )
        .await;
        let (socket, _) = model_request(&model).await;
        sse(
            socket,
            &[
                json!({"type": "response.output_item.added", "output_index": 0, "item": {
                    "type": "web_search_call", "id": "same-search", "status": "in_progress"
                }}),
                json!({"type": "response.output_item.done", "output_index": 0, "item": {
                    "type": "web_search_call", "id": "same-search", "status": "completed",
                    "action": {"type": "search", "query": "Reusable fixture"}
                }}),
                json!({"type": "response.output_item.done", "output_index": 1, "item": {
                    "type": "function_call", "name": "read_file", "call_id": "same-call",
                    "arguments": r#"{"path":"notes.md"}"#
                }}),
            ],
            true,
        )
        .await;
        let (socket, _) = model_request(&model).await;
        sse(
            socket,
            &[json!({"type": "response.output_text.delta", "delta": "Done."})],
            true,
        )
        .await;
        let mut ids = Vec::new();
        for name in ["web_search", "read_file"] {
            let start = session_update(&mut output).await;
            assert_eq!(start["sessionUpdate"], "tool_call");
            assert_eq!(start["name"], name);
            let end = session_update(&mut output).await;
            assert_eq!(end["sessionUpdate"], "tool_call_update");
            assert_eq!(end["status"], "completed");
            assert_eq!(start["toolCallId"], end["toolCallId"]);
            ids.push(start["toolCallId"].clone());
        }
        complete_prompt(&mut output, "Done.").await;
        finish(child, input).await;
        if let Some(first) = &first_ids {
            assert!(
                ids.iter().zip(first).all(|(new, old)| new != old),
                "tool ids before resume: {first:?}; after resume: {ids:?}"
            );
        } else {
            first_ids = Some(ids);
        }
    }
}

#[tokio::test]
async fn acp_resumes_saved_context_across_processes_without_replay() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let cwd = dir.path().join("workspace");
    let other = dir.path().join("other");
    for folder in [&home, &cwd, &other] {
        std::fs::create_dir(folder).unwrap();
    }
    std::fs::write(cwd.join("AGENTS.md"), "Review before creating.").unwrap();
    let model = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", model.local_addr().unwrap());
    let (first, mut input, mut output) = initialized_agent(&home, &endpoint).await;
    send(
        &mut input,
        request(2, "session/new", json!({"cwd": cwd, "mcpServers": []})),
    )
    .await;
    let opened = receive(&mut output).await;
    let session = opened["result"]["sessionId"].as_str().unwrap();
    let prompt = |text| {
        request(
            3,
            "session/prompt",
            json!({
                "sessionId": session, "prompt": [{"type":"text", "text": text}]
            }),
        )
    };
    send(&mut input, prompt("Earlier user question")).await;
    let ask = receive(&mut output).await;
    assert_eq!(ask["method"], "elicitation/create");
    assert_eq!(ask["params"]["sessionId"], session);
    send(&mut input, approval(&ask)).await;
    let (socket, body) = model_request(&model).await;
    assert!(body.contains("Earlier user question"));
    assert!(body.contains("Review before creating."));
    sse(
        socket,
        &[json!({"type":"response.output_text.delta", "delta":"Earlier agent reply"})],
        true,
    )
    .await;
    complete_prompt(&mut output, "Earlier agent reply").await;

    let relative_transcript = format!(".sakana/sessions/{session}.jsonl");
    std::fs::create_dir_all(other.join(".sakana/sessions")).unwrap();
    std::fs::copy(
        cwd.join(&relative_transcript),
        other.join(&relative_transcript),
    )
    .unwrap();
    let (second, mut next_input, mut next_output) = initialized_agent(&home, &endpoint).await;
    let resume = |id| {
        request(
            id,
            "session/resume",
            json!({
                "cwd": cwd, "sessionId": session, "mcpServers": [{
                    "name":"resume-fixture", "command":"/never-run-this", "args":[], "env":[]
                }]
            }),
        )
    };
    for (id, workspace, session_id) in [(40, &cwd, "missing-session"), (41, &other, session)] {
        send(
            &mut next_input,
            request(
                id,
                "session/resume",
                json!({"cwd": workspace, "sessionId": session_id}),
            ),
        )
        .await;
        assert_eq!(receive(&mut next_output).await["error"]["code"], -32002);
    }
    send(&mut next_input, resume(42)).await;
    let occupied = receive(&mut next_output).await;
    assert!(occupied["error"]["message"]
        .as_str()
        .unwrap()
        .contains("another process"));
    finish(first, input).await;
    let queued = json!({
        "type": "queue", "ts": 0, "pending": [
            {"text": "Saved first", "try_steering": true},
            {"text": "Saved steering", "try_steering": true}
        ]
    });
    let mut transcript = std::fs::OpenOptions::new()
        .append(true)
        .open(cwd.join(&relative_transcript))
        .unwrap();
    writeln!(transcript, "{queued}").unwrap();
    drop(transcript);

    std::fs::write(cwd.join("AGENTS.md"), "New prompt needs review.").unwrap();
    send(&mut next_input, resume(43)).await;
    let resumed = receive(&mut next_output).await;
    assert_eq!(resumed["id"], 43, "resume must not replay history");
    assert!(resumed["result"].is_object(), "{resumed}");
    send(&mut next_input, resume(44)).await;
    let occupied = receive(&mut next_output).await;
    assert!(occupied["error"]["message"]
        .as_str()
        .unwrap()
        .contains("this ACP process"));

    send(&mut next_input, prompt("Next user question")).await;
    let ask = receive(&mut next_output).await;
    assert_eq!(ask["method"], "elicitation/create");
    assert_eq!(ask["params"]["sessionId"], session);
    send(&mut next_input, approval(&ask)).await;
    let (socket, restored) = model_request(&model).await;
    assert!(restored.contains("Saved first") && restored.contains("Saved steering"));
    assert!(!restored.contains("Next user question"));
    sse(
        socket,
        &[json!({"type":"response.output_text.delta", "delta":"Restored work"})],
        true,
    )
    .await;
    for text in [
        "Running a queued message: Saved first",
        "Running a queued message: Saved steering",
        "Restored work",
    ] {
        let update = receive(&mut next_output).await;
        assert_eq!(update["params"]["update"]["content"]["text"], text);
    }
    let (socket, body) = model_request(&model).await;
    let body: Value = serde_json::from_str(&body).unwrap();
    let input_items = body["input"].as_array().unwrap();
    assert!(input_items
        .iter()
        .any(|item| item["role"] == "user" && item["content"] == "Earlier user question"));
    assert!(input_items
        .iter()
        .any(|item| item["role"] == "assistant" && item["content"] == "Earlier agent reply"));
    assert!(input_items
        .iter()
        .any(|item| item["role"] == "user" && item["content"] == "Next user question"));
    sse(
        socket,
        &[json!({"type":"response.output_text.delta", "delta":"Continued"})],
        true,
    )
    .await;
    complete_prompt(&mut next_output, "Continued").await;
    finish(second, next_input).await;
}

async fn initialized_agent(
    home: &Path,
    endpoint: &str,
) -> (Child, ChildStdin, Lines<BufReader<ChildStdout>>) {
    let mut child = agent(home, endpoint)
        .env("SAKANA_API_KEY", "dummy")
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let mut output = BufReader::new(child.stdout.take().unwrap()).lines();
    send(
        &mut input,
        request(
            1,
            "initialize",
            json!({
                "protocolVersion": 1, "clientCapabilities": {"elicitation":{"form":{}}}
            }),
        ),
    )
    .await;
    let initialized = receive(&mut output).await;
    let caps = &initialized["result"]["agentCapabilities"];
    assert!(
        caps["sessionCapabilities"]["resume"].is_object(),
        "{initialized}"
    );
    assert_eq!(caps["loadSession"], false);
    (child, input, output)
}

async fn complete_prompt(output: &mut Lines<BufReader<ChildStdout>>, text: &str) {
    let chunk = receive(output).await;
    assert_eq!(chunk["params"]["update"]["content"]["text"], text);
    let done = receive(output).await;
    assert_eq!(done["id"], 3);
    assert_eq!(done["result"]["stopReason"], "end_turn");
}

async fn finish(mut child: Child, input: ChildStdin) {
    drop(input);
    assert!(timeout(DEADLINE, child.wait())
        .await
        .unwrap()
        .unwrap()
        .success());
}

#[tokio::test]
async fn acp_reports_missing_login_and_requires_workspace_trust() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().join("workspace");
    let home = dir.path().join("home");
    std::fs::create_dir(&cwd).unwrap();
    std::fs::create_dir(&home).unwrap();
    let model = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", model.local_addr().unwrap());

    for with_key in [false, true] {
        let mut command = agent(&home, &endpoint);
        if with_key {
            command.env("SAKANA_API_KEY", "dummy");
        }
        let mut child = command
            .args(["--permission-mode", "workspace-write"])
            .env("SAKANA_REASONING_EFFORT", "invalid-stage2-effort")
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut input = child.stdin.take().unwrap();
        let mut output = BufReader::new(child.stdout.take().unwrap()).lines();
        send(
            &mut input,
            request(1, "initialize", json!({"protocolVersion": 1})),
        )
        .await;
        assert_eq!(receive(&mut output).await["id"], 1);
        send(
            &mut input,
            request(2, "session/new", json!({"cwd": cwd, "mcpServers": []})),
        )
        .await;
        let setup = receive(&mut output).await;
        assert_eq!(setup["id"], 2);
        if with_key {
            let session = setup["result"]["sessionId"].as_str().unwrap();
            let transcript = cwd.join(format!(".sakana/sessions/{session}.jsonl"));
            std::fs::write(cwd.join("AGENTS.md"), "Unreviewed workspace prompt.").unwrap();
            send(
                &mut input,
                request(
                    3,
                    "session/prompt",
                    json!({
                        "sessionId": session, "prompt": [{"type": "text", "text": "Check trust."}]
                    }),
                ),
            )
            .await;
            let denied = tokio::select! {
                result = response(&mut output, 3) => result,
                _ = model.accept() => panic!("unreviewed repository prompt reached the model"),
            };
            let message = denied["error"]["message"].as_str().unwrap();
            assert!(!transcript.exists());
            assert!(
                message.contains("does not support form elicitation"),
                "{message}"
            );
            assert!(message.contains("restart the ACP agent"), "{message}");
        } else {
            assert_eq!(setup["error"]["code"], -32000);
            let message = setup["error"]["message"].as_str().unwrap();
            assert!(message.contains("sakana login") && message.contains("SAKANA_API_KEY"));
        }
        assert!(!home.join("trusted_repos.json").exists());
        drop(input);
        let result = timeout(DEADLINE, child.wait_with_output())
            .await
            .unwrap()
            .unwrap();
        assert!(result.status.success());
        assert!(String::from_utf8_lossy(&result.stderr).contains("invalid-stage2-effort"));
        assert!(output.next_line().await.unwrap().is_none());
    }
}

#[cfg(unix)]
#[tokio::test]
async fn acp_rechecks_trust_after_cancelling_the_first_open() {
    use sha2::{Digest, Sha256};
    use tokio::net::unix::pipe;

    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().join("project");
    let home = dir.path().join("home");
    let skill = cwd.join(".agents/skills/fixture");
    std::fs::create_dir_all(&skill).unwrap();
    std::fs::create_dir(&home).unwrap();
    let skill_text = "---\nname: fixture\ndescription: The trusted fixture.\n---\n";
    std::fs::write(skill.join("SKILL.md"), skill_text).unwrap();
    let signature = format!(
        "{}\t{:x}",
        cwd.canonicalize().unwrap().display(),
        Sha256::digest(skill_text)
    );
    let trusted = serde_json::to_vec(&[signature]).unwrap();
    let trust_store = home.join("trusted_repos.json");
    assert!(Command::new("mkfifo")
        .arg(&trust_store)
        .status()
        .await
        .unwrap()
        .success());

    let model = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (child, mut input, mut output) =
        initialized_agent(&home, &format!("http://{}", model.local_addr().unwrap())).await;
    send(
        &mut input,
        request(2, "session/new", json!({"cwd": cwd, "mcpServers": []})),
    )
    .await;
    let opened = response(&mut output, 2).await;
    let session = opened["result"]["sessionId"].as_str().unwrap();
    let prompt = |id| {
        request(
            id,
            "session/prompt",
            json!({"sessionId": session, "prompt": [{"type": "text", "text": "Check trust."}]}),
        )
    };
    send(&mut input, prompt(3)).await;
    // The reader is inside the first checked open. Hold it there until the
    // client sends Stop, then let the open succeed with the trusted skill.
    let mut writer = timeout(DEADLINE, async {
        loop {
            match pipe::OpenOptions::new().open_sender(&trust_store) {
                Ok(writer) => break writer,
                Err(error) if error.raw_os_error() == Some(libc::ENXIO) => {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                Err(error) => panic!("cannot open trust fixture: {error}"),
            }
        }
    })
    .await
    .expect("checked open did not read the trust store");
    send(
        &mut input,
        json!({"jsonrpc": "2.0", "method": "session/cancel", "params": {"sessionId": session}}),
    )
    .await;
    send(&mut input, prompt(4)).await;
    let busy = response(&mut output, 4).await;
    assert!(busy["error"]["message"]
        .as_str()
        .unwrap()
        .contains("already has a prompt"));
    std::fs::remove_file(&trust_store).unwrap();
    std::fs::write(&trust_store, &trusted).unwrap();
    writer.write_all(&trusted).await.unwrap();
    drop(writer);
    let stopped = response(&mut output, 3).await;
    assert_eq!(stopped["result"]["stopReason"], "cancelled", "{stopped}");
    assert!(cwd
        .join(format!(".sakana/sessions/{session}.jsonl"))
        .is_file());

    std::fs::write(cwd.join("AGENTS.md"), "Unreviewed workspace prompt.").unwrap();
    send(&mut input, prompt(5)).await;
    let ask = tokio::select! {
        message = receive(&mut output) => message,
        _ = model.accept() => panic!("unreviewed repository prompt reached the model"),
    };
    assert_eq!(ask["method"], "elicitation/create", "{ask}");
    assert_eq!(ask["params"]["sessionId"], session);
    send(
        &mut input,
        json!({"jsonrpc": "2.0", "id": ask["id"], "result": {"action": "decline"}}),
    )
    .await;
    let refused = response(&mut output, 5).await;
    assert!(refused["error"]["message"]
        .as_str()
        .unwrap()
        .contains("were not trusted"));
    finish(child, input).await;
    assert!(timeout(Duration::from_millis(75), model.accept())
        .await
        .is_err());
}

fn agent(home: &Path, endpoint: &str) -> Command {
    let mut command = agent_command(home, endpoint);
    command.args(["--no-web-search", "acp"]);
    command
}

fn agent_command(home: &Path, endpoint: &str) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_sakana"));
    command
        .current_dir(home)
        .env_clear()
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("SAKANA_HOME", home)
        .env("SAKANA_BASE_URL", endpoint)
        .env("SAKANA_MAX_RETRIES", "0")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true);
    command
}

fn approval(ask: &Value) -> Value {
    json!({"jsonrpc": "2.0", "id": ask["id"], "result": {"action": "accept", "content": {"trust": true}}})
}

fn request(id: u32, method: &str, params: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params})
}

async fn send(input: &mut ChildStdin, message: Value) {
    input
        .write_all(format!("{message}\n").as_bytes())
        .await
        .unwrap();
}

async fn receive(output: &mut Lines<BufReader<ChildStdout>>) -> Value {
    let line = timeout(DEADLINE, output.next_line())
        .await
        .expect("ACP reply timed out")
        .unwrap()
        .expect("agent stdout closed");
    let message: Value = serde_json::from_str(&line)
        .unwrap_or_else(|error| panic!("invalid ACP frame {line:?}: {error}"));
    assert_eq!(message["jsonrpc"], "2.0", "{message}");
    message
}

async fn response(output: &mut Lines<BufReader<ChildStdout>>, id: u32) -> Value {
    loop {
        let message = receive(output).await;
        if message["id"] == id {
            return message;
        }
        assert_eq!(message["method"], "$/cancel_request", "{message}");
    }
}

async fn model_request(listener: &TcpListener) -> (TcpStream, String) {
    timeout(DEADLINE, async {
        let (socket, _) = listener.accept().await.unwrap();
        let mut request = BufReader::new(socket);
        let mut headers = (&mut request).lines();
        let start = headers.next_line().await.unwrap().unwrap();
        assert!(start.starts_with("POST "), "{start}");
        let mut body_len = 0;
        while let Some(header) = headers.next_line().await.unwrap() {
            if header.is_empty() {
                break;
            }
            if let Some((name, length)) = header.split_once(':') {
                if name.eq_ignore_ascii_case("content-length") {
                    body_len = length.trim().parse().unwrap();
                }
            }
        }
        let mut body = vec![0; body_len];
        request.read_exact(&mut body).await.unwrap();
        (request.into_inner(), String::from_utf8(body).unwrap())
    })
    .await
    .expect("mock model request timed out")
}

async fn sse(mut socket: TcpStream, events: &[Value], complete: bool) -> TcpStream {
    socket
        .write_all(
            b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
        )
        .await
        .unwrap();
    for event in events {
        socket
            .write_all(format!("data: {event}\n\n").as_bytes())
            .await
            .unwrap();
    }
    if complete {
        socket
            .write_all(b"data: {\"type\":\"response.completed\"}\n\n")
            .await
            .unwrap();
        socket.shutdown().await.unwrap();
    }
    socket
}
