use super::framing::JsonlWriter;
use super::protocol::{
    AgentSettledEvent, ApprovalDecisionKind, ApprovalRequestEvent, CompactionResponseData,
    HookErrorEvent, RpcCommand, RpcImageInput, RpcResponse, RpcStateData, StreamingBehavior,
};
use crate::args::{CliArgs, CliMode};
use futures_util::StreamExt;
use jimu::hooks::{HookPermissionOverride, HookPermissionOverrides, HookRuntime};
use jimu::mcp::{McpHub, McpServerEntry, has_cwd_dependent_stdio};
use jimu::providers::ProviderStore;
use jimu::session::{
    BuiltWorkspaceTools, HostConfig, apply_session_model_on_open, build_auth_provider,
    build_http_transport, canonical_jsonl_path, has_existing_session_content, paths_same_dir,
    resolve_existing_session_cwd, resolve_model_metadata, set_model_atomic, validate_base_url,
};
use jimu_agent::{
    AgentEvent, AgentMessage, AgentMiddleware, BeforeToolCallCtx, BeforeToolCallResult, QueueMode,
};
use jimu_ai::{
    ApiKind, AssistantMessageEvent, BoxFuture, CancelToken, ContentPart, HttpTransport,
    ImageContent, Message, Model, StopReason, StreamProvider, TextContent,
};
use jimu_kit::{CALL_TOOL_NAME, CODEMODE_EXEC_TOOL_NAME, KitError, KitEvent, KitSession};
use jimu_session::{
    CompactionConfig, JsonlSessionStore, MemorySessionStore, SessionEvent, SessionStore,
};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::{Mutex as AsyncMutex, oneshot};
use tokio::task::JoinHandle;
use uuid::Uuid;

fn find_active_branch_model(
    session: &KitSession,
    provider: &str,
    model_id: &str,
    store: &ProviderStore,
) -> Option<Model> {
    let mut matched = session
        .header()
        .initial_model
        .filter(|m| m.provider == provider && m.model_id == model_id);
    for entry in session.active_branch() {
        if let jimu_session::SessionEntryPayload::ModelChange {
            provider: p,
            model_id: id,
            api,
            base_url,
            context_window,
            max_output_tokens,
            supports_images,
            supports_reasoning,
        } = entry.payload
            && p == provider
            && id == model_id
        {
            matched = Some(jimu_session::SessionModelMetadata {
                provider: p,
                model_id: id,
                api,
                base_url,
                context_window,
                max_output_tokens,
                supports_images,
                supports_reasoning,
            });
        }
    }
    resolve_model_metadata(matched.as_ref(), store)
}

#[allow(clippy::too_many_arguments)]
fn build_model(
    store: &ProviderStore,
    provider: &str,
    model_id: &str,
    api_override: Option<ApiKind>,
    base_url_override: Option<String>,
    context_window: Option<u32>,
    max_output_tokens: Option<u32>,
    supports_images: Option<bool>,
    supports_reasoning: Option<bool>,
) -> Model {
    let mut model = store.model(provider, model_id);
    if let Some(api) = api_override {
        model.api = api;
    }
    if let Some(url) = base_url_override {
        model.base_url = url;
    }
    if let Some(cw) = context_window {
        model.context_window = cw;
    }
    if let Some(mo) = max_output_tokens {
        model.max_output_tokens = mo;
    }
    if let Some(si) = supports_images {
        model.supports_images = si;
    }
    if let Some(sr) = supports_reasoning {
        model.supports_reasoning = sr;
    }
    model
}

fn build_content_parts(message: String, images: Option<Vec<RpcImageInput>>) -> Vec<ContentPart> {
    let mut parts = Vec::new();
    if !message.is_empty() || images.as_ref().is_none_or(Vec::is_empty) {
        parts.push(ContentPart::Text(TextContent::plain(message)));
    }
    if let Some(imgs) = images {
        for img in imgs {
            parts.push(ContentPart::Image(ImageContent::from(img)));
        }
    }
    parts
}

fn flush_hook_errors(hook_runtime: &Arc<HookRuntime>, writer: &JsonlWriter) {
    for err in hook_runtime.take_errors() {
        writer.send_json(&HookErrorEvent::new(err));
    }
}

#[derive(Debug, Clone)]
struct PendingApprovalResolution {
    decision: ApprovalDecisionKind,
    reason: Option<String>,
    updated_input: Option<Value>,
}

struct RpcApprovalController {
    enabled: AtomicBool,
    permission_mode: Mutex<String>,
    pending: Mutex<HashMap<String, oneshot::Sender<PendingApprovalResolution>>>,
    writer: JsonlWriter,
}

impl RpcApprovalController {
    fn new(initial_mode: String, writer: JsonlWriter) -> Self {
        Self {
            enabled: AtomicBool::new(false),
            permission_mode: Mutex::new(initial_mode),
            pending: Mutex::new(HashMap::new()),
            writer,
        }
    }

    fn is_enabled(&self) -> bool {
        self.enabled.load(Ordering::Acquire)
    }

    fn set_enabled(&self, enabled: bool) {
        self.enabled.store(enabled, Ordering::Release);
    }

    fn permission_mode(&self) -> String {
        self.permission_mode
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn set_permission_mode(&self, mode: &str) -> Result<(), String> {
        if !matches!(mode, "default" | "acceptEdits" | "bypassPermissions") {
            return Err(format!(
                "unsupported permission mode `{mode}` (expected default, acceptEdits, or bypassPermissions)"
            ));
        }
        *self
            .permission_mode
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = mode.to_owned();
        Ok(())
    }

    fn resolve(
        &self,
        request_id: &str,
        decision: ApprovalDecisionKind,
        reason: Option<String>,
        updated_input: Option<Value>,
    ) -> Result<(), String> {
        let tx = self
            .pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(request_id)
            .ok_or_else(|| {
                format!("unknown or already resolved approval request `{request_id}`")
            })?;
        let _ = tx.send(PendingApprovalResolution {
            decision,
            reason,
            updated_input,
        });
        Ok(())
    }

    async fn request(
        &self,
        event: ApprovalRequestEvent,
        cancel: CancelToken,
    ) -> Result<PendingApprovalResolution, String> {
        let request_id = event.request_id.clone();
        let (tx, rx) = oneshot::channel();
        self.pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(request_id.clone(), tx);
        self.writer.send_json(&event);

        tokio::select! {
            biased;
            () = cancel.cancelled() => {
                self.pending.lock().unwrap_or_else(|e| e.into_inner()).remove(&request_id);
                Err("Approval cancelled".to_owned())
            }
            res = rx => {
                match res {
                    Ok(decision) => Ok(decision),
                    Err(_) => Err("Approval request closed without response".to_owned()),
                }
            }
        }
    }
}

fn rpc_tool_requires_approval(
    mode: &str,
    tool_name: &str,
    enabled_builtins: &HashSet<String>,
) -> bool {
    if mode == "bypassPermissions" {
        return false;
    }
    let is_builtin = enabled_builtins.contains(tool_name);
    if is_builtin
        && matches!(
            tool_name,
            "read" | "find" | "grep" | "sleep" | "web_fetch" | "exec"
        )
    {
        return false;
    }
    if matches!(tool_name, "tool_search" | "call_tool") {
        return false;
    }
    if mode == "acceptEdits" && is_builtin && matches!(tool_name, "write" | "edit" | "apply_patch")
    {
        return false;
    }
    true
}

struct RpcApprovalMiddleware {
    controller: Arc<RpcApprovalController>,
    enabled_builtins: Arc<HashSet<String>>,
    hook_overrides: HookPermissionOverrides,
}

impl AgentMiddleware for RpcApprovalMiddleware {
    fn approve_server_tool<'a>(
        &'a self,
        request: &'a jimu_ai::ServerToolApproval,
        cancel: CancelToken,
    ) -> BoxFuture<'a, Option<bool>> {
        Box::pin(async move {
            if !self.controller.is_enabled() {
                return Some(false);
            }
            let request_id = format!("apr_{}", Uuid::now_v7());
            let input = serde_json::from_str::<Value>(&request.arguments)
                .unwrap_or_else(|_| Value::String(request.arguments.clone()));
            let event = ApprovalRequestEvent::server_tool(
                request_id,
                request.name.clone(),
                request.server_label.clone(),
                input,
            );
            match self.controller.request(event, cancel).await {
                Ok(res) => Some(res.decision == ApprovalDecisionKind::Allow),
                Err(_) => Some(false),
            }
        })
    }

    fn before_tool_call<'a>(
        &'a self,
        ctx: BeforeToolCallCtx<'a>,
        cancel: CancelToken,
    ) -> BoxFuture<'a, Option<BeforeToolCallResult>> {
        Box::pin(async move {
            let hook_override = self.hook_overrides.take(&ctx.tool_call.id);
            if !self.controller.is_enabled() {
                return None;
            }
            let needs_approval = match hook_override {
                Some(HookPermissionOverride::Allow) => false,
                Some(HookPermissionOverride::Ask) => true,
                None => {
                    let mode = self.controller.permission_mode();
                    rpc_tool_requires_approval(&mode, &ctx.tool_call.name, &self.enabled_builtins)
                }
            };
            if !needs_approval {
                return None;
            }

            let request_id = format!("apr_{}", Uuid::now_v7());
            let event = ApprovalRequestEvent::tool(
                request_id,
                ctx.tool_call.name.clone(),
                ctx.tool_call.id.clone(),
                ctx.args.clone(),
            );
            match self.controller.request(event, cancel).await {
                Ok(res) => match res.decision {
                    ApprovalDecisionKind::Allow => {
                        res.updated_input.map(|args| BeforeToolCallResult {
                            block: false,
                            reason: None,
                            terminate: false,
                            args_override: Some(args),
                        })
                    }
                    ApprovalDecisionKind::Deny => Some(BeforeToolCallResult {
                        block: true,
                        reason: Some(
                            res.reason
                                .unwrap_or_else(|| "Denied by RPC host approval".to_owned()),
                        ),
                        terminate: false,
                        args_override: None,
                    }),
                },
                Err(reason) => Some(BeforeToolCallResult {
                    block: true,
                    reason: Some(reason),
                    terminate: false,
                    args_override: None,
                }),
            }
        })
    }
}

struct ActiveRunTask {
    running: Arc<AtomicBool>,
    aborted: Arc<AtomicBool>,
    handle: JoinHandle<()>,
}

struct ActiveCompactionTask {
    running: Arc<AtomicBool>,
    handle: JoinHandle<()>,
}

struct SessionRuntimeState {
    session: Arc<KitSession>,
    built_tools: Arc<BuiltWorkspaceTools>,
    mcp_hub: Arc<McpHub>,
    session_file: Option<PathBuf>,
    cwd: PathBuf,
}

struct RpcWorkspace {
    host: HostConfig,
    transport: Arc<dyn HttpTransport>,
    provider_store: Arc<ProviderStore>,
    provider: Arc<dyn StreamProvider>,
    hook_runtime: Arc<HookRuntime>,
    mcp_entries: Vec<McpServerEntry>,
}

impl RpcWorkspace {
    fn open(host: HostConfig) -> Result<Self, String> {
        let transport = build_http_transport(host.transport_override.clone(), &host.env);
        let provider_store = Arc::new(ProviderStore::new(host.provider_store_config()));
        for warning in provider_store.warnings() {
            eprintln!("warning: {warning}");
        }

        let provider = build_auth_provider(
            Arc::clone(&provider_store),
            Arc::clone(&transport),
            host.provider_override.clone(),
            true,
            true,
        );

        let mcp_entries = host.resolve_mcp_entries(&[])?;
        let hook_runtime = Arc::new(HookRuntime::new(
            host.hooks.clone(),
            host.cwd.clone(),
            host.env.clone(),
            Arc::clone(&transport),
        ));

        Ok(Self {
            host,
            transport,
            provider_store,
            provider,
            hook_runtime,
            mcp_entries,
        })
    }
    // Only a prompt with no local or restored model needs discovery. If another
    // operation (e.g. get_available_models) populated the cache, use that first.
    async fn resolve_missing_model(
        &self,
        session: &KitSession,
        cancel: CancelToken,
    ) -> Result<(), String> {
        if session.model().id.is_empty() {
            let mut model = self.provider_store.startup_model();
            if model.is_none() {
                self.provider_store
                    .refresh_catalog(&*self.transport, cancel)
                    .await;
                model = self.provider_store.startup_model();
            }
            if let Some(model) = model {
                set_model_atomic(session, model)?;
            }
        }
        Ok(())
    }
}

pub struct RpcRuntime {
    launch_cwd: PathBuf,
    workspace: RpcWorkspace,
    command_tool_names: Mutex<Vec<String>>,
    approval: Arc<RpcApprovalController>,
    no_session: bool,
    compaction_config: Mutex<CompactionConfig>,
    state: Mutex<SessionRuntimeState>,
    queued_steering: Arc<Mutex<VecDeque<(String, String)>>>,
    queued_follow_up: Arc<Mutex<VecDeque<(String, String)>>>,
    active_run: AsyncMutex<Option<ActiveRunTask>>,
    active_compaction: AsyncMutex<Option<ActiveCompactionTask>>,
    writer: JsonlWriter,
}

impl RpcRuntime {
    pub async fn new(
        host: HostConfig,
        args: &CliArgs,
        writer: JsonlWriter,
        startup_cancel: CancelToken,
    ) -> Result<Self, String> {
        let (store, session_file, session_cwd): (Arc<dyn SessionStore>, Option<PathBuf>, PathBuf) =
            if args.no_session {
                (Arc::new(MemorySessionStore::new()), None, host.cwd.clone())
            } else if let Some(path) = &args.session {
                let resolved_path = canonical_jsonl_path(path);
                let resolved_cwd = resolve_existing_session_cwd(&resolved_path, &host.cwd)?;
                (
                    Arc::new(JsonlSessionStore::new(resolved_path.clone())),
                    Some(resolved_path),
                    resolved_cwd,
                )
            } else {
                (Arc::new(MemorySessionStore::new()), None, host.cwd.clone())
            };

        let launch_cwd = host.cwd.clone();
        let host = host.for_workspace(&session_cwd);
        let workspace = RpcWorkspace::open(host)?;
        let host = &workspace.host;
        let (mcp_hub, mcp_warnings) = McpHub::connect(
            workspace.mcp_entries.clone(),
            &host.env,
            &session_cwd,
            Arc::clone(&workspace.transport),
            startup_cancel.clone(),
        )
        .await
        .map_err(|err| err.to_string())?;
        for warning in mcp_warnings {
            eprintln!("warning: {warning}");
        }
        let mcp_hub = Arc::new(mcp_hub);

        let initial_model = workspace
            .provider_store
            .startup_model()
            .unwrap_or_else(|| workspace.provider_store.unconfigured_placeholder_model());

        let mut compaction = CompactionConfig::default();
        if let Some(reserve) = host.compact_tokens {
            compaction.compaction_reserve_tokens = Some(reserve);
        }

        let approval = Arc::new(RpcApprovalController::new(
            host.initial_mode.clone(),
            writer.clone(),
        ));
        let explicit_model_override = host.provider.is_some() || host.explicit_model.is_some();
        let (session, built_tools, command_tool_names) = match build_kit_session(
            host,
            &session_cwd,
            &workspace.transport,
            &workspace.provider_store,
            Arc::clone(&workspace.provider),
            &workspace.hook_runtime,
            &approval,
            &mcp_hub,
            store,
            compaction.clone(),
            initial_model,
            !explicit_model_override,
            host.api.clone(),
            host.base_url.clone(),
            host.context_window,
            host.thinking,
            host.fast,
            QueueMode::OneAtATime,
            QueueMode::OneAtATime,
            None,
            startup_cancel.clone(),
        )
        .await
        {
            Ok(built) => built,
            Err(err) => {
                mcp_hub.shutdown().await;
                return Err(err);
            }
        };

        if matches!(args.mode, CliMode::Text | CliMode::Json)
            && let Err(error) = workspace
                .resolve_missing_model(&session, startup_cancel)
                .await
        {
            built_tools.shutdown().await;
            mcp_hub.shutdown().await;
            return Err(error);
        }

        Ok(Self {
            command_tool_names: Mutex::new(command_tool_names),
            approval,
            launch_cwd,
            workspace,
            no_session: args.no_session,
            compaction_config: Mutex::new(compaction),
            state: Mutex::new(SessionRuntimeState {
                session,
                built_tools: Arc::new(built_tools),
                mcp_hub,
                session_file,
                cwd: session_cwd,
            }),
            queued_steering: Arc::new(Mutex::new(VecDeque::new())),
            queued_follow_up: Arc::new(Mutex::new(VecDeque::new())),
            active_run: AsyncMutex::new(None),
            active_compaction: AsyncMutex::new(None),
            writer,
        })
    }

    fn current_session(&self) -> Arc<KitSession> {
        Arc::clone(&self.state.lock().unwrap_or_else(|e| e.into_inner()).session)
    }

    async fn reap_finished_run_locked(&self, guard: &mut Option<ActiveRunTask>) {
        if guard
            .as_ref()
            .is_some_and(|task| !task.running.load(Ordering::Acquire))
            && let Some(task) = guard.take()
        {
            let _ = task.handle.await;
        }
    }

    async fn reap_finished_compaction_locked(&self, guard: &mut Option<ActiveCompactionTask>) {
        if guard
            .as_ref()
            .is_some_and(|task| !task.running.load(Ordering::Acquire))
            && let Some(task) = guard.take()
        {
            let _ = task.handle.await;
        }
    }

    async fn is_busy(&self) -> bool {
        let mut run_guard = self.active_run.lock().await;
        self.reap_finished_run_locked(&mut run_guard).await;
        let mut comp_guard = self.active_compaction.lock().await;
        self.reap_finished_compaction_locked(&mut comp_guard).await;
        run_guard.is_some() || comp_guard.is_some() || self.current_session().is_running()
    }

    pub async fn handle_command(&mut self, id: Option<String>, cmd: RpcCommand) {
        let command_name = cmd.command_name();
        match cmd {
            RpcCommand::Prompt {
                message,
                is_meta,
                images,
                streaming_behavior,
            } => {
                self.handle_prompt(id, message, images, streaming_behavior, is_meta)
                    .await;
            }
            RpcCommand::Steer {
                message,
                is_meta,
                images,
            } => {
                self.queue_steer(message, images, is_meta).await;
                self.writer.send_json(&RpcResponse::ok(
                    id,
                    command_name,
                    Some(json!({ "disposition": "queued" })),
                ));
            }
            RpcCommand::FollowUp {
                message,
                is_meta,
                images,
            } => {
                self.queue_follow_up(message, images, is_meta);
                self.writer.send_json(&RpcResponse::ok(
                    id,
                    command_name,
                    Some(json!({ "disposition": "queued" })),
                ));
            }
            RpcCommand::Abort => {
                self.abort_active().await;
                self.writer
                    .send_json(&RpcResponse::ok(id, command_name, None));
            }
            RpcCommand::ClearQueue => {
                self.current_session().clear_all_queues();
                let steering: Vec<String> = self
                    .queued_steering
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .drain(..)
                    .map(|(_, text)| text)
                    .collect();
                let follow_up: Vec<String> = self
                    .queued_follow_up
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .drain(..)
                    .map(|(_, text)| text)
                    .collect();
                self.writer.send_json(&RpcResponse::ok(
                    id,
                    command_name,
                    Some(json!({
                        "steering": steering,
                        "follow_up": follow_up,
                    })),
                ));
            }
            RpcCommand::GetState => {
                let (is_streaming, is_compacting) = {
                    let mut run_guard = self.active_run.lock().await;
                    self.reap_finished_run_locked(&mut run_guard).await;
                    let mut comp_guard = self.active_compaction.lock().await;
                    self.reap_finished_compaction_locked(&mut comp_guard).await;
                    let session = self.current_session();
                    (
                        run_guard.is_some(),
                        comp_guard.is_some() || session.is_compacting(),
                    )
                };
                let data = self.snapshot_state(is_streaming, is_compacting);
                self.writer.send_json(&RpcResponse::ok(
                    id,
                    command_name,
                    serde_json::to_value(data).ok(),
                ));
            }
            RpcCommand::SetModel {
                provider,
                model_id,
                api,
                base_url,
                context_window,
                max_output_tokens,
                supports_images,
                supports_reasoning,
            } => {
                if self.is_busy().await {
                    self.writer.send_json(&RpcResponse::error(
                        id,
                        command_name,
                        "Cannot change model while session is busy",
                    ));
                    return;
                }
                let res = self.handle_set_model(
                    provider,
                    model_id,
                    api,
                    base_url,
                    context_window,
                    max_output_tokens,
                    supports_images,
                    supports_reasoning,
                );
                self.send_result(id, command_name, res);
            }
            RpcCommand::GetAvailableModels => {
                self.workspace
                    .provider_store
                    .refresh_catalog(&*self.workspace.transport, CancelToken::new())
                    .await;
                let models = self.available_models_for_active_branch();
                self.writer.send_json(&RpcResponse::ok(
                    id,
                    command_name,
                    Some(json!({ "models": models })),
                ));
            }
            RpcCommand::SetThinkingLevel { level } => {
                if self.is_busy().await {
                    self.writer.send_json(&RpcResponse::error(
                        id,
                        command_name,
                        "Cannot change thinking level while session is busy",
                    ));
                    return;
                }
                let res = self
                    .current_session()
                    .set_thinking_level(level)
                    .map(|()| None)
                    .map_err(|e| e.to_string());
                self.send_result_opt(id, command_name, res);
            }
            RpcCommand::SetFast { fast } => {
                if self.is_busy().await {
                    self.writer.send_json(&RpcResponse::error(
                        id,
                        command_name,
                        "Cannot change fast mode while session is busy",
                    ));
                    return;
                }
                let res = self
                    .current_session()
                    .set_fast(fast)
                    .map(|()| None)
                    .map_err(|e| e.to_string());
                self.send_result_opt(id, command_name, res);
            }
            RpcCommand::SetContext { name, text } => {
                let changed = self.current_session().set_context(name, text);
                self.writer.send_json(&RpcResponse::ok(
                    id,
                    command_name,
                    Some(json!({ "changed": changed })),
                ));
            }
            RpcCommand::AppendContext { name, text } => {
                self.current_session()
                    .append_named_context(name.as_deref().unwrap_or("context"), text);
                self.writer
                    .send_json(&RpcResponse::ok(id, command_name, None));
            }
            RpcCommand::AppendMeta { text, images } => {
                self.current_session()
                    .append_meta_parts(build_content_parts(text, images));
                self.writer
                    .send_json(&RpcResponse::ok(id, command_name, None));
            }
            RpcCommand::Compact {
                custom_instructions,
            } => {
                self.handle_manual_compact(id, custom_instructions).await;
            }
            RpcCommand::SetAutoCompaction { enabled } => {
                {
                    let mut cfg = self
                        .compaction_config
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    cfg.enabled = enabled;
                }
                self.current_session().set_auto_compaction(enabled);
                self.writer.send_json(&RpcResponse::ok(
                    id,
                    command_name,
                    Some(json!({ "enabled": enabled })),
                ));
            }
            RpcCommand::SetSteeringMode { mode } => {
                self.current_session().set_steering_mode(mode);
                self.writer
                    .send_json(&RpcResponse::ok(id, command_name, None));
            }
            RpcCommand::SetFollowUpMode { mode } => {
                self.current_session().set_follow_up_mode(mode);
                self.writer
                    .send_json(&RpcResponse::ok(id, command_name, None));
            }
            RpcCommand::NewSession {
                session_path,
                parent_session,
            } => {
                if self.is_busy().await {
                    self.writer.send_json(&RpcResponse::error(
                        id,
                        command_name,
                        "Cannot start a new session while busy",
                    ));
                    return;
                }
                let res = self.handle_new_session(session_path, parent_session).await;
                self.send_result(id, command_name, res);
            }
            RpcCommand::SwitchSession { session_path } => {
                if self.is_busy().await {
                    self.writer.send_json(&RpcResponse::error(
                        id,
                        command_name,
                        "Cannot switch session while busy",
                    ));
                    return;
                }
                let res = self.handle_switch_session(session_path).await;
                self.send_result(id, command_name, res);
            }
            RpcCommand::Fork { entry_id } => {
                if self.is_busy().await {
                    self.writer.send_json(&RpcResponse::error(
                        id,
                        command_name,
                        "Cannot fork session while busy",
                    ));
                    return;
                }
                let res = self.handle_fork(&entry_id);
                self.send_result(id, command_name, res);
            }
            RpcCommand::GetEntries { since } => {
                let session = self.current_session();
                let all_entries = session.entries();
                let entries = match since.as_deref() {
                    Some(since_id) => match all_entries.iter().position(|e| e.id == since_id) {
                        Some(idx) => all_entries[idx + 1..].to_vec(),
                        None => Vec::new(),
                    },
                    None => all_entries,
                };
                let leaf_id = session.leaf_id();
                self.writer.send_json(&RpcResponse::ok(
                    id,
                    command_name,
                    Some(json!({ "entries": entries, "leaf_id": leaf_id })),
                ));
            }
            RpcCommand::GetTree => {
                let session = self.current_session();
                let tree = session.tree();
                let leaf_id = session.leaf_id();
                self.writer.send_json(&RpcResponse::ok(
                    id,
                    command_name,
                    Some(json!({ "tree": tree, "leaf_id": leaf_id })),
                ));
            }
            RpcCommand::GetMessages { include_meta } => {
                let session = self.current_session();
                let messages = if include_meta.unwrap_or(true) {
                    session.messages()
                } else {
                    session.visible_messages()
                };
                self.writer.send_json(&RpcResponse::ok(
                    id,
                    command_name,
                    Some(json!({ "messages": messages })),
                ));
            }
            RpcCommand::GetLastAssistantText => {
                let text = self
                    .current_session()
                    .messages()
                    .into_iter()
                    .rev()
                    .find_map(|msg| match msg {
                        AgentMessage::Llm(Message::Assistant(assistant)) => {
                            Some(assistant.text_output())
                        }
                        _ => None,
                    });
                self.writer.send_json(&RpcResponse::ok(
                    id,
                    command_name,
                    Some(json!({ "text": text })),
                ));
            }
            RpcCommand::SetPermissionMode { mode } => {
                let res = self
                    .approval
                    .set_permission_mode(&mode)
                    .map(|()| json!({ "permission_mode": mode }));
                self.send_result(id, command_name, res);
            }
            RpcCommand::SetApprovalEnabled { enabled } => {
                self.approval.set_enabled(enabled);
                self.writer.send_json(&RpcResponse::ok(
                    id,
                    command_name,
                    Some(json!({ "approval_enabled": enabled })),
                ));
            }
            RpcCommand::ApprovalResponse {
                request_id,
                decision,
                reason,
                updated_input,
            } => {
                let res = self
                    .approval
                    .resolve(&request_id, decision, reason, updated_input)
                    .map(|()| json!({ "request_id": request_id }));
                self.send_result(id, command_name, res);
            }
            RpcCommand::Reload => {
                if self.is_busy().await {
                    self.writer.send_json(&RpcResponse::error(
                        id,
                        command_name,
                        "Cannot reload while session is busy",
                    ));
                    return;
                }
                let res = self.handle_reload();
                self.send_result(id, command_name, res);
            }
        }
    }

    async fn queue_steer(
        &self,
        message: String,
        images: Option<Vec<RpcImageInput>>,
        is_meta: bool,
    ) {
        let queue_id = Uuid::now_v7().to_string();
        let parts = build_content_parts(message.clone(), images);
        if !is_meta {
            self.queued_steering
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push_back((queue_id.clone(), message));
        }
        let _ = self
            .current_session()
            .steer_parts(queue_id, parts, is_meta)
            .await;
    }

    fn queue_follow_up(&self, message: String, images: Option<Vec<RpcImageInput>>, is_meta: bool) {
        let queue_id = Uuid::now_v7().to_string();
        let parts = build_content_parts(message.clone(), images);
        if !is_meta {
            self.queued_follow_up
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push_back((queue_id.clone(), message));
        }
        self.current_session()
            .follow_up_parts(queue_id, parts, is_meta);
    }

    async fn handle_prompt(
        &self,
        id: Option<String>,
        message: String,
        images: Option<Vec<RpcImageInput>>,
        streaming_behavior: Option<StreamingBehavior>,
        is_meta: bool,
    ) {
        let mut active_guard = self.active_run.lock().await;
        self.reap_finished_run_locked(&mut active_guard).await;

        if active_guard.is_some() {
            match streaming_behavior {
                Some(StreamingBehavior::Steer) => {
                    self.queue_steer(message, images, is_meta).await;
                    self.writer.send_json(&RpcResponse::ok(
                        id,
                        "prompt",
                        Some(json!({ "disposition": "queued" })),
                    ));
                }
                Some(StreamingBehavior::FollowUp) => {
                    self.queue_follow_up(message, images, is_meta);
                    self.writer.send_json(&RpcResponse::ok(
                        id,
                        "prompt",
                        Some(json!({ "disposition": "queued" })),
                    ));
                }
                None => {
                    self.writer.send_json(&RpcResponse::error(
                        id,
                        "prompt",
                        "Agent is already streaming; specify `streaming_behavior` (\"steer\" or \"followUp\")",
                    ));
                }
            }
            return;
        }

        {
            let mut comp_guard = self.active_compaction.lock().await;
            self.reap_finished_compaction_locked(&mut comp_guard).await;
            if comp_guard.is_some() || self.current_session().is_compacting() {
                self.writer.send_json(&RpcResponse::error(
                    id,
                    "prompt",
                    "Session is currently compacting",
                ));
                return;
            }
        }

        let session = self.current_session();
        if let Err(error) = self
            .workspace
            .resolve_missing_model(&session, CancelToken::new())
            .await
        {
            self.writer
                .send_json(&RpcResponse::error(id, "prompt", error));
            return;
        }
        if let Some(bg_prompt) = session.drain_background_prompt() {
            session.append_meta(bg_prompt);
        }

        let content = build_content_parts(message, images);
        let mut stream = match session.prompt_parts_stream_owned(content, is_meta) {
            Ok(stream) => stream,
            Err(err) => {
                self.writer
                    .send_json(&RpcResponse::error(id, "prompt", err.to_string()));
                return;
            }
        };

        // Enqueue prompt acceptance before spawning stream forwarding so stdout ordering is strict.
        self.writer.send_json(&RpcResponse::ok(
            id,
            "prompt",
            Some(json!({ "disposition": "started" })),
        ));

        let running = Arc::new(AtomicBool::new(true));
        let aborted = Arc::new(AtomicBool::new(false));
        let task_hooks = Arc::clone(&self.workspace.hook_runtime);
        let task_steering = Arc::clone(&self.queued_steering);
        let task_follow_up = Arc::clone(&self.queued_follow_up);
        let task_running = Arc::clone(&running);
        let task_aborted = Arc::clone(&aborted);
        let task_writer = self.writer.clone();

        let handle = tokio::spawn(async move {
            let mut saw_abort = false;
            let mut stream_error: Option<String> = None;

            while let Some(ev) = stream.next().await {
                match ev {
                    KitEvent::Session(session_ev) => {
                        task_writer.send_json(&session_ev);
                    }
                    KitEvent::Agent(agent_ev) => {
                        match &agent_ev {
                            AgentEvent::Steered { id: steer_id, .. } => {
                                let mut q = task_steering.lock().unwrap_or_else(|e| e.into_inner());
                                if let Some(pos) = q.iter().position(|(qid, _)| qid == steer_id) {
                                    q.remove(pos);
                                }
                            }
                            AgentEvent::MessageStart {
                                message: AgentMessage::Llm(Message::User(user)),
                            } => {
                                if let Some(uid) = &user.id {
                                    let mut q =
                                        task_follow_up.lock().unwrap_or_else(|e| e.into_inner());
                                    if let Some(pos) = q.iter().position(|(qid, _)| qid == uid) {
                                        q.remove(pos);
                                    }
                                }
                            }
                            AgentEvent::MessageEnd {
                                message: AgentMessage::Llm(Message::Assistant(assistant)),
                            } => {
                                if assistant.stop_reason == StopReason::Aborted {
                                    saw_abort = true;
                                }
                            }
                            AgentEvent::AgentEnd { .. } => {
                                task_steering
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner())
                                    .clear();
                            }
                            _ => {}
                        }
                        task_writer.send_json(&agent_ev);
                        flush_hook_errors(&task_hooks, &task_writer);
                    }
                    KitEvent::Error(err) => {
                        if stream_error.is_none() {
                            stream_error = Some(err);
                        }
                    }
                }
            }

            let final_aborted = if stream_error.is_some() {
                task_aborted.load(Ordering::Acquire)
            } else {
                saw_abort || task_aborted.load(Ordering::Acquire)
            };
            // Always clear tracked steering once the stream settles (normal end, error such as
            // failed auto-compaction, or abort) so `pending_message_count` matches Kit's drained
            // agent queue and stale steering never leaks into the next turn.
            task_steering
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clear();
            task_running.store(false, Ordering::Release);
            task_writer.send_json(&AgentSettledEvent::with_error(final_aborted, stream_error));
        });

        *active_guard = Some(ActiveRunTask {
            running,
            aborted,
            handle,
        });
    }

    pub async fn shutdown_tools(&self) {
        let (tools, mcp_hub) = {
            let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            (Arc::clone(&guard.built_tools), Arc::clone(&guard.mcp_hub))
        };
        tools.shutdown().await;
        mcp_hub.shutdown().await;
    }

    pub async fn abort_active(&self) {
        let mut active_guard = self.active_run.lock().await;
        let mut comp_guard = self.active_compaction.lock().await;
        let session = self.current_session();

        if let Some(comp_task) = comp_guard.take() {
            session.abort_now();
            let _ = comp_task.handle.await;
        }
        if let Some(task) = active_guard.take() {
            task.aborted.store(true, Ordering::SeqCst);
            session.abort_now();
            let _ = task.handle.await;
        }
        session.abort().await;
        let _ = session.drain_steering();
        self.queued_steering
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }

    pub async fn wait_for_active_run(&self) {
        let mut active_guard = self.active_run.lock().await;
        if let Some(task) = active_guard.take() {
            let _ = task.handle.await;
        }
        let mut comp_guard = self.active_compaction.lock().await;
        if let Some(comp_task) = comp_guard.take() {
            let _ = comp_task.handle.await;
        }
    }

    pub fn abort_now_sync(&self) {
        self.current_session().abort_now();
        if let Ok(mut guard) = self.active_run.try_lock()
            && let Some(task) = guard.take()
        {
            task.aborted.store(true, Ordering::SeqCst);
            task.handle.abort();
        }
        if let Ok(mut comp_guard) = self.active_compaction.try_lock()
            && let Some(comp_task) = comp_guard.take()
        {
            comp_task.handle.abort();
        }
    }

    fn available_models_for_active_branch(&self) -> Vec<Model> {
        let mut models = self.workspace.provider_store.models();
        let upsert = |list: &mut Vec<Model>, model: Model| {
            if let Some(slot) = list
                .iter_mut()
                .find(|m| m.provider == model.provider && m.id == model.id)
            {
                *slot = model;
            } else {
                list.push(model);
            }
        };
        let session = self.current_session();
        if let Some(hdr_model) = resolve_model_metadata(
            session.header().initial_model.as_ref(),
            &self.workspace.provider_store,
        ) {
            upsert(&mut models, hdr_model);
        }
        for entry in session.active_branch() {
            if let jimu_session::SessionEntryPayload::ModelChange {
                provider,
                model_id,
                api,
                base_url,
                context_window,
                max_output_tokens,
                supports_images,
                supports_reasoning,
            } = entry.payload
            {
                let meta = jimu_session::SessionModelMetadata {
                    provider,
                    model_id,
                    api,
                    base_url,
                    context_window,
                    max_output_tokens,
                    supports_images,
                    supports_reasoning,
                };
                if let Some(branch_model) =
                    resolve_model_metadata(Some(&meta), &self.workspace.provider_store)
                {
                    upsert(&mut models, branch_model);
                }
            }
        }
        let current = session.model();
        if !current.id.trim().is_empty() {
            upsert(&mut models, current);
        }
        models
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_set_model(
        &self,
        provider: String,
        model_id: String,
        api: Option<ApiKind>,
        base_url: Option<String>,
        context_window: Option<u32>,
        max_output_tokens: Option<u32>,
        supports_images: Option<bool>,
        supports_reasoning: Option<bool>,
    ) -> Result<serde_json::Value, String> {
        let session = self.current_session();
        let current = session.model();
        if let Some(url) = base_url.as_deref() {
            validate_base_url(url)?;
        }

        let catalog = self.workspace.provider_store.models();
        let apply_overrides = |mut base: Model| {
            if api.as_ref().is_some_and(|a| *a != base.api)
                || base_url
                    .as_deref()
                    .is_some_and(|url| !jimu::providers::same_origin(&base.base_url, url))
            {
                base.server_tools.clear();
            }
            if let Some(a) = api.clone() {
                base.api = a;
            }
            if let Some(u) = base_url.clone() {
                base.base_url = u;
            }
            if let Some(cw) = context_window {
                base.context_window = cw;
            }
            if let Some(mo) = max_output_tokens {
                base.max_output_tokens = mo;
            }
            if let Some(si) = supports_images {
                base.supports_images = si;
            }
            if let Some(sr) = supports_reasoning {
                base.supports_reasoning = sr;
            }
            base
        };
        let resolved = if provider == current.provider && model_id == current.id {
            apply_overrides(current)
        } else if let Some(branch_model) = find_active_branch_model(
            &session,
            &provider,
            &model_id,
            &self.workspace.provider_store,
        ) {
            apply_overrides(branch_model)
        } else if let Some(existing) = catalog
            .iter()
            .find(|m| m.provider == provider && m.id == model_id)
            .cloned()
        {
            apply_overrides(existing)
        } else if provider == current.provider {
            let mut model = current;
            model.id.clone_from(&model_id);
            model.name = model_id.clone();
            apply_overrides(model)
        } else {
            build_model(
                &self.workspace.provider_store,
                &provider,
                &model_id,
                api,
                base_url,
                context_window,
                max_output_tokens,
                supports_images,
                supports_reasoning,
            )
        };

        set_model_atomic(&session, resolved.clone())?;

        serde_json::to_value(resolved).map_err(|e| e.to_string())
    }

    fn handle_reload(&mut self) -> Result<serde_json::Value, String> {
        let session = self.current_session();
        let cwd = self
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .cwd
            .clone();
        let old_names: Vec<String> = self
            .command_tool_names
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let old_name_set: HashSet<&str> = old_names.iter().map(String::as_str).collect();

        let mut existing_names: HashSet<String> = session
            .resident_tool_definitions()
            .into_iter()
            .map(|def| def.name)
            .collect();
        for def in session.deferred_tools() {
            if !old_name_set.contains(def.name.as_str()) {
                existing_names.insert(def.name);
            }
        }

        let mut next_host = self.workspace.host.clone();
        next_host.resolve();
        let new_tools = next_host.build_command_tools(&cwd, &existing_names)?;
        let old_refs: Vec<&str> = old_names.iter().map(String::as_str).collect();
        if !old_refs.is_empty() {
            session.remove_tools(&old_refs).map_err(|e| e.to_string())?;
        }

        let has_gateway = session
            .resident_tool_definitions()
            .into_iter()
            .any(|def| def.name == CALL_TOOL_NAME || def.name == CODEMODE_EXEC_TOOL_NAME);
        let next_names = if new_tools.is_empty() {
            Vec::new()
        } else if has_gateway {
            let names: Vec<String> = new_tools.iter().map(|t| t.definition().name).collect();
            session.upsert_tools(new_tools).map_err(|e| e.to_string())?;
            names
        } else {
            Vec::new()
        };

        self.workspace
            .hook_runtime
            .replace_config(next_host.hooks.clone(), next_host.env.clone());
        let hook_count = self.workspace.hook_runtime.handler_count();
        self.workspace.host = next_host;
        *self
            .command_tool_names
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = next_names.clone();
        let _ = session.reload_skills();

        Ok(json!({
            "command_tools": next_names,
            "hook_count": hook_count,
        }))
    }

    async fn handle_manual_compact(&self, id: Option<String>, custom_instructions: Option<String>) {
        let mut run_guard = self.active_run.lock().await;
        self.reap_finished_run_locked(&mut run_guard).await;
        let mut comp_guard = self.active_compaction.lock().await;
        self.reap_finished_compaction_locked(&mut comp_guard).await;

        let session = self.current_session();
        if run_guard.is_some() || comp_guard.is_some() || session.is_running() {
            self.writer.send_json(&RpcResponse::error(
                id,
                "compact",
                "Cannot compact while session is busy",
            ));
            return;
        }

        // Synchronously claim Activity::Compacting BEFORE spawning so concurrent `abort` or
        // `get_state` never races ahead of compaction registration.
        let event_writer = self.writer.clone();
        let compact_fut =
            match session.start_compact_with_instructions(custom_instructions, move |ev| {
                event_writer.send_json(&ev);
            }) {
                Ok(fut) => fut,
                Err(KitError::Busy) => {
                    self.writer.send_json(&RpcResponse::error(
                        id,
                        "compact",
                        "Cannot compact while session is busy",
                    ));
                    return;
                }
                Err(err) => {
                    self.writer
                        .send_json(&RpcResponse::error(id, "compact", err.to_string()));
                    return;
                }
            };

        let running = Arc::new(AtomicBool::new(true));
        let task_writer = self.writer.clone();
        let task_running = Arc::clone(&running);

        let handle = tokio::spawn(async move {
            let outcome = match compact_fut.await {
                Ok(res) => {
                    let dto = CompactionResponseData::from(res);
                    serde_json::to_value(dto).map_err(|e| e.to_string())
                }
                Err(KitError::Aborted) => Err("Compaction aborted".to_string()),
                Err(err) => Err(err.to_string()),
            };

            task_running.store(false, Ordering::Release);

            match outcome {
                Ok(data) => task_writer.send_json(&RpcResponse::ok(id, "compact", Some(data))),
                Err(err) => task_writer.send_json(&RpcResponse::error(id, "compact", err)),
            }
        });

        *comp_guard = Some(ActiveCompactionTask { running, handle });
    }

    async fn handle_new_session(
        &mut self,
        session_path: Option<String>,
        parent_session: Option<String>,
    ) -> Result<serde_json::Value, String> {
        let (
            current_model,
            current_thinking,
            current_fast,
            steer_mode,
            follow_mode,
            current_file,
            current_cwd,
            current_hub,
        ) = {
            let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            (
                guard.session.model(),
                guard.session.thinking_level(),
                guard.session.fast(),
                guard.session.steering_mode(),
                guard.session.follow_up_mode(),
                guard.session_file.clone(),
                guard.cwd.clone(),
                Arc::clone(&guard.mcp_hub),
            )
        };

        let (store, new_file): (Arc<dyn SessionStore>, Option<PathBuf>) =
            if let Some(path_str) = session_path {
                let p = canonical_jsonl_path(std::path::Path::new(&path_str));
                (Arc::new(JsonlSessionStore::new(p.clone())), Some(p))
            } else if self.no_session {
                (Arc::new(MemorySessionStore::new()), None)
            } else if let Some(prev) = current_file.as_ref() {
                let dir = prev
                    .parent()
                    .map(PathBuf::from)
                    .unwrap_or_else(|| self.launch_cwd.clone());
                let fresh =
                    canonical_jsonl_path(&dir.join(format!("session-{}.jsonl", Uuid::now_v7())));
                (Arc::new(JsonlSessionStore::new(fresh.clone())), Some(fresh))
            } else {
                (Arc::new(MemorySessionStore::new()), None)
            };

        let has_existing = match &new_file {
            Some(path) => has_existing_session_content(path)?,
            None => false,
        };
        let next_cwd = match &new_file {
            Some(path) => resolve_existing_session_cwd(path, &self.launch_cwd)?,
            None => self.launch_cwd.clone(),
        };

        let changed_project =
            jimu::core::trust::project_root(&next_cwd) != self.workspace.host.project_root;
        let replacement = if changed_project {
            Some(RpcWorkspace::open(
                self.workspace.host.for_workspace(&next_cwd),
            )?)
        } else {
            None
        };
        let workspace = replacement.as_ref().unwrap_or(&self.workspace);
        let reconnect_mcp = changed_project
            || !paths_same_dir(&current_cwd, &next_cwd)
                && has_cwd_dependent_stdio(&workspace.mcp_entries);
        let (target_hub, replaced_hub) = if reconnect_mcp {
            let (hub, warnings) = McpHub::connect(
                workspace.mcp_entries.clone(),
                &workspace.host.env,
                &next_cwd,
                Arc::clone(&workspace.transport),
                CancelToken::new(),
            )
            .await
            .map_err(|err| err.to_string())?;
            for warning in warnings {
                eprintln!("warning: {warning}");
            }
            (Arc::new(hub), true)
        } else {
            (current_hub, false)
        };

        let mut compaction = self
            .compaction_config
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();

        let (current_model, current_thinking, current_fast) = if changed_project {
            compaction.compaction_reserve_tokens = workspace.host.compact_tokens;
            let model = workspace
                .provider_store
                .startup_model()
                .unwrap_or_else(|| workspace.provider_store.unconfigured_placeholder_model());
            (model, workspace.host.thinking, workspace.host.fast)
        } else {
            (current_model, current_thinking, current_fast)
        };
        let (next_session, next_tools, next_command_tools) = match build_kit_session(
            &workspace.host,
            &next_cwd,
            &workspace.transport,
            &workspace.provider_store,
            Arc::clone(&workspace.provider),
            &workspace.hook_runtime,
            &self.approval,
            &target_hub,
            store,
            compaction.clone(),
            current_model,
            has_existing,
            None,
            None,
            None,
            current_thinking,
            current_fast,
            steer_mode,
            follow_mode,
            parent_session,
            CancelToken::new(),
        )
        .await
        {
            Ok(built) => built,
            Err(err) => {
                if replaced_hub {
                    target_hub.shutdown().await;
                }
                return Err(err);
            }
        };

        *self
            .command_tool_names
            .get_mut()
            .unwrap_or_else(|e| e.into_inner()) = next_command_tools;
        if let Some(workspace) = replacement {
            *self
                .compaction_config
                .get_mut()
                .unwrap_or_else(|e| e.into_inner()) = compaction;
            self.workspace = workspace;
        }
        let (prev_tools, prev_hub) = {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            guard.session = Arc::clone(&next_session);
            guard.session_file = new_file.clone();
            guard.cwd = next_cwd;
            let prev_hub = if replaced_hub {
                Some(std::mem::replace(&mut guard.mcp_hub, target_hub))
            } else {
                None
            };
            let prev_tools = std::mem::replace(&mut guard.built_tools, Arc::new(next_tools));
            (prev_tools, prev_hub)
        };
        prev_tools.shutdown().await;
        if let Some(prev_hub) = prev_hub {
            prev_hub.shutdown().await;
        }

        self.queued_steering
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.queued_follow_up
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();

        Ok(json!({
            "cancelled": false,
            "session_id": next_session.session_id(),
            "session_file": new_file.map(|p| p.display().to_string()),
        }))
    }

    async fn handle_switch_session(
        &mut self,
        session_path: String,
    ) -> Result<serde_json::Value, String> {
        let mut result = self.handle_new_session(Some(session_path), None).await?;
        result["leaf_id"] = json!(self.current_session().leaf_id());
        Ok(result)
    }

    fn handle_fork(&self, entry_id: &str) -> Result<serde_json::Value, String> {
        let session = self.current_session();
        let from_leaf_id = session.leaf_id();
        session
            .fork_with_model_resolver(entry_id, |meta| {
                resolve_model_metadata(meta, &self.workspace.provider_store)
            })
            .map_err(|e| e.to_string())?;
        self.writer.send_json(&SessionEvent::Forked {
            from_leaf_id,
            to_leaf_id: entry_id.to_string(),
        });
        Ok(json!({
            "cancelled": false,
            "leaf_id": entry_id,
        }))
    }

    fn snapshot_state(&self, is_streaming: bool, is_compacting: bool) -> RpcStateData {
        let (session, session_file, cwd) = {
            let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            (
                Arc::clone(&guard.session),
                guard.session_file.clone(),
                guard.cwd.clone(),
            )
        };
        let pending_message_count = self
            .queued_steering
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .len()
            + self
                .queued_follow_up
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .len();
        let tools = session
            .resident_tool_definitions()
            .into_iter()
            .map(|t| t.name)
            .collect();
        let command_tools = self
            .command_tool_names
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let hook_count = self.workspace.hook_runtime.handler_count();

        RpcStateData {
            model: session.model(),
            thinking_level: session.thinking_level(),
            fast: session.fast(),
            is_streaming,
            is_compacting,
            steering_mode: session.steering_mode(),
            follow_up_mode: session.follow_up_mode(),
            session_file: session_file.map(|p| p.display().to_string()),
            session_id: session.session_id(),
            leaf_id: session.leaf_id(),
            cwd: cwd.display().to_string(),
            auto_compaction_enabled: session.compaction_config().enabled,
            message_count: session.messages().len(),
            pending_message_count,
            permission_mode: self.approval.permission_mode(),
            approval_enabled: self.approval.is_enabled(),
            tools,
            command_tools,
            hook_count,
        }
    }

    fn send_result(
        &self,
        id: Option<String>,
        command: &'static str,
        res: Result<serde_json::Value, String>,
    ) {
        match res {
            Ok(data) => self
                .writer
                .send_json(&RpcResponse::ok(id, command, Some(data))),
            Err(err) => self.writer.send_json(&RpcResponse::error(id, command, err)),
        }
    }

    fn send_result_opt(
        &self,
        id: Option<String>,
        command: &'static str,
        res: Result<Option<serde_json::Value>, String>,
    ) {
        match res {
            Ok(data) => self.writer.send_json(&RpcResponse::ok(id, command, data)),
            Err(err) => self.writer.send_json(&RpcResponse::error(id, command, err)),
        }
    }

    /// Run a single one-shot prompt (used by `jimu -p` / `--mode text` / `--mode json`).
    pub async fn run_oneshot(&self, prompt: String, mode: CliMode) -> Result<(), String> {
        let session = self.current_session();
        if session.model().id.trim().is_empty() {
            return Err(
                "No model configured. Pass --provider <id> -m <model>, or add models to ~/.jimu/providers.json."
                    .into(),
            );
        }
        if let Some(bg_prompt) = session.drain_background_prompt() {
            session.append_meta(bg_prompt);
        }

        let mut stream = session
            .prompt_parts_stream_owned(vec![ContentPart::Text(TextContent::plain(prompt))], false)
            .map_err(|e| e.to_string())?;

        let mut printed_any_text = false;
        let mut saw_abort = false;
        let mut last_stop_reason: Option<StopReason> = None;
        let mut last_error_message: Option<String> = None;
        let mut stream_error: Option<String> = None;

        while let Some(ev) = stream.next().await {
            match ev {
                KitEvent::Session(session_ev) => {
                    if mode == CliMode::Json {
                        self.writer.send_json(&session_ev);
                    }
                }
                KitEvent::Agent(agent_ev) => {
                    match &agent_ev {
                        AgentEvent::MessageEnd {
                            message: AgentMessage::Llm(Message::Assistant(a)),
                        } => {
                            if a.stop_reason == StopReason::Aborted {
                                saw_abort = true;
                            }
                            last_stop_reason = Some(a.stop_reason);
                            if a.error_message.is_some() {
                                last_error_message = a.error_message.clone();
                            }
                        }
                        AgentEvent::TurnEnd { message, .. } => {
                            last_stop_reason = Some(message.stop_reason);
                            last_error_message = message.error_message.clone();
                        }
                        _ => {}
                    }

                    match mode {
                        CliMode::Json => {
                            self.writer.send_json(&agent_ev);
                            flush_hook_errors(&self.workspace.hook_runtime, &self.writer);
                        }
                        CliMode::Text => {
                            if let AgentEvent::MessageUpdate {
                                assistant_message_event:
                                    AssistantMessageEvent::TextDelta { delta, .. },
                                ..
                            } = &agent_ev
                            {
                                use std::io::Write;
                                let mut stdout = std::io::stdout().lock();
                                let _ = stdout.write_all(delta.as_bytes());
                                let _ = stdout.flush();
                                printed_any_text = true;
                            }
                            for err in self.workspace.hook_runtime.take_errors() {
                                eprintln!("[jimu] hook error: {err}");
                            }
                        }
                        CliMode::Rpc | CliMode::Acp | CliMode::Tui => {}
                    }
                }
                KitEvent::Error(err) => {
                    if stream_error.is_none() {
                        stream_error = Some(err);
                    }
                }
            }
        }

        if mode == CliMode::Text && printed_any_text {
            use std::io::Write;
            let mut stdout = std::io::stdout().lock();
            let _ = stdout.write_all(b"\n");
            let _ = stdout.flush();
        } else if mode == CliMode::Json {
            let settled_aborted = if stream_error.is_some() {
                false
            } else {
                saw_abort
            };
            self.writer.send_json(&AgentSettledEvent::with_error(
                settled_aborted,
                stream_error.clone(),
            ));
        }

        if let Some(err_msg) = stream_error {
            return Err(err_msg);
        }
        if last_stop_reason == Some(StopReason::Error) {
            return Err(last_error_message.unwrap_or_else(|| "Model request failed".to_string()));
        }
        if saw_abort || last_stop_reason == Some(StopReason::Aborted) {
            return Err(last_error_message.unwrap_or_else(|| "Operation aborted".to_string()));
        }

        Ok(())
    }
}

#[allow(clippy::too_many_arguments)]
async fn build_kit_session(
    host: &HostConfig,
    cwd: &std::path::Path,
    transport: &Arc<dyn HttpTransport>,
    provider_store: &ProviderStore,
    provider: Arc<dyn StreamProvider>,
    hook_runtime: &Arc<HookRuntime>,
    approval: &Arc<RpcApprovalController>,
    mcp_hub: &McpHub,
    store: Arc<dyn SessionStore>,
    compaction: CompactionConfig,
    fallback_model: Model,
    should_restore_model: bool,
    cli_api_override: Option<ApiKind>,
    cli_base_url_override: Option<String>,
    cli_context_window_override: Option<u32>,
    thinking_level: jimu_ai::ThinkingLevel,
    fast: bool,
    steering_mode: QueueMode,
    follow_up_mode: QueueMode,
    parent_session: Option<String>,
    cancel: CancelToken,
) -> Result<(Arc<KitSession>, BuiltWorkspaceTools, Vec<String>), String> {
    let requested_model = fallback_model.clone();
    let mut cfg = host.session_options(fallback_model);
    cfg.store = Some(store);
    cfg.parent_session = parent_session;
    cfg.thinking_level = thinking_level;
    cfg.fast = fast;
    cfg.compaction = compaction;
    cfg.steering_mode = steering_mode;
    cfg.follow_up_mode = follow_up_mode;
    let enabled_builtins = Arc::new(
        jimu::tools::ALL_BUILTIN_TOOL_NAMES
            .iter()
            .filter(|name| host.tools.is_enabled(name))
            .map(|s| (*s).to_owned())
            .collect(),
    );
    cfg.middlewares.push(Arc::new(RpcApprovalMiddleware {
        controller: Arc::clone(approval),
        enabled_builtins,
        hook_overrides: hook_runtime.permission_overrides(),
    }));
    let opened = host.open_session(
        provider,
        cfg,
        jimu::session::SessionResources {
            cwd,
            transport,
            hook_runtime: Some(Arc::clone(hook_runtime)),
            has_mcp: !mcp_hub.is_empty(),
            additional_directories: &[],
            wrap_tool: None,
            web_fetch: None,
        },
    )?;
    let session = Arc::new(opened.session);
    let built_tools = opened.built_tools;
    let command_tool_names = opened.command_tool_names;
    {
        let weak = Arc::downgrade(&session);
        hook_runtime.bind_session(
            session.session_id(),
            Arc::new(move |reason| {
                if let Some(s) = weak.upgrade() {
                    s.follow_up_meta(format!("stop_hook_{}", Uuid::now_v7()), reason);
                }
            }),
        );
    }

    if let Err(err) = apply_session_model_on_open(
        &session,
        provider_store,
        &requested_model,
        should_restore_model,
        cli_api_override,
        cli_base_url_override,
        cli_context_window_override,
    ) {
        built_tools.shutdown().await;
        return Err(err);
    }

    if !mcp_hub.is_empty() {
        match mcp_hub.attach_to_session(&session, cancel).await {
            Ok(warnings) => {
                for warning in warnings {
                    eprintln!("warning: {warning}");
                }
            }
            Err(err) => {
                built_tools.shutdown().await;
                return Err(err.to_string());
            }
        }
    }

    Ok((session, built_tools, command_tool_names))
}
