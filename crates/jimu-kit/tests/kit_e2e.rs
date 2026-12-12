//! End-to-end tests for `jimu-kit`: SkillCatalog discovery, deferred tool gateway
//! (`tool_search` deduplication + direct `call_tool` before/after `upsert_tools`/`remove_tools`),
//! prompt cache prefix preservation, QuickJS `exec` codemode multi-tool execution,
//! Streamable HTTP MCP client (`application/json` & SSE), and idle configuration updates.

use bytes::Bytes;
use futures_executor::block_on;
use futures_util::StreamExt;
use jimu_agent::{AgentEvent, AgentTool, AgentToolResult, ClosureTool};
use jimu_ai::{
    ApiKind, CancelToken, Client, ContentPart, Message, Model, ModelCost, ThinkingLevel,
    ToolDefinition,
};
use jimu_kit::{
    BackgroundNotification, CALL_TOOL_NAME, CODEMODE_EXEC_TOOL_NAME, INSTRUCTIONS_CONTEXT_NAME,
    InstructionCatalog, InstructionDiscoveryConfig, KitEvent, KitSession, KitSessionConfig,
    KitToolSpec, KitTurnOrigin, McpClient, McpToolRegistrationMode, SkillCatalog,
    SkillDiscoveryConfig, SkillEnableRule, SkillSelector, TOOL_SEARCH_NAME, WalkBoundary,
};
#[cfg(all(feature = "stdio", not(target_arch = "wasm32")))]
use jimu_kit::{StdioMcpConfig, StdioMcpTransport};
use jimu_schema::{int_schema, obj_schema, str_schema};
use jimu_testkit::{FauxTransport, ScriptedHttpResponse, assert_prompt_prefix_identical};
use serde_json::{Value, json};
use std::sync::Arc;
use tempfile::tempdir;

fn test_model() -> Model {
    Model {
        id: "gpt-5.4".into(),
        name: "GPT-5.4".into(),
        provider: "openai".into(),
        api: ApiKind::OpenaiResponses,
        base_url: "https://api.openai.com/v1".into(),
        context_window: 200_000,
        max_output_tokens: 16_384,
        supports_images: true,
        supports_reasoning: true,
        cost: ModelCost::default(),
        headers: Vec::new(),
        server_tools: Vec::new(),
        compat: None,
    }
}

fn openai_sse_text(id: &str, text: &str) -> Vec<String> {
    let text_json = serde_json::to_string(text).unwrap();
    vec![
        format!(
            "data: {{\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{{\"type\":\"message\",\"id\":\"msg_{id}\"}}}}\n\n"
        ),
        format!(
            "data: {{\"type\":\"response.output_text.delta\",\"output_index\":0,\"delta\":{text_json}}}\n\n"
        ),
        format!(
            "data: {{\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{{\"type\":\"message\",\"id\":\"msg_{id}\",\"content\":[{{\"type\":\"output_text\",\"text\":{text_json}}}]}}}}\n\n"
        ),
        format!(
            "data: {{\"type\":\"response.completed\",\"response\":{{\"id\":\"resp_{id}\",\"status\":\"completed\",\"usage\":{{\"input_tokens\":100,\"output_tokens\":20,\"total_tokens\":120}}}}}}\n\n"
        ),
    ]
}

fn openai_sse_tool_call(id: &str, call_id: &str, name: &str, args: &Value) -> Vec<String> {
    let args_escaped = serde_json::to_string(&args.to_string()).unwrap();
    vec![
        format!(
            "data: {{\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{{\"type\":\"function_call\",\"id\":\"fc_{id}\",\"call_id\":\"{call_id}\",\"name\":\"{name}\"}}}}\n\n"
        ),
        format!(
            "data: {{\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{{\"type\":\"function_call\",\"id\":\"fc_{id}\",\"call_id\":\"{call_id}\",\"name\":\"{name}\",\"arguments\":{args_escaped}}}}}\n\n"
        ),
        format!(
            "data: {{\"type\":\"response.completed\",\"response\":{{\"id\":\"resp_{id}\",\"status\":\"completed\",\"usage\":{{\"input_tokens\":100,\"output_tokens\":25,\"total_tokens\":125}}}}}}\n\n"
        ),
    ]
}

fn make_add_tool(name: &str, description: &str) -> Arc<dyn AgentTool> {
    let def = ToolDefinition {
        name: name.into(),
        description: description.into(),
        parameters: obj_schema([("a", int_schema(), true), ("b", int_schema(), true)]),
    };
    Arc::new(ClosureTool::new(def, |_id, args, _cancel, _prog| {
        Box::pin(async move {
            let a = args["a"].as_i64().unwrap_or(0);
            let b = args["b"].as_i64().unwrap_or(0);
            Ok(AgentToolResult {
                content: vec![ContentPart::Text(jimu_ai::TextContent::plain(format!(
                    "{}",
                    a + b
                )))],
                details: Value::Null,
                structured_content: Some(json!({ "sum": a + b })),
                is_error: false,
                terminate: false,
            })
        })
    }))
}

fn make_echo_tool(name: &str, description: &str) -> Arc<dyn AgentTool> {
    let def = ToolDefinition {
        name: name.into(),
        description: description.into(),
        parameters: obj_schema([("msg", str_schema(), true)]),
    };
    Arc::new(ClosureTool::new(def, |_id, args, _cancel, _prog| {
        Box::pin(async move {
            let msg = args["msg"].as_str().unwrap_or("").to_string();
            Ok(AgentToolResult::text(format!("echo:{msg}")))
        })
    }))
}

fn json_http_response(
    status: u16,
    headers: Vec<(String, String)>,
    body: Value,
) -> ScriptedHttpResponse {
    let mut all_headers = headers;
    all_headers.push(("content-type".into(), "application/json".into()));
    let bytes = Bytes::from(serde_json::to_vec(&body).unwrap());
    ScriptedHttpResponse::stream(
        status,
        all_headers,
        Box::pin(futures_util::stream::iter(vec![Ok(bytes)])),
    )
}

#[test]
fn skills_deferred_tools_upsert_remove_and_prompt_cache_stability() {
    block_on(async {
        let dir = tempdir().unwrap();
        // Nested SKILL.md with frontmatter + top-level .md skill without frontmatter.
        let deploy_dir = dir.path().join("deploy-app");
        std::fs::create_dir_all(&deploy_dir).unwrap();
        std::fs::write(
            deploy_dir.join("SKILL.md"),
            "---\nname: deploy-app\ndescription: Deploy services safely to production\n---\n# Deploy\nRun checks first.\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("quick-triage.md"),
            "# Quick Triage Guide\nInspect logs immediately.\n",
        )
        .unwrap();

        let transport = Arc::new(FauxTransport::new());
        let provider = Arc::new(Client::new(transport.clone()));

        let config = KitSessionConfig::new(test_model())
            .with_system_prompt("You are Jimu Kit.")
            .with_skill_root(dir.path())
            .with_resident_tool(make_echo_tool("resident_echo", "Echo a string"))
            .with_deferred_tool(make_add_tool("math_add", "Add two integers together"));

        let session = KitSession::new(provider, config).unwrap();

        // Resident tools MUST NOT contain deferred `math_add`.
        let resident_names: Vec<String> = session
            .resident_tool_definitions()
            .into_iter()
            .map(|t| t.name)
            .collect();
        assert!(resident_names.contains(&"resident_echo".to_string()));
        assert!(resident_names.contains(&TOOL_SEARCH_NAME.to_string()));
        assert!(resident_names.contains(&CALL_TOOL_NAME.to_string()));
        assert!(!resident_names.contains(&"math_add".to_string()));

        // Turn 1: model directly calls `call_tool` on `math_add` WITHOUT calling `tool_search` first!
        transport.enqueue_sse(openai_sse_tool_call(
            "t1a",
            "call_direct",
            CALL_TOOL_NAME,
            &json!({ "name": "math_add", "arguments": { "a": 17, "b": 25 } }),
        ));
        transport.enqueue_sse(openai_sse_text("t1b", "The sum is 42."));

        let turn1_msgs = session.prompt("Add 17 and 25").await.unwrap();
        let direct_tool_result = turn1_msgs
            .iter()
            .find_map(|m| match m {
                jimu_agent::AgentMessage::Llm(Message::ToolResult(tr)) => Some(tr),
                _ => None,
            })
            .expect("direct call_tool must produce a ToolResultMessage");
        assert!(!direct_tool_result.is_error);
        match &direct_tool_result.content[0] {
            ContentPart::Text(t) => assert_eq!(t.text, "42"),
            other => panic!("expected text result, got {other:?}"),
        }

        // Verify skills & deferred_tools context blocks were injected in request 0 and resident tools never included math_add.
        let reqs_after_t1 = transport.requests();
        assert_eq!(reqs_after_t1.len(), 2);
        let wire_tool_names: Vec<&str> = reqs_after_t1[0].body_json["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap())
            .collect();
        assert!(!wire_tool_names.contains(&"math_add"));
        let req0_str = reqs_after_t1[0].body_json.to_string();
        assert!(req0_str.contains("<available_skills>"));
        assert!(req0_str.contains("deploy-app"));
        assert!(req0_str.contains("quick-triage"));
        assert!(req0_str.contains("math_add: Add two integers together"));

        // Dynamic upsert_tools while idle -> resident tools stay byte-identical; deferred catalog updates via <system-reminder>.
        session
            .upsert_tools(vec![make_echo_tool(
                "dyn_greet",
                "Greet a user dynamically",
            )])
            .unwrap();

        // Turn 2: call `tool_search` twice for `dyn_greet` to verify schema deduplication, then call `dyn_greet`.
        transport.enqueue_sse(openai_sse_tool_call(
            "t2a",
            "call_s1",
            TOOL_SEARCH_NAME,
            &json!({ "query": "select:dyn_greet", "limit": 5 }),
        ));
        transport.enqueue_sse(openai_sse_tool_call(
            "t2b",
            "call_s2",
            TOOL_SEARCH_NAME,
            &json!({ "query": "greet", "limit": 5 }),
        ));
        transport.enqueue_sse(openai_sse_tool_call(
            "t2c",
            "call_dyn",
            CALL_TOOL_NAME,
            &json!({ "name": "dyn_greet", "arguments": { "msg": "hi" } }),
        ));
        transport.enqueue_sse(openai_sse_text("t2d", "Greeted!"));

        let turn2_msgs = session.prompt("Search and greet").await.unwrap();
        let tool_results: Vec<String> = turn2_msgs
            .iter()
            .filter_map(|m| match m {
                jimu_agent::AgentMessage::Llm(Message::ToolResult(tr)) => match &tr.content[0] {
                    ContentPart::Text(t) => Some(t.text.clone()),
                    _ => None,
                },
                _ => None,
            })
            .collect();
        assert_eq!(tool_results.len(), 3);

        // First search returns full schema; second search deduplicates into `already_loaded`.
        let s1: Value = serde_json::from_str(&tool_results[0]).unwrap();
        assert_eq!(s1["tools"].as_array().unwrap().len(), 1);
        assert_eq!(s1["tools"][0]["name"], "dyn_greet");
        assert!(s1["tools"][0]["parameters"]["properties"]["msg"].is_object());

        let s2: Value = serde_json::from_str(&tool_results[1]).unwrap();
        assert!(s2["tools"].as_array().unwrap().is_empty());
        assert_eq!(s2["already_loaded"], json!(["dyn_greet"]));

        assert_eq!(tool_results[2], "echo:hi");

        // Remove `dyn_greet` while idle and verify `call_tool` now errors while resident prefix stays identical.
        assert_eq!(session.remove_tools(&["dyn_greet"]).unwrap(), 1);
        transport.enqueue_sse(openai_sse_tool_call(
            "t3a",
            "call_removed",
            CALL_TOOL_NAME,
            &json!({ "name": "dyn_greet", "arguments": { "msg": "gone" } }),
        ));
        transport.enqueue_sse(openai_sse_text("t3b", "Tool was removed."));
        let turn3_msgs = session.prompt("Try calling removed tool").await.unwrap();
        let removed_res = turn3_msgs
            .iter()
            .find_map(|m| match m {
                jimu_agent::AgentMessage::Llm(Message::ToolResult(tr)) => Some(tr),
                _ => None,
            })
            .unwrap();
        assert!(removed_res.is_error);

        // Verify prompt cache prefix stayed 100% identical across ALL turns including upsert_tools & remove_tools!
        let all_reqs = transport.requests();
        for pair in all_reqs.windows(2) {
            assert_prompt_prefix_identical(&pair[0], &pair[1]);
        }

        // Verify idle configuration updates succeed with zero spurious Busy.
        session.set_thinking_level(ThinkingLevel::Medium).unwrap();
        session.set_fast(true).unwrap();
        let mut alt_model = test_model();
        alt_model.id = "gpt-5.4-mini".into();
        session.set_model(alt_model).unwrap();
        assert_eq!(session.model().id, "gpt-5.4-mini");
        assert_eq!(session.thinking_level(), ThinkingLevel::Medium);
        assert!(session.fast());
        session.abort().await;
    });
}

#[test]
fn codemode_exec_bridges_resident_and_deferred_tools_without_recursion() {
    block_on(async {
        let transport = Arc::new(FauxTransport::new());
        let provider = Arc::new(Client::new(transport.clone()));

        let config = KitSessionConfig::new(test_model())
            .with_system_prompt("Use exec when orchestrating tools.")
            .with_resident_tool(make_echo_tool("resident_echo", "Echo text"))
            .with_deferred_tool(make_add_tool("deferred_add", "Add two integers"))
            .with_codemode(true);

        let session = KitSession::new(provider, config).unwrap();
        assert!(
            session
                .resident_tool_definitions()
                .iter()
                .any(|t| t.name == CODEMODE_EXEC_TOOL_NAME)
        );

        let script = r#"
            const sum = await tools.deferred_add({ a: 10, b: 32 });
            const echoed = await tools.resident_echo({ msg: "val=" + sum.sum });
            let execBlocked = false;
            try { void tools.exec; } catch (e) { execBlocked = true; }
            const hasExec = ALL_TOOLS.some(t => t.name === "exec") || !execBlocked;
            store("last_sum", sum.sum);
            return { echoed, sum: sum.sum, hasExec };
        "#;

        transport.enqueue_sse(openai_sse_tool_call(
            "cm1",
            "call_exec",
            CODEMODE_EXEC_TOOL_NAME,
            &json!({ "code": script }),
        ));
        transport.enqueue_sse(openai_sse_text("cm2", "Codemode completed."));

        // Exercise `prompt_stream` as well.
        let mut stream = session.prompt_stream("Run codemode script").unwrap();
        let mut exec_result_text = None;
        while let Some(ev) = stream.next().await {
            if let KitEvent::Agent(AgentEvent::ToolExecutionEnd {
                tool_name,
                result,
                is_error,
                ..
            }) = ev
                && tool_name == CODEMODE_EXEC_TOOL_NAME
            {
                assert!(!is_error, "codemode script failed: {result:?}");
                if let Some(ContentPart::Text(t)) = result.content.first() {
                    exec_result_text = Some(t.text.clone());
                }
            }
        }

        let parsed: Value = serde_json::from_str(&exec_result_text.expect("exec output")).unwrap();
        assert_eq!(parsed["echoed"], "echo:val=42");
        assert_eq!(parsed["sum"], 42);
        assert_eq!(
            parsed["hasExec"], false,
            "exec must be excluded to prevent recursion"
        );
    });
}

#[test]
fn streamable_http_mcp_client_json_and_sse_integrated_into_kit_session() {
    block_on(async {
        let mcp_http = Arc::new(FauxTransport::new());

        // 1. initialize -> JSON response with Mcp-Session-Id header.
        mcp_http.enqueue(json_http_response(
            200,
            vec![("Mcp-Session-Id".into(), "sess_abc123".into())],
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "result": {
                    "protocolVersion": "2025-03-26",
                    "capabilities": { "tools": {} },
                    "serverInfo": { "name": "faux-mcp", "version": "1.0.0" }
                }
            }),
        ));
        // 2. notifications/initialized -> 202 Accepted empty body.
        mcp_http.enqueue(ScriptedHttpResponse::stream(
            202,
            vec![],
            Box::pin(futures_util::stream::empty()),
        ));
        // 3. tools/list -> text/event-stream (SSE) response!
        mcp_http.enqueue_sse([
            "event: message\ndata: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/progress\",\"params\":{\"progress\":1}}\n\n",
            "event: message\ndata: {\"jsonrpc\":\"2.0\",\"id\":2,\"result\":{\"tools\":[{\"name\":\"lookup_weather\",\"description\":\"Get city weather\",\"inputSchema\":{\"type\":\"object\",\"properties\":{\"city\":{\"type\":\"string\"}},\"required\":[\"city\"]}}]}}\n\n",
        ]);
        // 4. tools/call -> text/event-stream (SSE) response!
        mcp_http.enqueue_sse([
            "data: {\"jsonrpc\":\"2.0\",\"id\":3,\"result\":{\"content\":[{\"type\":\"text\",\"text\":\"Tokyo: 22C sunny\"}],\"isError\":false}}\n\n",
        ]);

        let mcp_client = Arc::new(McpClient::with_http(
            mcp_http.clone(),
            "https://mcp.example.invalid/mcp",
            vec![("authorization".into(), "Bearer secret".into())],
        ));
        let init = mcp_client
            .initialize("jimu-test", "0.1.0", CancelToken::new())
            .await
            .unwrap();
        assert_eq!(init.server_info.name, "faux-mcp");

        // Attach MCP tools as deferred tools into KitSession and execute via `call_tool`.
        let llm_http = Arc::new(FauxTransport::new());
        let llm_provider = Arc::new(Client::new(llm_http.clone()));
        let session = KitSession::new(llm_provider, KitSessionConfig::new(test_model())).unwrap();
        llm_http.enqueue_sse(openai_sse_text("m0", "Ready."));
        session.prompt("Start.").await.unwrap();

        let attached = session
            .attach_mcp_client(
                Arc::clone(&mcp_client),
                McpToolRegistrationMode::Auto,
                Some("mcp"),
                CancelToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(attached, vec!["mcp_lookup_weather".to_string()]);
        assert_eq!(session.deferred_tools()[0].name, "mcp_lookup_weather");

        llm_http.enqueue_sse(openai_sse_tool_call(
            "m1",
            "call_mcp_weather",
            CALL_TOOL_NAME,
            &json!({ "name": "mcp_lookup_weather", "arguments": { "city": "Tokyo" } }),
        ));
        llm_http.enqueue_sse(openai_sse_text("m2", "It is 22C and sunny in Tokyo."));

        let msgs = session
            .prompt("What is the weather in Tokyo?")
            .await
            .unwrap();
        let tr = msgs
            .iter()
            .find_map(|m| match m {
                jimu_agent::AgentMessage::Llm(Message::ToolResult(tr)) => Some(tr),
                _ => None,
            })
            .unwrap();
        assert!(!tr.is_error);
        match &tr.content[0] {
            ContentPart::Text(t) => assert_eq!(t.text, "Tokyo: 22C sunny"),
            other => panic!("expected text, got {other:?}"),
        }

        let llm_requests = llm_http.requests();
        assert_prompt_prefix_identical(&llm_requests[0], &llm_requests[1]);

        // Verify MCP HTTP protocol headers (Mcp-Session-Id & MCP-Protocol-Version propagated!).
        let mcp_reqs = mcp_http.requests();
        assert_eq!(mcp_reqs.len(), 4);
        assert_eq!(mcp_reqs[0].body_json["method"], "initialize");
        assert_eq!(mcp_reqs[1].body_json["method"], "notifications/initialized");
        assert_eq!(mcp_reqs[1].header("mcp-session-id"), Some("sess_abc123"));
        assert_eq!(
            mcp_reqs[1].header("mcp-protocol-version"),
            Some("2025-03-26")
        );
        assert_eq!(mcp_reqs[2].body_json["method"], "tools/list");
        assert_eq!(mcp_reqs[3].body_json["method"], "tools/call");
        assert_eq!(mcp_reqs[3].body_json["params"]["name"], "lookup_weather");
        assert_eq!(
            mcp_reqs[3].body_json["params"]["arguments"]["city"],
            "Tokyo"
        );
    });
}

#[cfg(all(feature = "stdio", not(target_arch = "wasm32")))]
#[test]
fn stdio_mcp_transport_real_python_subprocess_integrated_into_kit_session() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    rt.block_on(async {
        let py_server = r#"
import json, sys

for raw in sys.stdin:
    line = raw.strip()
    if not line:
        continue
    msg = json.loads(line)
    method = msg.get("method")
    req_id = msg.get("id")
    if method == "initialize":
        resp = {
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "protocolVersion": "2025-03-26",
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "py-stdio-mcp", "version": "0.1.0"},
            },
        }
        sys.stdout.write(json.dumps(resp) + "\n")
        sys.stdout.flush()
    elif method == "notifications/initialized":
        continue
    elif method == "tools/list":
        # Emit an unsolicited notification before the real response to verify correlation!
        sys.stdout.write(json.dumps({
            "jsonrpc": "2.0",
            "method": "notifications/message",
            "params": {"level": "info", "data": "listing tools"},
        }) + "\n")
        resp = {
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "tools": [{
                    "name": "multiply",
                    "description": "Multiply two integers",
                    "inputSchema": {
                        "type": "object",
                        "properties": {
                            "x": {"type": "integer"},
                            "y": {"type": "integer"}
                        },
                        "required": ["x", "y"]
                    }
                }]
            },
        }
        sys.stdout.write(json.dumps(resp) + "\n")
        sys.stdout.flush()
    elif method == "tools/call":
        args = msg.get("params", {}).get("arguments", {})
        prod = int(args["x"]) * int(args["y"])
        resp = {
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "content": [{"type": "text", "text": f"product={prod}"}],
                "structuredContent": {"product": prod},
                "isError": False,
            },
        }
        sys.stdout.write(json.dumps(resp) + "\n")
        sys.stdout.flush()
"#;

        let transport = Arc::new(
            StdioMcpTransport::spawn(StdioMcpConfig {
                command: "python3".into(),
                args: vec!["-u".into(), "-c".into(), py_server.into()],
                env: Vec::new(),
                remove_env: Vec::new(),
                cwd: None,
            })
            .unwrap(),
        );
        let mcp_client = Arc::new(McpClient::new(transport.clone()));

        let init = mcp_client
            .initialize("jimu-stdio-e2e", "0.1.0", CancelToken::new())
            .await
            .unwrap();
        assert_eq!(init.server_info.name, "py-stdio-mcp");

        let llm_http = Arc::new(FauxTransport::new());
        let llm_provider = Arc::new(Client::new(llm_http.clone()));
        let session = KitSession::new(llm_provider, KitSessionConfig::new(test_model())).unwrap();

        let attached = session
            .attach_mcp_client(
                Arc::clone(&mcp_client),
                McpToolRegistrationMode::Deferred,
                Some("stdio"),
                CancelToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(attached, vec!["stdio_multiply".to_string()]);

        llm_http.enqueue_sse(openai_sse_tool_call(
            "s1",
            "call_mul",
            CALL_TOOL_NAME,
            &json!({ "name": "stdio_multiply", "arguments": { "x": 6, "y": 7 } }),
        ));
        llm_http.enqueue_sse(openai_sse_text("s2", "6 * 7 = 42."));

        let msgs = session.prompt("Multiply 6 and 7").await.unwrap();
        let tr = msgs
            .iter()
            .find_map(|m| match m {
                jimu_agent::AgentMessage::Llm(Message::ToolResult(tr)) => Some(tr),
                _ => None,
            })
            .unwrap();
        assert!(!tr.is_error);
        match &tr.content[0] {
            ContentPart::Text(t) => assert_eq!(t.text, "product=42"),
            other => panic!("expected text, got {other:?}"),
        }

        // Verify pre-cancelled request returns McpError::Cancelled immediately.
        let cancelled = CancelToken::new();
        cancelled.cancel();
        let err = mcp_client.list_tools(cancelled).await.unwrap_err();
        assert!(matches!(err, jimu_kit::McpError::Cancelled));

        // Clean shutdown terminates the subprocess cleanly.
        transport.close().await;
    });
}

#[test]
fn codemode_exec_serializes_sequential_tools_and_breaks_arc_cycle() {
    use jimu_agent::ToolExecutionMode;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct ModeAwareTool {
        def: ToolDefinition,
        mode: ToolExecutionMode,
        in_flight: Arc<AtomicUsize>,
        max_in_flight: Arc<AtomicUsize>,
        parallel_gate: Option<Arc<std::sync::Mutex<Option<futures_channel::oneshot::Sender<()>>>>>,
        parallel_wait:
            Option<Arc<std::sync::Mutex<Option<futures_channel::oneshot::Receiver<()>>>>>,
    }

    impl AgentTool for ModeAwareTool {
        fn definition(&self) -> ToolDefinition {
            self.def.clone()
        }

        fn execution_mode(&self) -> ToolExecutionMode {
            self.mode
        }

        fn execute(
            &self,
            _tool_call_id: String,
            args: Value,
            _cancel: CancelToken,
            _on_update: jimu_agent::ToolProgressCallback,
        ) -> jimu_ai::BoxFuture<'_, Result<AgentToolResult, String>> {
            let in_flight = Arc::clone(&self.in_flight);
            let max_in_flight = Arc::clone(&self.max_in_flight);
            let gate = self.parallel_gate.clone();
            let wait = self.parallel_wait.clone();
            let mode = self.mode;
            Box::pin(async move {
                let current = in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                max_in_flight.fetch_max(current, Ordering::SeqCst);

                if mode == ToolExecutionMode::Parallel {
                    // Two-party deterministic rendezvous: only resolves if BOTH calls overlap!
                    if current >= 2 {
                        if let Some(tx) = gate.and_then(|g| g.lock().unwrap().take()) {
                            let _ = tx.send(());
                        }
                    } else if let Some(rx) = wait.and_then(|w| w.lock().unwrap().take()) {
                        let _ = rx.await;
                    }
                } else {
                    // Yield several polls so a concurrent Sequential call would definitely overlap if unguarded.
                    for _ in 0..4 {
                        let mut yielded = false;
                        futures_util::future::poll_fn(|cx| {
                            if yielded {
                                std::task::Poll::Ready(())
                            } else {
                                yielded = true;
                                cx.waker().wake_by_ref();
                                std::task::Poll::Pending
                            }
                        })
                        .await;
                    }
                }

                in_flight.fetch_sub(1, Ordering::SeqCst);
                Ok(AgentToolResult::text(
                    args.get("n")
                        .and_then(Value::as_i64)
                        .unwrap_or(0)
                        .to_string(),
                ))
            })
        }
    }

    block_on(async {
        let seq_in_flight = Arc::new(AtomicUsize::new(0));
        let seq_max = Arc::new(AtomicUsize::new(0));
        let seq_tool: Arc<dyn AgentTool> = Arc::new(ModeAwareTool {
            def: ToolDefinition {
                name: "seq_edit".into(),
                description: "Sequential mutating tool".into(),
                parameters: obj_schema([("n", int_schema(), true)]),
            },
            mode: ToolExecutionMode::Sequential,
            in_flight: Arc::clone(&seq_in_flight),
            max_in_flight: Arc::clone(&seq_max),
            parallel_gate: None,
            parallel_wait: None,
        });

        let (par_tx, par_rx) = futures_channel::oneshot::channel();
        let par_in_flight = Arc::new(AtomicUsize::new(0));
        let par_max = Arc::new(AtomicUsize::new(0));
        let par_tool: Arc<dyn AgentTool> = Arc::new(ModeAwareTool {
            def: ToolDefinition {
                name: "par_read".into(),
                description: "Parallel read tool".into(),
                parameters: obj_schema([("n", int_schema(), true)]),
            },
            mode: ToolExecutionMode::Parallel,
            in_flight: Arc::clone(&par_in_flight),
            max_in_flight: Arc::clone(&par_max),
            parallel_gate: Some(Arc::new(std::sync::Mutex::new(Some(par_tx)))),
            parallel_wait: Some(Arc::new(std::sync::Mutex::new(Some(par_rx)))),
        });

        let transport = Arc::new(FauxTransport::new());
        let provider = Arc::new(Client::new(transport.clone()));
        let session = KitSession::new(
            provider,
            KitSessionConfig::new(test_model())
                .with_resident_tool(Arc::clone(&seq_tool))
                .with_deferred_tool(Arc::clone(&par_tool))
                .with_codemode(true),
        )
        .unwrap();

        let script = r#"
            const seqRes = await Promise.all([
                tools.seq_edit({ n: 1 }),
                tools.seq_edit({ n: 2 }),
                tools.seq_edit({ n: 3 }),
            ]);
            const parRes = await Promise.all([
                tools.par_read({ n: 10 }),
                tools.par_read({ n: 20 }),
            ]);
            return { seqRes, parRes };
        "#;
        transport.enqueue_sse(openai_sse_tool_call(
            "sq1",
            "call_exec_seq",
            CODEMODE_EXEC_TOOL_NAME,
            &json!({ "code": script }),
        ));
        transport.enqueue_sse(openai_sse_text("sq2", "Done."));

        session.prompt("run seq and par").await.unwrap();
        assert_eq!(
            seq_max.load(Ordering::SeqCst),
            1,
            "Sequential tools inside codemode Promise.all must never overlap"
        );
        assert_eq!(
            par_max.load(Ordering::SeqCst),
            2,
            "Parallel tools inside codemode Promise.all must still run concurrently"
        );

        // (#23) Dropping KitSession must release all user tools (no Arc cycle via CodemodeExecTool).
        assert!(Arc::strong_count(&seq_tool) > 1);
        drop(session);
        assert_eq!(
            Arc::strong_count(&seq_tool),
            1,
            "dropping KitSession with codemode enabled must not leak resident tools"
        );
        assert_eq!(Arc::strong_count(&par_tool), 1);
    });
}

#[test]
fn review_regressions_baseline_sync_compaction_guard_unpolled_stream_mcp_and_skills_clear() {
    use jimu_session::{
        CompactionInput, CompactionOutput, CompactionStrategy, JsonlSessionStore, SessionError,
    };

    // 1. (#8 + #38) set_system_prompt, resident MCP attach, reopen, and deleting last skill.
    block_on(async {
        let dir = tempdir().unwrap();
        let session_path = dir.path().join("kit.jsonl");
        let skills_dir = dir.path().join("skills");
        std::fs::create_dir_all(&skills_dir).unwrap();
        let skill_file = skills_dir.join("only-skill.md");
        std::fs::write(&skill_file, "# Only Skill\nDoes one thing.\n").unwrap();

        let llm_http = Arc::new(FauxTransport::new());
        let llm_provider = Arc::new(Client::new(llm_http.clone()));
        let store = Arc::new(JsonlSessionStore::new(&session_path));

        let session = KitSession::new(
            llm_provider.clone(),
            KitSessionConfig::new(test_model())
                .with_system_prompt("Prompt A")
                .with_skill_discovery(SkillDiscoveryConfig {
                    include_user_skills: false,
                    ..SkillDiscoveryConfig::default()
                })
                .with_skill_root(&skills_dir)
                .with_store(store)
                .with_codemode(true),
        )
        .unwrap();

        // Attach initial resident MCP tools before Turn 1 so they enter the session baseline.
        let mcp_http = Arc::new(FauxTransport::new());
        mcp_http.enqueue(json_http_response(
            200,
            vec![("Mcp-Session-Id".into(), "sess_res".into())],
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "result": {
                    "protocolVersion": "2025-03-26",
                    "capabilities": { "tools": {} },
                    "serverInfo": { "name": "res-mcp", "version": "1.0.0" }
                }
            }),
        ));
        mcp_http.enqueue(ScriptedHttpResponse::stream(
            202,
            vec![],
            Box::pin(futures_util::stream::empty()),
        ));
        mcp_http.enqueue(json_http_response(
            200,
            vec![],
            json!({
                "jsonrpc": "2.0",
                "id": 2,
                "result": {
                    "tools": [{
                        "name": "ping_res",
                        "description": "Resident MCP ping",
                        "inputSchema": { "type": "object", "properties": {} }
                    }]
                }
            }),
        ));
        let mcp_client = Arc::new(McpClient::with_http(
            mcp_http.clone(),
            "https://mcp.example.invalid/mcp",
            vec![],
        ));
        mcp_client
            .initialize("jimu-test", "0.1.0", CancelToken::new())
            .await
            .unwrap();
        let initial_discovered = mcp_client.list_tools(CancelToken::new()).await.unwrap();
        let batch_a = mcp_client.to_agent_tools(&initial_discovered, Some("mcp"));

        let mcp_http_b = Arc::new(FauxTransport::new());
        mcp_http_b.enqueue(json_http_response(
            200,
            vec![("Mcp-Session-Id".into(), "sess_res_b".into())],
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "result": {
                    "protocolVersion": "2025-03-26",
                    "capabilities": { "tools": {} },
                    "serverInfo": { "name": "res-mcp-b", "version": "1.0.0" }
                }
            }),
        ));
        mcp_http_b.enqueue(ScriptedHttpResponse::stream(
            202,
            vec![],
            Box::pin(futures_util::stream::empty()),
        ));
        mcp_http_b.enqueue(json_http_response(
            200,
            vec![],
            json!({
                "jsonrpc": "2.0",
                "id": 2,
                "result": {
                    "tools": [{
                        "name": "pong_res",
                        "description": "Second resident MCP tool",
                        "inputSchema": {
                            "type": "object",
                            "properties": {
                                "alpha": { "type": "string" },
                                "beta": { "type": "string" }
                            }
                        }
                    }]
                }
            }),
        ));
        let mcp_client_b = Arc::new(McpClient::with_http(
            mcp_http_b.clone(),
            "https://mcp-b.example.invalid/mcp",
            vec![],
        ));
        mcp_client_b
            .initialize("jimu-test", "0.1.0", CancelToken::new())
            .await
            .unwrap();
        let discovered_b = mcp_client_b.list_tools(CancelToken::new()).await.unwrap();
        let batch_b = mcp_client_b.to_agent_tools(&discovered_b, Some("mcp"));

        session
            .attach_mcp_tool_batches(vec![
                (batch_a.clone(), McpToolRegistrationMode::Resident),
                (batch_b.clone(), McpToolRegistrationMode::Auto),
            ])
            .unwrap();

        llm_http.enqueue_sse(openai_sse_text("b1", "Reply A"));
        session.prompt("Turn 1").await.unwrap();
        assert_eq!(llm_http.requests()[0].body_json["instructions"], "Prompt A");
        assert!(
            llm_http.requests()[0]
                .body_json
                .to_string()
                .contains("only-skill")
        );

        // Update system prompt and verify late Resident MCP tools defer instead of mutating
        // top-level tools once the session has already started.
        session.set_system_prompt("Prompt B").unwrap();
        mcp_http.enqueue(json_http_response(
            200,
            vec![],
            json!({
                "jsonrpc": "2.0",
                "id": 3,
                "result": {
                    "tools": [{
                        "name": "late_res",
                        "description": "Late resident MCP tool must defer",
                        "inputSchema": { "type": "object", "properties": {} }
                    }]
                }
            }),
        ));
        session
            .attach_mcp_client(
                mcp_client,
                McpToolRegistrationMode::Resident,
                Some("mcp"),
                CancelToken::new(),
            )
            .await
            .unwrap();

        // (#38) Delete the last skill and reload_skills().
        std::fs::remove_file(&skill_file).unwrap();
        assert!(
            session.reload_skills(),
            "deleting the last skill must report a removal"
        );

        llm_http.enqueue_sse(openai_sse_text("b2", "Reply B"));
        session.prompt("Turn 2").await.unwrap();

        let reqs = llm_http.requests();
        assert_eq!(reqs[1].body_json["instructions"], "Prompt B");
        let turn2_tools: Vec<&str> = reqs[1].body_json["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap())
            .collect();
        assert!(turn2_tools.contains(&"mcp_ping_res"));
        assert!(turn2_tools.contains(&"mcp_pong_res"));
        assert!(
            !turn2_tools.contains(&"mcp_late_res"),
            "late resident MCP tools must not mutate started top-level tools"
        );
        assert!(
            session
                .deferred_tools()
                .iter()
                .any(|t| t.name == "mcp_late_res")
        );
        assert!(turn2_tools.contains(&CODEMODE_EXEC_TOOL_NAME));
        assert!(
            reqs[1]
                .body_json
                .to_string()
                .contains("The only-skill skill has been removed")
        );
        // Conversation history from Turn 1 preserved.
        assert!(reqs[1].body_json.to_string().contains("Reply A"));
        // Subsequent reload with still 0 skills is a NO-OP.
        assert!(!session.reload_skills());

        // Reopen persisted session with ONLY server A (server B absent/offline): top-level
        // tools JSON bytes must stay identical, and calling absent `mcp_pong_res` returns an
        // unavailable tool error without mutating the baseline.
        let reopened_partial = KitSession::new(
            llm_provider.clone(),
            KitSessionConfig::new(test_model())
                .with_system_prompt("IGNORED")
                .with_store(Arc::new(JsonlSessionStore::new(&session_path)))
                .with_codemode(true),
        )
        .unwrap();
        assert_eq!(reopened_partial.system_prompt(), "Prompt B");
        let entries_before = reopened_partial.entries().len();
        reopened_partial
            .attach_mcp_tool_batches(vec![(batch_a.clone(), McpToolRegistrationMode::Resident)])
            .unwrap();
        assert_eq!(
            reopened_partial.entries().len(),
            entries_before,
            "reopening with a partial MCP subset must not rewrite SystemBaseline"
        );
        llm_http.enqueue_sse(openai_sse_tool_call(
            "b3_call",
            "call_absent_pong",
            "mcp_pong_res",
            &json!({ "alpha": "x", "beta": "y" }),
        ));
        llm_http.enqueue_sse(openai_sse_text("b3", "Handled unavailable."));
        let partial_msgs = reopened_partial.prompt("Turn 3").await.unwrap();
        let absent_tr = partial_msgs
            .iter()
            .find_map(|m| match m {
                jimu_agent::AgentMessage::Llm(Message::ToolResult(tr)) => Some(tr),
                _ => None,
            })
            .unwrap();
        assert!(
            absent_tr.is_error,
            "absent baseline slot must error on call"
        );
        let reqs = llm_http.requests();
        assert_eq!(
            serde_json::to_string(&reqs[1].body_json["tools"]).unwrap(),
            serde_json::to_string(&reqs[2].body_json["tools"]).unwrap(),
            "partial MCP reopen must keep top-level tools serialized bytes identical"
        );

        // Reopen again and re-attach server A + server B with REORDERED property keys (`beta`,
        // `alpha`): byte-order mismatch must keep baseline frozen and route B to deferred!
        mcp_http_b.enqueue(json_http_response(
            200,
            vec![],
            json!({
                "jsonrpc": "2.0",
                "id": 3,
                "result": {
                    "tools": [{
                        "name": "pong_res",
                        "description": "Second resident MCP tool",
                        "inputSchema": {
                            "type": "object",
                            "properties": {
                                "beta": { "type": "string" },
                                "alpha": { "type": "string" }
                            }
                        }
                    }]
                }
            }),
        ));
        let discovered_b_reordered = mcp_client_b.list_tools(CancelToken::new()).await.unwrap();
        let batch_b_reordered = mcp_client_b.to_agent_tools(&discovered_b_reordered, Some("mcp"));
        let reopened_reordered = KitSession::new(
            llm_provider.clone(),
            KitSessionConfig::new(test_model())
                .with_system_prompt("IGNORED")
                .with_store(Arc::new(JsonlSessionStore::new(&session_path)))
                .with_codemode(true),
        )
        .unwrap();
        let entries_before = reopened_reordered.entries().len();
        // Also verify sequential single-server re-attach preserves exact baseline bytes.
        reopened_reordered
            .attach_mcp_tool_batches(vec![(batch_a, McpToolRegistrationMode::Resident)])
            .unwrap();
        reopened_reordered
            .attach_mcp_tool_batches(vec![(batch_b_reordered, McpToolRegistrationMode::Auto)])
            .unwrap();
        assert_eq!(reopened_reordered.entries().len(), entries_before);
        assert!(
            reopened_reordered
                .deferred_tools()
                .iter()
                .any(|t| t.name == "mcp_pong_res"),
            "property key reordering must detect byte drift and route updated tool to deferred"
        );
        llm_http.enqueue_sse(openai_sse_text("b4", "Reply D"));
        reopened_reordered.prompt("Turn 4").await.unwrap();
        let reqs = llm_http.requests();
        assert_eq!(
            serde_json::to_string(&reqs[1].body_json["tools"]).unwrap(),
            serde_json::to_string(&reqs[4].body_json["tools"]).unwrap(),
            "reordered MCP schema must keep top-level tools serialized bytes identical"
        );

        // Verify unpolled AND once-polled-then-parked `start_compact_with_instructions` futures
        // never deadlock `abort().await`.
        let unpolled_compact = reopened_reordered
            .start_compact_with_instructions(None, |_| {})
            .unwrap();
        assert!(reopened_reordered.is_running());
        reopened_reordered.abort().await;
        assert!(!reopened_reordered.is_running());
        assert!(matches!(
            unpolled_compact.await,
            Err(jimu_kit::KitError::Aborted)
        ));

        // Poll a manual compaction future until Pending on a stalled summary request, park it
        // without dropping, then call `abort().await` to confirm lock-free cancellation handoff.
        let (hold_tx, hold_rx) = futures_channel::oneshot::channel::<()>();
        let pending_body = futures_util::stream::once(async move {
            let _ = hold_rx.await;
            Ok(bytes::Bytes::new())
        });
        llm_http.enqueue(ScriptedHttpResponse::stream(
            200,
            vec![("content-type".into(), "text/event-stream".into())],
            Box::pin(pending_body),
        ));
        let mut parked_compact = reopened_reordered
            .start_compact_with_instructions(None, |_| {})
            .unwrap();
        let waker = futures_util::task::noop_waker();
        let mut cx = std::task::Context::from_waker(&waker);
        assert!(parked_compact.as_mut().poll(&mut cx).is_pending());
        reopened_reordered.abort().await;
        assert!(!reopened_reordered.is_running());
        assert!(matches!(
            parked_compact.await,
            Err(jimu_kit::KitError::Aborted)
        ));
        drop(hold_tx);

        // Also verify plain `compact()` (used by TUI and ACP) does not deadlock `abort().await`
        // when parked on Pending.
        let (hold2_tx, hold2_rx) = futures_channel::oneshot::channel::<()>();
        let pending_body2 = futures_util::stream::once(async move {
            let _ = hold2_rx.await;
            Ok(bytes::Bytes::new())
        });
        llm_http.enqueue(ScriptedHttpResponse::stream(
            200,
            vec![("content-type".into(), "text/event-stream".into())],
            Box::pin(pending_body2),
        ));
        let mut parked_plain_compact = Box::pin(reopened_reordered.compact());
        assert!(parked_plain_compact.as_mut().poll(&mut cx).is_pending());
        reopened_reordered.abort().await;
        assert!(!reopened_reordered.is_running());
        assert!(matches!(
            parked_plain_compact.await,
            Err(jimu_kit::KitError::Aborted)
        ));
        drop(hold2_tx);

        // Verify parked non-streaming `prompt()` does not deadlock `abort().await` (Round-5 P1-7).
        let (hold3_tx, hold3_rx) = futures_channel::oneshot::channel::<()>();
        let pending_body3 = futures_util::stream::once(async move {
            let _ = hold3_rx.await;
            Ok(bytes::Bytes::new())
        });
        llm_http.enqueue(ScriptedHttpResponse::stream(
            200,
            vec![("content-type".into(), "text/event-stream".into())],
            Box::pin(pending_body3),
        ));
        let mut parked_prompt = Box::pin(reopened_reordered.prompt("Parked non-streaming prompt"));
        assert!(parked_prompt.as_mut().poll(&mut cx).is_pending());
        reopened_reordered.abort().await;
        assert!(!reopened_reordered.is_running());
        let aborted_msgs = parked_prompt
            .await
            .expect("aborted prompt resolves cleanly");
        assert!(
            aborted_msgs.iter().any(|m| matches!(
                m,
                jimu_agent::AgentMessage::Llm(jimu_ai::Message::Assistant(a))
                    if a.stop_reason == jimu_ai::StopReason::Aborted
            )),
            "expected aborted assistant message, got {aborted_msgs:?}"
        );
        drop(hold3_tx);

        // Verify plain `fork()` restores same `(provider, id)` across endpoints A -> B -> A
        // (including RFC 3986 `@` in path segments), direct prompt after reopen hits active leaf B,
        // and forking to SystemBaseline keeps root SessionHeader initial_model (P1-2/P1-5/P1-9).
        let baseline_id = reopened_reordered.entries()[0].id.clone();
        let before_switch_leaf = reopened_reordered.leaf_id().unwrap();
        let endpoint_b = "https://endpoint-b.example.invalid/tenant@east/v1";
        let mut model_same_id_b = test_model();
        model_same_id_b.base_url = endpoint_b.into();
        reopened_reordered
            .set_model(model_same_id_b.clone())
            .unwrap();
        llm_http.enqueue_sse(openai_sse_text("b5", "On B"));
        reopened_reordered.prompt("Turn 5 on B").await.unwrap();
        let on_b_leaf = reopened_reordered.leaf_id().unwrap();

        // Reopen directly while active leaf is on B: first `prompt()` without `fork()` hits B!
        let reopened_on_b = KitSession::new(
            llm_provider.clone(),
            KitSessionConfig::new(test_model())
                .with_store(Arc::new(JsonlSessionStore::new(&session_path))),
        )
        .unwrap();
        assert_eq!(reopened_on_b.model().base_url, endpoint_b);
        llm_http.enqueue_sse(openai_sse_text("b6", "Direct on B"));
        reopened_on_b.prompt("Turn 6 direct on B").await.unwrap();
        assert!(
            llm_http
                .requests()
                .last()
                .unwrap()
                .url
                .starts_with(endpoint_b),
            "reopened session must route first prompt to active branch endpoint B"
        );

        reopened_on_b.fork(&before_switch_leaf).unwrap();
        assert_eq!(reopened_on_b.model().id, test_model().id);
        assert_eq!(reopened_on_b.model().base_url, test_model().base_url);
        reopened_on_b.fork(&on_b_leaf).unwrap();
        assert_eq!(reopened_on_b.model().id, test_model().id);
        assert_eq!(reopened_on_b.model().base_url, endpoint_b);
        // Forking all the way back to SystemBaseline still restores root SessionHeader initial_model.
        reopened_on_b.fork(&baseline_id).unwrap();
        assert_eq!(reopened_on_b.model().id, test_model().id);
        assert_eq!(reopened_on_b.model().base_url, test_model().base_url);

        // Verify both compaction AND normal prompt waiting on an async `get_api_key` resolver
        // cancel immediately on `abort()` (P1-8 & Round-6 P1-10).
        let hang_key = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let hang_key_cb = Arc::clone(&hang_key);
        let mut hanging_key_cfg = KitSessionConfig::new(test_model());
        hanging_key_cfg.compaction.keep_recent_tokens = 0;
        hanging_key_cfg.get_api_key = Some(Arc::new(move |_provider: &str| {
            let hang = hang_key_cb.load(std::sync::atomic::Ordering::SeqCst);
            Box::pin(async move {
                if hang {
                    futures_util::future::pending::<Option<String>>().await
                } else {
                    Some("test-key".to_owned())
                }
            })
        }));
        let hanging_session = KitSession::new(llm_provider.clone(), hanging_key_cfg).unwrap();
        llm_http.enqueue_sse(openai_sse_text("hk1", "Turn 1"));
        hanging_session.prompt("Seed turn 1").await.unwrap();
        llm_http.enqueue_sse(openai_sse_text("hk2", "Turn 2"));
        hanging_session.prompt("Seed turn 2").await.unwrap();
        hang_key.store(true, std::sync::atomic::Ordering::SeqCst);
        let mut hanging_compact = Box::pin(hanging_session.compact());
        assert!(hanging_compact.as_mut().poll(&mut cx).is_pending());
        hanging_session.abort().await;
        assert!(!hanging_session.is_running());
        assert!(matches!(
            hanging_compact.await,
            Err(jimu_kit::KitError::Aborted)
        ));

        let mut hanging_prompt = Box::pin(hanging_session.prompt("Blocked on api key"));
        assert!(hanging_prompt.as_mut().poll(&mut cx).is_pending());
        hanging_session.abort().await;
        assert!(!hanging_session.is_running());
        let aborted_key_msgs = hanging_prompt.await.expect("aborted prompt resolves");
        assert!(aborted_key_msgs.iter().any(|m| matches!(
            m,
            jimu_agent::AgentMessage::Llm(jimu_ai::Message::Assistant(a))
                if a.stop_reason == jimu_ai::StopReason::Aborted
        )));

        // Verify a persisted empty `tools: []` baseline (--no-tools) stays frozen as empty when
        // reopened with tools/gateway enabled.
        let empty_path = dir.path().join("no_tools.jsonl");
        let empty_http = Arc::new(FauxTransport::new());
        let empty_provider = Arc::new(Client::new(empty_http.clone()));
        let mut empty_cfg = KitSessionConfig::new(test_model())
            .with_system_prompt("Chat only")
            .with_store(Arc::new(JsonlSessionStore::new(&empty_path)));
        empty_cfg.enable_deferred_gateway = false;
        let empty_session = KitSession::new(empty_provider.clone(), empty_cfg).unwrap();
        empty_http.enqueue_sse(openai_sse_text("e1", "Hi"));
        empty_session.prompt("Hello").await.unwrap();
        let mut reopened_empty_cfg = KitSessionConfig::new(test_model())
            .with_system_prompt("IGNORED")
            .with_codemode(true)
            .with_store(Arc::new(JsonlSessionStore::new(&empty_path)));
        reopened_empty_cfg.enable_deferred_gateway = true;
        let reopened_empty = KitSession::new(empty_provider, reopened_empty_cfg).unwrap();
        empty_http.enqueue_sse(openai_sse_text("e2", "Still chat only"));
        reopened_empty.prompt("Again").await.unwrap();
        let empty_reqs = empty_http.requests();
        assert_eq!(
            serde_json::to_string(&empty_reqs[0].body_json["tools"]).unwrap(),
            serde_json::to_string(&empty_reqs[1].body_json["tools"]).unwrap(),
            "reopening a persisted empty tools baseline must keep top-level tools empty"
        );
        let _ = batch_b;
    });

    // 2. (#18) Dropping an unpolled prompt_stream does not drop queued set_context blocks.
    block_on(async {
        let llm_http = Arc::new(FauxTransport::new());
        let session = KitSession::new(
            Arc::new(Client::new(llm_http.clone())),
            KitSessionConfig::new(test_model()),
        )
        .unwrap();

        assert!(session.set_context("env", "staging-unpolled"));
        {
            let unpolled = session.prompt_stream("never polled").unwrap();
            assert!(session.is_running());
            session.steer("stale-unpolled", "STALE_UNPOLLED_STEER");
            session.abort_now();
            drop(unpolled);
        }
        assert!(
            session.pending_inputs().is_empty(),
            "dropping an aborted unpolled prompt_stream must clear queued steering before idle"
        );
        assert!(!session.is_running());

        llm_http.enqueue_sse(openai_sse_text("u1", "Got staging context."));
        session.prompt("actual prompt").await.unwrap();
        let reqs = llm_http.requests();
        assert_eq!(reqs.len(), 1);
        assert!(
            reqs[0].body_json.to_string().contains("staging-unpolled"),
            "context block must still be delivered after dropping an unpolled prompt_stream"
        );
    });

    // 3. (#17) Manual compact() guards against concurrent prompt/stream/mutations until committed.
    block_on(async {
        struct GatedCompaction {
            started: std::sync::Mutex<Option<futures_channel::oneshot::Sender<()>>>,
            release: std::sync::Mutex<Option<futures_channel::oneshot::Receiver<()>>>,
        }
        impl CompactionStrategy for GatedCompaction {
            fn compact<'a>(
                &'a self,
                _provider: &'a dyn jimu_ai::StreamProvider,
                input: CompactionInput,
            ) -> jimu_ai::BoxFuture<'a, Result<CompactionOutput, SessionError>> {
                Box::pin(async move {
                    let started_tx = self.started.lock().unwrap().take();
                    if let Some(tx) = started_tx {
                        let _ = tx.send(());
                    }
                    let release_rx = self.release.lock().unwrap().take();
                    if let Some(rx) = release_rx {
                        let _ = rx.await;
                    }
                    Ok(CompactionOutput {
                        summary: "Compacted summary".into(),
                        first_kept_entry_id: input.first_kept_entry_id,
                        usage: None,
                        details: input.details,
                    })
                })
            }
        }

        let (started_tx, started_rx) = futures_channel::oneshot::channel();
        let (release_tx, release_rx) = futures_channel::oneshot::channel();
        let strategy = Arc::new(GatedCompaction {
            started: std::sync::Mutex::new(Some(started_tx)),
            release: std::sync::Mutex::new(Some(release_rx)),
        });

        let llm_http = Arc::new(FauxTransport::new());
        let session = KitSession::new(
            Arc::new(Client::new(llm_http.clone())),
            KitSessionConfig::new(test_model()).with_compaction_strategy(strategy),
        )
        .unwrap();

        llm_http.enqueue_sse(openai_sse_text("c1", "Turn 1 reply"));
        session.prompt("Turn 1").await.unwrap();
        let leaf = session.leaf_id().unwrap();

        let compact_fut = session.compact();
        let probe_fut = async {
            started_rx.await.unwrap();
            assert!(session.is_running());
            assert!(matches!(
                session.prompt("concurrent").await,
                Err(jimu_kit::KitError::Busy)
            ));
            assert!(matches!(
                session.prompt_stream("concurrent"),
                Err(jimu_kit::KitError::Busy)
            ));
            assert!(matches!(session.fork(&leaf), Err(jimu_kit::KitError::Busy)));
            assert!(matches!(
                session.set_model(test_model()),
                Err(jimu_kit::KitError::Busy)
            ));
            assert!(matches!(
                session.upsert_tools(vec![]),
                Err(jimu_kit::KitError::Busy)
            ));
            assert!(matches!(
                session.remove_tools(&["x"]),
                Err(jimu_kit::KitError::Busy)
            ));
            release_tx.send(()).unwrap();
        };

        let (compact_res, ()) = futures_util::future::join(compact_fut, probe_fut).await;
        assert!(compact_res.unwrap().is_some());
        assert!(!session.is_running());

        llm_http.enqueue_sse(openai_sse_text("c2", "After compaction"));
        session.prompt("Turn 2").await.unwrap();
    });

    // 4. (#29 & #30) MCP HTTP clears stale session_id on 404/initialize & replies to SSE ping.
    block_on(async {
        let mcp_http = Arc::new(FauxTransport::new());
        // 1. First initialize -> sess_old
        mcp_http.enqueue(json_http_response(
            200,
            vec![("Mcp-Session-Id".into(), "sess_old".into())],
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "result": {
                    "protocolVersion": "2025-03-26",
                    "capabilities": { "tools": {} },
                    "serverInfo": { "name": "faux-mcp", "version": "1.0.0" }
                }
            }),
        ));
        // 2. notifications/initialized -> 202
        mcp_http.enqueue(ScriptedHttpResponse::stream(
            202,
            vec![],
            Box::pin(futures_util::stream::empty()),
        ));
        // 3. tools/list with stale sess_old -> 404 Not Found
        mcp_http.enqueue(json_http_response(
            404,
            vec![],
            json!({ "error": "session expired" }),
        ));
        // 4. Re-initialize -> must NOT send Mcp-Session-Id; server issues sess_new
        mcp_http.enqueue(json_http_response(
            200,
            vec![("Mcp-Session-Id".into(), "sess_new".into())],
            json!({
                "jsonrpc": "2.0",
                "id": 3,
                "result": {
                    "protocolVersion": "2025-03-26",
                    "capabilities": { "tools": {} },
                    "serverInfo": { "name": "faux-mcp", "version": "1.0.0" }
                }
            }),
        ));
        // 5. notifications/initialized -> 202
        mcp_http.enqueue(ScriptedHttpResponse::stream(
            202,
            vec![],
            Box::pin(futures_util::stream::empty()),
        ));
        // 6. tools/call SSE stream: server sends `ping` request BEFORE returning tool result!
        mcp_http.enqueue_sse([
            "data: {\"jsonrpc\":\"2.0\",\"id\":\"srv-ping-1\",\"method\":\"ping\"}\n\n",
            "data: {\"jsonrpc\":\"2.0\",\"id\":4,\"result\":{\"content\":[{\"type\":\"text\",\"text\":\"pong-ok\"}],\"isError\":false}}\n\n",
        ]);
        // 7. HTTP 202 response for client's POST reply to server's `ping`
        mcp_http.enqueue(ScriptedHttpResponse::stream(
            202,
            vec![],
            Box::pin(futures_util::stream::empty()),
        ));

        let transport = Arc::new(jimu_kit::StreamableHttpMcpTransport::new(
            mcp_http.clone(),
            "https://mcp.example.invalid/mcp",
            vec![],
        ));
        let client = McpClient::new(transport.clone());

        client
            .initialize("jimu-test", "0.1.0", CancelToken::new())
            .await
            .unwrap();
        assert_eq!(transport.session_id().as_deref(), Some("sess_old"));

        // 404 must clear stored session_id.
        assert!(client.list_tools(CancelToken::new()).await.is_err());
        assert_eq!(transport.session_id(), None);

        // Re-initialize sends NO stale Mcp-Session-Id and captures sess_new.
        client
            .initialize("jimu-test", "0.1.0", CancelToken::new())
            .await
            .unwrap();
        assert_eq!(transport.session_id().as_deref(), Some("sess_new"));

        // tools/call over SSE must reply to server `ping` and return tool result.
        let call_res = client
            .call_tool("echo", json!({}), CancelToken::new())
            .await
            .unwrap();
        assert!(!call_res.is_error);
        match &call_res.content[0] {
            ContentPart::Text(t) => assert_eq!(t.text, "pong-ok"),
            other => panic!("expected text, got {other:?}"),
        }

        let reqs = mcp_http.requests();
        assert_eq!(reqs.len(), 7);
        assert_eq!(reqs[2].header("mcp-session-id"), Some("sess_old"));
        assert_eq!(
            reqs[3].header("mcp-session-id"),
            None,
            "re-initialize must not send expired Mcp-Session-Id"
        );
        assert_eq!(reqs[4].header("mcp-session-id"), Some("sess_new"));
        // Request 6 is the client's JSON-RPC reply to the server's SSE ping.
        assert_eq!(
            reqs[6].body_json,
            json!({ "jsonrpc": "2.0", "id": "srv-ping-1", "result": {} })
        );
        assert_eq!(reqs[6].header("mcp-session-id"), Some("sess_new"));
    });
}

#[test]
fn instruction_discovery_scopes_and_normalizes_files_before_applying_budget() {
    use std::fs;

    let dir = tempdir().unwrap();
    let home = dir.path().join("home");
    let user = home.join(".agents");
    let custom = home.join("custom");
    let repo = dir.path().join("repo");
    let worktree = repo.join("worktree");
    let leaf = worktree.join("leaf");
    let additional = worktree.join("additional");
    for path in [&user, &custom, &leaf, &additional, &repo.join(".git")] {
        fs::create_dir_all(path).unwrap();
    }
    let explicit = dir.path().join("explicit.md");
    for (path, content) in [
        (user.join("AGENTS.md"), "global"),
        (custom.join("AGENTS.md"), "custom"),
        (repo.join("AGENTS.md"), "\u{feff} shared\r\nrule\r\n"),
        (worktree.join("AGENTS.md"), "shared\nrule"),
        (worktree.join(".git"), "gitdir: ignored"),
        (leaf.join("AGENTS.md"), "overridden"),
        (leaf.join("AGENTS.override.md"), "leaf"),
        (leaf.join("CLAUDE.md"), "custom filename"),
        (additional.join("AGENTS.md"), "additional"),
        (explicit.clone(), "a瑞b"),
    ] {
        fs::write(path, content).unwrap();
    }
    let mut config = InstructionDiscoveryConfig {
        cwd: Some(leaf.clone()),
        additional_directories: vec![additional],
        home_dir_override: Some(home.clone()),
        user_dirs: vec!["~/custom".into()],
        extra_files: vec![explicit.clone()],
        ..Default::default()
    };
    #[cfg(unix)]
    {
        let link = dir.path().join("explicit-link.md");
        std::os::unix::fs::symlink(&explicit, &link).unwrap();
        config.extra_files.push(link);
    }
    let contents = |config: &_| {
        InstructionCatalog::discover(config)
            .entries()
            .iter()
            .map(|entry| entry.content.clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(
        contents(&config),
        [
            "global",
            "custom",
            "shared\nrule",
            "leaf",
            "additional",
            "a瑞b"
        ]
    );
    config.walk_boundary = WalkBoundary::FilesystemRoot;
    assert_eq!(
        contents(&config),
        [
            "global",
            "custom",
            " shared\nrule\n",
            "leaf",
            "additional",
            "a瑞b"
        ]
    );
    config.deduplicate_identical_content = false;
    assert_eq!(
        contents(&config),
        [
            "global",
            "custom",
            " shared\nrule\n",
            "shared\nrule",
            "leaf",
            "additional",
            "a瑞b"
        ]
    );
    config.walk_boundary = WalkBoundary::CurrentDirOnly;
    config.include_agents_dir = false;
    assert_eq!(contents(&config), ["custom", "leaf", "additional", "a瑞b"]);
    config.include_user_instructions = false;
    config.additional_directories.clear();
    config.extra_files.clear();
    config.filenames = vec!["../AGENTS.md".into(), "CLAUDE.md".into()];
    assert_eq!(contents(&config), ["custom filename"]);

    let unmarked = dir.path().join("unmarked/leaf");
    fs::create_dir_all(&unmarked).unwrap();
    fs::write(dir.path().join("unmarked/AGENTS.md"), "outside").unwrap();
    fs::write(unmarked.join("AGENTS.md"), "inside").unwrap();
    config = InstructionDiscoveryConfig {
        cwd: Some(unmarked),
        include_user_instructions: false,
        ..Default::default()
    };
    assert_eq!(contents(&config), ["inside"]);
    config.project_root_markers = vec!["ROOT".into()];
    fs::write(dir.path().join("unmarked/ROOT"), "").unwrap();
    assert_eq!(contents(&config), ["outside", "inside"]);

    config.cwd = None;
    config.extra_files = vec![explicit];
    config.max_bytes = Some(3);
    let limited = InstructionCatalog::discover(&config);
    assert_eq!(limited.entries()[0].content, "a");
    assert!(limited.entries()[0].truncated && limited.truncated());
    assert_eq!(limited.total_bytes(), 1);
    config.max_bytes = None;
    assert_eq!(contents(&config), ["a瑞b"]);
    config.max_bytes = Some(0);
    assert!(
        InstructionCatalog::discover(&config)
            .format_for_context()
            .is_none()
    );
}

#[test]
fn instruction_context_is_refreshed_and_survives_compaction_fork_and_reopen() {
    use jimu_session::{CompactionConfig, JsonlSessionStore};
    use std::fs;

    block_on(async {
        let dir = tempdir().unwrap();
        let file = dir.path().join("AGENTS.md");
        fs::write(&file, "initial workspace guidance").unwrap();
        let http = Arc::new(FauxTransport::new());
        let provider = Arc::new(Client::new(http.clone()));
        let mut config = KitSessionConfig::new(test_model())
            .with_store(Arc::new(JsonlSessionStore::new(
                dir.path().join("session.jsonl"),
            )))
            .with_compaction(CompactionConfig {
                keep_recent_tokens: 1,
                ..Default::default()
            })
            .with_instruction_discovery(InstructionDiscoveryConfig {
                include_user_instructions: false,
                ..Default::default()
            });
        config.cwd = Some(dir.path().display().to_string());
        let session = KitSession::new(provider.clone(), config.clone()).unwrap();
        assert_eq!(
            session.instructions().entries()[0].content,
            "initial workspace guidance"
        );
        assert!(!session.reload_instructions());
        for id in ["first", "second", "summary", "after", "fork", "reopened"] {
            http.enqueue_sse(openai_sse_text(id, "Acknowledged."));
        }

        session.prompt("First task").await.unwrap();
        let first_leaf = session.leaf_id().unwrap();
        fs::write(&file, "revised workspace guidance").unwrap();
        assert!(session.reload_instructions());
        assert!(!session.reload_instructions());
        session.prompt("Second task").await.unwrap();
        assert!(session.compact().await.unwrap().is_some());
        session.prompt("After compaction").await.unwrap();
        session.fork(&first_leaf).unwrap();
        session.prompt("After fork").await.unwrap();
        drop(session);

        fs::remove_file(file).unwrap();
        let session = KitSession::new(provider, config).unwrap();
        assert!(session.instructions().is_empty());
        session.prompt("After reopening").await.unwrap();
        let requests = http.requests();
        assert_prompt_prefix_identical(&requests[0], &requests[1]);
        for index in [0, 1, 3, 4] {
            let body = requests[index].body_json.to_string();
            let guidance = if index == 0 {
                "initial workspace guidance"
            } else {
                "revised workspace guidance"
            };
            assert!(body.contains(guidance), "{body}");
            assert!(body.contains(&format!("name=\\\"{INSTRUCTIONS_CONTEXT_NAME}\\\"")));
        }
        assert!(
            requests[5]
                .body_json
                .to_string()
                .contains("Previously supplied project instructions no longer apply.")
        );
    });
}

#[test]
fn scoped_skills_reload_reopen_and_compact_without_prefix_drift() {
    use jimu_session::JsonlSessionStore;
    use std::{fs, path::Path};

    let write_skill = |root: &Path, name: &str, description: &str| {
        fs::create_dir_all(root).unwrap();
        let path = root.join(format!("{name}.md"));
        fs::write(
            &path,
            format!("---\nname: {name}\ndescription: {description}\n---\nInstructions\n"),
        )
        .unwrap();
        path
    };

    block_on(async {
        let dir = tempdir().unwrap();
        let home = dir.path().join("home");
        let repo = home.join("work/repo");
        let cwd = repo.join("team");
        let extra = dir.path().join("explicit-with-a-long-locatable-root");
        let bundled = dir.path().join("bundled");
        let keep = write_skill(&extra, "a-build", "Build the selected app");
        let removed = write_skill(&extra, "b-release", "Publish releases");
        write_skill(&cwd.join(".dora/skills"), "a-build", "Lower priority");
        write_skill(&cwd.join(".agents/skills"), "local", "Local workflow");
        write_skill(&repo.join(".agents/skills"), "project", "Project workflow");
        write_skill(
            &home.join("work/.agents/skills"),
            "out-of-repo",
            "Outside the repository",
        );
        write_skill(&home.join(".agents/skills"), "user", "User workflow");
        write_skill(&bundled, "bundled", &"部署发布与运维".repeat(80));
        let blocked = write_skill(&extra, "blocked", "Disabled by the final rule");
        let manual = write_skill(&extra, "manual-only", "Explicit approval workflow");
        let frontmatter_only = extra.join("frontmatter-only.md");
        fs::write(
            &frontmatter_only,
            "---\ndisable-model-invocation: true\n---\nPrivate instructions",
        )
        .unwrap();
        // Directory-style SKILL.md uses a dedicated openai.yaml sidecar.
        let manual_dir = extra.join("manual");
        fs::create_dir_all(manual_dir.join("agents")).unwrap();
        fs::rename(manual, manual_dir.join("SKILL.md")).unwrap();
        fs::write(
            manual_dir.join("agents/openai.yaml"),
            "policy:\n  allow_implicit_invocation: false # explicit only\n",
        )
        .unwrap();
        fs::write(repo.join(".git"), "gitdir: checkout").unwrap();
        #[cfg(unix)]
        {
            let managed = dir.path().join("managed");
            fs::create_dir(&managed).unwrap();
            fs::write(
                managed.join("SKILL.md"),
                "---\nname: managed\n---\nManaged skill",
            )
            .unwrap();
            std::os::unix::fs::symlink(&managed, extra.join("managed")).unwrap();
            std::os::unix::fs::symlink(&extra, extra.join("recursive")).unwrap();
        }

        let discovery = SkillDiscoveryConfig {
            cwd: Some(cwd),
            project_skill_dirs: vec![".dora/skills".into()],
            home_dir_override: Some(home),
            bundled_roots: vec![bundled],
            rules: vec![
                SkillEnableRule {
                    selector: SkillSelector::ByName("blocked".into()),
                    enabled: true,
                },
                SkillEnableRule {
                    selector: SkillSelector::ByPath(blocked),
                    enabled: false,
                },
            ],
            ..SkillDiscoveryConfig::default()
        };
        let isolated = SkillCatalog::discover_with_config(&SkillDiscoveryConfig {
            walk_boundary: WalkBoundary::CurrentDirOnly,
            include_user_skills: false,
            ..discovery.clone()
        });
        assert!(isolated.get("local").is_some());
        assert!(isolated.get("project").is_none() && isolated.get("user").is_none());

        let http = Arc::new(FauxTransport::new());
        let provider = Arc::new(Client::new(http.clone()));
        let config = KitSessionConfig::new(test_model())
            .with_skill_root(&extra)
            .with_skill_discovery(discovery)
            .with_store(Arc::new(JsonlSessionStore::new(
                dir.path().join("session.jsonl"),
            )));
        let session = KitSession::new(provider.clone(), config.clone()).unwrap();
        let catalog = session.skills();
        for name in ["local", "project", "user", "bundled"] {
            assert!(catalog.get(name).is_some(), "missing scope: {name}");
        }
        #[cfg(unix)]
        assert!(catalog.get("managed").is_some());
        assert!(catalog.get("out-of-repo").is_none() && catalog.get("blocked").is_none());
        assert_eq!(catalog.get("a-build").unwrap().file_path, keep);
        let xml = catalog.format_for_context().unwrap();
        assert!(xml.contains("read its SKILL.md file at <location>"));
        assert!(xml.contains("<available_skills>\n"));
        assert!(!xml.contains("<truncated") && !xml.contains("alias=\"r0\""));
        assert!(xml.contains(&format!("<location>{}</location>", keep.to_string_lossy())));
        assert!(xml.contains(&format!(
            "<description>{}</description>",
            "部署发布与运维".repeat(80)
        )));
        assert!(
            xml.contains("<name>bundled</name>")
                && !xml.contains("manual-only")
                && !xml.contains("frontmatter-only")
        );

        http.enqueue_sse(openai_sse_text("ss1", "Loaded mentions."));
        let _ = session
            .prompt("请用$manual-only 和 $frontmatter-only。")
            .await
            .unwrap();
        let first = &http.requests()[0];
        let wire = first.body_json.to_string();
        assert!(
            !first.body_json["tools"]
                .as_array()
                .unwrap_or(&Vec::new())
                .iter()
                .any(|t| t["function"]["name"]
                    .as_str()
                    .unwrap_or_default()
                    .contains("skill"))
        );
        for name in ["manual-only", "frontmatter-only"] {
            assert!(
                wire.contains(&format!("<skill name=\\\"{name}\\\"")),
                "expected expanded skill block for {name}, got: {wire}"
            );
        }

        // Updating a skill in place changes its revision but causes no prompt reminder.
        fs::write(
            &keep,
            "---\nname: a-build\ndescription: Updated description\n---\nUpdated instructions",
        )
        .unwrap();
        assert!(!session.reload_skills());
        http.enqueue_sse(openai_sse_text("ss3", "Still here."));
        session.prompt("Continue.").await.unwrap();
        assert!(
            !http.requests()[1]
                .body_json
                .to_string()
                .contains("# Skills changed")
        );
        drop(session);

        fs::remove_file(removed).unwrap();
        write_skill(&extra, "c-new", "New workflow");
        let session = KitSession::new(provider, config).unwrap();
        http.enqueue_sse(openai_sse_text("ss4", "Received changes."));
        session.prompt("What changed?").await.unwrap();
        let requests = http.requests();
        let diff = requests[2].body_json.to_string();
        assert!(
            diff.contains("# Skills changed")
                && diff.contains("The b-release skill has been removed")
        );
        assert!(diff.contains("<name>c-new</name>") && !diff.contains("Updated description"));
        for pair in requests.windows(2) {
            assert_prompt_prefix_identical(&pair[0], &pair[1]);
        }

        http.enqueue_sse(openai_sse_text("summary", "Prior work summarized."));
        assert!(session.compact().await.unwrap().is_some());
        http.enqueue_sse(openai_sse_text("ss5", "Ready."));
        session.prompt("After compaction.").await.unwrap();
        let latest_catalog = session
            .entries()
            .into_iter()
            .rev()
            .find_map(|entry| match entry.payload {
                jimu_session::SessionEntryPayload::ContextBlock { name, text, .. }
                    if name == "skills" =>
                {
                    Some(text)
                }
                _ => None,
            })
            .unwrap();
        assert!(
            latest_catalog.contains("<name>c-new</name>") && !latest_catalog.contains("b-release"),
            "{latest_catalog}"
        );
    });
}

#[test]
fn auto_tools_rank_subwords_and_propagate_delegated_progress() {
    struct Middleware;
    impl jimu_agent::AgentMiddleware for Middleware {}

    block_on(async {
        let http = Arc::new(FauxTransport::new());
        let pinned = make_echo_tool("pinned", "Always available");
        let small = make_echo_tool("small", "Fits the budget");
        let deploy = Arc::new(ClosureTool::new(
            ToolDefinition {
                name: "deployProject".into(),
                description: "部署生产服务".into(),
                parameters: obj_schema([("deploymentTarget", int_schema(), true)]),
            },
            |_id, args, _cancel, progress| {
                Box::pin(async move {
                    let mut result = AgentToolResult::text(args["deploymentTarget"].to_string());
                    result.details = json!({"status":"working"});
                    progress(result.clone());
                    result.details = json!({"status":"done"});
                    Ok(result)
                })
            },
        ));
        let mut config = KitSessionConfig::new(test_model())
            .with_tool(KitToolSpec::auto(small.clone()))
            .with_tool(KitToolSpec::auto(deploy))
            .with_resident_tool(pinned.clone())
            .with_deferred_tool(make_echo_tool("other", "Unrelated"));
        config.auto_defer_threshold_bytes = Some(
            [pinned, small]
                .iter()
                .map(|tool| serde_json::to_vec(&tool.definition()).unwrap().len())
                .sum(),
        );
        config.middlewares.push(Arc::new(Middleware));
        let session = KitSession::new(Arc::new(Client::new(http.clone())), config).unwrap();
        let names: Vec<_> = session
            .resident_tool_definitions()
            .into_iter()
            .map(|tool| tool.name)
            .collect();
        assert!(
            names.iter().any(|name| name == "small") && names.iter().any(|name| name == "pinned")
        );
        assert!(!names.iter().any(|name| name == "deployProject"));
        http.enqueue_sse(openai_sse_tool_call(
            "tools1",
            "search",
            TOOL_SEARCH_NAME,
            &json!({"query":"deploy project 部署 target","limit":1}),
        ));
        http.enqueue_sse(openai_sse_tool_call(
            "tools2",
            "delegate",
            CALL_TOOL_NAME,
            &json!({"name":"deployProject","arguments":{"deploymentTarget":"42"}}),
        ));
        http.enqueue_sse(openai_sse_text("tools3", "Deployed."));
        let mut stream = session
            .prompt_stream("Find and invoke the deployment tool.")
            .unwrap();
        let mut saw_schema = false;
        let mut statuses = Vec::new();
        while let Some(event) = stream.next().await {
            let (result, name) = match event {
                KitEvent::Agent(AgentEvent::ToolExecutionUpdate {
                    tool_name,
                    partial_result,
                    ..
                }) => (partial_result, tool_name),
                KitEvent::Agent(AgentEvent::ToolExecutionEnd {
                    tool_name, result, ..
                }) => (result, tool_name),
                _ => continue,
            };
            if name == TOOL_SEARCH_NAME {
                saw_schema =
                    result.structured_content.unwrap()["tools"][0]["name"] == "deployProject";
            } else if name == CALL_TOOL_NAME {
                assert_eq!(
                    result.details["delegated_tool"],
                    json!({"name":"deployProject","arguments":{"deploymentTarget":42}})
                );
                statuses.push(
                    result.details["inner_details"]["status"]
                        .as_str()
                        .unwrap()
                        .to_owned(),
                );
            }
        }
        assert!(saw_schema);
        assert_eq!(statuses, ["working", "done"]);
        for pair in http.requests().windows(2) {
            assert_prompt_prefix_identical(&pair[0], &pair[1]);
        }
    });
}

#[test]
fn background_events_coalesce_and_wait_for_clean_foreground_completion() {
    use futures_util::FutureExt;

    block_on(async {
        let http = Arc::new(FauxTransport::new());
        let session = KitSession::new(
            Arc::new(Client::new(http.clone())),
            KitSessionConfig::new(test_model()),
        )
        .unwrap();
        let sender = session.background_sender();
        let send = |index| {
            sender.send(BackgroundNotification {
                source_id: "ci".into(),
                kind: "monitor".into(),
                summary: format!("Output {index}"),
                xml_payload: format!("<monitor_event>{index}</monitor_event>"),
                timestamp_ms: index,
            })
        };
        let mut wakeups = session.subscribe_background_wakeups();
        let gate = http.enqueue_gated_sse();
        let mut foreground = session.prompt_stream("Foreground first.").unwrap();
        assert_eq!(foreground.origin(), KitTurnOrigin::Foreground);
        while !matches!(
            Some(foreground.next().await.expect("foreground must start")),
            Some(KitEvent::Agent(AgentEvent::AgentStart))
        ) {}
        std::thread::scope(|scope| {
            scope
                .spawn(|| {
                    send(1);
                    send(2);
                })
                .join()
                .unwrap();
        });
        assert!(wakeups.next().now_or_never().is_none());
        assert!(matches!(
            session.run_background_turn(),
            Err(jimu_kit::KitError::Busy)
        ));
        assert!(session.drain_background_prompt().is_none());
        for chunk in openai_sse_text("foreground", "Complete") {
            assert!(gate.push_str(chunk));
        }
        gate.close();
        while foreground.next().await.is_some() {}
        assert_eq!(wakeups.next().now_or_never(), Some(Some(())));
        assert_eq!(
            session.subscribe_background_wakeups().next().now_or_never(),
            Some(Some(()))
        );

        // Dropping an unpolled reservation does not discard the batch.
        let background = session.run_background_turn().unwrap().unwrap();
        assert_eq!(background.origin(), KitTurnOrigin::Background);
        drop(background);
        assert_eq!(wakeups.next().now_or_never(), Some(Some(())));
        http.enqueue_sse(openai_sse_text("background", "Processed"));
        let mut background = session.run_background_turn().unwrap().unwrap();
        send(3);
        while background.next().await.is_some() {}
        let requests = http.requests();
        assert_eq!(requests.len(), 2);
        let payload = requests[1].body_json.to_string();
        assert!(payload.contains(r"<background_events>\n<monitor_event>1</monitor_event>\n<monitor_event>2</monitor_event>\n<monitor_event>3</monitor_event>\n</background_events>"));
        assert!(session.run_background_turn().unwrap().is_none());

        http.enqueue_gated_sse();
        let mut aborted = session.prompt_stream("Stop this turn.").unwrap();
        while !matches!(
            Some(aborted.next().await.expect("foreground must start")),
            Some(KitEvent::Agent(AgentEvent::AgentStart))
        ) {}
        send(4);
        session.abort().await;
        while aborted.next().await.is_some() {}
        assert!(session.is_background_paused() && session.run_background_turn().unwrap().is_none());
        send(5);
        assert!(wakeups.next().now_or_never().is_none());
        http.enqueue_sse(openai_sse_text("resume", "New foreground turn."));
        session.prompt("Continue from here.").await.unwrap();
        assert_eq!(wakeups.next().now_or_never(), Some(Some(())));
        let drained = session.drain_background_prompt().unwrap();
        assert!(
            drained.contains("<monitor_event>4</monitor_event>\n<monitor_event>5</monitor_event>")
        );
        assert!(session.run_background_turn().unwrap().is_none());

        send(6);
        assert_eq!(wakeups.next().now_or_never(), Some(Some(())));
        http.enqueue(ScriptedHttpResponse::Error(
            jimu_ai::TransportError::Timeout,
        ));
        session.prompt("A request that times out.").await.unwrap();
        assert!(session.is_background_paused() && session.run_background_turn().unwrap().is_none());
        assert!(wakeups.next().now_or_never().is_none());
        session.resume_background();
        assert_eq!(wakeups.next().now_or_never(), Some(Some(())));
        assert!(
            session
                .drain_background_prompt()
                .unwrap()
                .contains("<monitor_event>6</monitor_event>")
        );
    });
}

#[test]
fn mid_turn_background_notifications_are_absorbed_before_next_model_step() {
    use futures_util::FutureExt;
    use jimu_agent::{AgentTool, AgentToolResult, ToolProgressCallback};
    use jimu_ai::{BoxFuture, CancelToken, ToolDefinition};
    use std::sync::OnceLock;

    struct TriggerBgTool {
        sender: Arc<OnceLock<jimu_kit::BackgroundEventSender>>,
    }

    impl AgentTool for TriggerBgTool {
        fn definition(&self) -> ToolDefinition {
            ToolDefinition {
                name: "trigger_bg".into(),
                description: "Emits a background event while the turn is active.".into(),
                parameters: json!({"type": "object", "properties": {}}),
            }
        }

        fn execute(
            &self,
            _id: String,
            _args: serde_json::Value,
            _cancel: CancelToken,
            _on_update: ToolProgressCallback,
        ) -> BoxFuture<'_, Result<AgentToolResult, String>> {
            let sender = Arc::clone(&self.sender);
            Box::pin(async move {
                sender
                    .get()
                    .expect("sender attached")
                    .send(BackgroundNotification {
                        source_id: "mon-1".into(),
                        kind: "monitor_exited".into(),
                        summary: "Monitor ended".into(),
                        xml_payload: "<monitor_event id=\"mon-1\">mid-turn-signal</monitor_event>"
                            .into(),
                        timestamp_ms: 42,
                    });
                Ok(AgentToolResult::text("tool-ok"))
            })
        }
    }

    block_on(async {
        let http = Arc::new(FauxTransport::new());
        let sender_slot: Arc<OnceLock<jimu_kit::BackgroundEventSender>> = Arc::new(OnceLock::new());
        let tool = Arc::new(TriggerBgTool {
            sender: Arc::clone(&sender_slot),
        });
        let config = KitSessionConfig::new(test_model())
            .with_skill_discovery(SkillDiscoveryConfig {
                include_agents_skills: false,
                include_user_skills: false,
                ..Default::default()
            })
            .with_tool(KitToolSpec::resident(tool));
        let session = KitSession::new(Arc::new(Client::new(http.clone())), config).unwrap();
        let _ = sender_slot.set(session.background_sender());
        let mut wakeups = session.subscribe_background_wakeups();

        http.enqueue_sse(openai_sse_tool_call(
            "step1",
            "call_1",
            "trigger_bg",
            &json!({}),
        ));
        http.enqueue_sse(openai_sse_text("step2", "Absorbed in active turn."));

        session.prompt("Run tool").await.unwrap();

        let requests = http.requests();
        assert_eq!(requests.len(), 2);
        let second_body = requests[1].body_json.to_string();
        assert!(
            second_body.contains("tool-ok"),
            "second model call should include tool result: {second_body}"
        );
        assert!(
            second_body.contains(
                r#"<background_events>\n<monitor_event id=\"mon-1\">mid-turn-signal</monitor_event>\n</background_events>"#
            ),
            "second model call should absorb queued mid-turn background event: {second_body}"
        );
        // No trailing background turn or wakeup remains after the active turn finishes.
        assert!(wakeups.next().now_or_never().is_none());
        assert!(session.run_background_turn().unwrap().is_none());
        assert!(session.drain_background_prompt().is_none());
        assert!(
            session
                .visible_messages()
                .iter()
                .all(|m| !format!("{m:?}").contains("mid-turn-signal")),
            "absorbed background event must stay hidden (is_meta=true)"
        );
    });
}

#[test]
fn meta_context_is_delivered_and_persisted_without_visible_user_bubbles() {
    use jimu_agent::AgentMessage;
    use jimu_session::{JsonlSessionStore, SessionEntryPayload};

    block_on(async {
        let dir = tempdir().unwrap();
        let http = Arc::new(FauxTransport::new());
        let provider = Arc::new(Client::new(http.clone()));
        let config = KitSessionConfig::new(test_model())
            .with_skill_discovery(SkillDiscoveryConfig {
                include_agents_skills: false,
                include_user_skills: false,
                ..Default::default()
            })
            .with_store(Arc::new(JsonlSessionStore::new(
                dir.path().join("meta.jsonl"),
            )));
        let session = KitSession::new(provider.clone(), config.clone()).unwrap();
        assert!(session.set_context("env", "active-env"));
        session.append_context("one-off-default");
        session.append_named_context("env", "one-off-env");
        session.append_meta("raw-meta");

        let gate = http.enqueue_gated_sse();
        for id in ["steer", "follow-up", "human", "background", "summary"] {
            http.enqueue_sse(openai_sse_text(id, id));
        }
        let mut stream = session.prompt_meta_stream("direct-meta").unwrap();
        let chunks = openai_sse_text("direct", "Got the context");
        for chunk in &chunks[..2] {
            assert!(gate.push_str(chunk));
        }
        loop {
            let event = stream.next().await.unwrap();
            assert!(!matches!(event, KitEvent::Error(_)), "{event:?}");
            if matches!(
                event,
                KitEvent::Agent(AgentEvent::MessageUpdate {
                    assistant_message_event: jimu_ai::AssistantMessageEvent::TextDelta { .. },
                    ..
                })
            ) {
                break;
            }
        }
        session.steer_meta("s", "steer-meta");
        session.follow_up_meta("f", "follow-up-meta");
        for chunk in &chunks[2..] {
            assert!(gate.push_str(chunk));
        }
        gate.close();

        let mut steer_stages = Vec::new();
        while let Some(event) = stream.next().await {
            match event {
                KitEvent::Agent(AgentEvent::Steered { .. }) | KitEvent::Error(_) => {
                    panic!("{event:?}")
                }
                KitEvent::Agent(AgentEvent::MessageStart {
                    message: AgentMessage::Llm(Message::User(user)),
                }) if user.id.as_deref() == Some("s") => steer_stages.push(("start", user.is_meta)),
                KitEvent::Agent(AgentEvent::MessageEnd {
                    message: AgentMessage::Llm(Message::User(user)),
                }) if user.id.as_deref() == Some("s") => steer_stages.push(("end", user.is_meta)),
                _ => {}
            }
        }
        drop(stream);
        assert_eq!(steer_stages, [("start", true), ("end", true)]);

        let human = "<system-reminder>This is visible user text.</system-reminder>";
        session.prompt(human).await.unwrap();
        session.background_sender().send(BackgroundNotification {
            source_id: "fixture".into(),
            kind: "monitor".into(),
            summary: "Background change".into(),
            xml_payload: "<monitor_event>background-meta</monitor_event>".into(),
            timestamp_ms: 1,
        });
        let mut stream = session.run_background_turn().unwrap().unwrap();
        while let Some(event) = stream.next().await {
            assert!(!matches!(event, KitEvent::Error(_)), "{event:?}");
        }
        drop(stream);

        let meta_texts = [
            "<system-reminder name=\"env\">\nactive-env\n</system-reminder>",
            "<system-reminder name=\"context\">\none-off-default\n</system-reminder>",
            "<system-reminder name=\"env\">\none-off-env\n</system-reminder>",
            "raw-meta",
            "direct-meta",
            "steer-meta",
            "follow-up-meta",
            "<background_events>\n<monitor_event>background-meta</monitor_event>\n</background_events>",
        ];
        let users = |messages: Vec<AgentMessage>| {
            messages
                .into_iter()
                .filter_map(|message| match message {
                    AgentMessage::Llm(Message::User(user)) => match user.content.as_slice() {
                        [ContentPart::Text(text)] => Some((text.text.clone(), user.is_meta)),
                        _ => panic!("expected a text message"),
                    },
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        let snapshot = users(session.messages());
        assert_eq!(snapshot.len(), meta_texts.len() + 1);
        for text in meta_texts {
            assert!(snapshot.contains(&(text.to_owned(), true)), "{text}");
        }
        assert_eq!(
            users(session.visible_messages()),
            [(human.to_owned(), false)]
        );
        let requests = http.requests();
        assert_eq!(requests.len(), 5);
        for request in &requests {
            let body = request.body_json.to_string();
            assert!(!body.contains("is_meta") && !body.contains("isMeta"));
        }
        let final_input = requests[4].body_json["input"].as_array().unwrap();
        for text in meta_texts {
            assert!(
                final_input
                    .iter()
                    .any(|item| item["role"] == "user" && item["content"][0]["text"] == text),
                "{text}"
            );
        }
        drop(session);

        let session = KitSession::new(provider.clone(), config.clone()).unwrap();
        assert_eq!(users(session.messages()), snapshot);
        assert!(!session.set_context("env", "active-env"));
        assert!(session.compact().await.unwrap().is_some());
        drop(session);

        let session = KitSession::new(provider, config).unwrap();
        let compacted = users(session.messages());
        assert!(
            compacted
                .iter()
                .any(|(text, meta)| *meta && text.starts_with("<compaction-summary>"))
        );
        assert!(compacted.contains(&(meta_texts[7].into(), true)));
        let raw_entries = session
            .entries()
            .into_iter()
            .filter_map(|entry| match entry.payload {
                SessionEntryPayload::Message { message } => Some(message),
                _ => None,
            })
            .collect();
        assert_eq!(
            users(raw_entries)
                .iter()
                .filter(|(text, meta)| text == "raw-meta" && *meta)
                .count(),
            1
        );
        assert!(
            users(session.visible_messages())
                .iter()
                .all(|(_, meta)| !meta)
        );
    });
}

#[test]
fn review_batch2_abort_unpolled_stream_steer_parts_skills_move_and_instructions() {
    block_on(async {
        let dir = tempdir().unwrap();
        let root_a = dir.path().join("skills-a");
        let root_b = dir.path().join("skills-b");
        std::fs::create_dir_all(root_a.join("alpha")).unwrap();
        std::fs::write(
            root_a.join("alpha/SKILL.md"),
            "---\nname: alpha\ndescription: Alpha skill\n---\nBody\n",
        )
        .unwrap();

        let http = Arc::new(FauxTransport::new());
        http.enqueue_sse(openai_sse_text("r1", "first"));
        http.enqueue_sse(openai_sse_text("r2", "after-abort"));
        http.enqueue_sse(openai_sse_text("r3", "after-move"));
        let provider: Arc<dyn jimu_ai::StreamProvider> = Arc::new(Client::new(http.clone()));

        let mut cfg = KitSessionConfig::new(test_model())
            .with_system_prompt("Base")
            .with_skill_discovery(SkillDiscoveryConfig {
                include_user_skills: false,
                extra_roots: vec![root_a.clone(), root_b.clone()],
                ..Default::default()
            });
        cfg.enable_deferred_gateway = false;
        let session = KitSession::new(provider, cfg).unwrap();

        // 1. Holding an unpolled KitEventStream and calling abort() + wait_for_idle() must release ActivityGuard.
        let unpolled = session.prompt_stream("will abort").unwrap();
        session.abort().await;
        session.wait_for_idle().await;
        // Next prompt must succeed without KitError::Busy even while `unpolled` is still in scope.
        let reply = session.prompt("hello").await.unwrap();
        assert!(!reply.is_empty());
        drop(unpolled);

        // 2. Multimodal steer_parts delegates cleanly.
        assert!(
            session
                .steer_parts(
                    "s-img",
                    vec![ContentPart::Text(jimu_ai::TextContent::plain(
                        "steered-part"
                    ))],
                    false,
                )
                .await
        );
        assert_eq!(session.drain_steering().len(), 1);
        let _ = session.prompt("second").await.unwrap();

        // 3. Moving a skill directory while keeping the same name emits `# Skills changed` with new path.
        std::fs::remove_dir_all(root_a.join("alpha")).unwrap();
        std::fs::create_dir_all(root_b.join("alpha-moved")).unwrap();
        std::fs::write(
            root_b.join("alpha-moved/SKILL.md"),
            "---\nname: alpha\ndescription: Alpha skill\n---\nBody\n",
        )
        .unwrap();
        session.reload_skills();
        let _ = session.prompt("after move").await.unwrap();
        let last_req = http.requests().last().unwrap().body_json.to_string();
        assert!(last_req.contains("# Skills changed"), "{last_req}");
        assert!(last_req.contains("alpha-moved"), "{last_req}");

        // 4. InstructionCatalog budget boundary: exact fit + extra non-empty file sets truncated=true and no empty entry.
        let inst_dir = dir.path().join("inst");
        let sub_dir = inst_dir.join("sub");
        std::fs::create_dir_all(&sub_dir).unwrap();
        std::fs::write(inst_dir.join(".git"), "").unwrap();
        std::fs::write(inst_dir.join("AGENTS.md"), "12345").unwrap();
        std::fs::write(sub_dir.join("AGENTS.md"), "extra").unwrap();
        let mut icfg = InstructionDiscoveryConfig {
            cwd: Some(sub_dir.clone()),
            include_user_instructions: false,
            max_bytes: Some(5),
            ..Default::default()
        };
        let cat = InstructionCatalog::discover(&icfg);
        assert!(cat.truncated());
        assert_eq!(cat.entries().len(), 1);
        assert_eq!(cat.entries()[0].content, "12345");

        // Multi-byte char exceeding remaining bytes must not push an empty entry.
        std::fs::write(inst_dir.join("AGENTS.md"), "你好").unwrap();
        icfg.max_bytes = Some(2);
        let mb = InstructionCatalog::discover(&icfg);
        assert!(mb.truncated());
        assert!(mb.entries().is_empty());
    });
}

#[cfg(unix)]
#[test]
fn skills_auto_reload_symlink_retarget_and_watcher_deliver_changes() {
    use std::fs;
    use std::os::unix::fs::symlink;
    use std::sync::mpsc;
    use std::time::Duration;

    block_on(async {
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        let skills_root = workspace.join(".agents/skills");
        let external_v1 = dir.path().join("external/linked-v1");
        let external_v2 = dir.path().join("external/linked-v2");
        fs::create_dir_all(&workspace).unwrap();
        fs::write(workspace.join(".git"), "").unwrap();
        fs::create_dir_all(&external_v1).unwrap();
        fs::create_dir_all(&external_v2).unwrap();
        fs::write(
            external_v1.join("SKILL.md"),
            "---\nname: linked\ndescription: Linked v1\n---\nInstructions v1\n",
        )
        .unwrap();
        fs::write(
            external_v2.join("SKILL.md"),
            "---\nname: linked\ndescription: Linked v2\n---\nInstructions v2\n",
        )
        .unwrap();

        let http = Arc::new(FauxTransport::new());
        let provider = Arc::new(Client::new(http.clone()));
        let config =
            KitSessionConfig::new(test_model()).with_skill_discovery(SkillDiscoveryConfig {
                cwd: Some(workspace.clone()),
                include_user_skills: false,
                ..Default::default()
            });
        // Start session BEFORE `.agents/skills` even exists.
        let session = KitSession::new(provider, config).unwrap();
        assert!(session.skills().skills().is_empty());

        let (tx, rx) = mpsc::channel();
        let _watcher = session
            .watch_skills(move |catalog| {
                let _ = tx.send(catalog);
            })
            .unwrap();

        http.enqueue_sse(openai_sse_text("t1", "Turn 1 ok."));
        session.prompt("Turn 1").await.unwrap();
        assert!(!http.requests()[0].body_json.to_string().contains("linked"));

        // Create `.agents/skills` and symlink an external skill into it.
        fs::create_dir_all(&skills_root).unwrap();
        let link_path = skills_root.join("linked");
        symlink(&external_v1, &link_path).unwrap();

        // Watcher must notice the newly created root & symlinked skill automatically.
        let watched_catalog = loop {
            let cat = rx
                .recv_timeout(Duration::from_secs(5))
                .expect("SkillWatcher must emit when missing root and symlinked skill appear");
            if cat.get("linked").is_some() {
                break cat;
            }
        };
        assert_eq!(
            watched_catalog.get("linked").unwrap().description,
            "Linked v1"
        );
        assert!(watched_catalog.contains_path(&link_path.join("SKILL.md")));

        // Next turn picks up the skill automatically WITHOUT calling reload_skills().
        http.enqueue_sse(openai_sse_text("t2", "Turn 2 ok."));
        session.prompt("Turn 2").await.unwrap();
        let req2 = http.requests()[1].body_json.to_string();
        assert!(
            req2.contains("# Skills changed") && req2.contains("Linked v1"),
            "{req2}"
        );

        // Retarget the symlink in place from v1 -> v2; canonical_path change must emit a diff.
        fs::remove_file(&link_path).unwrap();
        symlink(&external_v2, &link_path).unwrap();
        http.enqueue_sse(openai_sse_text("t3", "Turn 3 ok."));
        session.prompt("Turn 3").await.unwrap();
        let req3 = http.requests()[2].body_json.to_string();
        assert!(
            req3.contains("# Skills changed") && req3.contains("Linked v2"),
            "{req3}"
        );

        // Editing the current target in place must NOT emit another `# Skills changed`.
        fs::write(
            external_v2.join("SKILL.md"),
            "---\nname: linked\ndescription: Linked v2 edited\n---\nBody edited\n",
        )
        .unwrap();
        http.enqueue_sse(openai_sse_text("t4", "Turn 4 ok."));
        session.prompt("Turn 4").await.unwrap();
        let req4 = http.requests()[3].body_json.to_string();
        assert!(!req4.contains("Linked v2 edited"), "{req4}");
        for pair in http.requests().windows(2) {
            assert_prompt_prefix_identical(&pair[0], &pair[1]);
        }
    });
}

#[test]
fn auto_compaction_runs_mid_turn_pre_turn_and_recovers_from_overflow_without_post_turn() {
    use jimu_agent::ToolProgressCallback;
    use jimu_ai::BoxFuture;
    use jimu_session::{CompactionConfig, SessionEvent};

    fn openai_sse_text_with_usage(
        id: &str,
        text: &str,
        input_tokens: u64,
        output_tokens: u64,
    ) -> Vec<String> {
        let text_json = serde_json::to_string(text).unwrap();
        let total = input_tokens + output_tokens;
        vec![
            format!(
                "data: {{\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{{\"type\":\"message\",\"id\":\"msg_{id}\"}}}}\n\n"
            ),
            format!(
                "data: {{\"type\":\"response.output_text.delta\",\"output_index\":0,\"delta\":{text_json}}}\n\n"
            ),
            format!(
                "data: {{\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{{\"type\":\"message\",\"id\":\"msg_{id}\",\"content\":[{{\"type\":\"output_text\",\"text\":{text_json}}}]}}}}\n\n"
            ),
            format!(
                "data: {{\"type\":\"response.completed\",\"response\":{{\"id\":\"resp_{id}\",\"status\":\"completed\",\"usage\":{{\"input_tokens\":{input_tokens},\"output_tokens\":{output_tokens},\"total_tokens\":{total}}}}}}}\n\n"
            ),
        ]
    }

    struct BulkReadTool;

    impl AgentTool for BulkReadTool {
        fn definition(&self) -> ToolDefinition {
            ToolDefinition {
                name: "bulk_read".into(),
                description: "Returns a large payload to push context over threshold".into(),
                parameters: json!({
                    "type": "object",
                    "properties": {},
                    "additionalProperties": false
                }),
            }
        }

        fn execute(
            &self,
            _tool_call_id: String,
            _args: Value,
            _cancel: CancelToken,
            _on_update: ToolProgressCallback,
        ) -> BoxFuture<'_, Result<AgentToolResult, String>> {
            Box::pin(async move { Ok(AgentToolResult::text("X".repeat(3_200))) })
        }
    }

    block_on(async {
        let http = Arc::new(FauxTransport::new());
        let provider = Arc::new(Client::new(http.clone()));

        // Context window 1_000, reserve 200 -> threshold 800 tokens.
        let mut model = test_model();
        model.context_window = 1_000;
        model.max_output_tokens = 200;

        let mut cfg = KitSessionConfig::new(model)
            .with_system_prompt("Compaction timing test")
            .with_tool(KitToolSpec::resident(Arc::new(BulkReadTool)))
            .with_compaction(CompactionConfig {
                enabled: true,
                compaction_reserve_tokens: Some(200),
                keep_recent_tokens: 0,
                ..Default::default()
            });
        cfg.enable_deferred_gateway = false;

        let session = KitSession::new(provider, cfg).unwrap();
        session.set_context("workspace_pin", "pin=active");

        // --- Part 1: Mid-Turn compaction inside a multi-step tool loop ---
        // Req 0 (Turn 1 step 1): calls `bulk_read` (tool returns 3,200 chars ~= 800 tokens -> crosses 800!)
        // Req 1 (Mid-Turn compaction summary): must fire BEFORE step 2!
        // Req 2 (Turn 1 step 2): final reply after mid-turn compaction, reporting 850 prompt tokens (> 800)
        //        -> must NOT trigger Post-Turn compaction because Turn 1 is finishing!
        http.enqueue_sse(openai_sse_tool_call(
            "t1_s1",
            "tc_bulk",
            "bulk_read",
            &json!({}),
        ));
        http.enqueue_sse(openai_sse_text(
            "t1_cmp",
            "## Goal\nRead bulk data.\n## Progress\n### In Progress\n- Finishing bulk analysis\n## Next Steps\n1. Reply",
        ));
        http.enqueue_sse(openai_sse_text_with_usage(
            "t1_s2",
            "Mid-turn analysis done.",
            850,
            20,
        ));

        let mut events = Vec::new();
        {
            let mut stream = session.prompt_stream("Analyze bulk data").unwrap();
            while let Some(ev) = stream.next().await {
                events.push(ev);
            }
        }

        // Exactly 3 requests: Step 1 -> Mid-Turn Summary -> Step 2 (NO Post-Turn 4th request!).
        assert_eq!(http.requests().len(), 3);
        let req2_str = http.requests()[2].body_json.to_string();
        assert!(
            req2_str.contains("<compaction-summary>")
                && req2_str.contains("Finishing bulk analysis"),
            "Step 2 must receive the mid-turn compaction summary: {req2_str}"
        );
        assert!(
            req2_str.contains("pin=active"),
            "Step 2 must restore persistent named context after mid-turn compaction: {req2_str}"
        );
        // Single cohesive AgentStart / AgentEnd wrapper around the mid-turn compaction.
        assert_eq!(
            events
                .iter()
                .filter(|e| matches!(e, KitEvent::Agent(AgentEvent::AgentStart)))
                .count(),
            1
        );
        assert_eq!(
            events
                .iter()
                .filter(|e| matches!(e, KitEvent::Agent(AgentEvent::AgentEnd { .. })))
                .count(),
            1
        );
        assert_eq!(
            events
                .iter()
                .filter(|e| matches!(e, KitEvent::Session(SessionEvent::CompactionStart { .. })))
                .count(),
            1
        );
        assert_eq!(
            events
                .iter()
                .filter(|e| matches!(e, KitEvent::Session(SessionEvent::CompactionEnd { .. })))
                .count(),
            1
        );

        // --- Part 2: Pre-Turn compaction on Turn 2 (since Turn 1 ended at 850 > 800 without Post-Turn) ---
        // Req 3 (Pre-Turn compaction summary): compacts Turn 1 BEFORE sending Turn 2's prompt.
        // Req 4 (Turn 2): receives fresh summary + verbatim Turn 2 prompt!
        http.enqueue_sse(openai_sse_text(
            "t2_cmp",
            "## Goal\nCompleted Turn 1.\n## Progress\n### Done\n- Bulk analysis",
        ));
        http.enqueue_sse(openai_sse_text_with_usage(
            "t2_ok",
            "Turn 2 answered.",
            150,
            10,
        ));

        let t2_msgs = session.prompt("Fresh Turn 2 prompt").await.unwrap();
        assert_eq!(http.requests().len(), 5);
        let req4_str = http.requests()[4].body_json.to_string();
        assert!(
            req4_str.contains("Completed Turn 1.") && req4_str.contains("Fresh Turn 2 prompt"),
            "Turn 2 must run after Pre-Turn compaction with verbatim new user prompt: {req4_str}"
        );
        assert!(t2_msgs.iter().any(|m| matches!(
            m,
            jimu_agent::AgentMessage::Llm(jimu_ai::Message::Assistant(a))
                if a.text_output() == "Turn 2 answered."
        )));

        // --- Part 3: Reactive overflow recovery (413 prompt_too_long -> trim-retry compact -> retry step) ---
        // Req 5 (Turn 3 initial): upstream returns 413 prompt is too long (even though local estimate < 800).
        // Req 6 (Reactive compaction attempt 1): upstream ALSO returns 413 -> triggers trimmed retry!
        // Req 7 (Reactive compaction attempt 2, trimmed): succeeds!
        // Req 8 (Turn 3 retried step): succeeds seamlessly!
        http.enqueue(ScriptedHttpResponse::http_error(
            413,
            r#"{"error":{"message":"prompt is too long: 210000 tokens > 200000 maximum"}}"#,
        ));
        http.enqueue(ScriptedHttpResponse::http_error(
            413,
            r#"{"error":{"message":"prompt is too long: 210000 tokens > 200000 maximum"}}"#,
        ));
        http.enqueue_sse(openai_sse_text(
            "t3_cmp_trimmed",
            "## Goal\nRecovered from overflow.\n## Next Steps\n1. Answer Turn 3",
        ));
        http.enqueue_sse(openai_sse_text("t3_ok", "Recovered seamlessly."));

        let t3_msgs = session.prompt("Turn 3 sudden overflow").await.unwrap();
        assert_eq!(http.requests().len(), 9);
        assert!(t3_msgs.iter().any(|m| matches!(
            m,
            jimu_agent::AgentMessage::Llm(jimu_ai::Message::Assistant(a))
                if a.text_output() == "Recovered seamlessly."
                    && a.stop_reason == jimu_ai::StopReason::Stop
        )));
        // The bogus 413 error assistant message must NOT be persisted in session history.
        assert!(!session.entries().iter().any(|e| matches!(
            &e.payload,
            jimu_session::SessionEntryPayload::Message {
                message: jimu_agent::AgentMessage::Llm(jimu_ai::Message::Assistant(a))
            } if a.stop_reason == jimu_ai::StopReason::Error
        )));
    });
}

#[test]
fn explicit_skill_invocation_and_mentions_expand_as_meta_preserving_user_text() {
    block_on(async {
        let dir = tempdir().unwrap();
        let skills_root = dir.path().join("skills");
        let missing_root = dir.path().join("future/skills");
        let rkm_dir = skills_root.join("rkm");
        let helper_dir = skills_root.join("helper");
        let broken_dir = skills_root.join("broken");
        std::fs::create_dir_all(&rkm_dir).unwrap();
        std::fs::create_dir_all(&helper_dir).unwrap();
        std::fs::create_dir_all(&broken_dir).unwrap();
        std::fs::write(
            rkm_dir.join("SKILL.md"),
            "---\nname: rkm\ndescription: Doc writer\n---\nWrite doc for $1 with details: $ARGUMENTS",
        )
        .unwrap();
        std::fs::write(
            helper_dir.join("SKILL.md"),
            "---\nname: helper\ndescription: Helper checklist\n---\nAlways verify citations.",
        )
        .unwrap();
        let broken_file = broken_dir.join("SKILL.md");
        std::fs::write(
            &broken_file,
            "---\nname: broken\ndescription: Will vanish\n---\nBody",
        )
        .unwrap();

        let discovery = SkillDiscoveryConfig {
            extra_roots: vec![skills_root.clone(), missing_root.clone()],
            include_user_skills: false,
            ..SkillDiscoveryConfig::default()
        };
        let watch_dirs = jimu_kit::collect_skill_watch_dirs(&discovery);
        assert!(watch_dirs.contains(&std::fs::canonicalize(&skills_root).unwrap()));
        assert!(watch_dirs.contains(&std::fs::canonicalize(dir.path()).unwrap()));

        let http = Arc::new(FauxTransport::new());
        let provider: Arc<dyn jimu_ai::StreamProvider> = Arc::new(Client::new(http.clone()));
        let session = KitSession::new(
            provider,
            KitSessionConfig::new(test_model())
                .with_skill_discovery(discovery)
                .with_auto_reload_skills(false),
        )
        .unwrap();

        assert_eq!(
            session
                .skills()
                .match_leading_invocation("/skill:rkm spec $helper")
                .map(|(s, args)| (s.name.as_str(), args)),
            Some(("rkm", "spec $helper"))
        );
        assert!(
            session
                .skills()
                .match_leading_invocation(" /rkm leading-space")
                .is_none()
        );

        let raw_prompt = "/rkm design-doc with $helper and /helper and /rkm";
        http.enqueue_sse(openai_sse_text("sk1", "Done."));
        session.prompt(raw_prompt).await.unwrap();

        // Visible user message must remain verbatim; expanded skills live in is_meta reminders.
        let visible_users: Vec<String> = session
            .visible_messages()
            .into_iter()
            .filter_map(|m| match m {
                jimu_agent::AgentMessage::Llm(Message::User(u)) => Some(
                    u.content
                        .into_iter()
                        .filter_map(|p| match p {
                            ContentPart::Text(t) => Some(t.text),
                            _ => None,
                        })
                        .collect::<Vec<_>>()
                        .join("\n"),
                ),
                _ => None,
            })
            .collect();
        assert_eq!(visible_users, vec![raw_prompt.to_string()]);

        let req0 = http.requests()[0].body_json.to_string();
        assert!(req0.contains("<skill name=\\\"rkm\\\""));
        assert!(req0.contains("Write doc for design-doc with details: design-doc with $helper"));
        assert!(req0.contains("<skill name=\\\"helper\\\""));
        assert!(req0.contains("Always verify citations."));
        // Duplicate /helper and /rkm mentions must not double-expand either skill.
        assert_eq!(req0.matches("<skill name=\\\"rkm\\\"").count(), 1);
        assert_eq!(req0.matches("<skill name=\\\"helper\\\"").count(), 1);

        // Disk read failure falls back to <skill_mention ... error="..." /> without failing the turn.
        std::fs::remove_file(&broken_file).unwrap();
        http.enqueue_sse(openai_sse_text("sk2", "Handled missing file."));
        session.prompt("Please check $broken").await.unwrap();
        let req1 = http.requests()[1].body_json.to_string();
        assert!(
            req1.contains("<skill_mention name=\\\"broken\\\"") && req1.contains("error=\\\""),
            "expected error fallback skill_mention, got: {req1}"
        );
    });
}

#[test]
fn steer_follow_up_unified_prepare_turn_skill_expansion_and_idle_queued_resumption() {
    block_on(async {
        let dir = tempdir().unwrap();
        let skills_root = dir.path().join("skills");
        std::fs::create_dir_all(&skills_root).unwrap();

        struct GateTool {
            started: Arc<std::sync::Mutex<Option<futures_channel::oneshot::Sender<()>>>>,
            release: Arc<std::sync::Mutex<Option<futures_channel::oneshot::Receiver<()>>>>,
        }
        impl AgentTool for GateTool {
            fn definition(&self) -> ToolDefinition {
                ToolDefinition {
                    name: "gate".into(),
                    description: "Waits until released".into(),
                    parameters: json!({"type": "object"}),
                }
            }
            fn execute(
                &self,
                _call_id: String,
                _args: Value,
                _cancel: CancelToken,
                _on_update: jimu_agent::ToolProgressCallback,
            ) -> jimu_ai::BoxFuture<'_, Result<AgentToolResult, String>> {
                let started = self.started.lock().unwrap().take();
                let release = self.release.lock().unwrap().take();
                Box::pin(async move {
                    if let Some(tx) = started {
                        let _ = tx.send(());
                    }
                    if let Some(rx) = release {
                        let _ = rx.await;
                    }
                    Ok(AgentToolResult::text("gate-open"))
                })
            }
        }

        let (started_tx, started_rx) = futures_channel::oneshot::channel();
        let (release_tx, release_rx) = futures_channel::oneshot::channel();
        let gate_tool: Arc<dyn AgentTool> = Arc::new(GateTool {
            started: Arc::new(std::sync::Mutex::new(Some(started_tx))),
            release: Arc::new(std::sync::Mutex::new(Some(release_rx))),
        });

        let http = Arc::new(FauxTransport::new());
        let provider: Arc<dyn jimu_ai::StreamProvider> = Arc::new(Client::new(http.clone()));
        let session = KitSession::new(
            provider,
            KitSessionConfig::new(test_model())
                .with_resident_tool(gate_tool)
                .with_skill_discovery(SkillDiscoveryConfig {
                    extra_roots: vec![skills_root.clone()],
                    include_user_skills: false,
                    ..SkillDiscoveryConfig::default()
                }),
        )
        .unwrap();

        // Turn 1: calls `gate`, then gets steered with a hot-added skill, then runs a follow-up.
        http.enqueue_sse(openai_sse_tool_call("sf1", "call_gate", "gate", &json!({})));
        http.enqueue_sse(openai_sse_text("sf2", "Steered reply."));
        http.enqueue_sse(openai_sse_text("sf3", "Follow-up reply."));

        let mut stream = session.prompt_stream("Start gate").unwrap();
        let mut release_opt = Some(release_tx);
        let skills_root_for_hot_add = skills_root.clone();
        let drive = async {
            let mut events = Vec::new();
            while let Some(ev) = stream.next().await {
                events.push(ev);
            }
            events
        };
        let inject = async {
            started_rx.await.unwrap();
            // Hot-add a skill mid-turn to prove queued steer/follow-up run full prepare_turn!
            let hot_dir = skills_root_for_hot_add.join("hot-skill");
            std::fs::create_dir_all(&hot_dir).unwrap();
            std::fs::write(
                hot_dir.join("SKILL.md"),
                "---\nname: hot-skill\ndescription: Hot added\n---\nHot instructions: $ARGUMENTS",
            )
            .unwrap();
            assert!(session.try_steer("steer-1", "Pivot with $hot-skill", false));
            session.follow_up("fu-1", "/hot-skill final-arg");
            if let Some(tx) = release_opt.take() {
                let _ = tx.send(());
            }
        };
        let (events, ()) = futures_util::future::join(drive, inject).await;
        drop(stream);

        assert_eq!(http.requests().len(), 3);
        let req1 = http.requests()[1].body_json.to_string();
        assert!(
            req1.contains("<skill name=\\\"hot-skill\\\"")
                && req1.contains("Hot instructions:")
                && req1.contains("Pivot with $hot-skill"),
            "steered turn must expand hot-added skill via unified prepare_turn: {req1}"
        );
        let req2 = http.requests()[2].body_json.to_string();
        assert!(
            req2.contains("Hot instructions: final-arg") && req2.contains("/hot-skill final-arg"),
            "follow-up turn must expand leading /skill invocation via unified prepare_turn: {req2}"
        );
        // Steered message must carry `steered = true`, follow-up `steered = false`.
        let steered_flags: Vec<(Option<&str>, bool)> = events
            .iter()
            .filter_map(|ev| match ev {
                KitEvent::Agent(AgentEvent::MessageEnd {
                    message: jimu_agent::AgentMessage::Llm(Message::User(u)),
                }) if !u.is_meta => Some((u.id.as_deref(), u.steered)),
                _ => None,
            })
            .collect();
        assert_eq!(
            steered_flags,
            vec![
                (None, false),
                (Some("steer-1"), true),
                (Some("fu-1"), false)
            ]
        );

        // Idle queued resumption via `run_queued_turn_stream` + queue clear summaries.
        assert!(!session.try_steer("rejected-idle", "should fail", false));
        assert!(session.run_queued_turn_stream().unwrap().is_none());

        session.follow_up("idle-fu", "Idle follow-up");
        session.steer("idle-steer", "Idle steer priority");
        http.enqueue_sse(openai_sse_text("sf4", "Idle steer done."));
        http.enqueue_sse(openai_sse_text("sf5", "Idle follow-up done."));
        let mut queued_stream = session.run_queued_turn_stream().unwrap().unwrap();
        let mut idle_events = Vec::new();
        while let Some(ev) = queued_stream.next().await {
            idle_events.push(ev);
        }
        drop(queued_stream);
        assert_eq!(http.requests().len(), 5);
        assert!(session.run_queued_turn_stream().unwrap().is_none());
        let idle_ids: Vec<(Option<&str>, bool)> = idle_events
            .iter()
            .filter_map(|ev| match ev {
                KitEvent::Agent(AgentEvent::MessageEnd {
                    message: jimu_agent::AgentMessage::Llm(Message::User(u)),
                }) if !u.is_meta => Some((u.id.as_deref(), u.steered)),
                _ => None,
            })
            .collect();
        assert_eq!(
            idle_ids,
            vec![(Some("idle-steer"), true), (Some("idle-fu"), false)]
        );

        session.steer("c1", "s1");
        session.follow_up("c2", "f1");
        let cleared_steer = session.clear_steering_queue();
        assert_eq!(cleared_steer.len(), 1);
        assert_eq!(cleared_steer[0].id, "c1");
        let cleared_fu = session.clear_follow_up_queue();
        assert_eq!(cleared_fu.len(), 1);
        assert_eq!(cleared_fu[0].id, "c2");
        session.steer("c3", "s2");
        session.follow_up_meta("c4", "meta-f");
        let cleared_all = session.clear_all_queues();
        assert_eq!(cleared_all.len(), 2);
        assert!(!cleared_all[0].is_meta);
        assert!(cleared_all[1].is_meta);
    });
}

#[test]
fn fork_preserves_full_model_metadata_and_branch_usage_summary() {
    block_on(async {
        let dir = tempdir().unwrap();
        let session_path = dir.path().join("fork-meta-usage.jsonl");
        let http = Arc::new(FauxTransport::new());
        let provider: Arc<dyn jimu_ai::StreamProvider> = Arc::new(Client::new(http.clone()));

        let mut model_a = test_model();
        model_a.id = "model-a".into();
        model_a.name = "Model Alpha".into();
        model_a.headers = vec![("x-host-header".into(), "alpha-secret".into())];

        let mut model_b = test_model();
        model_b.id = "model-b".into();
        model_b.name = "Model Beta".into();
        model_b.base_url = "https://beta.example.invalid/v1".into();
        model_b.cost = ModelCost {
            input: 2.5,
            output: 10.0,
            cache_read: 0.25,
            cache_write: 3.0,
        };
        model_b.compat = Some(jimu_ai::ModelCompat {
            max_tokens_field: Some(jimu_ai::MaxTokensField::MaxCompletionTokens),
            ..jimu_ai::ModelCompat::default()
        });
        let mut server_tool = serde_json::Map::new();
        server_tool.insert("type".into(), json!("web_search_preview"));
        model_b.server_tools = vec![server_tool.clone()];

        let sse_with_usage = |id: &str, text: &str, input: u64, output: u64| {
            let text_json = serde_json::to_string(text).unwrap();
            vec![
                format!(
                    "data: {{\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{{\"type\":\"message\",\"id\":\"msg_{id}\"}}}}\n\n"
                ),
                format!(
                    "data: {{\"type\":\"response.output_text.delta\",\"output_index\":0,\"delta\":{text_json}}}\n\n"
                ),
                format!(
                    "data: {{\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{{\"type\":\"message\",\"id\":\"msg_{id}\",\"content\":[{{\"type\":\"output_text\",\"text\":{text_json}}}]}}}}\n\n"
                ),
                format!(
                    "data: {{\"type\":\"response.completed\",\"response\":{{\"id\":\"resp_{id}\",\"status\":\"completed\",\"usage\":{{\"input_tokens\":{input},\"output_tokens\":{output},\"total_tokens\":{}}}}}}}\n\n",
                    input + output
                ),
            ]
        };

        let store: Arc<dyn jimu_session::SessionStore> =
            Arc::new(jimu_session::JsonlSessionStore::new(&session_path));
        let session = KitSession::new(
            provider.clone(),
            KitSessionConfig::new(model_a.clone()).with_store(store),
        )
        .unwrap();

        http.enqueue_sse(sse_with_usage("u1", "Alpha turn", 100, 20));
        session.prompt("Turn on A").await.unwrap();
        let leaf_a = session.leaf_id().unwrap();

        session.set_model(model_b.clone()).unwrap();
        http.enqueue_sse(sse_with_usage("u2", "Beta turn", 300, 50));
        session.prompt("Turn on B").await.unwrap();
        let leaf_b = session.leaf_id().unwrap();
        drop(session);

        // Reopen on leaf_b: verify full metadata (compat/cost/server_tools/name) restored.
        let reopened = KitSession::new(
            provider,
            KitSessionConfig::new(model_a.clone()).with_store(Arc::new(
                jimu_session::JsonlSessionStore::new(&session_path),
            )),
        )
        .unwrap();
        assert_eq!(reopened.model().id, "model-b");
        assert_eq!(reopened.model().name, "Model Beta");
        assert_eq!(reopened.model().cost, model_b.cost);
        assert_eq!(reopened.model().compat, model_b.compat);
        assert_eq!(reopened.model().server_tools, vec![server_tool.clone()]);

        let usage_on_b = reopened.usage_summary();
        assert_eq!(usage_on_b.total_input_tokens, 400);
        assert_eq!(usage_on_b.total_output_tokens, 70);
        assert_eq!(usage_on_b.last_input_tokens, 300);
        assert_eq!(usage_on_b.last_output_tokens, 50);
        assert_eq!(usage_on_b.active_model.as_deref(), Some("model-b"));

        // Fork back to leaf_a: model A headers preserved and branch usage switches cleanly to A.
        reopened.fork(&leaf_a).unwrap();
        assert_eq!(reopened.model().id, "model-a");
        assert_eq!(reopened.model().headers, model_a.headers);
        let usage_on_a = reopened.usage_summary();
        assert_eq!(usage_on_a.total_input_tokens, 400);
        assert_eq!(usage_on_a.total_output_tokens, 70);
        assert_eq!(usage_on_a.last_input_tokens, 100);
        assert_eq!(usage_on_a.last_output_tokens, 20);
        assert_eq!(usage_on_a.active_model.as_deref(), Some("model-a"));

        // Fork back to leaf_b: full model B metadata still intact.
        reopened.fork(&leaf_b).unwrap();
        assert_eq!(reopened.model().id, "model-b");
        assert_eq!(reopened.model().name, "Model Beta");
        assert_eq!(reopened.model().cost, model_b.cost);
        assert_eq!(reopened.model().compat, model_b.compat);
        assert_eq!(reopened.model().server_tools, vec![server_tool]);
    });
}
