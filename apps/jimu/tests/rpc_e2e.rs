mod config_fixture;
use config_fixture::assert_default_tools;
use serde_json::{Value, json};
use std::path::Path;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::Notify;

struct RpcClientProc {
    child: Child,
    stdin: Option<ChildStdin>,
    stdout: BufReader<ChildStdout>,
    buf: Vec<u8>,
    _fixture_home: tempfile::TempDir,
}

impl RpcClientProc {
    fn spawn(args: &[&str]) -> Self {
        Self::spawn_with_home(args, tempfile::tempdir().expect("fixture home"))
    }

    fn spawn_with_home(args: &[&str], home: tempfile::TempDir) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_jimu"))
            .args(args)
            .env("HOME", home.path())
            .env("JIMU_HOME", home.path().join(".jimu"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn jimu binary");
        let stdin = child.stdin.take().expect("piped stdin");
        let stdout = BufReader::new(child.stdout.take().expect("piped stdout"));
        Self {
            child,
            stdin: Some(stdin),
            stdout,
            buf: Vec::with_capacity(4096),
            _fixture_home: home,
        }
    }

    async fn send_raw_bytes(&mut self, bytes: &[u8]) {
        let stdin = self.stdin.as_mut().expect("stdin still open");
        stdin.write_all(bytes).await.expect("write stdin");
        stdin.flush().await.expect("flush stdin");
    }

    async fn send_json(&mut self, val: &Value) {
        let mut line = serde_json::to_string(val).expect("serialize cmd");
        line.push('\n');
        self.send_raw_bytes(line.as_bytes()).await;
    }

    /// Strict LF byte reader matching RPC framing (never splits on U+2028/U+2029).
    async fn next_record(&mut self) -> Value {
        self.buf.clear();
        let n = self
            .stdout
            .read_until(b'\n', &mut self.buf)
            .await
            .expect("read stdout");
        assert!(n > 0, "unexpected EOF on jimu stdout");
        if self.buf.last() == Some(&b'\n') {
            self.buf.pop();
        }
        if self.buf.last() == Some(&b'\r') {
            self.buf.pop();
        }
        let text = String::from_utf8(self.buf.clone()).expect("valid utf8 record");
        serde_json::from_str(&text).unwrap_or_else(|e| panic!("invalid JSON record `{text}`: {e}"))
    }

    async fn read_response_for(&mut self, id: &str) -> (Value, Vec<Value>) {
        let mut events = Vec::new();
        loop {
            let rec = self.next_record().await;
            if rec.get("type").and_then(Value::as_str) == Some("response")
                && rec.get("id").and_then(Value::as_str) == Some(id)
            {
                return (rec, events);
            }
            events.push(rec);
        }
    }

    async fn close_stdin_and_wait(mut self) -> std::process::ExitStatus {
        drop(self.stdin.take());
        self.child.wait().await.expect("wait child")
    }
}

async fn read_http_request_body(stream: &mut TcpStream) -> String {
    read_http_request(stream).await.1
}

async fn read_http_request(stream: &mut TcpStream) -> (String, String) {
    let mut raw = Vec::new();
    let mut tmp = [0u8; 4096];
    let header_end;
    loop {
        let n = stream.read(&mut tmp).await.expect("read http req");
        assert!(n > 0, "client closed before full headers");
        raw.extend_from_slice(&tmp[..n]);
        if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
            header_end = pos + 4;
            break;
        }
    }
    let headers_str = String::from_utf8_lossy(&raw[..header_end]);
    let content_len: usize = headers_str
        .lines()
        .find_map(|l| {
            let (k, v) = l.split_once(':')?;
            if k.eq_ignore_ascii_case("content-length") {
                v.trim().parse().ok()
            } else {
                None
            }
        })
        .unwrap_or(0);

    while raw.len() < header_end + content_len {
        let n = stream.read(&mut tmp).await.expect("read http body");
        if n == 0 {
            break;
        }
        raw.extend_from_slice(&tmp[..n]);
    }
    (
        String::from_utf8_lossy(&raw[..header_end]).into_owned(),
        String::from_utf8_lossy(&raw[header_end..header_end + content_len]).into_owned(),
    )
}

fn sse_chunk(delta: Value, finish_reason: Option<&str>) -> String {
    let payload = json!({
        "id": "chatcmpl-mock",
        "object": "chat.completion.chunk",
        "choices": [{
            "index": 0,
            "delta": delta,
            "finish_reason": finish_reason,
        }]
    });
    format!("data: {payload}\n\n")
}

async fn write_sse_headers(stream: &mut TcpStream) {
    let headers = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nConnection: close\r\n\r\n";
    stream
        .write_all(headers.as_bytes())
        .await
        .expect("write sse headers");
    stream.flush().await.expect("flush headers");
}

#[tokio::test]
async fn rpc_full_lifecycle_over_stdio_pipes() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let ws = tmp.path();
    std::fs::write(ws.join("input.txt"), "alpha-file-content").expect("write input.txt");
    std::fs::create_dir(ws.join(".git")).expect("set project root");
    let home = tempfile::tempdir().expect("fixture home");
    let data_dir = home.path().join("data");
    for (root, name) in [
        (ws.join(".agents/skills"), "rpc-agents-skill"),
        (ws.join(".jimu/skills"), "rpc-project-skill"),
        (ws.join("extra-skills"), "rpc-extra-skill"),
        (home.path().join(".agents/skills"), "rpc-user-agents-skill"),
        (data_dir.join("skills"), "rpc-user-jimu-skill"),
    ] {
        let dir = root.join(name);
        std::fs::create_dir_all(&dir).expect("create skill folder");
        std::fs::write(
            dir.join("SKILL.md"),
            format!("---\nname: {name}\ndescription: RPC fixture\n---\n"),
        )
        .expect("write skill");
    }
    let extra_instructions = ws.join("extra.md");
    let last_instructions = ws.join("last.md");
    let instruction_sources = [
        (
            home.path().join(".agents/AGENTS.md"),
            "neutral user instructions",
        ),
        (data_dir.join("AGENTS.md"), "data directory instructions"),
        (ws.join("AGENTS.override.md"), "workspace instructions"),
        (extra_instructions.clone(), "explicit instructions one"),
        (last_instructions.clone(), "explicit instructions two"),
    ];
    for (file, text) in &instruction_sources {
        std::fs::write(file, text).unwrap();
    }
    let extra_skills = ws.join("extra-skills");

    let hook_settings = json!({
        "hooks": {
            "PostToolUse": [
                {
                    "matcher": "^read$",
                    "hooks": [
                        {
                            "type": "command",
                            "command": r#"printf '{"additionalContext":"[post-hook-ok]"}'"#
                        }
                    ]
                }
            ]
        }
    });
    let hook_settings_str = hook_settings.to_string();

    let session_path = ws.join("session.jsonl");

    // Local loopback mock OpenAI Chat Completions SSE server.
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback");
    let addr = listener.local_addr().expect("local addr");
    let captured_bodies: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let release_req1 = Arc::new(Notify::new());

    let srv_bodies = Arc::clone(&captured_bodies);
    let srv_release_req1 = Arc::clone(&release_req1);

    let server_handle = tokio::spawn(async move {
        let mut req_idx = 0usize;
        while let Ok((mut socket, _)) = listener.accept().await {
            let body_str = read_http_request_body(&mut socket).await;
            let body_json: Value = serde_json::from_str(&body_str).expect("valid req json");
            srv_bodies.lock().unwrap().push(body_json);
            req_idx += 1;

            write_sse_headers(&mut socket).await;

            match req_idx {
                1 => {
                    // Emit initial delta, wait for test to inspect streaming state & enqueue steer,
                    // then emit write + read tool calls.
                    let chunk1 = sse_chunk(
                        json!({ "role": "assistant", "content": "working..." }),
                        None,
                    );
                    socket.write_all(chunk1.as_bytes()).await.unwrap();
                    socket.flush().await.unwrap();

                    srv_release_req1.notified().await;

                    let tc_write = sse_chunk(
                        json!({
                            "tool_calls": [{
                                "index": 0,
                                "id": "call_write_1",
                                "type": "function",
                                "function": {
                                    "name": "write",
                                    "arguments": "{\"path\":\"created.txt\",\"content\":\"hello-jimu\"}"
                                }
                            }]
                        }),
                        None,
                    );
                    let tc_read = sse_chunk(
                        json!({
                            "tool_calls": [{
                                "index": 1,
                                "id": "call_read_1",
                                "type": "function",
                                "function": {
                                    "name": "read",
                                    "arguments": "{\"path\":\"input.txt\"}"
                                }
                            }]
                        }),
                        Some("tool_calls"),
                    );
                    socket.write_all(tc_write.as_bytes()).await.unwrap();
                    socket.write_all(tc_read.as_bytes()).await.unwrap();
                    socket.write_all(b"data: [DONE]\n\n").await.unwrap();
                    socket.flush().await.unwrap();
                }
                2 => {
                    let c1 = sse_chunk(json!({ "role": "assistant", "content": "Done " }), None);
                    let c2 = sse_chunk(json!({ "content": "after steer!" }), Some("stop"));
                    socket.write_all(c1.as_bytes()).await.unwrap();
                    socket.write_all(c2.as_bytes()).await.unwrap();
                    socket.write_all(b"data: [DONE]\n\n").await.unwrap();
                    socket.flush().await.unwrap();
                }
                3 => {
                    // Emit one delta then hold open until client aborts the connection.
                    let c1 = sse_chunk(
                        json!({ "role": "assistant", "content": "partial-before-abort" }),
                        None,
                    );
                    let _ = socket.write_all(c1.as_bytes()).await;
                    let _ = socket.flush().await;
                    // Wait for client disconnect (abort).
                    let mut drain = [0u8; 64];
                    let _ = socket.read(&mut drain).await;
                }
                _ => {
                    let c1 = sse_chunk(
                        json!({ "role": "assistant", "content": "extra" }),
                        Some("stop"),
                    );
                    let _ = socket.write_all(c1.as_bytes()).await;
                    let _ = socket.write_all(b"data: [DONE]\n\n").await;
                    let _ = socket.flush().await;
                }
            }
        }
    });

    let base_url = format!("http://{addr}/v1");
    let cwd_str = ws.display().to_string();
    let session_str = session_path.display().to_string();

    let mut proc = RpcClientProc::spawn_with_home(
        &[
            "--mode",
            "rpc",
            "--cwd",
            &cwd_str,
            "--provider",
            "mock",
            "--model",
            "mock-1",
            "--api",
            "openai-completions",
            "--base-url",
            &base_url,
            "--session",
            &session_str,
            "--settings",
            &hook_settings_str,
            "--skill-dir",
            extra_skills.to_str().unwrap(),
            "--jimu-home",
            data_dir.to_str().unwrap(),
            "--walk-boundary=cwd-only",
            "--instruction-max-bytes=unlimited",
            "--instruction-file",
            extra_instructions.to_str().unwrap(),
            "--instruction-file",
            last_instructions.to_str().unwrap(),
        ],
        home,
    );

    // 1. Malformed JSON emits parse error without crashing.
    proc.send_raw_bytes(b"{not-valid-json\n").await;
    let parse_err = proc.next_record().await;
    assert_eq!(parse_err["type"], "response");
    assert_eq!(parse_err["command"], "parse");
    assert_eq!(parse_err["success"], false);

    // 2. get_state reflects model, tools, and loaded JS extension.
    proc.send_json(&json!({ "id": "s1", "type": "get_state" }))
        .await;
    let (state_resp, _) = proc.read_response_for("s1").await;
    assert_eq!(state_resp["success"], true);
    assert_eq!(state_resp["data"]["model"]["id"], "mock-1");
    assert_eq!(state_resp["data"]["is_streaming"], false);
    let tools: Vec<&str> = state_resp["data"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    for name in [
        "read",
        "write",
        "edit",
        "exec",
        "find",
        "grep",
        "exec_command",
        "write_stdin",
        "monitor",
        "sleep",
        "web_fetch",
    ] {
        assert!(tools.contains(&name), "missing default tool {name}");
    }
    assert!(
        !tools.contains(&"bash"),
        "legacy duplicate bash tool must not be registered"
    );
    assert_eq!(state_resp["data"]["hook_count"], 1);
    assert_eq!(state_resp["data"]["approval_enabled"], false);

    // 3. set_context queues named context block for the next turn.
    proc.send_json(&json!({
        "id": "ctx1",
        "type": "set_context",
        "name": "workspace_env",
        "text": "mode=test"
    }))
    .await;
    let (r_ctx1, _) = proc.read_response_for("ctx1").await;
    assert_eq!(r_ctx1["data"]["changed"], true);

    for command in [
        json!({"id":"append-ctx","type":"append_context","name":"fixture","text":"one-off RPC context"}),
        json!({"id":"append-meta","type":"append_meta","text":"raw RPC context"}),
        json!({"id":"steer-mode","type":"set_steering_mode","mode":"all"}),
    ] {
        proc.send_json(&command).await;
        assert_eq!(
            proc.read_response_for(command["id"].as_str().unwrap())
                .await
                .0["success"],
            true
        );
    }

    // 4. Send prompt containing raw UTF-8 U+2028 inside JSON string (must not split record!).
    let raw_prompt = "{\"id\":\"p1\",\"type\":\"prompt\",\"isMeta\":true,\"message\":\"hello\u{2028}world\"}\r\n";
    proc.send_raw_bytes(raw_prompt.as_bytes()).await;
    let (p1_resp, _) = proc.read_response_for("p1").await;
    assert_eq!(p1_resp["success"], true);
    assert_eq!(p1_resp["data"]["disposition"], "started");

    // Wait until streaming delta arrives so we know Request 1 is active mid-stream.
    let mut saw_context_event = false;
    let mut saw_skill_catalog = false;
    loop {
        let ev = proc.next_record().await;
        if ev["type"] == "context_appended" && ev["name"] == "workspace_env" {
            saw_context_event = true;
        }
        if ev["type"] == "context_appended" && ev["name"] == "skills" {
            let text = ev["text"].as_str().unwrap();
            assert!(
                text.contains("rpc-agents-skill")
                    && text.contains("rpc-project-skill")
                    && text.contains("rpc-extra-skill")
                    && text.contains("rpc-user-agents-skill")
                    && text.contains("rpc-user-jimu-skill")
            );
            saw_skill_catalog = true;
        }
        if ev["type"] == "message_update"
            && ev["assistant_message_event"]["type"] == "text_delta"
            && ev["assistant_message_event"]["delta"] == "working..."
        {
            break;
        }
    }
    assert!(saw_context_event, "expected context_appended event");
    assert!(saw_skill_catalog, "expected discovered skills in context");

    // Concurrently inspect state & enqueue mid-stream steer while prompt is running.
    proc.send_json(&json!({ "id": "s2", "type": "get_state" }))
        .await;
    let (s2_resp, _) = proc.read_response_for("s2").await;
    assert_eq!(s2_resp["data"]["is_streaming"], true);

    proc.send_json(&json!({
        "id": "st1",
        "type": "steer",
        "message": "switch to beta"
    }))
    .await;
    let (st1_resp, _) = proc.read_response_for("st1").await;
    assert_eq!(st1_resp["success"], true);
    assert_eq!(st1_resp["data"]["disposition"], "queued");

    proc.send_json(&json!({
        "id":"hidden-steer","type":"steer","message":"hidden RPC steer","isMeta":true
    }))
    .await;
    assert_eq!(
        proc.read_response_for("hidden-steer").await.0["data"]["disposition"],
        "queued"
    );

    // Release Request 1 so tool calls run and queued steer is delivered to Request 2.
    release_req1.notify_one();

    let mut saw_steered = false;
    let mut saw_read_hooked = false;
    let mut streamed_text = String::new();
    loop {
        let ev = proc.next_record().await;
        match ev["type"].as_str() {
            Some("steered") => {
                assert_eq!(ev["text"], "switch to beta");
                saw_steered = true;
            }
            Some("tool_execution_end") => {
                if ev["tool_name"] == "read" {
                    let out: String = ev["result"]["content"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(|part| part["text"].as_str())
                        .collect();
                    if out.contains("alpha-file-content") && out.contains("[post-hook-ok]") {
                        saw_read_hooked = true;
                    }
                }
            }
            Some("message_update") => {
                if ev["assistant_message_event"]["type"] == "text_delta" {
                    streamed_text.push_str(
                        ev["assistant_message_event"]["delta"]
                            .as_str()
                            .unwrap_or(""),
                    );
                }
            }
            Some("agent_settled") => {
                assert_eq!(ev["aborted"], false);
                break;
            }
            _ => {}
        }
    }

    assert!(saw_steered, "expected steered event");
    assert!(saw_read_hooked, "expected PostToolUse hook output");
    assert_eq!(streamed_text, "Done after steer!");
    assert_eq!(
        std::fs::read_to_string(ws.join("created.txt")).expect("created.txt"),
        "hello-jimu"
    );

    // Verify wire requests captured U+2028, <system-reminder>, JS hook output, and steer message.
    {
        let bodies = captured_bodies.lock().unwrap();
        assert!(bodies.len() >= 2);
        let req1_msgs: Vec<&str> = bodies[0]["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|m| m["content"].as_str())
            .collect();
        assert!(
            req1_msgs.iter().any(|c| c.contains("hello\u{2028}world")),
            "expected U+2028 preserved in request 1 messages: {req1_msgs:?}"
        );
        assert!(
            req1_msgs
                .iter()
                .any(|c| c.contains("<system-reminder name=\"workspace_env\">")),
            "expected <system-reminder> in request 1 messages: {req1_msgs:?}"
        );
        let instructions = req1_msgs
            .iter()
            .find(|content| content.contains("<system-reminder name=\"instructions\">"))
            .unwrap();
        let positions: Vec<_> = instruction_sources
            .iter()
            .map(|(_, text)| instructions.find(text).unwrap())
            .collect();
        assert!(positions.windows(2).all(|pair| pair[0] < pair[1]));
        let req2_str = serde_json::to_string(&bodies[1]).unwrap();
        assert!(req2_str.contains("[post-hook-ok]"));
        assert!(req2_str.contains("switch to beta"));
        assert!(req2_str.contains("hidden RPC steer"));
        assert!(
            req1_msgs
                .iter()
                .any(|text| text.contains("raw RPC context"))
        );
        assert!(
            req1_msgs
                .iter()
                .any(|text| text.contains("one-off RPC context"))
        );
        for body in &bodies[..2] {
            let bytes = body.to_string();
            assert!(!bytes.contains("is_meta") && !bytes.contains("isMeta"));
        }
    }

    for include_meta in [true, false] {
        let mut command = json!({"id":"msgs","type":"get_messages"});
        if !include_meta {
            command["includeMeta"] = json!(false);
        }
        proc.send_json(&command).await;
        let (response, _) = proc.read_response_for("msgs").await;
        let users = response["data"]["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|message| message["role"] == "user")
            .collect::<Vec<_>>();
        assert!(
            users
                .iter()
                .any(|user| user["content"][0]["text"] == "switch to beta")
        );
        for text in ["hello\u{2028}world", "raw RPC context", "hidden RPC steer"] {
            let matching = users
                .iter()
                .filter(|user| user["content"][0]["text"] == text)
                .collect::<Vec<_>>();
            assert_eq!(matching.len(), usize::from(include_meta), "{text}");
            assert!(
                matching.iter().all(|user| user["is_meta"] == true),
                "{text}"
            );
        }
        if !include_meta {
            assert_eq!(users.len(), 1);
        }
    }

    // Check deduplication after turn flushed the context block onto the branch.
    proc.send_json(&json!({
        "id": "ctx2",
        "type": "set_context",
        "name": "workspace_env",
        "text": "mode=test"
    }))
    .await;
    let (r_ctx2, _) = proc.read_response_for("ctx2").await;
    assert_eq!(r_ctx2["data"]["changed"], false);

    // Check get_last_assistant_text.
    proc.send_json(&json!({ "id": "last1", "type": "get_last_assistant_text" }))
        .await;
    let (last_resp, _) = proc.read_response_for("last1").await;
    assert_eq!(last_resp["data"]["text"], "Done after steer!");

    // 5. Mid-stream abort.
    proc.send_json(&json!({
        "id": "p2",
        "type": "prompt",
        "message": "long running request"
    }))
    .await;
    let (p2_resp, _) = proc.read_response_for("p2").await;
    assert_eq!(p2_resp["data"]["disposition"], "started");

    loop {
        let ev = proc.next_record().await;
        if ev["type"] == "message_update"
            && ev["assistant_message_event"]["type"] == "text_delta"
            && ev["assistant_message_event"]["delta"] == "partial-before-abort"
        {
            break;
        }
    }

    proc.send_json(&json!({ "id": "ab1", "type": "abort" }))
        .await;
    let (ab1_resp, ab_events) = proc.read_response_for("ab1").await;
    assert_eq!(ab1_resp["success"], true);
    assert!(
        ab_events
            .iter()
            .any(|e| e["type"] == "agent_settled" && e["aborted"] == true),
        "expected agent_settled(aborted=true) before abort response"
    );

    // 6. get_entries, get_tree, fork, and queue/config commands.
    proc.send_json(&json!({ "id": "ent1", "type": "get_entries" }))
        .await;
    let (ent_resp, _) = proc.read_response_for("ent1").await;
    let entries = ent_resp["data"]["entries"].as_array().unwrap();
    assert!(entries.len() >= 4);
    assert_eq!(
        entries
            .iter()
            .filter(|entry| entry["message"]["content"][0]["text"] == "raw RPC context")
            .count(),
        1
    );
    let fork_target_id = entries[1]["id"].as_str().unwrap().to_string();

    proc.send_json(&json!({ "id": "fk1", "type": "fork", "entry_id": fork_target_id }))
        .await;
    let (fk_resp, fk_events) = proc.read_response_for("fk1").await;
    assert_eq!(fk_resp["success"], true);
    assert_eq!(fk_resp["data"]["leaf_id"], fork_target_id);
    assert!(fk_events.iter().any(|e| e["type"] == "forked"));

    proc.send_json(&json!({ "id": "tr1", "type": "get_tree" }))
        .await;
    let (tr_resp, _) = proc.read_response_for("tr1").await;
    assert_eq!(tr_resp["data"]["leaf_id"], fork_target_id);
    assert!(!tr_resp["data"]["tree"].as_array().unwrap().is_empty());

    // Queue + clear_queue
    proc.send_json(&json!({ "id": "q1", "type": "steer", "message": "queued-s" }))
        .await;
    let _ = proc.read_response_for("q1").await;
    proc.send_json(&json!({ "id": "q2", "type": "clear_queue" }))
        .await;
    let (clr_resp, _) = proc.read_response_for("q2").await;
    assert_eq!(clr_resp["data"]["steering"], json!(["queued-s"]));

    // Model + thinking + fast + auto_compaction
    proc.send_json(&json!({
        "id": "m1",
        "type": "set_model",
        "provider": "mock",
        "model_id": "mock-2"
    }))
    .await;
    let (m1_resp, _) = proc.read_response_for("m1").await;
    assert_eq!(m1_resp["success"], true);
    assert_eq!(m1_resp["data"]["id"], "mock-2");

    proc.send_json(&json!({ "id": "m2", "type": "get_available_models" }))
        .await;
    let (m2_resp, _) = proc.read_response_for("m2").await;
    assert_eq!(m2_resp["data"]["models"].as_array().unwrap().len(), 2);

    proc.send_json(&json!({ "id": "th1", "type": "set_thinking_level", "level": "medium" }))
        .await;
    assert_eq!(proc.read_response_for("th1").await.0["success"], true);

    proc.send_json(&json!({ "id": "f1", "type": "set_fast", "fast": true }))
        .await;
    assert_eq!(proc.read_response_for("f1").await.0["success"], true);

    proc.send_json(&json!({ "id": "rn1", "type": "set_session_name", "name": "  RPC   Session " }))
        .await;
    let (rn1_resp, _) = proc.read_response_for("rn1").await;
    assert_eq!(rn1_resp["success"], true);
    assert_eq!(rn1_resp["data"]["name"], "RPC Session");

    proc.send_json(&json!({ "id": "st_rn", "type": "get_state" }))
        .await;
    let (st_rn_resp, _) = proc.read_response_for("st_rn").await;
    assert_eq!(st_rn_resp["data"]["session_name"], "RPC Session");

    proc.send_json(&json!({ "id": "ac1", "type": "set_auto_compaction", "enabled": false }))
        .await;
    assert_eq!(
        proc.read_response_for("ac1").await.0["data"]["enabled"],
        false
    );

    // Verify session JSONL persisted on disk, then test new_session + switch_session.
    assert!(Path::new(&session_path).exists());
    proc.send_json(&json!({ "id": "ns1", "type": "new_session" }))
        .await;
    let (ns_resp, _) = proc.read_response_for("ns1").await;
    assert_eq!(ns_resp["success"], true);
    let new_sid = ns_resp["data"]["session_id"].as_str().unwrap().to_string();

    proc.send_json(&json!({
        "id": "sw1",
        "type": "switch_session",
        "session_path": session_str
    }))
    .await;
    let (sw_resp, _) = proc.read_response_for("sw1").await;
    assert_eq!(sw_resp["success"], true);
    assert_ne!(sw_resp["data"]["session_id"].as_str().unwrap(), new_sid);

    // 7. Clean exit on stdin EOF.
    let status = proc.close_stdin_and_wait().await;
    assert!(status.success(), "expected clean exit 0, got {status}");

    server_handle.abort();
}

#[tokio::test]
async fn rpc_live_deepseek_smoke_if_key_present() {
    if std::env::var("DORA_TEST_DEEPSEEK_KEY")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .is_none()
    {
        return;
    }

    let workspace = tempfile::tempdir().expect("live fixture workspace");
    let mut proc = RpcClientProc::spawn(&[
        "--mode",
        "rpc",
        "--cwd",
        workspace.path().to_str().unwrap(),
        "--no-session",
        "--no-tools",
        "--provider",
        "deepseek",
        "--model",
        "deepseek-flash",
        "--api",
        "openai-completions",
        "--base-url",
        "https://api.deepseek.com/v1",
        "--api-key-env",
        "DORA_TEST_DEEPSEEK_KEY",
    ]);

    proc.send_json(&json!({
        "id": "live-1",
        "type": "prompt",
        "message": "Reply with exactly the single word PONG."
    }))
    .await;
    let (resp, _) = proc.read_response_for("live-1").await;
    assert_eq!(resp["success"], true);
    assert_eq!(resp["data"]["disposition"], "started");

    let mut saw_delta = false;
    loop {
        let ev = proc.next_record().await;
        if ev["type"] == "message_update" && ev["assistant_message_event"]["type"] == "text_delta" {
            saw_delta = true;
        }
        if ev["type"] == "agent_settled" {
            assert_eq!(ev["aborted"], false);
            break;
        }
    }
    assert!(
        saw_delta,
        "expected streaming text_delta from live DeepSeek"
    );

    proc.send_json(&json!({ "id": "live-last", "type": "get_last_assistant_text" }))
        .await;
    let (last, _) = proc.read_response_for("live-last").await;
    let reply = last["data"]["text"].as_str().unwrap_or("");
    assert!(!reply.trim().is_empty(), "expected non-empty live reply");

    let status = proc.close_stdin_and_wait().await;
    assert!(status.success(), "expected clean exit 0, got {status}");
}

#[tokio::test]
async fn rpc_review_regressions_defaults_init_oneshot_model_restore_and_async_compact() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let ws = tmp.path();
    let cwd_str = ws.display().to_string();

    // #13: Initialization failure (--session pointing to a directory) must exit non-zero immediately without hanging.
    let bad_init = Command::new(env!("CARGO_BIN_EXE_jimu"))
        .args(["--mode", "rpc", "--cwd", &cwd_str, "--session", &cwd_str])
        .stdin(Stdio::null())
        .output()
        .await
        .expect("run jimu with dir session");
    assert!(
        !bad_init.status.success(),
        "expected non-zero exit when --session is a directory"
    );
    let bad_stderr = String::from_utf8_lossy(&bad_init.stderr);
    assert!(
        bad_stderr.contains("error:"),
        "expected error on stderr: {bad_stderr}"
    );

    // #9: Built-in presets provide connection metadata only (no hardcoded legacy model IDs).
    let empty_home = tempfile::tempdir().expect("empty home");
    let empty_home_str = empty_home.path().display().to_string();
    for (provider, expected_url) in [
        ("anthropic", "https://api.anthropic.com"),
        ("deepseek", "https://api.deepseek.com/v1"),
    ] {
        let mut p = RpcClientProc::spawn(&[
            "--mode",
            "rpc",
            "--no-session",
            "--no-tools",
            "--jimu-home",
            &empty_home_str,
            "--provider",
            provider,
        ]);
        p.send_json(&json!({ "id": "st", "type": "get_state" }))
            .await;
        let (resp, _) = p.read_response_for("st").await;
        assert_eq!(resp["data"]["model"]["id"], "");
        assert_eq!(resp["data"]["model"]["base_url"], expected_url);
        assert!(p.close_stdin_and_wait().await.success());
    }

    // #14: One-shot text & json modes exit non-zero on provider request failure (closed loopback port).
    let dead_listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let dead_addr = dead_listener.local_addr().expect("addr");
    drop(dead_listener);
    let dead_url = format!("http://{dead_addr}/v1");

    let oneshot_text = Command::new(env!("CARGO_BIN_EXE_jimu"))
        .args([
            "-p",
            "--no-user-instructions",
            "--no-session",
            "--no-tools",
            "--provider",
            "mock",
            "-m",
            "mock-1",
            "--api",
            "openai-completions",
            "--base-url",
            &dead_url,
            "ping",
        ])
        .output()
        .await
        .expect("run oneshot text");
    assert!(
        !oneshot_text.status.success(),
        "expected non-zero exit in text mode"
    );
    assert!(
        !oneshot_text.stderr.is_empty(),
        "expected error message on stderr in text mode"
    );

    let oneshot_json = Command::new(env!("CARGO_BIN_EXE_jimu"))
        .args([
            "--mode",
            "json",
            "--no-instructions",
            "--no-session",
            "--no-tools",
            "--provider",
            "mock",
            "--model",
            "mock-1",
            "--api",
            "openai-completions",
            "--base-url",
            &dead_url,
            "ping",
        ])
        .output()
        .await
        .expect("run oneshot json");
    assert!(
        !oneshot_json.status.success(),
        "expected non-zero exit in json mode"
    );

    // #15 & #16: Model persistence across restart + non-blocking manual compact with get_state & abort.
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind mock");
    let addr = listener.local_addr().expect("local addr");
    let compact_req_seen = Arc::new(Notify::new());
    let srv_compact_seen = Arc::clone(&compact_req_seen);

    let server = tokio::spawn(async move {
        let mut idx = 0usize;
        while let Ok((mut sock, _)) = listener.accept().await {
            let _ = read_http_request_body(&mut sock).await;
            idx += 1;
            write_sse_headers(&mut sock).await;
            if idx == 1 {
                let c = sse_chunk(
                    json!({ "role": "assistant", "content": "turn1 ok" }),
                    Some("stop"),
                );
                let _ = sock.write_all(c.as_bytes()).await;
                let _ = sock.write_all(b"data: [DONE]\n\n").await;
                let _ = sock.flush().await;
            } else {
                // Stall compaction summarization stream until aborted by client.
                srv_compact_seen.notify_one();
                let mut buf = [0u8; 64];
                let _ = sock.read(&mut buf).await;
            }
        }
    });

    let base_url = format!("http://{addr}/v1");
    let session_path = ws.join("persist-model.jsonl");
    let session_str = session_path.display().to_string();

    // First process: set_model to custom local/chosen + run 1 turn so compaction has messages.
    {
        let mut p1 = RpcClientProc::spawn(&[
            "--mode",
            "rpc",
            "--cwd",
            &cwd_str,
            "--no-tools",
            "--session",
            &session_str,
        ]);
        p1.send_json(&json!({
            "id": "sm1",
            "type": "set_model",
            "provider": "local",
            "model_id": "chosen",
            "api": "openai-completions",
            "base_url": base_url,
            "context_window": 32000,
            "max_output_tokens": 4096,
            "supports_images": false,
            "supports_reasoning": false
        }))
        .await;
        let (sm_resp, _) = p1.read_response_for("sm1").await;
        assert_eq!(sm_resp["success"], true);

        p1.send_json(&json!({ "id": "pr1", "type": "prompt", "message": "hello" }))
            .await;
        let (pr_resp, _) = p1.read_response_for("pr1").await;
        assert_eq!(pr_resp["success"], true);
        loop {
            let ev = p1.next_record().await;
            if ev["type"] == "agent_settled" {
                assert_eq!(ev["aborted"], false);
                break;
            }
        }
        assert!(p1.close_stdin_and_wait().await.success());
    }

    // Second process: reopen same --session WITHOUT --provider/--model -> restores local/chosen & custom base_url!
    {
        let mut p2 = RpcClientProc::spawn(&[
            "--mode",
            "rpc",
            "--cwd",
            &cwd_str,
            "--no-tools",
            "--session",
            &session_str,
        ]);
        p2.send_json(&json!({ "id": "gs1", "type": "get_state" }))
            .await;
        let (gs_resp, _) = p2.read_response_for("gs1").await;
        assert_eq!(gs_resp["data"]["model"]["provider"], "local");
        assert_eq!(gs_resp["data"]["model"]["id"], "chosen");
        assert_eq!(gs_resp["data"]["model"]["base_url"], base_url);
        assert_eq!(gs_resp["data"]["model"]["context_window"], 32000);

        // #16: Trigger manual compact (stalls on mock server), then verify get_state & busy prompt & abort do NOT block!
        p2.send_json(&json!({ "id": "cmp1", "type": "compact" }))
            .await;
        compact_req_seen.notified().await;

        p2.send_json(&json!({ "id": "gs2", "type": "get_state" }))
            .await;
        let (gs2_resp, _) = p2.read_response_for("gs2").await;
        assert_eq!(gs2_resp["success"], true);
        assert_eq!(gs2_resp["data"]["is_compacting"], true);

        p2.send_json(&json!({ "id": "busy1", "type": "prompt", "message": "blocked" }))
            .await;
        let (busy_resp, _) = p2.read_response_for("busy1").await;
        assert_eq!(busy_resp["success"], false);

        p2.send_json(&json!({ "id": "ab_cmp", "type": "abort" }))
            .await;
        let (ab_resp, between) = p2.read_response_for("ab_cmp").await;
        assert_eq!(ab_resp["success"], true);
        assert!(
            between
                .iter()
                .any(|r| r["type"] == "response" && r["id"] == "cmp1" && r["success"] == false),
            "expected aborted compact error response before abort settled: {between:?}"
        );

        assert!(p2.close_stdin_and_wait().await.success());
    }

    server.abort();
}

#[cfg(unix)]
#[tokio::test]
async fn rpc_reports_persistence_error_when_session_file_unwritable() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = tempfile::tempdir().expect("tempdir");
    let ws = tmp.path();
    let session_path = ws.join("readonly.jsonl");
    let cwd_str = ws.display().to_string();
    let session_str = session_path.display().to_string();

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind mock");
    let addr = listener.local_addr().expect("addr");
    let server = tokio::spawn(async move {
        if let Ok((mut sock, _)) = listener.accept().await {
            let _ = read_http_request_body(&mut sock).await;
            write_sse_headers(&mut sock).await;
            let c = sse_chunk(
                json!({ "role": "assistant", "content": "ok" }),
                Some("stop"),
            );
            let _ = sock.write_all(c.as_bytes()).await;
            let _ = sock.write_all(b"data: [DONE]\n\n").await;
            let _ = sock.flush().await;
        }
    });

    let base_url = format!("http://{addr}/v1");
    let mut proc = RpcClientProc::spawn(&[
        "--mode",
        "rpc",
        "--cwd",
        &cwd_str,
        "--no-tools",
        "--provider",
        "mock",
        "--model",
        "mock-1",
        "--api",
        "openai-completions",
        "--base-url",
        &base_url,
        "--session",
        &session_str,
    ]);

    // Ensure session header/baseline is written, then make file read-only so append_message fails.
    proc.send_json(&json!({ "id": "s0", "type": "get_state" }))
        .await;
    let _ = proc.read_response_for("s0").await;
    std::fs::set_permissions(&session_path, std::fs::Permissions::from_mode(0o444))
        .expect("chmod 0444");

    proc.send_json(&json!({ "id": "p_err", "type": "prompt", "message": "cannot persist" }))
        .await;
    let (p_resp, _) = proc.read_response_for("p_err").await;
    assert_eq!(p_resp["success"], true);

    let settled_error = loop {
        let ev = proc.next_record().await;
        if ev["type"] == "agent_settled" {
            break ev["error"].as_str().map(ToString::to_string);
        }
    };

    // Restore permissions so tempdir cleanup succeeds.
    let _ = std::fs::set_permissions(&session_path, std::fs::Permissions::from_mode(0o644));
    assert!(
        settled_error
            .as_deref()
            .is_some_and(|e| e.contains("failed to persist session message")),
        "expected persistence failure on agent_settled, got: {settled_error:?}"
    );

    assert!(proc.close_stdin_and_wait().await.success());
    server.abort();
}

#[tokio::test]
async fn acp_modes_initialize_over_stdio() {
    let mut peer = RpcClientProc::spawn(&["acp"]);
    peer.send_json(&json!({
        "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": 1}
    }))
    .await;
    let response = peer.next_record().await;
    assert_eq!(response["jsonrpc"], "2.0");
    assert_eq!(response["id"], 1);
    assert_eq!(response["result"]["protocolVersion"], 1);
    assert_eq!(response["result"]["agentInfo"]["name"], "jimu");
    peer.send_raw_bytes(b" \t\n{broken}\n").await;
    let malformed = peer.next_record().await;
    assert_eq!(malformed["error"]["code"], -32700);
    peer.send_json(&json!([])).await;
    assert_eq!(peer.next_record().await["error"]["code"], -32600);
    peer.send_json(&json!([
        {"jsonrpc":"2.0","method":"_ignored"},
        {"jsonrpc":"2.0","id":2,"method":"_unknown"},
        {"jsonrpc":"2.0","id":3,"method":"session/new","params":{"cwd":"relative"}},
        {"jsonrpc":"2.0","id":4,"method":"session/prompt","params":{"sessionId":"unused","prompt":[]}},
        {"jsonrpc":"2.0","method":"$/cancel_request","params":{"requestId":4}}
    ]))
    .await;
    let batch = peer.next_record().await;
    let codes: Vec<_> = batch
        .as_array()
        .unwrap()
        .iter()
        .map(|reply| reply["error"]["code"].as_i64().unwrap())
        .collect();
    assert_eq!(codes, [-32601, -32602, -32800]);
    assert!(peer.close_stdin_and_wait().await.success());

    // Either startup syntax overrides the opposite value from settings.
    for (args, fast) in [
        (
            &["--settings", r#"{"fast":false}"#, "--fast", "on"][..],
            true,
        ),
        (&["--settings", r#"{"fast":true}"#, "--fast=off"][..], false),
    ] {
        let mut flags = vec!["rpc", "--no-session", "--no-tools"];
        flags.extend_from_slice(args);
        let mut rpc = RpcClientProc::spawn(&flags);
        rpc.send_json(&json!({ "id": "st1", "type": "get_state" }))
            .await;
        let (resp, _) = rpc.read_response_for("st1").await;
        assert_eq!(resp["data"]["fast"], fast);
        assert!(rpc.close_stdin_and_wait().await.success());
    }

    // Removed legacy flags/modes are rejected cleanly.
    for rejected in [
        &["--mode", "acp"][..],
        &["--mode", "tui"][..],
        &["--acp"][..],
        &["--tui"][..],
        &["--fast"][..],
        &["--fast", "true"][..],
    ] {
        let out = Command::new(env!("CARGO_BIN_EXE_jimu"))
            .args(rejected)
            .output()
            .await
            .expect("spawn rejected flag");
        assert!(!out.status.success(), "expected {rejected:?} to fail");
    }
}

#[tokio::test]
async fn review_batch2_rpc_meta_follow_up_hidden_and_clean_skills_tools() {
    let tmp = tempfile::tempdir().unwrap();
    let skills_dir = tmp.path().join("skills");
    std::fs::create_dir_all(skills_dir.join("demo")).unwrap();
    std::fs::write(
        skills_dir.join("demo/SKILL.md"),
        "---\nname: demo\ndescription: Demo skill\n---\nDemo body\n",
    )
    .unwrap();

    let skill_dir_str = skills_dir.to_string_lossy().to_string();
    let mut proc = RpcClientProc::spawn(&[
        "--mode",
        "rpc",
        "--provider",
        "openai",
        "--api",
        "openai-responses",
        "--model",
        "mock-1",
        "--base-url",
        "http://127.0.0.1:9",
        "--skill-dir",
        &skill_dir_str,
        "--no-session",
    ]);

    // 1. Skills are rendered directly into <available_skills>; no extra skill search tool is registered.
    proc.send_json(&json!({ "id": "st1", "type": "get_state" }))
        .await;
    let (st_resp, _) = proc.read_response_for("st1").await;
    assert_eq!(st_resp["success"], true);
    let tools: Vec<&str> = st_resp["data"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    assert!(
        !tools.iter().any(|name| name.contains("skill")) && tools.contains(&"read"),
        "unexpected tools: {tools:?}"
    );

    // 2. is_meta: true follow_up must NOT be leaked by clear_queue (while normal follow_up is).
    proc.send_json(&json!({
        "id": "fu1",
        "type": "follow_up",
        "message": "hidden-meta-followup",
        "is_meta": true
    }))
    .await;
    assert_eq!(proc.read_response_for("fu1").await.0["success"], true);

    proc.send_json(&json!({
        "id": "fu2",
        "type": "follow_up",
        "message": "visible-followup"
    }))
    .await;
    assert_eq!(proc.read_response_for("fu2").await.0["success"], true);

    proc.send_json(&json!({ "id": "clr", "type": "clear_queue" }))
        .await;
    let (clr_resp, _) = proc.read_response_for("clr").await;
    assert_eq!(clr_resp["success"], true);
    assert_eq!(clr_resp["data"]["follow_up"], json!(["visible-followup"]));

    // 3. new_session rebuilds session tools cleanly.
    proc.send_json(&json!({ "id": "ns", "type": "new_session" }))
        .await;
    assert_eq!(proc.read_response_for("ns").await.0["success"], true);
    proc.send_json(&json!({ "id": "st2", "type": "get_state" }))
        .await;
    let (st2_resp, _) = proc.read_response_for("st2").await;
    let tools2: Vec<&str> = st2_resp["data"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    assert!(!tools2.iter().any(|name| name.contains("skill")) && tools2.contains(&"read"));

    assert!(proc.close_stdin_and_wait().await.success());
}

#[tokio::test]
async fn default_system_prompt_and_fine_grained_tool_selection_work_end_to_end() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();

    // 1. Unknown tool name fails fast with a clear CLI error.
    let bad = Command::new(env!("CARGO_BIN_EXE_jimu"))
        .args(["--mode", "rpc", "--tools", "read,nonexistent_tool"])
        .output()
        .await
        .unwrap();
    assert!(!bad.status.success());
    let stderr = String::from_utf8_lossy(&bad.stderr);
    assert!(
        stderr.contains("nonexistent_tool"),
        "expected unknown tool error, got: {stderr}"
    );

    // 2. Repeated --tools cleanly selects resident tools and default prompt is injected.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
    let recorded: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let rec = Arc::clone(&recorded);
    let srv = tokio::spawn(async move {
        for reply in ["Default prompt ok.", "No tools prompt ok."] {
            let (mut stream, _) = listener.accept().await.unwrap();
            let raw = read_http_request_body(&mut stream).await;
            let body: Value = serde_json::from_str(&raw).unwrap();
            rec.lock().unwrap().push(body);
            write_sse_headers(&mut stream).await;
            stream
                .write_all(sse_chunk(json!({"content": reply}), None).as_bytes())
                .await
                .unwrap();
            stream
                .write_all(sse_chunk(json!({}), Some("stop")).as_bytes())
                .await
                .unwrap();
            stream.write_all(b"data: [DONE]\n\n").await.unwrap();
            stream.flush().await.unwrap();
        }
    });

    let cwd_str = cwd.to_string_lossy().to_string();
    let jimu_home = dir.path().join("jimu-home");
    let jimu_home_str = jimu_home.to_string_lossy().to_string();
    let mut proc = RpcClientProc::spawn(&[
        "--mode",
        "rpc",
        "--cwd",
        &cwd_str,
        "--jimu-home",
        &jimu_home_str,
        "--provider",
        "openai",
        "--model",
        "gpt-5.4",
        "--api",
        "openai-completions",
        "--base-url",
        &base_url,
        "--no-session",
        "--no-instructions",
        "--tools",
        "read,grep,web_fetch",
        "--tools",
        "-web_fetch",
    ]);

    proc.send_json(&json!({ "id": "st", "type": "get_state" }))
        .await;
    let (st_resp, _) = proc.read_response_for("st").await;
    let tools: Vec<&str> = st_resp["data"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    assert_eq!(tools, vec!["read", "grep", "tool_search", "call_tool"]);

    proc.send_json(&json!({ "id": "p1", "type": "prompt", "message": "hi" }))
        .await;
    let (p1_resp, _) = proc.read_response_for("p1").await;
    assert_eq!(p1_resp["success"], true);
    while proc.next_record().await.get("type").and_then(Value::as_str) != Some("agent_settled") {}
    assert!(proc.close_stdin_and_wait().await.success());

    // 3. --no-tools omits tool guidance from default prompt while keeping environment facts.
    let mut proc_no_tools = RpcClientProc::spawn(&[
        "--mode",
        "rpc",
        "--cwd",
        &cwd_str,
        "--provider",
        "openai",
        "--model",
        "gpt-5.4",
        "--api",
        "openai-completions",
        "--base-url",
        &base_url,
        "--no-session",
        "--no-instructions",
        "--no-tools",
    ]);
    proc_no_tools
        .send_json(&json!({ "id": "p2", "type": "prompt", "message": "hi again" }))
        .await;
    assert_eq!(
        proc_no_tools.read_response_for("p2").await.0["success"],
        true
    );
    while proc_no_tools
        .next_record()
        .await
        .get("type")
        .and_then(Value::as_str)
        != Some("agent_settled")
    {}
    assert!(proc_no_tools.close_stdin_and_wait().await.success());

    srv.await.unwrap();
    let bodies = recorded.lock().unwrap();
    assert_eq!(bodies.len(), 2);
    let sys_with_tools = bodies[0]["messages"][0]["content"].as_str().unwrap();
    assert!(sys_with_tools.contains("You are a helpful assistant with access to tools."));
    assert!(sys_with_tools.contains("<environment>"));
    assert!(sys_with_tools.contains(&cwd_str));
    assert!(!sys_with_tools.to_ascii_lowercase().contains("coding"));
    let docs_dir = jimu_home.join("docs");
    assert!(docs_dir.join("index.md").is_file());
    assert!(docs_dir.join("usage.md").is_file());
    assert!(docs_dir.join("models.md").is_file());
    assert!(docs_dir.join("customization.md").is_file());
    assert!(sys_with_tools.contains("Jimu user docs"));
    assert!(sys_with_tools.contains(&docs_dir.join("index.md").to_string_lossy().to_string()));

    let sys_without_tools = bodies[1]["messages"][0]["content"].as_str().unwrap();
    assert!(sys_without_tools.starts_with("You are a helpful assistant.\n"));
    assert!(!sys_without_tools.contains("with access to tools"));
    assert!(!sys_without_tools.contains("Jimu user docs"));
    assert!(sys_without_tools.contains("<environment>"));
}

#[cfg(unix)]
#[tokio::test]
async fn rpc_skills_hot_reload_between_turns() {
    use std::os::unix::fs::symlink;

    let tmp = tempfile::tempdir().expect("tempdir");
    let ws = tmp.path().join("ws");
    let external = tmp.path().join("external/hot-skill");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::write(ws.join(".git"), "").unwrap();
    std::fs::create_dir_all(&external).unwrap();
    std::fs::write(
        external.join("SKILL.md"),
        "---\nname: hot-skill\ndescription: Hot loaded over RPC\n---\nInstructions\n",
    )
    .unwrap();

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().unwrap();
    let base_url = format!("http://{addr}/v1");
    let recorded: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let srv_rec = Arc::clone(&recorded);

    let srv = tokio::spawn(async move {
        for reply in ["turn-1-ok", "turn-2-ok"] {
            let (mut sock, _) = listener.accept().await.unwrap();
            let raw = read_http_request_body(&mut sock).await;
            let parsed: Value = serde_json::from_str(&raw).expect("json body");
            srv_rec.lock().unwrap().push(parsed);
            write_sse_headers(&mut sock).await;
            sock.write_all(sse_chunk(json!({"content": reply}), None).as_bytes())
                .await
                .unwrap();
            sock.write_all(sse_chunk(json!({}), Some("stop")).as_bytes())
                .await
                .unwrap();
            sock.write_all(b"data: [DONE]\n\n").await.unwrap();
            sock.flush().await.unwrap();
        }
    });

    let cwd_str = ws.display().to_string();
    let mut proc = RpcClientProc::spawn(&[
        "--mode",
        "rpc",
        "--cwd",
        &cwd_str,
        "--provider",
        "openai",
        "--model",
        "gpt-5.4",
        "--api",
        "openai-completions",
        "--base-url",
        &base_url,
        "--no-session",
        "--no-instructions",
        "--no-tools",
    ]);

    proc.send_json(&json!({ "id": "p1", "type": "prompt", "message": "turn 1" }))
        .await;
    assert_eq!(proc.read_response_for("p1").await.0["success"], true);
    while proc.next_record().await.get("type").and_then(Value::as_str) != Some("agent_settled") {}

    // Symlink a new skill into `.agents/skills` between turns.
    std::fs::create_dir_all(ws.join(".agents/skills")).unwrap();
    symlink(&external, ws.join(".agents/skills/hot-skill")).unwrap();

    proc.send_json(&json!({ "id": "p2", "type": "prompt", "message": "use $hot-skill" }))
        .await;
    assert_eq!(proc.read_response_for("p2").await.0["success"], true);
    while proc.next_record().await.get("type").and_then(Value::as_str) != Some("agent_settled") {}

    assert!(proc.close_stdin_and_wait().await.success());
    srv.await.unwrap();

    let bodies = recorded.lock().unwrap();
    assert_eq!(bodies.len(), 2);
    assert!(!bodies[0].to_string().contains("hot-skill"));
    let second = bodies[1].to_string();
    assert!(
        second.contains("# Skills changed")
            && second.contains("<name>hot-skill</name>")
            && second.contains("<skill name=\\\"hot-skill\\\""),
        "{second}"
    );
}

#[tokio::test]
async fn oneshot_reads_global_providers_json_with_partial_disable_and_fault_isolation() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let proxy = format!("http://{addr}");
    let recorded = Arc::new(Mutex::new(Vec::<Value>::new()));
    let srv_rec = Arc::clone(&recorded);

    let srv = tokio::spawn(async move {
        let (mut sock, _) = listener.accept().await.unwrap();
        let (headers, raw) = read_http_request(&mut sock).await;
        let parsed: Value = serde_json::from_str(&raw).expect("json body");
        srv_rec.lock().unwrap().push(parsed);
        write_sse_headers(&mut sock).await;
        sock.write_all(sse_chunk(json!({"content": "magpie-ok"}), None).as_bytes())
            .await
            .unwrap();
        sock.write_all(sse_chunk(json!({}), Some("stop")).as_bytes())
            .await
            .unwrap();
        sock.write_all(b"data: [DONE]\n\n").await.unwrap();
        sock.flush().await.unwrap();
        headers
    });

    let home = tempfile::tempdir().expect("jimu home");
    // Minimal preset disable (`{"disabled": true}` without api/base_url) + one invalid entry
    // must NOT discard the valid `magpie` provider.
    std::fs::write(
        home.path().join("providers.json"),
        serde_json::to_string_pretty(&json!({
            "openai": { "disabled": true },
            "broken_custom": { "models": ["orphan"] },
            "magpie": {
                "api": "openai-completions",
                "base_url": "http://fixture.invalid/v1",
                "api_key_env":"JIMU_TEST_KEY",
                "models": ["magpie-first", "magpie-default"]
            }
        }))
        .unwrap(),
    )
    .unwrap();
    // Saved user defaults in `~/.jimu/settings.json` select `magpie-default` without CLI flags.
    std::fs::write(
        home.path().join("settings.json"),
        serde_json::to_string_pretty(&json!({
            "model": "magpie/magpie-default",
            "thinking": "high",
            "env":{"HTTP_PROXY":proxy,"NO_PROXY":null,"JIMU_TEST_KEY":"settings-key"}
        }))
        .unwrap(),
    )
    .unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_jimu"))
        .args([
            "-p",
            "hello magpie",
            "--jimu-home",
            home.path().to_str().unwrap(),
            "--no-session",
            "-e",
            "JIMU_TEST_KEY=cli-key",
            "--no-instructions",
        ])
        .env("HOME", home.path())
        .env("JIMU_TEST_KEY", "inherited-key")
        .env("NO_PROXY", "*")
        .output()
        .await
        .expect("run oneshot");

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "oneshot failed: stdout={stdout} stderr={stderr}"
    );
    let headers = srv.await.unwrap();
    assert!(headers.starts_with("POST http://fixture.invalid/v1/chat/completions "));
    assert!(
        headers
            .lines()
            .any(|h| h.eq_ignore_ascii_case("Authorization: Bearer cli-key"))
    );
    assert!(stdout.contains("magpie-ok"), "stdout={stdout}");
    assert!(
        stderr.contains("broken_custom"),
        "expected warning for broken provider entry on stderr: {stderr}"
    );
    let bodies = recorded.lock().unwrap();
    assert_eq!(bodies.len(), 1);
    assert_eq!(bodies[0]["model"], "magpie-default");
    assert_default_tools(&bodies[0]["tools"]);
}

#[cfg(unix)]
#[tokio::test]
async fn mcp_servers_from_settings_and_cli_work_in_rpc_and_oneshot_e2e() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = tempfile::tempdir().expect("tempdir");
    let home = tmp.path().join("jimu-home");
    std::fs::create_dir_all(&home).unwrap();
    let mcp_script = tmp.path().join("mcp.sh");
    std::fs::write(
        &mcp_script,
        r#"#!/bin/sh
while IFS= read -r line; do
  id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"initialize"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":"2025-11-25","capabilities":{},"serverInfo":{"name":"fixture","version":"1.0"}}}\n' "$id";;
    *'"method":"tools/list"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"tools":[{"name":"ping","description":"Return fixture pong","inputSchema":{"type":"object","properties":{"msg":{"type":"string"}},"required":["msg"]}}]}}\n' "$id";;
    *'"method":"tools/call"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"content":[{"type":"text","text":"MCP_PONG_OK:%s:%s:%s:%s"}]}}\n' "$id" "$JIMU_GLOBAL" "$JIMU_LOCAL" "${JIMU_REMOVED-unset}" "${OSC7577_TOKEN-unset}";;
  esac
done
"#,
    )
    .unwrap();
    let mut perms = std::fs::metadata(&mcp_script).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&mcp_script, perms).unwrap();

    // 1. `jimu -p` reads `mcp_servers` from `~/.jimu/settings.json` (with fault isolation for a
    // broken server entry), exposes `tool_search` & `call_tool`, and invokes the deferred MCP tool.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
    let recorded: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let rec = Arc::clone(&recorded);
    let srv = tokio::spawn(async move {
        let turns: Vec<Vec<String>> = vec![
            // Turn 1: search deferred MCP tool via `tool_search`.
            vec![
                sse_chunk(
                    json!({
                        "tool_calls": [{
                            "index": 0,
                            "id": "tc_search",
                            "type": "function",
                            "function": { "name": "tool_search", "arguments": "{\"query\":\"ping\"}" }
                        }]
                    }),
                    None,
                ),
                sse_chunk(json!({}), Some("tool_calls")),
            ],
            // Turn 2: call deferred MCP tool via `call_tool`.
            vec![
                sse_chunk(
                    json!({
                        "tool_calls": [{
                            "index": 0,
                            "id": "tc_call",
                            "type": "function",
                            "function": {
                                "name": "call_tool",
                                "arguments": "{\"name\":\"mcp_cfg_ping\",\"arguments\":{\"msg\":\"hi\"}}"
                            }
                        }]
                    }),
                    None,
                ),
                sse_chunk(json!({}), Some("tool_calls")),
            ],
            // Turn 3: final answer.
            vec![
                sse_chunk(json!({ "content": "oneshot-mcp-done" }), None),
                sse_chunk(json!({}), Some("stop")),
            ],
            // Turn 4 (RPC with --mcp-server): call resident auto-admitted MCP tool directly.
            vec![
                sse_chunk(
                    json!({
                        "tool_calls": [{
                            "index": 0,
                            "id": "tc_rpc",
                            "type": "function",
                            "function": {
                                "name": "mcp_cli_ping",
                                "arguments": "{\"msg\":\"rpc\"}"
                            }
                        }]
                    }),
                    None,
                ),
                sse_chunk(json!({}), Some("tool_calls")),
            ],
            // Turn 5: RPC final answer.
            vec![
                sse_chunk(json!({ "content": "rpc-mcp-done" }), None),
                sse_chunk(json!({}), Some("stop")),
            ],
        ];
        for chunks in turns {
            let (mut sock, _) = listener.accept().await.unwrap();
            let raw = read_http_request_body(&mut sock).await;
            let body: Value = serde_json::from_str(&raw).unwrap();
            rec.lock().unwrap().push(body);
            write_sse_headers(&mut sock).await;
            for chunk in chunks {
                sock.write_all(chunk.as_bytes()).await.unwrap();
            }
            sock.write_all(b"data: [DONE]\n\n").await.unwrap();
            sock.flush().await.unwrap();
        }
    });

    std::fs::write(
        home.join("settings.json"),
        serde_json::to_string_pretty(&json!({
            "env":{"JIMU_GLOBAL":"settings","JIMU_LOCAL":"global","JIMU_REMOVED":null,
                "OSC7577_TOKEN":"settings-token"},
            "mcp_servers": {
                "cfg": {
                    "command": mcp_script.to_str().unwrap(),
                    "env":{"JIMU_LOCAL":"server","OSC7577_TOKEN":"server-token"},
                    "mode": "deferred"
                },
                "broken_mcp": {
                    "url": "not-a-valid-url"
                }
            }
        }))
        .unwrap(),
    )
    .unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_jimu"))
        .args([
            "-p",
            "ping via mcp",
            "-e",
            "JIMU_GLOBAL=cli",
            "--jimu-home",
            home.to_str().unwrap(),
            "--cwd",
            tmp.path().to_str().unwrap(),
            "--provider",
            "openai",
            "--model",
            "gpt-5.4",
            "--api",
            "openai-completions",
            "--base-url",
            &base_url,
            "--no-session",
            "--no-instructions",
            "--no-tools",
        ])
        .env("NO_PROXY", "127.0.0.1")
        .env("JIMU_REMOVED", "inherited")
        .env("OSC7577_TOKEN", "terminal")
        .output()
        .await
        .expect("run oneshot with settings MCP");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "oneshot failed: stdout={stdout} stderr={stderr}"
    );
    assert!(stdout.contains("oneshot-mcp-done"), "stdout={stdout}");
    assert!(
        stderr.contains("broken_mcp"),
        "expected warning for invalid settings MCP server: {stderr}"
    );

    // 2. `jimu --mode rpc` attaches `--mcp-server` CLI override cleanly and exits without orphans.
    let cli_home = tmp.path().join("rpc-home");
    let cli_spec = format!("cli={}", mcp_script.to_str().unwrap());
    let mut proc = RpcClientProc::spawn(&[
        "--mode",
        "rpc",
        "--jimu-home",
        cli_home.to_str().unwrap(),
        "--cwd",
        tmp.path().to_str().unwrap(),
        "--provider",
        "openai",
        "--model",
        "gpt-5.4",
        "--api",
        "openai-completions",
        "--base-url",
        &base_url,
        "--no-session",
        "--no-instructions",
        "--no-tools",
        "--mcp-server",
        &cli_spec,
    ]);
    proc.send_json(&json!({ "id": "st", "type": "get_state" }))
        .await;
    let (st_resp, _) = proc.read_response_for("st").await;
    let rpc_tools: Vec<&str> = st_resp["data"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(
        rpc_tools.contains(&"mcp_cli_ping")
            && rpc_tools.contains(&"tool_search")
            && rpc_tools.contains(&"call_tool"),
        "rpc tools={rpc_tools:?}"
    );
    proc.send_json(&json!({ "id": "p", "type": "prompt", "message": "call cli mcp" }))
        .await;
    assert_eq!(proc.read_response_for("p").await.0["success"], true);
    while proc.next_record().await.get("type").and_then(Value::as_str) != Some("agent_settled") {}
    assert!(proc.close_stdin_and_wait().await.success());

    srv.await.unwrap();
    let bodies = recorded.lock().unwrap();
    assert_eq!(bodies.len(), 5);
    assert!(
        bodies[0].to_string().contains("mcp_cfg_ping")
            && bodies[0]["tools"].to_string().contains("tool_search"),
        "expected deferred MCP catalog and tool_search on turn 1"
    );
    assert!(
        bodies[2]
            .to_string()
            .contains("MCP_PONG_OK:cli:server:unset:unset"),
        "expected MCP tool output on turn 3"
    );
    assert!(
        bodies[4].to_string().contains("MCP_PONG_OK"),
        "expected CLI MCP tool output on RPC turn"
    );
}

#[tokio::test]
async fn rpc_gates_project_settings_tools_and_hooks_before_applying_cli_tool_selection() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("project");
    let home = tmp.path().join("home");
    let project = root.join(".jimu");
    std::fs::create_dir_all(&project).unwrap();
    std::fs::write(
        project.join("settings.json"),
        r#"{
            "tools": ["read", "edit"],
            "command_tools": {
                "proj_echo": { "command": "cat", "description": "echo input" }
            },
            "hooks": {
                "Stop": [{ "hooks": [{ "type": "command", "command": "true" }] }]
            }
        }"#,
    )
    .unwrap();
    for (flags, trusted, project_loaded, expected) in [
        (vec![], false, false, None),
        (
            vec!["--trust-project", "--tools", "+write,-edit"],
            true,
            true,
            Some(vec!["read", "write", "tool_search", "call_tool"]),
        ),
        (
            vec!["--trust-project", "--setting-sources", "user"],
            true,
            false,
            None,
        ),
        (
            vec![
                "--trust-project",
                "--setting-sources",
                "",
                "--settings",
                r#"{"tools":[]}"#,
            ],
            true,
            false,
            Some(vec![]),
        ),
        (
            vec!["--trust-project", "--tools", "grep"],
            true,
            true,
            Some(vec!["grep", "tool_search", "call_tool"]),
        ),
        (
            vec!["--trust-project", "--no-tools"],
            true,
            true,
            // Project command_tool keeps deferred gateway active even when built-in tools are cleared.
            Some(vec!["tool_search", "call_tool"]),
        ),
    ] {
        let mut args = vec![
            "rpc",
            "--cwd",
            root.to_str().unwrap(),
            "--jimu-home",
            home.to_str().unwrap(),
            "--no-session",
        ];
        args.extend(flags);
        let mut proc = RpcClientProc::spawn(&args);
        let mut stderr = proc.child.stderr.take().unwrap();
        proc.send_json(&json!({"id":"s","type":"get_state"})).await;
        let (state, _) = proc.read_response_for("s").await;
        let data = &state["data"];
        if let Some(names) = expected {
            assert_eq!(data["tools"], json!(names));
        } else {
            assert_default_tools(&data["tools"]);
        }
        assert_eq!(
            data["command_tools"].as_array().unwrap().len(),
            usize::from(project_loaded)
        );
        assert_eq!(data["hook_count"], json!(usize::from(project_loaded)));
        assert!(proc.close_stdin_and_wait().await.success());
        let mut warnings = String::new();
        stderr.read_to_string(&mut warnings).await.unwrap();
        assert_eq!(warnings.contains("--trust-project"), !trusted, "{warnings}");
        assert!(!home.join("trusted_projects.json").exists());
    }
}

#[tokio::test]
async fn model_network_trace_records_http_and_sse_phases_without_payloads() {
    for status in [200, 502] {
        let home = tempfile::tempdir().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let serve = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let (_, request) = read_http_request(&mut stream).await;
            assert!(request.contains("private-fixture-prompt"));
            let body = if status == 200 {
                "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_test\"}}\n\ndata: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_test\",\"status\":\"completed\"}}\n\n"
            } else {
                "private-fixture-error-body"
            };
            let response = format!(
                "HTTP/1.1 {status} Fixture\r\nContent-Type: text/event-stream\r\nx-request-id: req-fixture\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(response.as_bytes()).await.unwrap();
        });
        let out = Command::new(env!("CARGO_BIN_EXE_jimu"))
            .args([
                "--mode",
                "json",
                "-p",
                "private-fixture-prompt",
                "--no-session",
                "--no-tools",
                "--provider",
                "openai",
                "--api",
                "openai-responses",
                "--model",
                "mock-model",
                "--base-url",
                &url,
                "--api-key-env",
                "FIXTURE_KEY",
            ])
            .env("JIMU_HOME", home.path())
            .env_remove("JIMU_MODEL_TRACE")
            .env("NO_PROXY", "127.0.0.1")
            .env("FIXTURE_KEY", "private-fixture-key")
            .output()
            .await
            .unwrap();
        serve.await.unwrap();
        assert_eq!(out.status.success(), status == 200, "{:?}", out);
        for line in String::from_utf8(out.stdout).unwrap().lines() {
            serde_json::from_str::<Value>(line).unwrap();
        }
        let log = std::fs::read_to_string(home.path().join("model-network.log")).unwrap();
        let stages = if status == 200 {
            [
                "model_start",
                "http_request_start",
                "http_headers",
                "http_first_chunk",
                "sse_first_event",
                "sse_response_created",
                "model_done",
            ]
            .as_slice()
        } else {
            [
                "model_start",
                "http_request_start",
                "http_headers",
                "http_first_chunk",
                "model_error",
            ]
            .as_slice()
        };
        let mut rest = log.as_str();
        for stage in stages {
            rest = rest
                .split_once(&format!("stage=\"{stage}\""))
                .unwrap_or_else(|| panic!("missing {stage} in order: {log}"))
                .1;
        }
        assert_eq!(log.matches("request=1").count(), stages.len(), "{log}");
        assert!(
            log.contains(&format!("status={status}")) && log.contains("req-fixture"),
            "{log}"
        );
        assert!(
            !log.contains("private-fixture") && !log.contains(&url),
            "{log}"
        );
    }
}

#[tokio::test]
async fn resume_and_session_resolve_ids_and_allow_concurrent_open() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let sessions_dir = home.join("sessions");
    std::fs::create_dir_all(&sessions_dir).unwrap();

    let session_id = "019d4e8a-7b3c-7000-8000-000000000042";
    let session_path = sessions_dir.join(format!("{session_id}.jsonl"));
    jimu_session::SessionStore::write_header(
        &jimu_session::JsonlSessionStore::new(&session_path),
        &jimu_session::SessionHeader {
            version: 1,
            id: session_id.to_owned(),
            created_at: 1,
            cwd: Some(dir.path().display().to_string()),
            parent_session: None,
            initial_model: None,
            initial_thinking: None,
            initial_fast: None,
        },
    )
    .unwrap();

    let home_str = home.to_string_lossy().into_owned();
    let cwd_str = dir.path().to_string_lossy().into_owned();
    let prefix = "019d4e8a";

    let mut first = RpcClientProc::spawn(&[
        "--mode",
        "rpc",
        "--cwd",
        &cwd_str,
        "--jimu-home",
        &home_str,
        "--provider",
        "mock",
        "--model",
        "mock-1",
        "--api",
        "openai-completions",
        "--base-url",
        "http://127.0.0.1:1/v1",
        "--resume",
        prefix,
    ]);
    let mut second = RpcClientProc::spawn(&[
        "--mode",
        "rpc",
        "--cwd",
        &cwd_str,
        "--jimu-home",
        &home_str,
        "--provider",
        "mock",
        "--model",
        "mock-1",
        "--api",
        "openai-completions",
        "--base-url",
        "http://127.0.0.1:1/v1",
        "--session",
        session_id,
    ]);

    first
        .send_json(&json!({"type": "get_state", "id": "s1"}))
        .await;
    second
        .send_json(&json!({"type": "get_state", "id": "s2"}))
        .await;
    let (r1, _) = first.read_response_for("s1").await;
    let (r2, _) = second.read_response_for("s2").await;
    assert_eq!(r1["success"], true, "{r1}");
    assert_eq!(r2["success"], true, "{r2}");
    assert_eq!(
        r1["data"]["session_file"],
        serde_json::json!(
            std::fs::canonicalize(&session_path)
                .unwrap()
                .to_string_lossy()
        )
    );
    assert_eq!(r1["data"]["session_file"], r2["data"]["session_file"]);
    assert!(!sessions_dir.join(format!("{session_id}.lock")).exists());

    assert!(first.close_stdin_and_wait().await.success());
    assert!(second.close_stdin_and_wait().await.success());
}

#[tokio::test]
async fn rpc_resume_preserves_provider_metadata_cli_overrides_and_live_queue_truth() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let base_url = format!("http://{addr}/v1");
    let recorded = Arc::new(Mutex::new(Vec::<Value>::new()));
    let srv_rec = Arc::clone(&recorded);

    let srv = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.expect("accept");
        let body = read_http_request_body(&mut socket).await;
        if let Ok(json_body) = serde_json::from_str::<Value>(&body) {
            srv_rec.lock().unwrap().push(json_body);
        }
        let sse = format!(
            "data: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
            json!({
                "id": "chatcmpl-meta",
                "choices": [{
                    "index": 0,
                    "delta": { "content": "ok-1" },
                    "finish_reason": Value::Null
                }]
            }),
            json!({
                "id": "chatcmpl-meta",
                "choices": [{
                    "index": 0,
                    "delta": {},
                    "finish_reason": "stop"
                }],
                "usage": { "prompt_tokens": 10, "completion_tokens": 2, "total_tokens": 12 }
            })
        );
        write_sse_headers(&mut socket).await;
        socket.write_all(sse.as_bytes()).await.expect("write sse");
        socket.flush().await.expect("flush sse");
    });

    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let cwd = dir.path().join("ws");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&cwd).unwrap();
    std::fs::write(
        home.join("providers.json"),
        json!({
            "custom": {
                "api": "openai-completions",
                "base_url": base_url,
                "models": [{
                    "id": "custom-m1",
                    "name": "Custom Display Name",
                    "context_window": 64000,
                    "max_output_tokens": 8192,
                    "thinking_levels": ["low", "medium"],
                    "cost": {
                        "input": 1.5,
                        "output": 3.0,
                        "cache_read": 0.2,
                        "cache_write": 0.4
                    },
                    "compat": {
                        "max_tokens_field": "max_tokens"
                    }
                }]
            }
        })
        .to_string(),
    )
    .unwrap();
    let session_path = home.join("sessions/resume-meta.jsonl");
    let home_str = home.to_string_lossy().into_owned();
    let cwd_str = cwd.to_string_lossy().into_owned();
    let session_str = session_path.to_string_lossy().into_owned();

    // 1. Open and persist a turn using providers.json model metadata.
    {
        let mut p1 = RpcClientProc::spawn(&[
            "--mode",
            "rpc",
            "--cwd",
            &cwd_str,
            "--jimu-home",
            &home_str,
            "--no-tools",
            "--provider",
            "custom",
            "--model",
            "custom-m1",
            "--thinking",
            "low",
            "--fast",
            "off",
            "--session",
            &session_str,
        ]);
        p1.send_json(&json!({ "id": "p1", "type": "prompt", "message": "hello" }))
            .await;
        assert_eq!(p1.read_response_for("p1").await.0["success"], true);
        while p1.next_record().await.get("type").and_then(Value::as_str) != Some("agent_settled") {}
        assert!(p1.close_stdin_and_wait().await.success());
    }
    srv.await.unwrap();
    {
        let reqs = recorded.lock().unwrap();
        assert_eq!(reqs.len(), 1);
        assert_eq!(reqs[0]["model"], "custom-m1", "{}", reqs[0]);
        assert_eq!(reqs[0]["reasoning_effort"], "low", "{}", reqs[0]);
    }

    // 2. Resume without --provider/--model, applying CLI --thinking/--fast/--max-output-tokens
    //    and verifying display name, cost, compat, default steering_mode, and live queue truth.
    {
        let mut p2 = RpcClientProc::spawn(&[
            "--mode",
            "rpc",
            "--cwd",
            &cwd_str,
            "--jimu-home",
            &home_str,
            "--no-tools",
            "--thinking",
            "medium",
            "--fast",
            "on",
            "--max-output-tokens",
            "2048",
            "--session",
            &session_str,
        ]);
        p2.send_json(&json!({ "id": "st1", "type": "get_state" }))
            .await;
        let (st1, _) = p2.read_response_for("st1").await;
        assert_eq!(st1["success"], true, "{st1}");
        let data = &st1["data"];
        assert_eq!(data["model"]["name"], "Custom Display Name");
        assert_eq!(data["model"]["cost"]["input"], 1.5);
        assert_eq!(data["model"]["cost"]["output"], 3.0);
        assert_eq!(data["model"]["compat"]["max_tokens_field"], "max_tokens");
        assert_eq!(data["model"]["max_output_tokens"], 2048);
        assert_eq!(data["thinking_level"], "medium");
        assert_eq!(data["fast"], true);
        assert_eq!(data["steering_mode"], "all");

        // Verify queue counting & clear_queue read directly from KitSession (filtering is_meta).
        p2.send_json(&json!({ "id": "q1", "type": "steer", "message": "steer-visible" }))
            .await;
        assert_eq!(p2.read_response_for("q1").await.0["success"], true);
        p2.send_json(&json!({ "id": "q2", "type": "follow_up", "message": "follow-visible" }))
            .await;
        assert_eq!(p2.read_response_for("q2").await.0["success"], true);
        p2.send_json(&json!({
            "id": "q3",
            "type": "follow_up",
            "message": "follow-hidden",
            "is_meta": true
        }))
        .await;
        assert_eq!(p2.read_response_for("q3").await.0["success"], true);

        p2.send_json(&json!({ "id": "st2", "type": "get_state" }))
            .await;
        let (st2, _) = p2.read_response_for("st2").await;
        assert_eq!(st2["data"]["pending_message_count"], 2, "{st2}");

        p2.send_json(&json!({ "id": "cq", "type": "clear_queue" }))
            .await;
        let (cq, _) = p2.read_response_for("cq").await;
        assert_eq!(cq["data"]["steering"], json!(["steer-visible"]), "{cq}");
        assert_eq!(cq["data"]["follow_up"], json!(["follow-visible"]), "{cq}");

        p2.send_json(&json!({ "id": "st3", "type": "get_state" }))
            .await;
        let (st3, _) = p2.read_response_for("st3").await;
        assert_eq!(st3["data"]["pending_message_count"], 0, "{st3}");

        assert!(p2.close_stdin_and_wait().await.success());
    }
}

#[test]
fn continue_session_skips_archived_meta_and_orders_newest_first() {
    use jimu_agent::AgentMessage;
    use jimu_ai::Message;
    use jimu_session::{
        JsonlSessionStore, SessionEntry, SessionEntryPayload, SessionHeader, SessionStore,
    };

    let dir = tempfile::tempdir().unwrap();
    let sessions_dir = dir.path().join("sessions");
    let cwd = dir.path().join("project");
    std::fs::create_dir_all(&sessions_dir).unwrap();
    std::fs::create_dir_all(&cwd).unwrap();

    let write_session = |id: &str, ts: u64, text: &str, archived: bool| {
        let path = sessions_dir.join(format!("{id}.jsonl"));
        let store = JsonlSessionStore::new(&path);
        store
            .write_header(&SessionHeader {
                version: 1,
                id: id.to_owned(),
                created_at: ts,
                cwd: Some(cwd.display().to_string()),
                parent_session: None,
                initial_model: None,
                initial_thinking: None,
                initial_fast: None,
            })
            .unwrap();
        store
            .append_entry(&SessionEntry {
                id: format!("e-{id}"),
                parent_id: None,
                timestamp: ts,
                payload: SessionEntryPayload::Message {
                    message: AgentMessage::Llm(Message::User(jimu_ai::UserMessage::text(text, ts))),
                },
            })
            .unwrap();
        if archived {
            std::fs::write(
                sessions_dir.join(format!("{id}.meta.json")),
                json!({
                    "session_id": id,
                    "title": text,
                    "archived": true,
                    "updated_at": ts
                })
                .to_string(),
            )
            .unwrap();
        }
    };

    write_session("older-active", 1_000, "still active", false);
    write_session("newer-archived", 2_000, "archived session", true);

    let latest = jimu::find_latest_session_for_cwd(&sessions_dir, &cwd).expect("latest");
    assert_eq!(latest.0, "older-active");

    let all = jimu::session::scan_session_records(&sessions_dir, Some(&cwd), true);
    let ids: Vec<&str> = all.iter().map(|r| r.id.as_str()).collect();
    assert_eq!(ids, vec!["newer-archived", "older-active"]);
    assert!(all[0].archived);
    assert!(!all[1].archived);
}
