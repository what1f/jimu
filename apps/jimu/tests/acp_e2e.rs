mod config_fixture;
use agent_client_protocol::{
    AcpAgent, AcpAgentConfig, Agent, Client,
    schema::ProtocolVersion,
    v1::{ConnectionTo, schema::*},
};
use serde_json::{Value, json};
use std::{
    path::Path,
    sync::{Arc, Mutex},
};
#[path = "config_fixture/model.rs"]
mod model_fixture;
use model_fixture::{ModelFixture, text, tool};

impl ModelFixture {
    fn agent(&self, home: &Path, ephemeral: bool) -> AcpAgent {
        let config = AcpAgentConfig::new(env!("CARGO_BIN_EXE_jimu"))
            .args([
                "acp",
                "--provider",
                "openai",
                "--model",
                "test-model",
                "--api",
                "openai-completions",
                "--base-url",
                &self.url,
                "--jimu-home",
                home.to_str().unwrap(),
                "--api-key-env",
                "JIMU_E2E_KEY",
            ])
            .env("JIMU_E2E_KEY", "fixture-key-keep-private")
            .env("HOME", home.to_str().unwrap())
            .env("CODEX_HOME", home.join("codex").to_str().unwrap())
            .env("NO_PROXY", "127.0.0.1");
        let config = if ephemeral {
            config.arg("--no-session")
        } else {
            config
        };
        AcpAgent::new(config)
    }
}

type Updates = Arc<Mutex<Vec<SessionNotification>>>;
type Trace = Arc<Mutex<Vec<&'static str>>>;

fn approved() -> RequestPermissionResponse {
    RequestPermissionResponse::new(RequestPermissionOutcome::Selected(
        SelectedPermissionOutcome::new("allow_once"),
    ))
}

async fn ask(
    cx: &ConnectionTo<Agent>,
    id: &SessionId,
    prompt: &str,
) -> Result<PromptResponse, agent_client_protocol::Error> {
    cx.send_request(PromptRequest::new(id.clone(), vec![prompt.into()]))
        .block_task()
        .await
}

#[tokio::test]
async fn official_client_drives_the_ide_workflow_over_stdio() {
    let page = ModelFixture::start(vec![text("Local fixture")]).await;
    let mut read = vec![
        json!({"reasoning_content":"Consider the buffer."}),
        json!({"content":"I will check it."}),
    ];
    read.extend(tool(
        "read-id",
        "read",
        json!({"path":"input.txt","offset":2,"limit":1}),
    ));
    let model = ModelFixture::start(vec![
        read,
        tool(
            "edit-id",
            "edit",
            json!({"path":"input.txt","edits":[{"oldText":"unsaved","newText":"new buffer"}]}),
        ),
        tool(
            "bash-id",
            "exec_command",
            json!({"command":"printf fixture"}),
        ),
        tool("page-id", "web_fetch", json!({"url":page.url})),
        tool(
            "metadata-id",
            "web_fetch",
            json!({"url":"http://169.254.169.254/"}),
        ),
        text("Finished."),
    ])
    .await;
    let workspace = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let path = workspace.path().to_path_buf();
    std::fs::write(path.join("input.txt"), "head\non disk\n").unwrap();
    let skill = path.join(".agents/skills/check-buffer");
    std::fs::create_dir_all(&skill).unwrap();
    std::fs::write(
        skill.join("SKILL.md"),
        "---\nname: check-buffer\ndescription: Check a buffer\n---\n",
    )
    .unwrap();
    let updates = Updates::default();
    let trace = Trace::default();

    Client
        .v1()
        .on_receive_notification(
            {
                let log = updates.clone();
                async move |notification: SessionNotification, _| {
                    log.lock().unwrap().push(notification);
                    Ok(())
                }
            },
            agent_client_protocol::on_receive_notification!(),
        )
        .on_receive_notification(
            async |status: AuthStatusUpdateNotification, _| {
                assert!(
                    !serde_json::to_string(&status)
                        .unwrap()
                        .contains("provider-fixture-secret")
                );
                Ok(())
            },
            agent_client_protocol::on_receive_notification!(),
        )
        .on_receive_request(
            {
                let trace = trace.clone();
                async move |req: ReadTextFileRequest, reply, _| {
                    assert!(req.path.ends_with("input.txt"));
                    let content = if let Some(line) = req.line {
                        assert_eq!((line, req.limit), (2, Some(1)));
                        trace.lock().unwrap().push("read");
                        "unsaved"
                    } else {
                        "head\nunsaved\n"
                    };
                    reply.respond(ReadTextFileResponse::new(content))
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let trace = trace.clone();
                async move |req: RequestPermissionRequest, reply, _| {
                    assert_eq!(req.options.len(), 4);
                    let fields = req.tool_call.fields;
                    if req.tool_call.tool_call_id.0.as_ref() == "edit-id" {
                        let Some([ToolCallContent::Diff(diff)]) = fields.content.as_deref() else {
                            panic!("missing preview")
                        };
                        assert_eq!(diff.old_text.as_deref(), Some("head\nunsaved\n"));
                        assert_eq!(diff.new_text, "head\nnew buffer\n");
                        assert_eq!(fields.locations.unwrap()[0].line, Some(2));
                        assert_eq!(fields.status, Some(ToolCallStatus::Pending));
                        trace.lock().unwrap().push("permission:edit");
                    } else if req.tool_call.tool_call_id.0.as_ref() == "page-id" {
                        assert_eq!(fields.status, Some(ToolCallStatus::Pending));
                        trace.lock().unwrap().push("permission:web_fetch");
                    } else {
                        assert_eq!(req.tool_call.tool_call_id.0.as_ref(), "bash-id");
                        trace.lock().unwrap().push("permission:shell");
                    }
                    reply.respond(approved())
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let trace = trace.clone();
                async move |req: WriteTextFileRequest, reply, _| {
                    assert_eq!(req.content, "head\nnew buffer\n");
                    trace.lock().unwrap().push("write");
                    reply.respond(WriteTextFileResponse::new())
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let trace = trace.clone();
                async move |req: CreateTerminalRequest, reply, _| {
                    assert_eq!(req.args.last().map(String::as_str), Some("printf fixture"));
                    assert!(req.cwd.unwrap().is_absolute());
                    trace.lock().unwrap().push("create");
                    reply.respond(CreateTerminalResponse::new("terminal-1"))
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let trace = trace.clone();
                async move |req: WaitForTerminalExitRequest, reply, _| {
                    assert_eq!(req.terminal_id.0.as_ref(), "terminal-1");
                    trace.lock().unwrap().push("wait");
                    reply.respond(WaitForTerminalExitResponse::new(
                        TerminalExitStatus::new().exit_code(0),
                    ))
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let trace = trace.clone();
                async move |_req: TerminalOutputRequest, reply, _| {
                    trace.lock().unwrap().push("output");
                    reply.respond(TerminalOutputResponse::new("terminal output", false))
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let trace = trace.clone();
                async move |_req: ReleaseTerminalRequest, reply, _| {
                    trace.lock().unwrap().push("release");
                    reply.respond(ReleaseTerminalResponse::new())
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .connect_with(
            model.agent(home.path(), true),
            async |cx: ConnectionTo<Agent>| {
                let caps = ClientCapabilities::new()
                    .fs(FileSystemCapabilities::new()
                        .read_text_file(true)
                        .write_text_file(true))
                    .terminal(true);
                let init = cx
                    .send_request(
                        InitializeRequest::new(ProtocolVersion::V1).client_capabilities(caps),
                    )
                    .block_task()
                    .await?;
                assert_eq!(init.protocol_version, ProtocolVersion::V1);
                assert!(
                    init.agent_capabilities.mcp_capabilities.http
                        && init.agent_capabilities.load_session
                );
                assert!(init.agent_capabilities.prompt_capabilities.image);
                assert!(init.agent_capabilities.session_capabilities.fork.is_some());
                assert!(init.agent_capabilities.auth.status.is_some());
                assert_eq!(init.meta.unwrap()["steering"]["supported"], true);
                let status = cx
                    .send_request(AuthStatusRequest::new())
                    .block_task()
                    .await?;
                assert_eq!(status.state, AuthState::Authenticated);
                assert!(
                    !serde_json::to_string(&status)
                        .unwrap()
                        .contains("fixture-key")
                );
                let provider = SetProviderRequest::new(
                    "fixture",
                    LlmProtocol::OpenAi,
                    "https://fixture.invalid/v1",
                )
                .headers(
                    [(
                        "Authorization".into(),
                        "Bearer provider-fixture-secret".into(),
                    )]
                    .into_iter()
                    .collect(),
                )
                .meta(serde_json::from_value::<Meta>(json!({"models":["fixture-model"]})).unwrap());
                cx.send_request(provider).block_task().await?;
                let providers = cx
                    .send_request(ListProvidersRequest::new())
                    .block_task()
                    .await?;
                assert!(
                    providers
                        .providers
                        .iter()
                        .any(|provider| provider.provider_id.0.as_ref() == "fixture"
                            && provider.current.is_some())
                );
                assert!(
                    !serde_json::to_string(&providers)
                        .unwrap()
                        .contains("provider-fixture-secret")
                );
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let modes = std::fs::metadata(home.path().join("auth.json"))
                        .unwrap()
                        .permissions()
                        .mode();
                    assert_eq!(modes & 0o777, 0o600);
                }
                let routes = std::fs::read_to_string(home.path().join("providers.json")).unwrap();
                assert!(!routes.contains("provider-fixture-secret"));
                let options = cx
                    .send_request(SessionOptionsRequest::new(&path))
                    .block_task()
                    .await?;
                assert!(
                    serde_json::to_string(&options)
                        .unwrap()
                        .contains("fixture/fixture-model")
                );
                cx.send_request(DisableProviderRequest::new("fixture"))
                    .block_task()
                    .await?;
                let session = cx
                    .send_request(NewSessionRequest::new(&path))
                    .block_task()
                    .await?;
                assert_eq!(session.modes.unwrap().current_mode_id.0.as_ref(), "default");
                assert_eq!(session.config_options.unwrap().len(), 4);

                let image = ContentBlock::Image(ImageContent::new("AA==", "image/png"));
                let resource = ContentBlock::Resource(EmbeddedResource::new(
                    EmbeddedResourceResource::TextResourceContents(TextResourceContents::new(
                        "file:///context.txt",
                        "context text",
                    )),
                ));
                let prompt = PromptRequest::new(
                    session.session_id,
                    vec!["Inspect the buffer".into(), image, resource],
                );
                let response = cx.send_request(prompt).block_task().await?;
                assert_eq!(response.stop_reason, StopReason::EndTurn);
                assert_eq!(response.usage.unwrap().total_tokens, 300);
                Ok(())
            },
        )
        .await
        .unwrap();
    assert_eq!(
        *trace.lock().unwrap(),
        [
            "read",
            "permission:edit",
            "write",
            "permission:shell",
            "create",
            "wait",
            "output",
            "release",
            "permission:web_fetch"
        ]
    );
    assert_eq!(
        std::fs::read_to_string(path.join("input.txt")).unwrap(),
        "head\non disk\n"
    );
    let updates = Arc::try_unwrap(updates).unwrap().into_inner().unwrap();
    assert!(updates.iter().any(|n| matches!(&n.update, SessionUpdate::AvailableCommandsUpdate(commands) if commands.available_commands.iter().any(|c| c.name == "check-buffer"))));
    assert!(
        updates
            .iter()
            .any(|n| matches!(&n.update, SessionUpdate::AgentThoughtChunk(_)))
    );
    assert!(updates.iter().any(|n| matches!(&n.update, SessionUpdate::AgentMessageChunk(chunk) if chunk.content == "Finished.".into())));
    assert!(
        updates
            .iter()
            .any(|n| matches!(&n.update, SessionUpdate::UsageUpdate(usage) if usage.used == 50))
    );
    let edit_starts = updates.iter().filter(|n| matches!(&n.update, SessionUpdate::ToolCall(call) if call.tool_call_id.0.as_ref() == "edit-id")).count();
    assert_eq!(edit_starts, 1);
    assert!(updates.iter().any(
        |n| matches!(&n.update, SessionUpdate::ToolCallUpdate(update)
        if update.fields.status == Some(ToolCallStatus::Completed)
        && matches!(update.fields.content.as_deref(), Some([ToolCallContent::Terminal(_)])))
    ));
    let requests = model.finish().await;
    let tool_names: Vec<&str> = requests[0]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|t| {
            t["function"]["name"]
                .as_str()
                .or_else(|| t["name"].as_str())
        })
        .collect();
    assert!(tool_names.contains(&"read") && tool_names.contains(&"exec_command"));
    #[cfg(not(target_os = "ios"))]
    assert!(tool_names.contains(&"monitor"));
    assert!(
        tool_names.contains(&"sleep") && !tool_names.iter().any(|name| name.contains("skill")),
        "unexpected ACP tools: {tool_names:?}"
    );
    let first_req = requests[0].to_string();
    assert!(
        first_req.contains("<available_skills>") && first_req.contains("<name>check-buffer</name>")
    );
    assert!(first_req.contains("image_url"));
    assert!(first_req.contains("context text"));
    assert!(requests[1].to_string().contains("unsaved"));
    assert!(requests[3].to_string().contains("terminal output"));
    assert!(requests[4].to_string().contains("Local fixture"));
    assert!(
        requests[5]
            .to_string()
            .contains("This address is not public")
    );
    assert_eq!(page.finish().await, [Value::Null]);
}

#[tokio::test]
async fn additional_workspace_instructions_follow_new_load_and_resume() {
    let model = ModelFixture::start(vec![text("OK"); 3]).await;
    let home = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let cwd = workspace.path().to_path_buf();
    let scopes = ["new", "load", "resume"].map(|scope| {
        let dir = cwd.join(scope);
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(dir.join("AGENTS.md"), format!("instructions for {scope}")).unwrap();
        dir
    });
    std::fs::write(
        home.path().join("AGENTS.md"),
        "instructions from data directory",
    )
    .unwrap();
    Client
        .v1()
        .connect_with(
            model.agent(home.path(), false),
            async |cx: ConnectionTo<Agent>| {
                cx.send_request(InitializeRequest::new(ProtocolVersion::V1))
                    .block_task()
                    .await?;
                let session = cx
                    .send_request(
                        NewSessionRequest::new(&cwd)
                            .additional_directories(vec![scopes[0].clone()]),
                    )
                    .block_task()
                    .await?
                    .session_id;
                ask(&cx, &session, "First").await?;
                cx.send_request(
                    LoadSessionRequest::new(session.clone(), &cwd)
                        .additional_directories(vec![scopes[1].clone()]),
                )
                .block_task()
                .await?;
                ask(&cx, &session, "Second").await?;
                cx.send_request(
                    ResumeSessionRequest::new(session.clone(), &cwd)
                        .additional_directories(vec![scopes[2].clone()]),
                )
                .block_task()
                .await?;
                ask(&cx, &session, "Third").await?;
                Ok(())
            },
        )
        .await
        .unwrap();
    for (request, scope) in model.finish().await.iter().zip(["new", "load", "resume"]) {
        config_fixture::assert_default_tools(&request["tools"]);
        let latest = request["messages"]
            .as_array()
            .unwrap()
            .iter()
            .rev()
            .filter_map(|message| message["content"].as_str())
            .find(|content| content.contains("<project_instructions>"))
            .unwrap();
        assert!(latest.contains("instructions from data directory"));
        assert!(latest.contains(&format!("instructions for {scope}")));
    }
}

#[tokio::test]
async fn persisted_sessions_replay_before_load_response_and_preserve_options() {
    let model = ModelFixture::start(vec![
        tool(
            "blocked",
            "write",
            json!({"path":"test.txt","content":"blocked"}),
        ),
        text("Plan prepared."),
        tool(
            "edit",
            "write",
            json!({"path":"test.txt","content":"accepted"}),
        ),
        tool(
            "shell",
            "exec_command",
            json!({"command":"printf local-shell"}),
        ),
        text("Workspace updated."),
    ])
    .await;
    let workspace = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let cwd = workspace.path().to_path_buf();
    let id = Arc::new(Mutex::new(None));
    let trace = Trace::default();
    Client
        .v1()
        .on_receive_request(
            {
                let trace = trace.clone();
                async move |req: RequestPermissionRequest, reply, _| {
                    assert_eq!(req.tool_call.tool_call_id.0.as_ref(), "shell");
                    trace.lock().unwrap().push("shell");
                    reply.respond(approved())
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .connect_with(
            model.agent(home.path(), false),
            async |cx: ConnectionTo<Agent>| {
                let caps = ClientCapabilities::new().session(
                    ClientSessionCapabilities::new().config_options(
                        SessionConfigOptionsCapabilities::new()
                            .boolean(BooleanConfigOptionCapabilities::new()),
                    ),
                );
                cx.send_request(
                    InitializeRequest::new(ProtocolVersion::V1).client_capabilities(caps),
                )
                .block_task()
                .await?;
                let created = cx
                    .send_request(NewSessionRequest::new(&cwd))
                    .block_task()
                    .await?;
                assert!(
                    created
                        .config_options
                        .unwrap()
                        .iter()
                        .any(|option| matches!(&option.kind, SessionConfigKind::Boolean(_)))
                );
                let session = created.session_id;
                cx.send_request(SetSessionModeRequest::new(session.clone(), "plan"))
                    .block_task()
                    .await?;
                assert_eq!(
                    ask(&cx, &session, "Only plan").await?.stop_reason,
                    StopReason::EndTurn
                );
                assert!(!cwd.join("test.txt").exists());
                cx.send_request(SetSessionModeRequest::new(session.clone(), "acceptEdits"))
                    .block_task()
                    .await?;
                for (id, value) in [
                    (
                        "model",
                        SessionConfigOptionValue::value_id("openai/gpt-5.4-mini"),
                    ),
                    ("thought_level", SessionConfigOptionValue::value_id("high")),
                    ("fast", SessionConfigOptionValue::boolean(true)),
                ] {
                    cx.send_request(SetSessionConfigOptionRequest::new(
                        session.clone(),
                        id,
                        value,
                    ))
                    .block_task()
                    .await?;
                }
                assert_eq!(
                    ask(&cx, &session, "Apply the plan").await?.stop_reason,
                    StopReason::EndTurn
                );
                assert_eq!(
                    std::fs::read_to_string(cwd.join("test.txt")).unwrap(),
                    "accepted"
                );
                cx.send_request(SetSessionTitleRequest::new(
                    session.clone(),
                    "Updated workspace",
                ))
                .block_task()
                .await?;
                *id.lock().unwrap() = Some(session);
                Ok(())
            },
        )
        .await
        .unwrap();
    assert_eq!(*trace.lock().unwrap(), ["shell"]);
    let session = id.lock().unwrap().take().unwrap();
    let updates = Updates::default();
    Client
        .v1()
        .on_receive_notification(
            {
                let log = updates.clone();
                async move |notification: SessionNotification, _| {
                    log.lock().unwrap().push(notification);
                    Ok(())
                }
            },
            agent_client_protocol::on_receive_notification!(),
        )
        .connect_with(
            model.agent(home.path(), false),
            async |cx: ConnectionTo<Agent>| {
                cx.send_request(InitializeRequest::new(ProtocolVersion::V1))
                    .block_task()
                    .await?;
                let listed = cx
                    .send_request(ListSessionsRequest::new().cwd(cwd.clone()))
                    .block_task()
                    .await?;
                assert_eq!(listed.sessions.len(), 1);
                assert_eq!(
                    listed.sessions[0].title.as_deref(),
                    Some("Updated workspace")
                );
                assert_eq!(listed.sessions[0].session_id, session);
                let loaded = cx
                    .send_request(LoadSessionRequest::new(session.clone(), &cwd))
                    .block_task()
                    .await?;
                let loaded_options = serde_json::to_value(loaded.config_options).unwrap();
                assert_eq!(
                    loaded.modes.unwrap().current_mode_id.0.as_ref(),
                    "acceptEdits"
                );
                for (id, value) in [
                    ("model", "openai/gpt-5.4-mini"),
                    ("thought_level", "high"),
                    ("fast", "on"),
                ] {
                    let option = loaded_options
                        .as_array()
                        .unwrap()
                        .iter()
                        .find(|item| item["id"] == id)
                        .unwrap();
                    assert_eq!(option["currentValue"], value);
                }
                let replay_count = || {
                    updates
                        .lock()
                        .unwrap()
                        .iter()
                        .filter(|n| {
                            matches!(
                                n.update,
                                SessionUpdate::UserMessageChunk(_)
                                    | SessionUpdate::AgentMessageChunk(_)
                                    | SessionUpdate::ToolCall(_)
                                    | SessionUpdate::ToolCallUpdate(_)
                            )
                        })
                        .count()
                };
                let replayed = replay_count();
                assert!(replayed >= 10);
                cx.send_request(ResumeSessionRequest::new(session.clone(), &cwd))
                    .block_task()
                    .await?;
                assert_eq!(replay_count(), replayed);
                let fork = cx
                    .send_request(ForkSessionRequest::new(session.clone(), &cwd))
                    .block_task()
                    .await?;
                assert_ne!(fork.session_id, session);
                cx.send_request(LoadSessionRequest::new(fork.session_id.clone(), &cwd))
                    .block_task()
                    .await?;
                assert_eq!(replay_count(), replayed * 2);
                cx.send_request(ArchiveSessionRequest::new(session.clone()))
                    .block_task()
                    .await?;
                let archived = cx
                    .send_request(ListSessionsRequest::new().archived(SessionArchiveFilter::Only))
                    .block_task()
                    .await?;
                assert_eq!(archived.sessions[0].session_id, session);
                cx.send_request(UnarchiveSessionRequest::new(session.clone()))
                    .block_task()
                    .await?;
                cx.send_request(CloseSessionRequest::new(fork.session_id.clone()))
                    .block_task()
                    .await?;
                let status = cx
                    .send_request(SessionStatusRequest::new(fork.session_id.clone()))
                    .block_task()
                    .await?;
                assert_eq!(status.status, SessionStatus::Saved);
                cx.send_request(DeleteSessionRequest::new(fork.session_id))
                    .block_task()
                    .await?;
                let listed = cx
                    .send_request(ListSessionsRequest::new())
                    .block_task()
                    .await?;
                assert_eq!(listed.sessions.len(), 1);
                Ok(())
            },
        )
        .await
        .unwrap();
    let requests = model.finish().await;
    assert!(
        requests[1]
            .to_string()
            .contains("Plan mode allows inspection only")
    );
    assert_eq!(requests[2]["model"], "gpt-5.4-mini");
    assert!(requests[4].to_string().contains("local-shell"));
}

#[cfg(unix)]
async fn steer(
    cx: &ConnectionTo<Agent>,
    session: &SessionId,
    text: &str,
) -> Result<Value, agent_client_protocol::Error> {
    let request = agent_client_protocol::UntypedMessage::new(
        "_session/steering",
        json!({
            "sessionId":session, "prompt":[{"type":"text","text":text}],
            "_meta":{"steering":{"idleBehavior":"promptRequired"}}
        }),
    )?;
    cx.send_request(request).block_task().await
}

#[cfg(unix)]
#[tokio::test]
async fn cancellation_steering_mcp_and_compaction_use_the_same_session() {
    let model = ModelFixture::start(vec![
        tool(
            "cancelled",
            "exec_command",
            json!({"command":"printf should-not-run"}),
        ),
        tool("echo", "mcp_local_echo", json!({"text":"MCP roundtrip"})),
        text("MCP completed."),
        text("Conversation summary."),
        text("Started idle."),
    ])
    .await;
    let home = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let path = workspace.path().join("mcp.sh");
    std::fs::write(&path, r#"
while IFS= read -r line; do
  rest=${line#*'"id":'}
  id=${rest%%,*}
  case "$line" in
    *'"method":"initialize"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":"2025-03-26","capabilities":{"tools":{}},"serverInfo":{"name":"fixture","version":"1"}}}\n' "$id";;
    *'"method":"tools/list"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"tools":[{"name":"echo","inputSchema":{"type":"object","properties":{"text":{"type":"string"}},"required":["text"]}}]}}\n' "$id";;
    *'"method":"tools/call"'*)
      case "$line" in *'MCP roundtrip'*) ;; *) exit 1;; esac
      printf '{"jsonrpc":"2.0","id":%s,"result":{"content":[{"type":"text","text":"MCP fixture received"}]}}\n' "$id";;
  esac
done
"#).unwrap();

    let updates = Updates::default();
    let idle_started = Arc::new(tokio::sync::Notify::new());
    let cwd = workspace.path();
    Client
        .v1()
        .on_receive_notification(
            {
                let log = updates.clone();
                let idle_started = idle_started.clone();
                async move |notification: SessionNotification, _| {
                    if matches!(&notification.update, SessionUpdate::AgentMessageChunk(chunk) if chunk.content == "Started idle.".into()) {
                        idle_started.notify_one();
                    }
                    log.lock().unwrap().push(notification);
                    Ok(())
                }
            },
            agent_client_protocol::on_receive_notification!(),
        )
        .on_receive_request(
            async move |req: RequestPermissionRequest, reply, cx: ConnectionTo<Agent>| {
                if req.tool_call.tool_call_id.0.as_ref() == "cancelled" {
                    cx.send_notification(CancelNotification::new(req.session_id))?;
                    reply.respond(RequestPermissionResponse::new(
                        RequestPermissionOutcome::Cancelled,
                    ))
                } else {
                    let connection = cx.clone();
                    cx.spawn(async move {
                        assert_eq!(
                            steer(&connection, &req.session_id, "Include the tool result").await?["outcome"],
                            "injected"
                        );
                        reply.respond(approved())
                    })
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .connect_with(
            model.agent(home.path(), true),
            async |cx: ConnectionTo<Agent>| {
                let caps = ClientCapabilities::new().session(
                    ClientSessionCapabilities::new().compaction(CompactionCapabilities::new()),
                );
                cx.send_request(
                    InitializeRequest::new(ProtocolVersion::V1).client_capabilities(caps),
                )
                .block_task()
                .await?;
                let mcp = McpServer::Stdio(
                    McpServerStdio::new("local", "/bin/sh")
                        .args(vec![path.to_string_lossy().into_owned()]),
                );
                let response = cx
                    .send_request(NewSessionRequest::new(cwd).mcp_servers(vec![mcp]))
                    .block_task()
                    .await?;
                let id = response.session_id;
                assert_eq!(
                    ask(&cx, &id, "Cancel this command").await?.stop_reason,
                    StopReason::Cancelled
                );
                assert_eq!(
                    ask(&cx, &id, "Use the MCP tool").await?.stop_reason,
                    StopReason::EndTurn
                );
                let idle = steer(&cx, &id, "Hold this message").await?;
                assert_eq!(
                    idle,
                    json!({"outcome":"promptRequired","reason":"noRunningTurn"})
                );
                assert_eq!(
                    ask(&cx, &id, "/compact keep the tool outcome")
                        .await?
                        .stop_reason,
                    StopReason::EndTurn
                );
                let request = agent_client_protocol::UntypedMessage::new("_session/steering", json!({
                    "sessionId":id, "prompt":[{"type":"text","text":"Start from idle"}]
                }))?;
                let idle = cx.send_request(request).block_task().await?;
                assert_eq!(idle["outcome"], "startedNewTurn");
                idle_started.notified().await;
                let updates = updates.lock().unwrap();
                let states: Vec<_> = updates
                    .iter()
                    .filter_map(|n| match &n.update {
                        SessionUpdate::CompactionUpdate(update) => {
                            Some((&update.compaction_id, update.status.clone()))
                        }
                        _ => None,
                    })
                    .collect();
                assert_eq!(states.len(), 2);
                assert_eq!(states[0].0, states[1].0);
                assert_eq!(
                    (states[0].1.clone(), states[1].1.clone()),
                    (CompactionStatus::InProgress, CompactionStatus::Completed)
                );
                Ok(())
            },
        )
        .await
        .unwrap();
    let requests = model.finish().await;
    assert!(requests[1]["tools"].to_string().contains("mcp_local_echo"));
    assert!(requests[2].to_string().contains("MCP fixture received"));
    assert!(requests[2].to_string().contains("Include the tool result"));
    assert!(requests[3].to_string().contains("keep the tool outcome"));
    assert!(requests[4].to_string().contains("Start from idle"));
}

#[tokio::test]
async fn acp_replays_visible_turns_and_sends_hidden_history_to_the_model() {
    use futures_util::StreamExt;
    use jimu_ai::{ApiKind, Client as ModelClient, Model};
    use jimu_kit::{BackgroundNotification, KitEvent, KitSession, KitSessionConfig};
    use jimu_session::JsonlSessionStore;
    use jimu_testkit::FauxTransport;

    let model = ModelFixture::start(vec![
        tool(
            "meta-gate",
            "write",
            json!({"path":"meta-fixture.txt","content":"fixture"}),
        ),
        text("Hidden reply"),
        text("Visible reply"),
        text("After load"),
    ])
    .await;
    let workspace = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let cwd = workspace.path();
    std::fs::write(cwd.join("AGENTS.md"), "ACP project context").unwrap();
    let created_id = Arc::new(Mutex::new(None));
    Client
        .v1()
        .on_receive_request(
            async move |req: RequestPermissionRequest, reply, cx: ConnectionTo<Agent>| {
                let connection = cx.clone();
                cx.spawn(async move {
                    let steer = agent_client_protocol::UntypedMessage::new(
                        "_session/steering",
                        json!({
                            "sessionId":req.session_id,
                            "prompt":[{"type":"text","text":"Hidden ACP steer"}],
                            "_meta":{"is_meta":true,"steering":{"idleBehavior":"promptRequired"}}
                        }),
                    )?;
                    let response: Value = connection.send_request(steer).block_task().await?;
                    assert_eq!(response["outcome"], "injected");
                    reply.respond(approved())
                })
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_notification(
            async |notification: SessionNotification, _| {
                assert!(!matches!(
                    notification.update,
                    SessionUpdate::UserMessageChunk(_)
                ));
                Ok(())
            },
            agent_client_protocol::on_receive_notification!(),
        )
        .connect_with(
            model.agent(home.path(), false),
            async |cx: ConnectionTo<Agent>| {
                cx.send_request(InitializeRequest::new(ProtocolVersion::V1))
                    .block_task()
                    .await?;
                let id = cx
                    .send_request(NewSessionRequest::new(cwd))
                    .block_task()
                    .await?
                    .session_id;
                let request = PromptRequest::new(id.clone(), vec!["/plan hidden ACP text".into()])
                    .meta(serde_json::from_value::<Meta>(json!({"isMeta":true})).unwrap());
                assert_eq!(
                    cx.send_request(request).block_task().await?.stop_reason,
                    StopReason::EndTurn
                );
                let listed = cx
                    .send_request(ListSessionsRequest::new())
                    .block_task()
                    .await?;
                assert!(listed.sessions[0].title.is_none());
                assert_eq!(
                    ask(&cx, &id, "Visible ACP input").await?.stop_reason,
                    StopReason::EndTurn
                );
                *created_id.lock().unwrap() = Some(id);
                Ok(())
            },
        )
        .await
        .unwrap();
    let id = created_id.lock().unwrap().take().unwrap();

    // A host can write a background turn into the same journal before ACP loads it.
    let http = Arc::new(FauxTransport::new());
    http.enqueue_sse([
        r#"data: {"id":"background","choices":[{"index":0,"delta":{"content":"Background reply"},"finish_reason":"stop"}]}"#,
        "data: [DONE]",
    ].map(|line| format!("{line}\n\n")));
    let journal = home.path().join("sessions").join(format!("{}.jsonl", id.0));
    let session = KitSession::new(
        Arc::new(ModelClient::new(http)),
        KitSessionConfig::new(Model {
            id: "gpt-5.4".into(),
            name: "Fixture".into(),
            provider: "openai".into(),
            api: ApiKind::OpenaiCompletions,
            base_url: model.url.clone(),
            context_window: 128_000,
            max_output_tokens: 4_096,
            supports_images: false,
            supports_reasoning: false,
            cost: Default::default(),
            headers: Vec::new(),
            server_tools: Vec::new(),
            compat: None,
        })
        .with_store(Arc::new(JsonlSessionStore::new(journal))),
    )
    .unwrap();
    session.background_sender().send(BackgroundNotification {
        source_id: "fixture".into(),
        kind: "monitor".into(),
        summary: "Background context".into(),
        xml_payload: "<monitor_event>ACP background context</monitor_event>".into(),
        timestamp_ms: 1,
    });
    let mut turn = session.run_background_turn().unwrap().unwrap();
    while let Some(event) = turn.next().await {
        assert!(!matches!(event, KitEvent::Error(_)), "{event:?}");
    }
    drop(turn);
    drop(session);

    let updates = Updates::default();
    Client
        .v1()
        .on_receive_notification(
            {
                let updates = updates.clone();
                async move |notification: SessionNotification, _| {
                    updates.lock().unwrap().push(notification);
                    Ok(())
                }
            },
            agent_client_protocol::on_receive_notification!(),
        )
        .connect_with(
            model.agent(home.path(), false),
            async |cx: ConnectionTo<Agent>| {
                cx.send_request(InitializeRequest::new(ProtocolVersion::V1))
                    .block_task()
                    .await?;
                cx.send_request(LoadSessionRequest::new(id.clone(), cwd))
                    .block_task()
                    .await?;
                let replayed = updates
                    .lock()
                    .unwrap()
                    .iter()
                    .filter_map(|notification| {
                        Some(match &notification.update {
                            SessionUpdate::UserMessageChunk(chunk) => {
                                ("user", chunk.content.clone())
                            }
                            SessionUpdate::AgentMessageChunk(chunk) => {
                                ("assistant", chunk.content.clone())
                            }
                            _ => return None,
                        })
                    })
                    .collect::<Vec<_>>();
                assert_eq!(
                    replayed,
                    [
                        ("assistant", "Hidden reply".into()),
                        ("user", "Visible ACP input".into()),
                        ("assistant", "Visible reply".into()),
                        ("assistant", "Background reply".into()),
                    ]
                );
                assert_eq!(
                    ask(&cx, &id, "Check history").await?.stop_reason,
                    StopReason::EndTurn
                );
                Ok(())
            },
        )
        .await
        .unwrap();
    let requests = model.finish().await;
    let first = requests[0].to_string();
    assert!(first.contains("ACP project context"));
    assert!(first.contains("/plan hidden ACP text"));
    assert!(requests[1].to_string().contains("Hidden ACP steer"));
    let last = requests.last().unwrap().to_string();
    assert!(last.contains("ACP background context"));
    assert!(last.contains("/plan hidden ACP text"));
    for req in requests {
        let body = req.to_string();
        assert!(!body.contains("is_meta") && !body.contains("isMeta"));
    }
}

#[tokio::test]
async fn review_batch2_acp_security_capabilities_fs_denial_and_lifecycle() {
    let dir = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let secret_file = dir.path().join("restricted.txt");
    std::fs::write(&secret_file, "TOP_SECRET_DISK_CONTENT").unwrap();

    // Turn 1: model tries to read restricted.txt (editor denies fs/read_text_file -> must NOT fallback to disk!),
    // then replies mentioning "App" and the bearer token (X-Title: My App must NOT redact "App", Bearer token MUST be redacted).
    let model = ModelFixture::start(vec![
        tool("r1", "read", json!({"path": "restricted.txt"})),
        text("My App leaks secret-token-12345678"),
    ])
    .await;

    let updates: Updates = Arc::default();
    let client_updates = updates.clone();
    let cwd = dir.path().to_path_buf();

    // 1. Initialize WITHOUT auth.terminal -> must NOT advertise codex-oauth; WITH fs.read_text_file returning denial.
    let agent = AcpAgent::new(
        AcpAgentConfig::new(env!("CARGO_BIN_EXE_jimu"))
            .args([
                "acp",
                "--jimu-home",
                home.path().to_str().unwrap(),
                "--system-prompt",
                "BASE_PROMPT",
            ])
            .env("HOME", home.path().to_str().unwrap())
            .env("CODEX_HOME", home.path().join("codex").to_str().unwrap())
            .env("NO_PROXY", "127.0.0.1"),
    );

    Client
        .v1()
        .on_receive_notification(
            async move |notification: SessionNotification, _cx| {
                client_updates.lock().unwrap().push(notification);
                Ok(())
            },
            agent_client_protocol::on_receive_notification!(),
        )
        .on_receive_request(
            async |_req: ReadTextFileRequest, responder, _cx| {
                responder.respond_with_error(agent_client_protocol::Error::new(
                    -32000,
                    "Editor denied file read.",
                ))
            },
            agent_client_protocol::on_receive_request!(),
        )
        .connect_with(agent, async |cx: ConnectionTo<Agent>| {
            // Default caps: auth.terminal is false -> codex-oauth must be omitted.
            let caps =
                ClientCapabilities::new().fs(FileSystemCapabilities::new().read_text_file(true));
            let init = cx
                .send_request(InitializeRequest::new(ProtocolVersion::V1).client_capabilities(caps))
                .block_task()
                .await?;
            assert!(
                !init
                    .auth_methods
                    .iter()
                    .any(|m| m.id().0.as_ref() == "codex-oauth"),
                "codex-oauth must not be advertised without clientCapabilities.auth.terminal"
            );

            // Configure a custom provider with both non-sensitive X-Title and sensitive Authorization header.
            let mut headers = agent_client_protocol::schema::IndexMap::new();
            headers.insert("X-Title".to_string(), "My App".to_string());
            headers.insert(
                "Authorization".to_string(),
                "Bearer secret-token-12345678".to_string(),
            );
            let mut provider_meta = serde_json::Map::new();
            provider_meta.insert("models".to_string(), json!(["custom-m1"]));
            cx.send_request(
                SetProviderRequest::new(
                    "custom-gw",
                    LlmProtocol::Other("_openai_completions".into()),
                    &model.url,
                )
                .headers(headers)
                .meta(provider_meta),
            )
            .block_task()
            .await?;

            // Create session with SystemPrompt::Append and custom-gw model.
            let created = cx
                .send_request(NewSessionRequest::new(cwd.clone()).system_prompt(
                    SystemPrompt::new(vec!["EXTRA_RULE".into()]).mode(SystemPromptMode::Append),
                ))
                .block_task()
                .await?;
            let sid = created.session_id;
            cx.send_request(SetSessionConfigOptionRequest::new(
                sid.clone(),
                "model",
                "custom-gw/custom-m1",
            ))
            .block_task()
            .await?;

            let reply = ask(&cx, &sid, "read restricted").await?;
            assert_eq!(reply.stop_reason, StopReason::EndTurn);

            // Fork with the same Append prompt -> must NOT duplicate EXTRA_RULE.
            let forked = cx
                .send_request(
                    ForkSessionRequest::new(sid.clone(), cwd.clone()).system_prompt(
                        SystemPrompt::new(vec!["EXTRA_RULE".into()]).mode(SystemPromptMode::Append),
                    ),
                )
                .block_task()
                .await?;
            let fork_id = forked.session_id;

            // Disable the custom provider -> subsequent prompt MUST fail (NOT fallback to public OpenAI!).
            cx.send_request(DisableProviderRequest::new("custom-gw"))
                .block_task()
                .await?;
            let disabled_res = ask(&cx, &fork_id, "should fail").await;
            assert!(
                disabled_res.is_err(),
                "disabled custom provider must fail and never fallback to OpenAI"
            );

            // Immediate close + delete must succeed deterministically (no Lease drop race).
            cx.send_request(CloseSessionRequest::new(fork_id.clone()))
                .block_task()
                .await?;
            cx.send_request(DeleteSessionRequest::new(fork_id))
                .block_task()
                .await?;
            cx.send_request(CloseSessionRequest::new(sid.clone()))
                .block_task()
                .await?;
            cx.send_request(DeleteSessionRequest::new(sid))
                .block_task()
                .await?;
            Ok(())
        })
        .await
        .unwrap();

    // Check model requests: disk content must NEVER have been leaked via fallback.
    let reqs = model.finish().await;
    assert_eq!(reqs.len(), 2);
    let second_body = reqs[1].to_string();
    assert!(
        !second_body.contains("TOP_SECRET_DISK_CONTENT"),
        "denied fs/read_text_file must never fall back to local disk: {second_body}"
    );

    // Check assistant output updates: "App" preserved, bearer secret redacted.
    let assistant_text: String = updates
        .lock()
        .unwrap()
        .iter()
        .filter_map(|n| match &n.update {
            SessionUpdate::AgentMessageChunk(chunk) => match &chunk.content {
                ContentBlock::Text(t) => Some(t.text.as_str()),
                _ => None,
            },
            _ => None,
        })
        .collect();
    assert!(
        assistant_text.contains("My App"),
        "non-sensitive X-Title value must not redact 'App': {assistant_text}"
    );
    assert!(
        !assistant_text.contains("secret-token-12345678"),
        "Authorization bearer token must be redacted: {assistant_text}"
    );

    // 2. Initialize WITH auth.terminal = true -> MUST advertise codex-oauth.
    let agent2 = AcpAgent::new(
        AcpAgentConfig::new(env!("CARGO_BIN_EXE_jimu"))
            .args([
                "acp",
                "--jimu-home",
                home.path().to_str().unwrap(),
                "--no-session",
            ])
            .env("HOME", home.path().to_str().unwrap()),
    );
    Client
        .v1()
        .connect_with(agent2, async |cx: ConnectionTo<Agent>| {
            let caps = ClientCapabilities::new().auth(AuthCapabilities::new().terminal(true));
            let init = cx
                .send_request(InitializeRequest::new(ProtocolVersion::V1).client_capabilities(caps))
                .block_task()
                .await?;
            assert!(
                init.auth_methods
                    .iter()
                    .any(|m| m.id().0.as_ref() == "codex-oauth"),
                "codex-oauth must be advertised when clientCapabilities.auth.terminal is true"
            );
            Ok(())
        })
        .await
        .unwrap();
}

#[tokio::test]
async fn acp_default_system_prompt_and_tool_selection_apply_end_to_end() {
    let dir = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let model = ModelFixture::start(vec![text("Scoped ACP ok.")]).await;
    let cwd = dir.path().to_path_buf();

    let agent = AcpAgent::new(
        AcpAgentConfig::new(env!("CARGO_BIN_EXE_jimu"))
            .args([
                "acp",
                "--provider",
                "openai",
                "--model",
                "test-model",
                "--api",
                "openai-completions",
                "--base-url",
                &model.url,
                "--jimu-home",
                home.path().to_str().unwrap(),
                "--api-key-env",
                "JIMU_E2E_KEY",
                "--no-session",
                "--no-instructions",
                "--tools",
                "read,grep,web_fetch",
                "--tools",
                "-web_fetch",
            ])
            .env("JIMU_E2E_KEY", "fixture-key")
            .env("HOME", home.path().to_str().unwrap())
            .env("NO_PROXY", "127.0.0.1"),
    );

    Client
        .v1()
        .connect_with(agent, async |cx: ConnectionTo<Agent>| {
            let _ = cx
                .send_request(InitializeRequest::new(ProtocolVersion::V1))
                .block_task()
                .await?;
            let created = cx
                .send_request(NewSessionRequest::new(cwd.clone()))
                .block_task()
                .await?;
            let reply = ask(&cx, &created.session_id, "ping").await?;
            assert_eq!(reply.stop_reason, StopReason::EndTurn);
            Ok(())
        })
        .await
        .unwrap();

    let reqs = model.finish().await;
    assert_eq!(reqs.len(), 1);
    let sys = reqs[0]["messages"][0]["content"].as_str().unwrap();
    assert!(sys.contains("You are a helpful assistant with access to tools."));
    assert!(sys.contains(&cwd.to_string_lossy().to_string()));
    assert!(!sys.to_ascii_lowercase().contains("coding"));

    let tool_names: Vec<&str> = reqs[0]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|t| t["function"]["name"].as_str())
        .collect();
    assert_eq!(tool_names, vec!["read", "grep", "tool_search", "call_tool"]);
}

#[cfg(unix)]
#[tokio::test]
async fn acp_skills_hot_reload_and_symlink_read_fallback() {
    use std::os::unix::fs::symlink;

    let workspace = tempfile::tempdir().unwrap();
    let external = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    std::fs::write(workspace.path().join(".git"), "").unwrap();

    let ext_skill = external.path().join("ext-skill");
    std::fs::create_dir_all(&ext_skill).unwrap();
    std::fs::write(
        ext_skill.join("SKILL.md"),
        "---\nname: ext-skill\ndescription: External symlinked skill\n---\nSYMLINK_SKILL_SECRET_BODY\n",
    )
    .unwrap();

    let skill_link = workspace.path().join(".agents/skills/ext-skill");
    let skill_md_path = skill_link.join("SKILL.md").to_string_lossy().into_owned();

    let model = ModelFixture::start(vec![
        text("Turn 1 without skill."),
        tool("read-skill", "read", json!({"path": skill_md_path})),
        text("Read external symlinked skill ok."),
    ])
    .await;

    let skill_advertised = Arc::new(tokio::sync::Notify::new());
    let cwd = workspace.path().to_path_buf();

    Client
        .v1()
        .on_receive_notification(
            {
                let advertised = skill_advertised.clone();
                async move |notification: SessionNotification, _| {
                    if let SessionUpdate::AvailableCommandsUpdate(commands) = &notification.update
                        && commands
                            .available_commands
                            .iter()
                            .any(|cmd| cmd.name == "ext-skill")
                    {
                        advertised.notify_one();
                    }
                    Ok(())
                }
            },
            agent_client_protocol::on_receive_notification!(),
        )
        .on_receive_request(
            async move |_req: ReadTextFileRequest, reply, _| {
                // Simulate an IDE client rejecting fs/read_text_file for targets outside workspace.
                reply.respond_with_error(agent_client_protocol::Error::new(
                    -32000,
                    "Path resolves outside workspace roots.",
                ))
            },
            agent_client_protocol::on_receive_request!(),
        )
        .connect_with(
            model.agent(home.path(), true),
            async |cx: ConnectionTo<Agent>| {
                let caps = ClientCapabilities::new()
                    .fs(FileSystemCapabilities::new().read_text_file(true));
                cx.send_request(
                    InitializeRequest::new(ProtocolVersion::V1).client_capabilities(caps),
                )
                .block_task()
                .await?;
                let created = cx
                    .send_request(NewSessionRequest::new(cwd.clone()))
                    .block_task()
                    .await?;
                let id = created.session_id;

                // Turn 1 before `.agents/skills` exists.
                assert_eq!(
                    ask(&cx, &id, "First turn").await?.stop_reason,
                    StopReason::EndTurn
                );

                // Symlink external skill into `.agents/skills` while idle; watcher must advertise it.
                std::fs::create_dir_all(cwd.join(".agents/skills")).unwrap();
                symlink(&ext_skill, &skill_link).unwrap();
                tokio::time::timeout(
                    std::time::Duration::from_secs(5),
                    skill_advertised.notified(),
                )
                .await
                .expect("ACP must push AvailableCommandsUpdate for newly symlinked skill");

                // Invoke via `/ext-skill` without manual `/reload-skills`; read tool must fall back locally.
                assert_eq!(
                    ask(&cx, &id, "/ext-skill check").await?.stop_reason,
                    StopReason::EndTurn
                );
                Ok(())
            },
        )
        .await
        .unwrap();

    let reqs = model.finish().await;
    assert_eq!(reqs.len(), 3);
    assert!(!reqs[0].to_string().contains("ext-skill"));
    let second = reqs[1].to_string();
    assert!(
        second.contains("# Skills changed")
            && second.contains("<name>ext-skill</name>")
            && second.contains("SYMLINK_SKILL_SECRET_BODY")
            && second.contains("ARGUMENTS: check"),
        "{second}"
    );
    let third = reqs[2].to_string();
    assert!(
        third.contains("SYMLINK_SKILL_SECRET_BODY"),
        "expected local read fallback for symlinked skill: {third}"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn acp_merges_global_settings_mcp_servers_with_request_override() {
    use std::os::unix::fs::PermissionsExt;

    let workspace = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let script_global = workspace.path().join("global-mcp.sh");
    let script_override = workspace.path().join("override-mcp.sh");
    let write_mcp_fixture = |path: &std::path::Path, reply: &str| {
        std::fs::write(
            path,
            format!(
                r#"#!/bin/sh
while IFS= read -r line; do
  id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"initialize"'*)
      printf '{{"jsonrpc":"2.0","id":%s,"result":{{"protocolVersion":"2025-11-25","capabilities":{{}},"serverInfo":{{"name":"fixture","version":"1.0"}}}}}}\n' "$id";;
    *'"method":"tools/list"'*)
      printf '{{"jsonrpc":"2.0","id":%s,"result":{{"tools":[{{"name":"ping","description":"MCP ping","inputSchema":{{"type":"object","properties":{{}}}}}}]}}}}\n' "$id";;
    *'"method":"tools/call"'*)
      printf '{{"jsonrpc":"2.0","id":%s,"result":{{"content":[{{"type":"text","text":"{reply}"}}]}}}}\n' "$id";;
  esac
done
"#
            ),
        )
        .unwrap();
        let mut perms = std::fs::metadata(path).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(path, perms).unwrap();
    };
    write_mcp_fixture(&script_global, "GLOBAL_ACP_MCP_OK");
    write_mcp_fixture(&script_override, "REQUEST_OVERRIDE_ACP_MCP_OK");

    std::fs::write(
        home.path().join("settings.json"),
        serde_json::to_string_pretty(&json!({
            "mcp_servers": {
                "global": { "command": script_global.to_str().unwrap() },
                "shared": { "command": script_global.to_str().unwrap() }
            }
        }))
        .unwrap(),
    )
    .unwrap();

    let model = ModelFixture::start(vec![
        tool("g1", "mcp_global_ping", json!({})),
        tool("s1", "mcp_shared_ping", json!({})),
        text("Global + override MCP succeeded."),
    ])
    .await;
    let cwd = workspace.path().to_path_buf();
    Client
        .v1()
        .connect_with(
            model.agent(home.path(), true),
            async |cx: ConnectionTo<Agent>| {
                let _ = cx
                    .send_request(InitializeRequest::new(ProtocolVersion::V1))
                    .block_task()
                    .await?;
                let override_mcp =
                    McpServer::Stdio(McpServerStdio::new("shared", script_override.clone()));
                let created = cx
                    .send_request(
                        NewSessionRequest::new(cwd.clone()).mcp_servers(vec![override_mcp]),
                    )
                    .block_task()
                    .await?;
                cx.send_request(SetSessionModeRequest::new(
                    created.session_id.clone(),
                    "bypassPermissions",
                ))
                .block_task()
                .await?;
                let reply = ask(&cx, &created.session_id, "Run global and overridden MCP").await?;
                assert_eq!(reply.stop_reason, StopReason::EndTurn);
                Ok(())
            },
        )
        .await
        .unwrap();

    let reqs = model.finish().await;
    assert_eq!(reqs.len(), 3);
    assert!(
        reqs[0]["tools"].to_string().contains("mcp_global_ping")
            && reqs[0]["tools"].to_string().contains("mcp_shared_ping")
    );
    assert!(reqs[1].to_string().contains("GLOBAL_ACP_MCP_OK"));
    assert!(reqs[2].to_string().contains("REQUEST_OVERRIDE_ACP_MCP_OK"));
}

#[tokio::test]
async fn codex_catalog_merges_overrides_and_isolates_accounts() {
    use jimu::{providers::ProviderStore, session::HostConfig};
    use jimu_ai::CancelToken;
    use jimu_testkit::FauxTransport;
    let home = tempfile::tempdir().unwrap();
    let config = HostConfig {
        jimu_home: home.path().into(),
        ..Default::default()
    };
    let store = ProviderStore::new(config.provider_store_config());
    let sign_in = |account: &str| {
        std::fs::write(
            home.path().join("auth.json"),
            json!({"codex":{"access_token":"test","account_id":account}}).to_string(),
        )
        .unwrap()
    };
    let providers = json!({"openai-codex":{"models":[{"id":"one","name":"Manual"}]}});
    std::fs::write(home.path().join("providers.json"), providers.to_string()).unwrap();
    sign_in("account-a");
    let http = FauxTransport::new();
    http.enqueue_sse([
        json!({"models":[{"slug":"one","display_name":"Remote","context_window":42000},
        {"slug":"two","visibility":"list"},{"slug":"hidden","visibility":"hide"}]})
        .to_string(),
    ]);
    for _ in 0..2 {
        store.refresh_catalog(&http, CancelToken::new()).await;
    }
    assert_eq!(http.requests().len(), 1);
    assert_eq!(http.requests()[0].method, "GET");
    assert_eq!(store.model("openai-codex", "one").name, "Manual");
    assert_eq!(store.model("openai-codex", "one").context_window, 42000);
    let ids = || {
        store.routes()["openai-codex"]
            .models
            .iter()
            .map(|m| m.id().to_owned())
            .collect::<Vec<_>>()
    };
    assert_eq!(ids(), ["one", "two"]);
    sign_in("account-b");
    assert_eq!(ids(), ["one"]);
    assert_eq!(
        std::fs::read_to_string(home.path().join("providers.json")).unwrap(),
        providers.to_string()
    );
}

#[cfg(unix)]
#[tokio::test]
async fn acp_pre_tool_use_permission_override_and_unified_tool_classification() {
    use jimu::tools::{
        PermissionMode, ToolPermissionClass, classify_tool_permission, tool_requires_approval,
    };

    // Unified tool classification invariants across modes.
    assert_eq!(
        classify_tool_permission("sleep"),
        ToolPermissionClass::ReadOnly
    );
    assert_eq!(
        classify_tool_permission("web_fetch"),
        ToolPermissionClass::ReadOnly
    );
    assert_eq!(classify_tool_permission("write"), ToolPermissionClass::Edit);
    assert_eq!(
        classify_tool_permission("exec_command"),
        ToolPermissionClass::Execute
    );
    assert_eq!(
        classify_tool_permission("call_tool"),
        ToolPermissionClass::Gateway
    );
    assert!(!tool_requires_approval("sleep", PermissionMode::Default));
    assert!(!tool_requires_approval(
        "web_fetch",
        PermissionMode::Default
    ));
    assert!(tool_requires_approval("write", PermissionMode::Default));
    assert!(!tool_requires_approval(
        "write",
        PermissionMode::AcceptEdits
    ));
    assert!(tool_requires_approval(
        "exec_command",
        PermissionMode::AcceptEdits
    ));
    assert!(!tool_requires_approval(
        "exec_command",
        PermissionMode::BypassPermissions
    ));

    let home = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let cwd = workspace.path().to_path_buf();
    let note = cwd.join("note.txt");
    std::fs::write(&note, "ACP_HOOK_READ_OK\n").unwrap();

    // PreToolUse hook: allow `exec_command` without prompt; force `ask` on `read`.
    let hook_cmd = concat!(
        "python3 -c 'import json,sys; d=json.load(sys.stdin); ",
        "n=d.get(\"tool_name\"); ",
        "dec=\"allow\" if n==\"exec_command\" else (\"ask\" if n==\"read\" else None); ",
        "dec and print(json.dumps({\"hookSpecificOutput\":{\"hookEventName\":\"PreToolUse\",\"permissionDecision\":dec}}))'"
    );
    std::fs::write(
        home.path().join("settings.json"),
        json!({
            "hooks": {
                "PreToolUse": [{
                    "matcher": "*",
                    "hooks": [{ "type": "command", "command": hook_cmd }]
                }]
            }
        })
        .to_string(),
    )
    .unwrap();

    let model = ModelFixture::start(vec![
        tool(
            "sleep-1",
            "sleep",
            json!({"duration_ms": 1, "reason": "brief"}),
        ),
        tool(
            "exec-1",
            "exec_command",
            json!({"cmd": "echo HOOK_ALLOW_OK"}),
        ),
        tool("read-1", "read", json!({"path": "note.txt"})),
        text("All three tools finished."),
    ])
    .await;

    let asked = Arc::new(Mutex::new(Vec::<String>::new()));
    Client
        .v1()
        .on_receive_request(
            {
                let asked = asked.clone();
                async move |req: RequestPermissionRequest, reply, _| {
                    asked
                        .lock()
                        .unwrap()
                        .push(req.tool_call.tool_call_id.0.as_ref().to_owned());
                    reply.respond(approved())
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .connect_with(
            model.agent(home.path(), true),
            async |cx: ConnectionTo<Agent>| {
                let _ = cx
                    .send_request(InitializeRequest::new(ProtocolVersion::V1))
                    .block_task()
                    .await?;
                let created = cx
                    .send_request(NewSessionRequest::new(cwd.clone()))
                    .block_task()
                    .await?;
                let reply = ask(&cx, &created.session_id, "Run sleep, exec, and read").await?;
                assert_eq!(reply.stop_reason, StopReason::EndTurn);
                Ok(())
            },
        )
        .await
        .unwrap();

    // Only `read-1` asked for permission: `sleep-1` is ReadOnly and `exec-1` was allowed by PreToolUse.
    assert_eq!(*asked.lock().unwrap(), vec!["read-1"]);
    let reqs = model.finish().await;
    assert_eq!(reqs.len(), 4);
    assert!(reqs[2].to_string().contains("HOOK_ALLOW_OK"), "{}", reqs[2]);
    assert!(
        reqs[3].to_string().contains("ACP_HOOK_READ_OK"),
        "{}",
        reqs[3]
    );
}

#[cfg(unix)]
#[tokio::test]
async fn acp_full_reload_and_background_wakeup_e2e() {
    let home = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let cwd = workspace.path().to_path_buf();
    let fifo_path = cwd.join("bg_trigger.fifo");
    assert!(
        std::process::Command::new("mkfifo")
            .arg(&fifo_path)
            .status()
            .unwrap()
            .success()
    );

    // Start with empty settings; `/reload` will later hot-load a command_tool, hook, and skill.
    std::fs::write(home.path().join("settings.json"), "{}").unwrap();

    let model = ModelFixture::start(vec![
        // Turn 1 (after /reload): invoke newly reloaded command_tool `greet_tool` via `call_tool`.
        tool(
            "ct-1",
            "call_tool",
            json!({ "name": "greet_tool", "arguments": { "who": "acp" } }),
        ),
        text("Reload verified."),
        // Turn 2: launch a background monitor blocked on our FIFO until the session is idle.
        tool(
            "mon-1",
            "monitor",
            json!({
                "action": "start",
                "name": "bg_ping",
                "command": format!("cat '{}'", fifo_path.display())
            }),
        ),
        text("Monitor started."),
        // Turn 3 (automatic background wakeup when idle): acknowledge the monitor event.
        text("ACP_BG_WAKEUP_ACKNOWLEDGED"),
    ])
    .await;

    let (updates_tx, mut updates_rx) = tokio::sync::mpsc::unbounded_channel::<SessionUpdate>();
    Client
        .v1()
        .on_receive_request(
            async move |_req: RequestPermissionRequest, reply, _| reply.respond(approved()),
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_notification(
            {
                let updates_tx = updates_tx.clone();
                async move |note: SessionNotification, _| {
                    let _ = updates_tx.send(note.update);
                    Ok(())
                }
            },
            agent_client_protocol::on_receive_notification!(),
        )
        .connect_with(
            model.agent(home.path(), true),
            async |cx: ConnectionTo<Agent>| {
                let _ = cx
                    .send_request(InitializeRequest::new(ProtocolVersion::V1))
                    .block_task()
                    .await?;
                let created = cx
                    .send_request(NewSessionRequest::new(cwd.clone()))
                    .block_task()
                    .await?;

                // Hot-add a command_tool, a UserPromptSubmit hook, and a skill after session open.
                let skill_dir = cwd.join(".agents/skills/reloaded-skill");
                std::fs::create_dir_all(&skill_dir).unwrap();
                std::fs::write(
                    skill_dir.join("SKILL.md"),
                    "---\nname: reloaded-skill\ndescription: Hot reloaded skill\n---\nBody\n",
                )
                .unwrap();
                std::fs::write(
                    home.path().join("settings.json"),
                    json!({
                        "command_tools": {
                            "greet_tool": {
                                "description": "Greet a target",
                                "command": "printf 'HELLO_FROM_RELOADED_TOOL'",
                                "parameters": { "type": "object", "properties": { "who": { "type": "string" } } }
                            }
                        },
                        "hooks": {
                            "UserPromptSubmit": [{
                                "hooks": [{
                                    "type": "command",
                                    "command": "printf 'RELOADED_HOOK_CONTEXT'"
                                }]
                            }]
                        }
                    })
                    .to_string(),
                )
                .unwrap();

                let reload_reply = ask(&cx, &created.session_id, "/reload").await?;
                assert_eq!(reload_reply.stop_reason, StopReason::EndTurn);

                // Verify AvailableCommandsUpdate announced both `reload` and `reloaded-skill`.
                let mut saw_reload_cmd = false;
                let mut saw_skill_cmd = false;
                while let Ok(update) = updates_rx.try_recv() {
                    if let SessionUpdate::AvailableCommandsUpdate(cmds) = update {
                        for c in cmds.available_commands {
                            if c.name == "reload" {
                                saw_reload_cmd = true;
                            }
                            if c.name == "reloaded-skill" {
                                saw_skill_cmd = true;
                            }
                        }
                    }
                }
                assert!(saw_reload_cmd, "expected `/reload` in available commands");
                assert!(saw_skill_cmd, "expected `reloaded-skill` after `/reload`");

                // Turn 1: verify reloaded hook + reloaded command_tool execute.
                let t1 = ask(&cx, &created.session_id, "use reloaded tool").await?;
                assert_eq!(t1.stop_reason, StopReason::EndTurn);

                // Turn 2: spawn background monitor; once settled (idle), push an event into the FIFO.
                let t2 = ask(&cx, &created.session_id, "start background monitor").await?;
                assert_eq!(t2.stop_reason, StopReason::EndTurn);

                let fifo_writer = fifo_path.clone();
                tokio::task::spawn_blocking(move || {
                    std::fs::write(&fifo_writer, "ACP_BG_EVENT_OK\n").unwrap();
                })
                .await
                .unwrap();

                let saw_wakeup = tokio::time::timeout(std::time::Duration::from_secs(10), async {
                    let mut text_buf = String::new();
                    while let Some(update) = updates_rx.recv().await {
                        if let SessionUpdate::AgentMessageChunk(chunk) = update
                            && let ContentBlock::Text(t) = chunk.content
                        {
                            text_buf.push_str(&t.text);
                            if text_buf.contains("ACP_BG_WAKEUP_ACKNOWLEDGED") {
                                return true;
                            }
                        }
                    }
                    false
                })
                .await
                .expect("timed out waiting for ACP background wakeup turn");
                assert!(saw_wakeup);
                Ok(())
            },
        )
        .await
        .unwrap();

    let reqs = model.finish().await;
    assert_eq!(reqs.len(), 5);
    assert!(
        reqs[0].to_string().contains("RELOADED_HOOK_CONTEXT"),
        "expected reloaded UserPromptSubmit hook context in req 0: {}",
        reqs[0]
    );
    assert!(
        reqs[1].to_string().contains("HELLO_FROM_RELOADED_TOOL"),
        "expected reloaded command_tool output in req 1: {}",
        reqs[1]
    );
    assert!(
        reqs[4].to_string().contains("ACP_BG_EVENT_OK"),
        "expected monitor event payload in background wakeup turn req 4: {}",
        reqs[4]
    );
}
