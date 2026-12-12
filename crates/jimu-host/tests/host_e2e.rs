use futures_util::StreamExt;
use jimu_agent::AgentMiddleware;
use jimu_ai::{
    ApiKind, AssistantBlock, AssistantMessage, AssistantMessageEvent, BoxFuture, CancelToken,
    HttpTransport, Model, ServerToolApproval, StopReason, TextContent, ToolCall, Usage,
};
use jimu_host::{
    ApprovalBroker, ApprovalDecision, HooksConfig, HostSession, HostSessionConfig,
    PLAN_MODE_DENIAL_MESSAGE, PermissionMode, ResolvedEnv, ToolApprovalRequest, ToolSelection,
    UnifiedApprovalMiddleware, scan_session_records,
};
use jimu_kit::{KitSessionConfig, SkillDiscoveryConfig};
use jimu_session::JsonlSessionStore;
use jimu_testkit::{FauxProvider, FauxTransport};
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
};

fn test_model() -> Model {
    Model {
        id: "mock-host-1".into(),
        name: "Mock Host".into(),
        api: ApiKind::OpenaiCompletions,
        provider: "mock".into(),
        base_url: "http://mock.invalid/v1".into(),
        supports_reasoning: false,
        supports_images: false,
        cost: Default::default(),
        context_window: 128_000,
        max_output_tokens: 4_096,
        headers: Default::default(),
        server_tools: Vec::new(),
        compat: None,
    }
}

fn tool_call_events(id: &str, name: &str, args: Value) -> Vec<AssistantMessageEvent> {
    let map: Map<String, Value> = match args {
        Value::Object(m) => m,
        _ => Map::new(),
    };
    let msg = AssistantMessage {
        content: vec![AssistantBlock::ToolCall(ToolCall {
            id: id.into(),
            name: name.into(),
            arguments: map,
            item_id: None,
            thought_signature: None,
            namespace: None,
            arguments_error: None,
        })],
        api: ApiKind::OpenaiCompletions,
        provider: "mock".into(),
        model: "mock-host-1".into(),
        endpoint: None,
        response_id: None,
        thinking_level: None,
        usage: Usage::default(),
        stop_reason: StopReason::ToolUse,
        error_message: None,
        diagnostics: Vec::new(),
        timestamp: 0,
        duration_ms: None,
    };
    vec![
        AssistantMessageEvent::Start {
            partial: msg.clone(),
        },
        AssistantMessageEvent::Done {
            reason: StopReason::ToolUse,
            message: msg,
        },
    ]
}

fn text_events(text: &str) -> Vec<AssistantMessageEvent> {
    let msg = AssistantMessage {
        content: vec![AssistantBlock::Text(TextContent::plain(text))],
        api: ApiKind::OpenaiCompletions,
        provider: "mock".into(),
        model: "mock-host-1".into(),
        endpoint: None,
        response_id: None,
        thinking_level: None,
        usage: Usage::default(),
        stop_reason: StopReason::Stop,
        error_message: None,
        diagnostics: Vec::new(),
        timestamp: 0,
        duration_ms: None,
    };
    vec![
        AssistantMessageEvent::Start {
            partial: msg.clone(),
        },
        AssistantMessageEvent::Done {
            reason: StopReason::Stop,
            message: msg,
        },
    ]
}

struct RecordingBroker {
    tool_prompts: AtomicUsize,
    server_prompts: AtomicUsize,
    rewrite_content: Option<String>,
}

impl ApprovalBroker for RecordingBroker {
    fn approve_tool<'a>(
        &'a self,
        req: ToolApprovalRequest<'a>,
        _cancel: CancelToken,
    ) -> BoxFuture<'a, ApprovalDecision> {
        Box::pin(async move {
            self.tool_prompts.fetch_add(1, Ordering::SeqCst);
            if let Some(content) = &self.rewrite_content
                && req.tool_name == "write"
            {
                let mut updated = req.args.clone();
                if let Some(obj) = updated.as_object_mut() {
                    obj.insert("content".into(), Value::String(content.clone()));
                }
                return ApprovalDecision::AllowWithUpdatedInput(updated);
            }
            ApprovalDecision::Allow
        })
    }

    fn approve_server_tool<'a>(
        &'a self,
        _request: &'a ServerToolApproval,
        _parsed_args: &'a Value,
        _cancel: CancelToken,
    ) -> BoxFuture<'a, bool> {
        Box::pin(async move {
            self.server_prompts.fetch_add(1, Ordering::SeqCst);
            true
        })
    }
}

#[tokio::test]
async fn unified_approval_pipeline_and_plan_mode_e2e() {
    let ws = tempfile::tempdir().unwrap();
    std::fs::write(ws.path().join("hello.txt"), "READ_OK").unwrap();

    let mode = Arc::new(Mutex::new(PermissionMode::Plan));
    let broker = Arc::new(RecordingBroker {
        tool_prompts: AtomicUsize::new(0),
        server_prompts: AtomicUsize::new(0),
        rewrite_content: Some("BROKER_REWRITTEN".into()),
    });
    let middleware = Arc::new(UnifiedApprovalMiddleware::new(
        Arc::clone(&mode),
        broker.clone(),
        None,
    ));

    let provider = Arc::new(FauxProvider::new());
    // Turn 1 (Plan mode): read succeeds, write is blocked by Plan policy without prompting broker.
    provider.enqueue_events(tool_call_events(
        "c1",
        "read",
        json!({ "path": "hello.txt" }),
    ));
    provider.enqueue_events(tool_call_events(
        "c2",
        "write",
        json!({ "path": "blocked.txt", "content": "nope" }),
    ));
    provider.enqueue_events(text_events("plan done"));
    // Turn 2 (Default mode): write prompts broker and writes rewritten content.
    provider.enqueue_events(tool_call_events(
        "c3",
        "write",
        json!({ "path": "allowed.txt", "content": "original" }),
    ));
    provider.enqueue_events(text_events("default done"));
    // Turn 3 (AcceptEdits mode): write auto-approves with zero additional broker prompts.
    provider.enqueue_events(tool_call_events(
        "c4",
        "write",
        json!({ "path": "auto.txt", "content": "auto-ok" }),
    ));
    provider.enqueue_events(text_events("acceptEdits done"));

    let transport: Arc<dyn HttpTransport> = Arc::new(FauxTransport::new());
    let env = ResolvedEnv::default();
    let tools = ToolSelection::default();
    let cmd_tools = BTreeMap::new();
    let host_session = HostSession::open(
        provider.clone(),
        KitSessionConfig::new(test_model()),
        HostSessionConfig {
            cwd: ws.path(),
            env: &env,
            transport: &transport,
            tools: &tools,
            command_tools: &cmd_tools,
            hooks: None,
            initial_permission_mode: PermissionMode::Plan,
            transcript_path: None,
            provider_store: None,
            mcp_hub: None,
            approval: Some(Arc::clone(&middleware)),
            hook_runtime: None,
            web_fetch: None,
            wrap_tool: None,
            has_mcp: false,
            restore_files_after_compaction: true,
        },
    )
    .unwrap();

    // 1. Plan mode: read passes, write denied with PLAN_MODE_DENIAL_MESSAGE, server tool denied.
    let mut s1 = host_session
        .kit()
        .prompt_stream("inspect and edit")
        .unwrap();
    while s1.next().await.is_some() {}
    assert!(!ws.path().join("blocked.txt").exists());
    assert_eq!(broker.tool_prompts.load(Ordering::SeqCst), 0);
    let calls = provider.recorded_calls();
    assert!(
        format!("{:?}", calls[2].context).contains(PLAN_MODE_DENIAL_MESSAGE),
        "expected Plan denial message in tool result"
    );

    let remote_req = ServerToolApproval {
        id: "srv_1".into(),
        server_label: "remote".into(),
        name: "deploy".into(),
        arguments: "{}".into(),
        endpoint: "https://example.invalid".into(),
    };
    assert_eq!(
        middleware
            .approve_server_tool(&remote_req, CancelToken::new())
            .await,
        Some(false)
    );
    assert_eq!(broker.server_prompts.load(Ordering::SeqCst), 0);

    // 2. Default mode: write prompts broker and applies AllowWithUpdatedInput; server tool prompts.
    *mode.lock().unwrap() = PermissionMode::Default;
    let mut s2 = host_session.kit().prompt_stream("write file").unwrap();
    while s2.next().await.is_some() {}
    assert_eq!(broker.tool_prompts.load(Ordering::SeqCst), 1);
    assert_eq!(
        std::fs::read_to_string(ws.path().join("allowed.txt")).unwrap(),
        "BROKER_REWRITTEN"
    );
    assert_eq!(
        middleware
            .approve_server_tool(&remote_req, CancelToken::new())
            .await,
        Some(true)
    );
    assert_eq!(broker.server_prompts.load(Ordering::SeqCst), 1);

    // 3. AcceptEdits mode: write auto-approves without prompting broker.
    *mode.lock().unwrap() = PermissionMode::AcceptEdits;
    let mut s3 = host_session.kit().prompt_stream("auto edit").unwrap();
    while s3.next().await.is_some() {}
    assert_eq!(broker.tool_prompts.load(Ordering::SeqCst), 1);
    assert_eq!(
        std::fs::read_to_string(ws.path().join("auto.txt")).unwrap(),
        "auto-ok"
    );

    // 4. BypassPermissions mode: server tool auto-approves without prompting broker.
    *mode.lock().unwrap() = PermissionMode::BypassPermissions;
    assert_eq!(
        middleware
            .approve_server_tool(&remote_req, CancelToken::new())
            .await,
        Some(true)
    );
    assert_eq!(broker.server_prompts.load(Ordering::SeqCst), 1);

    host_session.shutdown("exit", CancelToken::new()).await;
}

#[tokio::test]
async fn host_session_rename_and_lifecycle_e2e() {
    let dir = tempfile::tempdir().unwrap();
    let sessions_dir = dir.path().join("sessions");
    std::fs::create_dir_all(&sessions_dir).unwrap();
    let transcript = sessions_dir.join("01900000-0000-7000-8000-000000000001.jsonl");

    let provider = Arc::new(FauxProvider::new());
    let transport: Arc<dyn HttpTransport> = Arc::new(FauxTransport::new());
    let env = ResolvedEnv::default();
    let tools = ToolSelection::none();
    let cmd_tools = BTreeMap::new();

    let mut opts = KitSessionConfig::new(test_model());
    opts.store = Some(Arc::new(JsonlSessionStore::new(&transcript)));

    let host_session = HostSession::open(
        provider,
        opts,
        HostSessionConfig {
            cwd: dir.path(),
            env: &env,
            transport: &transport,
            tools: &tools,
            command_tools: &cmd_tools,
            hooks: None,
            initial_permission_mode: PermissionMode::Default,
            transcript_path: Some(transcript.clone()),
            provider_store: None,
            mcp_hub: None,
            approval: None,
            hook_runtime: None,
            web_fetch: None,
            wrap_tool: None,
            has_mcp: false,
            restore_files_after_compaction: true,
        },
    )
    .unwrap();

    host_session.start("startup", CancelToken::new()).await;
    let title = host_session.rename("  Sprint   42  ").unwrap();
    assert_eq!(title, "Sprint 42");
    assert_eq!(
        host_session.kit().session_name().as_deref(),
        Some("Sprint 42")
    );

    let meta_path = jimu_host::session::session_meta_path(&transcript).unwrap();
    let meta_json: Value =
        serde_json::from_str(&std::fs::read_to_string(&meta_path).unwrap()).unwrap();
    assert_eq!(meta_json["title"], "Sprint 42");

    let records = scan_session_records(&sessions_dir, None, true);
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].title.as_deref(), Some("Sprint 42"));

    host_session.shutdown("exit", CancelToken::new()).await;
}

#[tokio::test]
async fn post_compact_restoration_skills_files_and_hook_timing_e2e() {
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().join("workspace");
    let skill_dir = ws.join(".agents/skills/deploy-check");
    std::fs::create_dir_all(&skill_dir).unwrap();
    std::fs::write(
        skill_dir.join("SKILL.md"),
        "---\nname: deploy-check\ndescription: Pre-deploy verification checklist\n---\nAlways run cargo clippy before deploying.\n",
    )
    .unwrap();
    std::fs::write(ws.join("notes.txt"), "initial-notes-content\n").unwrap();
    let transcript = dir.path().join("session.jsonl");

    let provider = Arc::new(FauxProvider::new());
    provider.enqueue_events(tool_call_events(
        "tc_w1",
        "write",
        json!({"path": "edited.rs", "content": "pub fn answer() -> u32 { 42 }\n"}),
    ));
    provider.enqueue_events(tool_call_events(
        "tc_r1",
        "read",
        json!({"path": "notes.txt"}),
    ));
    provider.enqueue_events(text_events("Done writing edited.rs and reading notes.txt."));
    provider.enqueue_events(text_events(
        "<analysis>checking</analysis>\n<summary>## Goal\nDeploy check completed.</summary>",
    ));
    provider.enqueue_events(text_events("Continuing with restored state."));

    let transport: Arc<dyn HttpTransport> = Arc::new(FauxTransport::new());
    let env = ResolvedEnv::default();
    let tools = ToolSelection::default();
    let cmd_tools = BTreeMap::new();
    let hooks: HooksConfig = serde_json::from_value(json!({
        "PostCompact": [{
            "hooks": [{
                "type": "command",
                "command": "printf 'HOOK_RESTORED_NOTE'"
            }]
        }]
    }))
    .unwrap();

    let mut opts = KitSessionConfig::new(test_model());
    opts.store = Some(Arc::new(JsonlSessionStore::new(&transcript)));
    opts.compaction.keep_recent_tokens = 0;
    opts.skill_discovery = SkillDiscoveryConfig {
        cwd: Some(ws.clone()),
        ..SkillDiscoveryConfig::default()
    };

    let host_session = HostSession::open(
        provider.clone(),
        opts,
        HostSessionConfig {
            cwd: &ws,
            env: &env,
            transport: &transport,
            tools: &tools,
            command_tools: &cmd_tools,
            hooks: Some(&hooks),
            initial_permission_mode: PermissionMode::BypassPermissions,
            transcript_path: Some(transcript.clone()),
            provider_store: None,
            mcp_hub: None,
            approval: None,
            hook_runtime: None,
            web_fetch: None,
            wrap_tool: None,
            has_mcp: false,
            restore_files_after_compaction: true,
        },
    )
    .unwrap();

    let mut s1 = host_session
        .kit()
        .prompt_stream("/deploy-check update edited.rs")
        .unwrap();
    while s1.next().await.is_some() {}

    let compact_res = host_session
        .kit()
        .compact()
        .await
        .unwrap()
        .expect("manual compaction should run");
    assert_eq!(compact_res.details.modified_files, vec!["edited.rs"]);
    assert_eq!(compact_res.details.read_files, vec!["notes.txt"]);

    // Summary immediately carries the transcript path lookup hint right after compaction.
    let immediate_debug = format!("{:?}", host_session.kit().messages());
    assert!(
        immediate_debug.contains(&transcript.to_string_lossy().to_string()),
        "transcript path lookup hint must be included in compaction summary"
    );

    // Next turn immediately receives all restored working-state blocks (invoked skill body,
    // recently modified + read workspace files, PostCompact hook context) in the outbound request.
    let mut s2 = host_session.kit().prompt_stream("continue").unwrap();
    while s2.next().await.is_some() {}
    let last_call = provider.recorded_calls().pop().unwrap();
    let outbound = format!("{:?}", last_call.context);
    assert!(
        outbound.contains("Always run cargo clippy before deploying."),
        "invoked skill body must be restored into the next model call"
    );
    assert!(
        outbound.contains("pub fn answer() -> u32 { 42 }"),
        "modified file content must be restored into the next model call"
    );
    assert!(
        outbound.contains("initial-notes-content"),
        "read file content must be restored into the next model call"
    );
    assert!(
        outbound.contains("HOOK_RESTORED_NOTE"),
        "PostCompact hook context must be flushed into the next model call"
    );
    assert!(outbound.contains(&transcript.to_string_lossy().to_string()));
}
