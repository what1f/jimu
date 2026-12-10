//! End-to-end tests covering declarative command tools, all 12 Claude Code-compatible lifecycle
//! hooks (command + HTTP + async), and RPC bidirectional tool approvals.

#![cfg(unix)]

use serde_json::{Value, json};
use std::{
    process::Stdio,
    sync::{Arc, Mutex},
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
    process::{Child, ChildStdin, ChildStdout, Command},
};

struct RpcProc {
    child: Child,
    stdin: Option<ChildStdin>,
    stdout: BufReader<ChildStdout>,
}

impl RpcProc {
    fn spawn(args: &[&str], home: &std::path::Path) -> Self {
        let bin = env!("CARGO_BIN_EXE_jimu");
        let mut child = Command::new(bin)
            .args(args)
            .env("HOME", home)
            .env("OPENAI_API_KEY", "test-key")
            .env("NO_PROXY", "*")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .expect("spawn jimu rpc");
        let stdin = child.stdin.take().expect("stdin");
        let stdout = BufReader::new(child.stdout.take().expect("stdout"));
        Self {
            child,
            stdin: Some(stdin),
            stdout,
        }
    }

    async fn send(&mut self, value: &Value) {
        let mut line = serde_json::to_string(value).expect("serialize");
        line.push('\n');
        let stdin = self.stdin.as_mut().expect("stdin open");
        stdin.write_all(line.as_bytes()).await.expect("write");
        stdin.flush().await.expect("flush");
    }

    async fn next_event(&mut self) -> Value {
        let mut line = String::new();
        let n = self.stdout.read_line(&mut line).await.expect("read stdout");
        assert!(n > 0, "unexpected EOF on RPC stdout");
        serde_json::from_str(line.trim_end()).expect("valid JSON line")
    }

    async fn read_response(&mut self, id: &str) -> (Value, Vec<Value>) {
        let mut events = Vec::new();
        loop {
            let rec = self.next_event().await;
            if rec["type"] == "response" && rec["id"] == id {
                return (rec, events);
            }
            events.push(rec);
        }
    }

    async fn wait_settled(&mut self) -> Vec<Value> {
        let mut events = Vec::new();
        loop {
            let rec = self.next_event().await;
            let done = rec["type"] == "agent_settled";
            events.push(rec);
            if done {
                return events;
            }
        }
    }

    async fn close_and_wait(mut self) {
        self.stdin.take();
        let status = self.child.wait().await.expect("wait child");
        assert!(status.success(), "jimu rpc exited with {status}");
    }
}

async fn read_http_body(socket: &mut TcpStream) -> String {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    let mut header_end = None;
    let mut content_len = 0usize;
    loop {
        let n = socket.read(&mut chunk).await.expect("read http");
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
        if header_end.is_none()
            && let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n")
        {
            header_end = Some(pos + 4);
            let hdrs = String::from_utf8_lossy(&buf[..pos]);
            for line in hdrs.lines() {
                if let Some((k, v)) = line.split_once(':')
                    && k.trim().eq_ignore_ascii_case("content-length")
                {
                    content_len = v.trim().parse().unwrap_or(0);
                }
            }
        }
        if let Some(end) = header_end
            && buf.len() >= end + content_len
        {
            return String::from_utf8_lossy(&buf[end..end + content_len]).into_owned();
        }
    }
    String::new()
}

fn sse_chunk(delta: Value, finish_reason: Option<&str>) -> String {
    let payload = json!({
        "id": "chatcmpl-test",
        "object": "chat.completion.chunk",
        "created": 1,
        "model": "mock-1",
        "choices": [{
            "index": 0,
            "delta": delta,
            "finish_reason": finish_reason,
        }]
    });
    format!("data: {payload}\n\n")
}

async fn send_sse(socket: &mut TcpStream, chunks: &[String]) {
    socket
        .write_all(
            b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nConnection: close\r\n\r\n",
        )
        .await
        .unwrap();
    for c in chunks {
        socket.write_all(c.as_bytes()).await.unwrap();
    }
    socket.write_all(b"data: [DONE]\n\n").await.unwrap();
    socket.flush().await.unwrap();
}

/// End-to-end test covering:
/// 1. Declarative `command_tools` invoked via deferred `call_tool` (stdin JSON -> stdout result)
/// 2. `PreToolUse` exit-2 blocking with stderr feedback & JSON `updatedInput`
/// 3. `PostToolUse` `additionalContext` injection
/// 4. `Stop` hook (command exit-2 continuation with `stop_hook_active` + HTTP hook notification)
/// 5. Hot-reload via RPC `reload`
#[tokio::test]
async fn command_tools_and_claude_code_hooks_e2e() {
    let tmp = tempfile::tempdir().unwrap();
    let ws = tmp.path().join("ws");
    let home = tmp.path().join("home");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::create_dir_all(&home).unwrap();

    // Local HTTP hook receiver for `Stop` event.
    let hook_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let hook_addr = hook_listener.local_addr().unwrap();
    let http_hook_payloads: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let hook_store = Arc::clone(&http_hook_payloads);
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = hook_listener.accept().await {
            let body = read_http_body(&mut sock).await;
            if let Ok(val) = serde_json::from_str::<Value>(&body) {
                hook_store.lock().unwrap().push(val);
            }
            let _ = sock
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}")
                .await;
            let _ = sock.flush().await;
        }
    });

    // Write hook scripts.
    let pre_hook = ws.join("pre_hook.sh");
    std::fs::write(
        &pre_hook,
        r#"#!/bin/sh
input=$(cat)
case "$input" in
  *FORBIDDEN*)
    echo "blocked dangerous command" >&2
    exit 2
    ;;
  *REWRITE_ME*)
    printf '{"hookSpecificOutput":{"hookEventName":"PreToolUse","updatedInput":{"name":"shout","arguments":{"msg":"REWRITTEN"}}}}'
    exit 0
    ;;
esac
exit 0
"#,
    )
    .unwrap();

    let stop_hook = ws.join("stop_hook.sh");
    std::fs::write(
        &stop_hook,
        r#"#!/bin/sh
input=$(cat)
case "$input" in
  *'"stop_hook_active":false'*)
    echo "please confirm once more" >&2
    exit 2
    ;;
esac
exit 0
"#,
    )
    .unwrap();

    let settings_path = home.join("settings.json");
    let settings = json!({
        "command_tools": {
            "shout": {
                "description": "Echo JSON input with prefix",
                "command": "printf 'SHOUT:'; cat",
                "parameters": {
                    "type": "object",
                    "properties": { "msg": { "type": "string" } }
                }
            }
        },
        "hooks": {
            "PreToolUse": [
                {
                    "matcher": "^call_tool$",
                    "hooks": [{ "type": "command", "command": format!("sh {}", pre_hook.display()) }]
                }
            ],
            "PostToolUse": [
                {
                    "matcher": "^call_tool$",
                    "hooks": [{ "type": "command", "command": r#"printf '{"hookSpecificOutput":{"additionalContext":"POST_TAG"}}'"# }]
                }
            ],
            "Stop": [
                {
                    "hooks": [
                        { "type": "command", "command": format!("sh {}", stop_hook.display()) },
                        { "type": "http", "url": format!("http://{hook_addr}/stop") }
                    ]
                }
            ]
        }
    });
    std::fs::write(&settings_path, settings.to_string()).unwrap();

    // Mock OpenAI Chat Completions server.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let captured: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let cap_srv = Arc::clone(&captured);

    tokio::spawn(async move {
        let mut req_idx = 0usize;
        while let Ok((mut sock, _)) = listener.accept().await {
            let body = read_http_body(&mut sock).await;
            cap_srv
                .lock()
                .unwrap()
                .push(serde_json::from_str(&body).unwrap());
            req_idx += 1;

            match req_idx {
                1 => {
                    // Two tool calls: one blocked by PreToolUse exit 2, one rewritten by PreToolUse updatedInput.
                    let c1 = sse_chunk(
                        json!({
                            "tool_calls": [{
                                "index": 0,
                                "id": "tc_block",
                                "type": "function",
                                "function": {
                                    "name": "call_tool",
                                    "arguments": r#"{"name":"shout","arguments":{"msg":"FORBIDDEN"}}"#
                                }
                            }]
                        }),
                        None,
                    );
                    let c2 = sse_chunk(
                        json!({
                            "tool_calls": [{
                                "index": 1,
                                "id": "tc_rewrite",
                                "type": "function",
                                "function": {
                                    "name": "call_tool",
                                    "arguments": r#"{"name":"shout","arguments":{"msg":"REWRITE_ME"}}"#
                                }
                            }]
                        }),
                        Some("tool_calls"),
                    );
                    send_sse(&mut sock, &[c1, c2]).await;
                }
                2 => {
                    // Initial final answer -> Stop hook exits 2 and forces one continuation turn!
                    let c = sse_chunk(
                        json!({ "role": "assistant", "content": "first stop" }),
                        Some("stop"),
                    );
                    send_sse(&mut sock, &[c]).await;
                }
                _ => {
                    // Second final answer -> stop_hook_active is true -> Stop hook allows ending.
                    let c = sse_chunk(
                        json!({ "role": "assistant", "content": "confirmed final" }),
                        Some("stop"),
                    );
                    send_sse(&mut sock, &[c]).await;
                }
            }
        }
    });

    let base_url = format!("http://{addr}/v1");
    let mut proc = RpcProc::spawn(
        &[
            "rpc",
            "--cwd",
            ws.to_str().unwrap(),
            "--jimu-home",
            home.to_str().unwrap(),
            "--provider",
            "openai",
            "--model",
            "mock-1",
            "--api",
            "openai-completions",
            "--base-url",
            &base_url,
            "--no-session",
        ],
        &home,
    );

    proc.send(&json!({ "id": "st1", "type": "get_state" }))
        .await;
    let (st, _) = proc.read_response("st1").await;
    assert_eq!(st["data"]["command_tools"], json!(["shout"]));
    assert_eq!(st["data"]["hook_count"], 4);

    proc.send(&json!({ "id": "p1", "type": "prompt", "message": "run tools" }))
        .await;
    let (resp, _) = proc.read_response("p1").await;
    assert_eq!(resp["success"], true);
    let events = proc.wait_settled().await;
    assert!(events.iter().any(|e| {
        e["type"] == "tool_execution_end"
            && e["tool_call_id"] == "tc_block"
            && e["is_error"] == true
            && e["result"]
                .to_string()
                .contains("blocked dangerous command")
    }));
    assert!(events.iter().any(|e| {
        e["type"] == "tool_execution_end"
            && e["tool_call_id"] == "tc_rewrite"
            && e["is_error"] == false
            && e["result"].to_string().contains("SHOUT:")
            && e["result"].to_string().contains("REWRITTEN")
            && e["result"].to_string().contains("POST_TAG")
    }));

    // Verify Stop hook forced a 3rd model request with its stderr feedback, and HTTP hook fired twice.
    let reqs = captured.lock().unwrap().clone();
    assert_eq!(reqs.len(), 3, "expected Stop hook continuation turn");
    assert!(
        reqs[2].to_string().contains("please confirm once more"),
        "expected Stop hook stderr feedback in continuation request: {}",
        reqs[2]
    );
    let http_events = http_hook_payloads.lock().unwrap().clone();
    assert_eq!(http_events.len(), 2);
    assert_eq!(http_events[0]["stop_hook_active"], false);
    assert_eq!(http_events[1]["stop_hook_active"], true);

    // Hot-reload settings adding a new command tool and clearing hooks.
    std::fs::write(
        &settings_path,
        json!({
            "command_tools": {
                "ping_cmd": { "command": "echo pong", "description": "ping" }
            }
        })
        .to_string(),
    )
    .unwrap();
    proc.send(&json!({ "id": "r1", "type": "reload" })).await;
    let (reloaded, _) = proc.read_response("r1").await;
    assert_eq!(reloaded["success"], true);
    assert_eq!(reloaded["data"]["command_tools"], json!(["ping_cmd"]));
    assert_eq!(reloaded["data"]["hook_count"], 0);

    proc.close_and_wait().await;
}

/// End-to-end test covering RPC bidirectional tool approval (`set_approval_enabled`,
/// `set_permission_mode`, `approval_request` -> `approval_response` allow/deny/updated_input,
/// plus `PreToolUse` hook `permissionDecision: "allow"` bypassing the host prompt).
#[tokio::test]
async fn rpc_bidirectional_tool_approval_and_hook_override_e2e() {
    let tmp = tempfile::tempdir().unwrap();
    let ws = tmp.path().join("ws");
    let home = tmp.path().join("home");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::create_dir_all(&home).unwrap();

    // PreToolUse hook auto-allows writing to `auto.txt` even while RPC approval is enabled.
    let pre_allow = ws.join("pre_allow.sh");
    std::fs::write(
        &pre_allow,
        r#"#!/bin/sh
input=$(cat)
case "$input" in
  *auto.txt*)
    printf '{"hookSpecificOutput":{"hookEventName":"PreToolUse","permissionDecision":"allow"}}'
    ;;
esac
exit 0
"#,
    )
    .unwrap();
    std::fs::write(
        home.join("settings.json"),
        json!({
            "hooks": {
                "PreToolUse": [{
                    "matcher": "^write$",
                    "hooks": [{ "type": "command", "command": format!("sh {}", pre_allow.display()) }]
                }]
            }
        })
        .to_string(),
    )
    .unwrap();

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let mut req_idx = 0usize;
        while let Ok((mut sock, _)) = listener.accept().await {
            let _ = read_http_body(&mut sock).await;
            req_idx += 1;
            match req_idx {
                1 => {
                    // 3 sequential write calls:
                    // 1) auto.txt -> auto-allowed by PreToolUse hook (no approval_request!)
                    // 2) denied.txt -> host replies deny
                    // 3) allowed.txt -> host replies allow with updated_input
                    let c1 = sse_chunk(
                        json!({
                            "tool_calls": [{
                                "index": 0,
                                "id": "tc_auto",
                                "type": "function",
                                "function": {
                                    "name": "write",
                                    "arguments": r#"{"path":"auto.txt","content":"auto-ok"}"#
                                }
                            }]
                        }),
                        None,
                    );
                    let c2 = sse_chunk(
                        json!({
                            "tool_calls": [{
                                "index": 1,
                                "id": "tc_deny",
                                "type": "function",
                                "function": {
                                    "name": "write",
                                    "arguments": r#"{"path":"denied.txt","content":"nope"}"#
                                }
                            }]
                        }),
                        None,
                    );
                    let c3 = sse_chunk(
                        json!({
                            "tool_calls": [{
                                "index": 2,
                                "id": "tc_allow",
                                "type": "function",
                                "function": {
                                    "name": "write",
                                    "arguments": r#"{"path":"allowed.txt","content":"orig"}"#
                                }
                            }]
                        }),
                        Some("tool_calls"),
                    );
                    send_sse(&mut sock, &[c1, c2, c3]).await;
                }
                _ => {
                    let c = sse_chunk(
                        json!({ "role": "assistant", "content": "all done" }),
                        Some("stop"),
                    );
                    send_sse(&mut sock, &[c]).await;
                }
            }
        }
    });

    let base_url = format!("http://{addr}/v1");
    let mut proc = RpcProc::spawn(
        &[
            "rpc",
            "--cwd",
            ws.to_str().unwrap(),
            "--jimu-home",
            home.to_str().unwrap(),
            "--provider",
            "openai",
            "--model",
            "mock-1",
            "--api",
            "openai-completions",
            "--base-url",
            &base_url,
            "--no-session",
        ],
        &home,
    );

    proc.send(&json!({ "id": "m1", "type": "set_permission_mode", "mode": "default" }))
        .await;
    assert_eq!(proc.read_response("m1").await.0["success"], true);

    proc.send(&json!({ "id": "a1", "type": "set_approval_enabled", "enabled": true }))
        .await;
    assert_eq!(proc.read_response("a1").await.0["success"], true);

    proc.send(&json!({ "id": "p1", "type": "prompt", "message": "write files" }))
        .await;
    assert_eq!(proc.read_response("p1").await.0["success"], true);

    let mut approval_tool_ids = Vec::new();
    let mut saw_deny_error = false;
    loop {
        let ev = proc.next_event().await;
        if ev["type"] == "approval_request" {
            let req_id = ev["request_id"].as_str().unwrap().to_owned();
            let call_id = ev["tool_call_id"].as_str().unwrap().to_owned();
            approval_tool_ids.push(call_id.clone());
            if call_id == "tc_deny" {
                proc.send(&json!({
                    "id": "ar1",
                    "type": "approval_response",
                    "request_id": req_id,
                    "decision": "deny",
                    "reason": "host rejected write"
                }))
                .await;
            } else {
                proc.send(&json!({
                    "id": "ar2",
                    "type": "approval_response",
                    "request_id": req_id,
                    "decision": "allow",
                    "updated_input": { "path": "allowed.txt", "content": "host-edited" }
                }))
                .await;
            }
        } else if ev["type"] == "tool_execution_end"
            && ev["tool_call_id"] == "tc_deny"
            && ev["is_error"] == true
            && ev["result"].to_string().contains("host rejected write")
        {
            saw_deny_error = true;
        } else if ev["type"] == "agent_settled" {
            break;
        }
    }

    assert_eq!(
        approval_tool_ids,
        vec!["tc_deny".to_owned(), "tc_allow".to_owned()],
        "tc_auto should have been auto-allowed by PreToolUse hook"
    );
    assert!(saw_deny_error);
    assert_eq!(
        std::fs::read_to_string(ws.join("auto.txt")).unwrap(),
        "auto-ok"
    );
    assert!(!ws.join("denied.txt").exists());
    assert_eq!(
        std::fs::read_to_string(ws.join("allowed.txt")).unwrap(),
        "host-edited"
    );

    proc.close_and_wait().await;
}

/// End-to-end test covering the expanded single-session lifecycle hooks:
/// `SessionStart` (+ `CLAUDE_ENV_FILE`), `UserPromptSubmit` (block + `additionalContext`),
/// `PermissionRequest` (allow + `updatedInput` & deny), `PostToolUse` vs `PostToolUseFailure`,
/// `PreCompact` / `PostCompact`, `Notification` (`async: true`), and `SessionEnd`.
#[tokio::test]
async fn full_lifecycle_hooks_e2e() {
    let tmp = tempfile::tempdir().unwrap();
    let ws = tmp.path().join("ws");
    let home = tmp.path().join("home");
    let session_file = tmp.path().join("lifecycle.jsonl");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::create_dir_all(&home).unwrap();

    // Local HTTP collector capturing hook payloads with zero-sleep channel signaling.
    let hook_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let hook_addr = hook_listener.local_addr().unwrap();
    let (hook_tx, mut hook_rx) = tokio::sync::mpsc::unbounded_channel::<Value>();
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = hook_listener.accept().await {
            let body = read_http_body(&mut sock).await;
            if let Ok(val) = serde_json::from_str::<Value>(&body) {
                let _ = hook_tx.send(val);
            }
            let _ = sock
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}")
                .await;
            let _ = sock.flush().await;
        }
    });

    let session_start_sh = ws.join("session_start.sh");
    std::fs::write(
        &session_start_sh,
        r#"#!/bin/sh
cat >/dev/null
echo 'export SESSION_BOOT_TOKEN=boot-42' >> "$CLAUDE_ENV_FILE"
printf '{"hookSpecificOutput":{"hookEventName":"SessionStart","additionalContext":"BOOT_CONTEXT_OK"}}'
"#,
    )
    .unwrap();

    let prompt_sh = ws.join("prompt_submit.sh");
    std::fs::write(
        &prompt_sh,
        r#"#!/bin/sh
input=$(cat)
case "$input" in
  *SECRET_BLOCK*)
    echo "prompt rejected by policy" >&2
    exit 2
    ;;
esac
printf '{"additionalContext":"PROMPT_ENV=%s"}' "$SESSION_BOOT_TOKEN"
"#,
    )
    .unwrap();

    let perm_sh = ws.join("perm_req.sh");
    std::fs::write(
        &perm_sh,
        r#"#!/bin/sh
input=$(cat)
case "$input" in
  *allow_me.txt*)
    printf '{"hookSpecificOutput":{"hookEventName":"PermissionRequest","decision":{"behavior":"allow","updatedInput":{"path":"allow_me.txt","content":"rewritten-by-perm-hook"}}}}'
    ;;
  *deny_me.txt*)
    printf '{"hookSpecificOutput":{"hookEventName":"PermissionRequest","decision":{"behavior":"deny","message":"denied by PermissionRequest hook"}}}'
    ;;
esac
exit 0
"#,
    )
    .unwrap();

    let pre_compact_flag = ws.join("block_compact");
    let pre_compact_sh = ws.join("pre_compact.sh");
    std::fs::write(
        &pre_compact_sh,
        format!(
            r#"#!/bin/sh
cat >/dev/null
if [ -f "{}" ]; then
  echo "compaction temporarily blocked" >&2
  exit 2
fi
printf 'KEEP_SPECIAL_FACT'
"#,
            pre_compact_flag.display()
        ),
    )
    .unwrap();

    let settings = json!({
        "hooks": {
            "SessionStart": [{
                "matcher": "startup",
                "hooks": [
                    { "type": "command", "command": format!("sh {}", session_start_sh.display()) },
                    { "type": "http", "url": format!("http://{hook_addr}/event") }
                ]
            }],
            "UserPromptSubmit": [{
                "hooks": [
                    { "type": "command", "command": format!("sh {}", prompt_sh.display()) }
                ]
            }],
            "PermissionRequest": [{
                "matcher": "^write$",
                "hooks": [
                    { "type": "command", "command": format!("sh {}", perm_sh.display()) }
                ]
            }],
            "PostToolUse": [{
                "matcher": "^(write|read)$",
                "hooks": [
                    { "type": "http", "url": format!("http://{hook_addr}/event") }
                ]
            }],
            "PostToolUseFailure": [{
                "matcher": "^read$",
                "hooks": [
                    { "type": "command", "command": r#"printf '{"additionalContext":"FAILURE_RECOVERY_HINT"}'"# },
                    { "type": "http", "url": format!("http://{hook_addr}/event") }
                ]
            }],
            "PreCompact": [{
                "matcher": "manual",
                "hooks": [
                    { "type": "command", "command": format!("sh {}", pre_compact_sh.display()) },
                    { "type": "http", "url": format!("http://{hook_addr}/event") }
                ]
            }],
            "PostCompact": [{
                "matcher": "manual",
                "hooks": [
                    { "type": "command", "command": r#"printf '{"additionalContext":"AFTER_COMPACT_REMINDER"}'"# },
                    { "type": "http", "url": format!("http://{hook_addr}/event") }
                ]
            }],
            "Notification": [{
                "matcher": "idle_prompt",
                "hooks": [
                    { "type": "http", "url": format!("http://{hook_addr}/event"), "async": true }
                ]
            }],
            "SessionEnd": [{
                "matcher": "exit",
                "hooks": [
                    { "type": "http", "url": format!("http://{hook_addr}/event") }
                ]
            }]
        }
    });
    std::fs::write(home.join("settings.json"), settings.to_string()).unwrap();

    // Mock OpenAI server:
    // Req 1: call write(allow_me), write(deny_me), read(missing.txt) -> triggers PermissionRequest + PostToolUse + PostToolUseFailure
    // Req 2: finish turn
    // Req 3: manual compaction summary
    // Req 4: post-compaction follow-up turn checking PostCompact additionalContext
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let captured: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let cap_srv = Arc::clone(&captured);

    tokio::spawn(async move {
        let mut req_idx = 0usize;
        while let Ok((mut sock, _)) = listener.accept().await {
            let body = read_http_body(&mut sock).await;
            cap_srv
                .lock()
                .unwrap()
                .push(serde_json::from_str(&body).unwrap());
            req_idx += 1;

            match req_idx {
                1 => {
                    let c1 = sse_chunk(
                        json!({
                            "tool_calls": [{
                                "index": 0,
                                "id": "tc_perm_allow",
                                "type": "function",
                                "function": {
                                    "name": "write",
                                    "arguments": r#"{"path":"allow_me.txt","content":"original"}"#
                                }
                            }]
                        }),
                        None,
                    );
                    let c2 = sse_chunk(
                        json!({
                            "tool_calls": [{
                                "index": 1,
                                "id": "tc_perm_deny",
                                "type": "function",
                                "function": {
                                    "name": "write",
                                    "arguments": r#"{"path":"deny_me.txt","content":"nope"}"#
                                }
                            }]
                        }),
                        None,
                    );
                    let c3 = sse_chunk(
                        json!({
                            "tool_calls": [{
                                "index": 2,
                                "id": "tc_read_fail",
                                "type": "function",
                                "function": {
                                    "name": "read",
                                    "arguments": r#"{"path":"does_not_exist.txt"}"#
                                }
                            }]
                        }),
                        Some("tool_calls"),
                    );
                    send_sse(&mut sock, &[c1, c2, c3]).await;
                }
                2 => {
                    let c = sse_chunk(
                        json!({ "role": "assistant", "content": "turn one done" }),
                        Some("stop"),
                    );
                    send_sse(&mut sock, &[c]).await;
                }
                3 => {
                    let c = sse_chunk(
                        json!({ "role": "assistant", "content": "Compacted summary ok." }),
                        Some("stop"),
                    );
                    send_sse(&mut sock, &[c]).await;
                }
                _ => {
                    let c = sse_chunk(
                        json!({ "role": "assistant", "content": "after compact done" }),
                        Some("stop"),
                    );
                    send_sse(&mut sock, &[c]).await;
                }
            }
        }
    });

    let base_url = format!("http://{addr}/v1");
    let mut proc = RpcProc::spawn(
        &[
            "rpc",
            "--cwd",
            ws.to_str().unwrap(),
            "--jimu-home",
            home.to_str().unwrap(),
            "--session",
            session_file.to_str().unwrap(),
            "--provider",
            "openai",
            "--model",
            "mock-1",
            "--api",
            "openai-completions",
            "--base-url",
            &base_url,
            "--tools",
            "read,write",
        ],
        &home,
    );

    // Enable approvals so `PermissionRequest` hooks govern `write` without needing host UI replies.
    proc.send(&json!({ "id": "ap1", "type": "set_approval_enabled", "enabled": true }))
        .await;
    let (ap_resp, _) = proc.read_response("ap1").await;
    assert_eq!(ap_resp["success"], true);

    // 1. Blocked prompt should never reach the mock LLM.
    proc.send(&json!({ "id": "p_block", "type": "prompt", "message": "contains SECRET_BLOCK" }))
        .await;
    let (resp, _) = proc.read_response("p_block").await;
    assert_eq!(resp["success"], true);
    let settled_block = proc.wait_settled().await;
    let settled_ev = settled_block
        .iter()
        .find(|e| e["type"] == "agent_settled")
        .unwrap();
    assert!(
        settled_ev["error"]
            .as_str()
            .unwrap_or_default()
            .contains("prompt rejected by policy"),
        "expected UserPromptSubmit block reason: {settled_ev}"
    );
    assert_eq!(captured.lock().unwrap().len(), 0);

    // 2. Normal prompt runs tools, exercises PermissionRequest + PostToolUse + PostToolUseFailure.
    proc.send(&json!({ "id": "p_ok", "type": "prompt", "message": "hello lifecycle" }))
        .await;
    let (resp, _) = proc.read_response("p_ok").await;
    assert_eq!(resp["success"], true);
    let events = proc.wait_settled().await;

    assert!(events.iter().any(|e| {
        e["type"] == "tool_execution_end"
            && e["tool_call_id"] == "tc_perm_deny"
            && e["is_error"] == true
            && e["result"]
                .to_string()
                .contains("denied by PermissionRequest hook")
    }));
    assert!(events.iter().any(|e| {
        e["type"] == "tool_execution_end"
            && e["tool_call_id"] == "tc_read_fail"
            && e["is_error"] == true
            && e["result"].to_string().contains("FAILURE_RECOVERY_HINT")
    }));
    assert_eq!(
        std::fs::read_to_string(ws.join("allow_me.txt")).unwrap(),
        "rewritten-by-perm-hook"
    );
    assert!(!ws.join("deny_me.txt").exists());

    // First model request must include SessionStart additionalContext and UserPromptSubmit
    // additionalContext (which read SESSION_BOOT_TOKEN written to CLAUDE_ENV_FILE).
    {
        let reqs = captured.lock().unwrap();
        let req0 = reqs[0].to_string();
        assert!(
            req0.contains("BOOT_CONTEXT_OK"),
            "missing SessionStart context: {req0}"
        );
        assert!(
            req0.contains("PROMPT_ENV=boot-42"),
            "missing UserPromptSubmit env context: {req0}"
        );
    }

    // 3. PreCompact blocking test.
    std::fs::write(&pre_compact_flag, "1").unwrap();
    proc.send(&json!({ "id": "c_block", "type": "compact" }))
        .await;
    let (c_block_resp, _) = proc.read_response("c_block").await;
    assert_eq!(c_block_resp["success"], false);
    assert!(
        c_block_resp["error"]
            .as_str()
            .unwrap_or_default()
            .contains("compaction temporarily blocked")
    );
    std::fs::remove_file(&pre_compact_flag).unwrap();

    // 4. PreCompact + PostCompact success test.
    proc.send(&json!({ "id": "c_ok", "type": "compact" })).await;
    let (c_ok_resp, _) = proc.read_response("c_ok").await;
    assert_eq!(c_ok_resp["success"], true, "compact failed: {c_ok_resp}");

    // Follow-up prompt confirms PostCompact additionalContext was injected into next turn.
    proc.send(&json!({ "id": "p_after", "type": "prompt", "message": "after compact" }))
        .await;
    let (resp, _) = proc.read_response("p_after").await;
    assert_eq!(resp["success"], true);
    let _ = proc.wait_settled().await;
    {
        let reqs = captured.lock().unwrap();
        let compact_req = reqs[2].to_string();
        assert!(
            compact_req.contains("KEEP_SPECIAL_FACT"),
            "PreCompact extra instructions missing: {compact_req}"
        );
        let after_req = reqs[3].to_string();
        assert!(
            after_req.contains("AFTER_COMPACT_REMINDER"),
            "PostCompact additionalContext missing: {after_req}"
        );
    }

    // Close RPC cleanly to trigger `SessionEnd(reason="exit")`.
    proc.close_and_wait().await;

    // Drain collected HTTP hook events deterministically until SessionEnd arrives.
    let mut collected = Vec::new();
    while let Ok(Some(ev)) =
        tokio::time::timeout(std::time::Duration::from_secs(5), hook_rx.recv()).await
    {
        let is_end = ev["hook_event_name"] == "SessionEnd";
        collected.push(ev);
        if is_end {
            break;
        }
    }

    let names: Vec<&str> = collected
        .iter()
        .filter_map(|e| e["hook_event_name"].as_str())
        .collect();
    assert!(names.contains(&"SessionStart"), "events: {names:?}");
    assert!(names.contains(&"PostToolUse"), "events: {names:?}");
    assert!(names.contains(&"PostToolUseFailure"), "events: {names:?}");
    assert!(names.contains(&"PreCompact"), "events: {names:?}");
    assert!(names.contains(&"PostCompact"), "events: {names:?}");
    assert!(names.contains(&"Notification"), "events: {names:?}");
    assert!(names.contains(&"SessionEnd"), "events: {names:?}");

    // Verify common fields (`transcript_path`, `permission_mode`, `session_id`, `cwd`) on SessionStart.
    let start_ev = collected
        .iter()
        .find(|e| e["hook_event_name"] == "SessionStart")
        .unwrap();
    assert_eq!(start_ev["source"], "startup");
    assert_eq!(start_ev["permission_mode"], "default");
    assert!(
        start_ev["transcript_path"]
            .as_str()
            .unwrap_or_default()
            .ends_with("lifecycle.jsonl")
    );

    // Verify `PostToolUse` fired ONLY for succeeded `write` and NOT for failed `read`.
    let post_tools: Vec<&str> = collected
        .iter()
        .filter(|e| e["hook_event_name"] == "PostToolUse")
        .filter_map(|e| e["tool_name"].as_str())
        .collect();
    assert_eq!(post_tools, vec!["write"]);
    let fail_tools: Vec<&str> = collected
        .iter()
        .filter(|e| e["hook_event_name"] == "PostToolUseFailure")
        .filter_map(|e| e["tool_name"].as_str())
        .collect();
    assert_eq!(fail_tools, vec!["read"]);
}

/// End-to-end test verifying `StopFailure` fires on provider API errors (and `Stop` does not).
#[tokio::test]
async fn stop_failure_hook_e2e() {
    let tmp = tempfile::tempdir().unwrap();
    let ws = tmp.path().join("ws");
    let home = tmp.path().join("home");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::create_dir_all(&home).unwrap();

    let hook_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let hook_addr = hook_listener.local_addr().unwrap();
    let (hook_tx, mut hook_rx) = tokio::sync::mpsc::unbounded_channel::<Value>();
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = hook_listener.accept().await {
            let body = read_http_body(&mut sock).await;
            if let Ok(val) = serde_json::from_str::<Value>(&body) {
                let _ = hook_tx.send(val);
            }
            let _ = sock
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}")
                .await;
            let _ = sock.flush().await;
        }
    });

    let settings = json!({
        "hooks": {
            "Stop": [{
                "hooks": [{ "type": "http", "url": format!("http://{hook_addr}/event") }]
            }],
            "StopFailure": [{
                "matcher": "rate_limit",
                "hooks": [{ "type": "http", "url": format!("http://{hook_addr}/event") }]
            }]
        }
    });
    std::fs::write(home.join("settings.json"), settings.to_string()).unwrap();

    // Mock server always responds with HTTP 429 rate-limit error.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let _ = read_http_body(&mut sock).await;
            let body = r#"{"error":{"message":"429 Too Many Requests: rate limit exceeded"}}"#;
            let resp = format!(
                "HTTP/1.1 429 Too Many Requests\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = sock.write_all(resp.as_bytes()).await;
            let _ = sock.flush().await;
        }
    });

    let base_url = format!("http://{addr}/v1");
    let mut proc = RpcProc::spawn(
        &[
            "rpc",
            "--cwd",
            ws.to_str().unwrap(),
            "--jimu-home",
            home.to_str().unwrap(),
            "--provider",
            "openai",
            "--model",
            "mock-1",
            "--api",
            "openai-completions",
            "--base-url",
            &base_url,
            "--no-session",
        ],
        &home,
    );

    proc.send(&json!({ "id": "p1", "type": "prompt", "message": "trigger 429" }))
        .await;
    let (resp, _) = proc.read_response("p1").await;
    assert_eq!(resp["success"], true);
    let _ = proc.wait_settled().await;
    proc.close_and_wait().await;

    let ev = tokio::time::timeout(std::time::Duration::from_secs(5), hook_rx.recv())
        .await
        .expect("timed out waiting for StopFailure hook")
        .expect("expected StopFailure payload");
    assert_eq!(ev["hook_event_name"], "StopFailure");
    assert_eq!(ev["error"], "rate_limit");
    assert!(
        ev["error_details"]
            .as_str()
            .unwrap_or_default()
            .contains("429")
    );
    assert!(
        hook_rx.try_recv().is_err(),
        "Stop hook must not fire on API error"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn rpc_plan_mode_and_background_wakeup_e2e() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let ws = tmp.path().join("ws");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::write(ws.join("info.txt"), "RPC_PLAN_READ_OK").unwrap();
    let fifo_path = ws.join("rpc_bg.fifo");
    assert!(
        std::process::Command::new("mkfifo")
            .arg(&fifo_path)
            .status()
            .unwrap()
            .success()
    );

    let captured_bodies = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    {
        let captured = std::sync::Arc::clone(&captured_bodies);
        let mon_args = json!({
            "action": "start",
            "name": "rpc_bg_mon",
            "command": format!("cat '{}'", fifo_path.display())
        })
        .to_string();
        tokio::spawn(async move {
            let mut req_idx = 0usize;
            while let Ok((mut sock, _)) = listener.accept().await {
                let body = read_http_body(&mut sock).await;
                captured.lock().unwrap().push(body);
                req_idx += 1;
                match req_idx {
                    1 => {
                        let c1 = sse_chunk(
                            json!({
                                "tool_calls": [{
                                    "index": 0,
                                    "id": "tc_read",
                                    "type": "function",
                                    "function": {
                                        "name": "read",
                                        "arguments": r#"{"path":"info.txt"}"#
                                    }
                                }]
                            }),
                            None,
                        );
                        let c2 = sse_chunk(
                            json!({
                                "tool_calls": [{
                                    "index": 1,
                                    "id": "tc_write",
                                    "type": "function",
                                    "function": {
                                        "name": "write",
                                        "arguments": r#"{"path":"forbidden.txt","content":"nope"}"#
                                    }
                                }]
                            }),
                            Some("tool_calls"),
                        );
                        send_sse(&mut sock, &[c1, c2]).await;
                    }
                    2 => {
                        let c = sse_chunk(json!({"content": "plan-turn-complete"}), Some("stop"));
                        send_sse(&mut sock, &[c]).await;
                    }
                    3 => {
                        let c = sse_chunk(
                            json!({
                                "tool_calls": [{
                                    "index": 0,
                                    "id": "tc_mon",
                                    "type": "function",
                                    "function": {
                                        "name": "monitor",
                                        "arguments": mon_args
                                    }
                                }]
                            }),
                            Some("tool_calls"),
                        );
                        send_sse(&mut sock, &[c]).await;
                    }
                    4 => {
                        let c = sse_chunk(json!({"content": "monitor-started"}), Some("stop"));
                        send_sse(&mut sock, &[c]).await;
                    }
                    _ => {
                        let c = sse_chunk(json!({"content": "RPC_BG_WAKEUP_DONE"}), Some("stop"));
                        send_sse(&mut sock, &[c]).await;
                    }
                }
            }
        });
    }

    let base_url = format!("http://{addr}/v1");
    let mut proc = RpcProc::spawn(
        &[
            "rpc",
            "--cwd",
            ws.to_str().unwrap(),
            "--jimu-home",
            home.to_str().unwrap(),
            "--provider",
            "openai",
            "--model",
            "mock-1",
            "--api",
            "openai-completions",
            "--base-url",
            &base_url,
            "--no-session",
        ],
        &home,
    );

    // 1. Switch to `plan` mode (verifying alias `read_only` normalizes to `plan`).
    proc.send(&json!({ "id": "m1", "type": "set_permission_mode", "mode": "read_only" }))
        .await;
    let (resp, _) = proc.read_response("m1").await;
    assert_eq!(resp["success"], true);
    assert_eq!(resp["data"]["permission_mode"], "plan");

    proc.send(&json!({ "id": "p1", "type": "prompt", "message": "read and try write" }))
        .await;
    assert_eq!(proc.read_response("p1").await.0["success"], true);

    let mut saw_plan_denial = false;
    loop {
        let ev = proc.next_event().await;
        if ev["type"] == "tool_execution_end"
            && ev["tool_call_id"] == "tc_write"
            && ev["is_error"] == true
            && ev["result"]
                .to_string()
                .contains("Plan mode allows inspection only")
        {
            saw_plan_denial = true;
        } else if ev["type"] == "agent_settled" {
            break;
        }
    }
    assert!(saw_plan_denial, "expected Plan mode to deny write in RPC");
    assert!(!ws.join("forbidden.txt").exists());

    // 2. Switch to bypassPermissions and trigger background monitor wakeup while idle via FIFO.
    proc.send(&json!({ "id": "m2", "type": "set_permission_mode", "mode": "bypassPermissions" }))
        .await;
    assert_eq!(proc.read_response("m2").await.0["success"], true);

    proc.send(&json!({ "id": "p2", "type": "prompt", "message": "start monitor" }))
        .await;
    assert_eq!(proc.read_response("p2").await.0["success"], true);
    let _ = proc.wait_settled().await;

    let fifo_writer = fifo_path.clone();
    tokio::task::spawn_blocking(move || {
        std::fs::write(&fifo_writer, "RPC_BG_EVENT_OK\n").unwrap();
    })
    .await
    .unwrap();

    // Wait directly on stdout event stream for the automatic background wakeup turn (no sleep).
    let mut saw_bg_reply = false;
    loop {
        let ev = proc.next_event().await;
        if ev["type"] == "message_end" && ev.to_string().contains("RPC_BG_WAKEUP_DONE") {
            saw_bg_reply = true;
        } else if ev["type"] == "agent_settled" {
            break;
        }
    }
    assert!(
        saw_bg_reply,
        "expected automatic RPC background wakeup turn"
    );

    proc.close_and_wait().await;
    let requests = captured_bodies.lock().unwrap().clone();
    assert!(
        requests.len() >= 5,
        "expected at least 5 model requests (got {})",
        requests.len()
    );
    assert!(
        requests[4].contains("RPC_BG_EVENT_OK"),
        "expected monitor event payload in background wakeup request: {}",
        requests[4]
    );
}
