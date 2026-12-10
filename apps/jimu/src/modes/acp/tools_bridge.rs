use crate::{
    acp::{
        edits::{self, Change},
        rpc::{CLIENT_TIMEOUT, Peer},
        schema::v1 as acp,
        session::Metadata,
        turn::content_block,
    },
    approval::{
        ApprovalBroker, ApprovalDecision, CachedApproval, ToolApprovalRequest, ToolPrepareOutcome,
    },
    tools::{PermissionMode, ToolPermissionClass, classify_tool_permission},
};
use jimu_agent::{
    AfterToolCallCtx, AgentTool, AgentToolResult, FinishTurnCtx, ToolExecutionMode,
    ToolProgressCallback,
};
use jimu_ai::{BoxFuture, CancelToken, ServerToolApproval, ToolDefinition};
use jimu_kit::SkillCatalog;
use jimu_tools::WebFetchTool;
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};
use url::Origin;

struct Call {
    fields: acp::ToolCallUpdateFields,
    changes: Vec<Change>,
    inside: bool,
    private_origin: Option<Origin>,
    ended: bool,
}

#[derive(Clone, PartialEq, Eq, Hash)]
enum Permission {
    Files,
    Execute,
    Tool(String),
}

pub(crate) struct Bridge {
    pub(crate) id: acp::SessionId,
    pub(crate) cwd: PathBuf,
    pub(crate) capabilities: acp::ClientCapabilities,
    pub(crate) peer: Arc<Peer>,
    pub(crate) mode: Arc<Mutex<PermissionMode>>,
    web_fetch: Option<Arc<WebFetchTool>>,
    env: crate::core::env::ResolvedEnv,
    roots: Vec<PathBuf>,
    skills: Mutex<SkillCatalog>,
    permissions: Mutex<HashMap<Permission, bool>>,
    calls: Mutex<HashMap<String, Call>>,
    builtins: Mutex<HashSet<String>>,
    turn: Mutex<Option<CancelToken>>,
}

impl Bridge {
    pub(crate) fn new(
        meta: &Metadata,
        env: crate::core::env::ResolvedEnv,
        capabilities: acp::ClientCapabilities,
        peer: Arc<Peer>,
        web_fetch: Option<Arc<WebFetchTool>>,
    ) -> Self {
        let roots = std::iter::once(&meta.cwd)
            .chain(&meta.additional_directories)
            .filter_map(|root| std::fs::canonicalize(root).ok())
            .collect();
        Self {
            id: meta.session_id.clone().into(),
            cwd: meta.cwd.clone(),
            env,
            capabilities,
            peer,
            web_fetch,
            roots,
            skills: Mutex::default(),
            mode: Arc::new(Mutex::new(meta.mode)),
            permissions: Mutex::default(),
            calls: Mutex::default(),
            builtins: Mutex::default(),
            turn: Mutex::default(),
        }
    }

    pub(crate) fn update(&self, update: acp::SessionUpdate) {
        self.peer.notify(
            "session/update",
            acp::SessionNotification::new(self.id.clone(), update),
        );
    }

    pub(crate) fn start_turn(&self, cancel: CancelToken) {
        self.calls.lock().unwrap_or_else(|e| e.into_inner()).clear();
        *self.turn.lock().unwrap_or_else(|e| e.into_inner()) = Some(cancel);
    }

    pub(crate) fn settle(&self) {
        for (id, call) in self.calls.lock().unwrap_or_else(|e| e.into_inner()).drain() {
            if !call.ended {
                self.tool_update(&id, call.fields.status(acp::ToolCallStatus::Failed));
            }
        }
        *self.turn.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }

    pub(crate) fn path(&self, path: impl AsRef<Path>) -> PathBuf {
        self.cwd.join(path)
    }

    pub(crate) fn is_inside_roots(&self, path: &Path) -> bool {
        let resolved = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        self.roots.iter().any(|root| resolved.starts_with(root))
    }

    pub(crate) fn update_skills(&self, catalog: SkillCatalog) {
        *self.skills.lock().unwrap_or_else(|e| e.into_inner()) = catalog;
    }

    pub(crate) fn is_skill_path(&self, path: &Path) -> bool {
        self.skills
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains_path(path)
    }

    pub(crate) async fn read_ide(
        &self,
        path: &Path,
        line: Option<u32>,
        limit: Option<u32>,
        cancel: &CancelToken,
    ) -> Option<Result<String, acp::Error>> {
        if !self.capabilities.fs.read_text_file {
            return None;
        }
        let request = acp::ReadTextFileRequest::new(self.id.clone(), path)
            .line(line)
            .limit(limit);
        Some(
            self.peer
                .request::<acp::ReadTextFileResponse>("fs/read_text_file", request, cancel)
                .await
                .map(|response| response.content),
        )
    }

    pub(crate) fn wrap(self: &Arc<Self>, tool: Arc<dyn AgentTool>) -> Arc<dyn AgentTool> {
        self.builtins
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(tool.definition().name);
        Arc::new(IdeTool {
            original: tool,
            bridge: self.clone(),
        })
    }

    fn is_builtin(&self, name: &str) -> bool {
        self.builtins
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(name)
    }

    fn permission_scope(&self, req: &ToolApprovalRequest<'_>) -> Result<Permission, String> {
        if let Some(custom) = req.custom_scope {
            return Ok(Permission::Tool(custom.to_owned()));
        }
        match req.permission_class {
            ToolPermissionClass::Edit if self.is_builtin(req.tool_name) => {
                let calls = self.calls.lock().unwrap_or_else(|e| e.into_inner());
                let Some(call) = calls.get(req.tool_call_id) else {
                    return Err("Tool call state missing.".into());
                };
                if call.inside {
                    Ok(Permission::Files)
                } else {
                    let mut targets: Vec<String> = call
                        .changes
                        .iter()
                        .map(|change| {
                            change
                                .target
                                .as_ref()
                                .unwrap_or(&change.path)
                                .to_string_lossy()
                                .into_owned()
                        })
                        .collect();
                    targets.sort();
                    Ok(Permission::Tool(format!("files:{}", json!(targets))))
                }
            }
            ToolPermissionClass::Execute if self.is_builtin(req.tool_name) => {
                Ok(Permission::Execute)
            }
            _ => Ok(Permission::Tool(req.tool_name.to_owned())),
        }
    }

    fn remote_scope(request: &ServerToolApproval) -> Permission {
        Permission::Tool(format!(
            "remote:{}",
            json!([request.endpoint, request.server_label, request.name])
        ))
    }

    async fn prompt_client_permission(
        &self,
        id: &str,
        scope: Permission,
        cancel: &CancelToken,
    ) -> Result<(), String> {
        let fields = self
            .calls
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(id)
            .map(|call| call.fields.clone())
            .ok_or_else(|| "Tool call state missing.".to_owned())?;
        let options = vec![
            acp::PermissionOption::new(
                "allow_once",
                "Allow once",
                acp::PermissionOptionKind::AllowOnce,
            ),
            acp::PermissionOption::new(
                "allow_always",
                "Always allow",
                acp::PermissionOptionKind::AllowAlways,
            ),
            acp::PermissionOption::new(
                "reject_once",
                "Deny once",
                acp::PermissionOptionKind::RejectOnce,
            ),
            acp::PermissionOption::new(
                "reject_always",
                "Always deny",
                acp::PermissionOptionKind::RejectAlways,
            ),
        ];
        let request = acp::RequestPermissionRequest::new(
            self.id.clone(),
            acp::ToolCallUpdate::new(id.to_owned(), fields),
            options,
        );
        let response = self
            .peer
            .request::<acp::RequestPermissionResponse>(
                "session/request_permission",
                request,
                cancel,
            )
            .await
            .map_err(|_| {
                if cancel.is_cancelled() {
                    "Operation cancelled.".to_owned()
                } else {
                    "Permission was not granted.".to_owned()
                }
            })?;
        if cancel.is_cancelled() {
            return Err("Operation cancelled.".into());
        }
        match response.outcome {
            acp::RequestPermissionOutcome::Cancelled => {
                if let Some(turn) = self.turn.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
                    turn.cancel();
                }
                cancel.cancel();
                Err("Operation cancelled.".into())
            }
            acp::RequestPermissionOutcome::Selected(choice) => match choice.option_id.0.as_ref() {
                "allow_once" => Ok(()),
                "allow_always" => {
                    self.permissions
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .insert(scope, true);
                    Ok(())
                }
                "reject_always" => {
                    self.permissions
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .insert(scope, false);
                    Err("Permission was denied.".into())
                }
                _ => Err("Permission was denied.".into()),
            },
            _ => Err("Permission was not granted.".into()),
        }
    }

    fn begin(&self, id: &str, name: &str, args: &Value, changes: Vec<Change>, inside: bool) {
        let (name, args) = delegated(name, args, &Value::Null);
        let (kind, title) = presentation(name);
        let content: Vec<_> = changes.iter().map(Change::diff).collect();
        let mut locations: Vec<_> = changes.iter().map(Change::location).collect();
        if locations.is_empty()
            && let Some(path) = args.get("path").and_then(Value::as_str)
        {
            locations.push(acp::ToolCallLocation::new(self.path(path)));
        }
        let call = acp::ToolCall::new(id.to_owned(), title)
            .name(name.to_owned())
            .kind(kind)
            .status(acp::ToolCallStatus::Pending)
            .content(content.clone())
            .locations(locations.clone())
            .raw_input(args.clone());
        let fields = acp::ToolCallUpdateFields::new()
            .title(title.to_string())
            .name(name.to_owned())
            .kind(kind)
            .status(acp::ToolCallStatus::Pending)
            .content(content)
            .locations(locations)
            .raw_input(args.clone());
        self.calls.lock().unwrap_or_else(|e| e.into_inner()).insert(
            id.into(),
            Call {
                fields,
                changes,
                inside,
                private_origin: None,
                ended: false,
            },
        );
        self.update(acp::SessionUpdate::ToolCall(call));
    }

    fn tool_update(&self, id: &str, fields: acp::ToolCallUpdateFields) {
        self.update(acp::SessionUpdate::ToolCallUpdate(
            acp::ToolCallUpdate::new(id.to_owned(), fields),
        ));
    }

    fn progress(&self, id: &str, result: &AgentToolResult) {
        if let Some(call) = self.calls.lock().unwrap_or_else(|e| e.into_inner()).get(id)
            && !call.ended
            && call.fields.content.as_ref().is_none_or(Vec::is_empty)
        {
            let content: Vec<_> = result
                .content
                .iter()
                .map(|part| acp::ToolCallContent::Content(acp::Content::new(content_block(part))))
                .collect();
            self.tool_update(
                id,
                acp::ToolCallUpdateFields::new()
                    .status(acp::ToolCallStatus::InProgress)
                    .content(content),
            );
        }
    }

    fn finish(&self, id: &str, result: &AgentToolResult) {
        if let Some(call) = self
            .calls
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_mut(id)
        {
            if call.ended {
                return;
            }
            call.ended = true;
            let mut fields = call
                .fields
                .clone()
                .status(if result.is_error {
                    acp::ToolCallStatus::Failed
                } else {
                    acp::ToolCallStatus::Completed
                })
                .raw_output(
                    result
                        .structured_content
                        .clone()
                        .unwrap_or_else(|| json!(result.content)),
                );
            if fields.content.as_ref().is_none_or(Vec::is_empty) {
                let content: Vec<_> = result
                    .content
                    .iter()
                    .map(|part| {
                        acp::ToolCallContent::Content(acp::Content::new(content_block(part)))
                    })
                    .collect();
                fields = fields.content(content);
            }
            self.tool_update(id, fields);
        }
    }

    async fn terminal(
        &self,
        id: &str,
        args: &Value,
        cancel: &CancelToken,
    ) -> Result<AgentToolResult, String> {
        let command = args
            .get("command")
            .and_then(Value::as_str)
            .filter(|command| !command.trim().is_empty() && !command.contains('\0'))
            .ok_or("A shell command is required.")?;
        let cwd = args
            .get("cwd")
            .and_then(Value::as_str)
            .map_or_else(|| self.cwd.clone(), |path| self.path(path));
        let shell = Shell::default();
        let timeout = args
            .get("timeout_ms")
            .and_then(|value| {
                value.as_u64().or_else(|| {
                    value
                        .as_f64()
                        .filter(|v| v.is_finite() && *v >= 0.0)
                        .map(|v| v.round() as u64)
                })
            })
            .map_or(Duration::from_secs(120), |ms| {
                Duration::from_millis(ms.clamp(1, 86_400_000))
            });
        if cancel.is_cancelled() {
            return Err("Operation cancelled.".into());
        }
        let create = acp::CreateTerminalRequest::new(self.id.clone(), shell.program)
            .env(vec![acp::EnvVariable::new(
                "AI_AGENT",
                self.env.get("AI_AGENT").unwrap_or("jimu"),
            )])
            .args(vec![shell.flag.into(), command.into()])
            .cwd(cwd)
            .output_byte_limit(1_048_576);
        // Obtain the terminal ID even if the turn is cancelled during creation, so we can release it.
        let cleanup = CancelToken::new();
        let terminal = self
            .peer
            .request::<acp::CreateTerminalResponse>("terminal/create", create, &cleanup)
            .await
            .map_err(|_| "The editor could not start a terminal.")?
            .terminal_id;
        let mut terminal_guard =
            TerminalCleanupGuard::new(self.peer.clone(), self.id.clone(), terminal.clone());
        let content = vec![acp::ToolCallContent::Terminal(acp::Terminal::new(
            terminal.clone(),
        ))];
        if let Some(call) = self
            .calls
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_mut(id)
        {
            call.fields.content = Some(content.clone());
        }
        self.tool_update(
            id,
            acp::ToolCallUpdateFields::new()
                .status(acp::ToolCallStatus::InProgress)
                .content(content),
        );
        let wait = acp::WaitForTerminalExitRequest::new(self.id.clone(), terminal.clone());
        let status = self
            .peer
            .request_with_timeout::<acp::WaitForTerminalExitResponse>(
                "terminal/wait_for_exit",
                wait,
                cancel,
                timeout,
            )
            .await;
        let release = acp::ReleaseTerminalRequest::new(self.id.clone(), terminal.clone());
        let kill = acp::KillTerminalRequest::new(self.id.clone(), terminal.clone());
        if self.peer.closed.is_cancelled() {
            terminal_guard.disarm();
            self.peer.send_cleanup("terminal/kill", kill);
            self.peer.send_cleanup("terminal/release", release);
            return Ok(AgentToolResult::error("Command cancelled."));
        }
        if status.is_err() {
            let _ = self
                .peer
                .request_with_timeout::<acp::KillTerminalResponse>(
                    "terminal/kill",
                    kill,
                    &cleanup,
                    Duration::from_secs(5),
                )
                .await;
        }
        let output = self
            .peer
            .request_with_timeout::<acp::TerminalOutputResponse>(
                "terminal/output",
                acp::TerminalOutputRequest::new(self.id.clone(), terminal),
                &cleanup,
                Duration::from_secs(5),
            )
            .await;
        terminal_guard.disarm();
        if self.peer.closed.is_cancelled() {
            self.peer.send_cleanup("terminal/release", release);
        } else {
            let _ = self
                .peer
                .request_with_timeout::<acp::ReleaseTerminalResponse>(
                    "terminal/release",
                    release,
                    &cleanup,
                    Duration::from_secs(5),
                )
                .await;
        }
        let raw_text = output
            .as_ref()
            .map(|output| output.output.as_str())
            .unwrap_or_default();
        let trunc = jimu_tools::truncate_tail_spillover(
            raw_text,
            jimu_tools::DEFAULT_MAX_OUTPUT_BYTES,
            jimu_tools::DEFAULT_MAX_OUTPUT_LINES,
        );
        let text = trunc.text.as_str();
        if cancel.is_cancelled() {
            return Ok(AgentToolResult::error(format!(
                "Command cancelled.\n{text}"
            )));
        }
        let exit = match status {
            Ok(status) => status.exit_status,
            Err(error) => {
                let message = if error.code == acp::ErrorCode::from(CLIENT_TIMEOUT) {
                    "Command timed out."
                } else {
                    "Command did not finish."
                };
                return Ok(AgentToolResult::error(format!("{message}\n{text}")));
            }
        };
        let mut result = AgentToolResult::text(format!(
            "Exit code: {}{}\n{text}",
            exit.exit_code
                .map_or_else(|| "none".into(), |code| code.to_string()),
            exit.signal
                .map_or_else(String::new, |signal| format!(" ({signal})"))
        ));
        result.is_error = exit.exit_code != Some(0) || output.is_err();
        if !trunc.truncated && output.is_ok_and(|output| output.truncated) {
            result
                .content
                .push(jimu_ai::ContentPart::Text(jimu_ai::TextContent::plain(
                    "Output was truncated.",
                )));
        }
        Ok(result)
    }
}

struct TerminalCleanupGuard {
    peer: Arc<Peer>,
    session_id: acp::SessionId,
    terminal_id: Option<acp::TerminalId>,
}

impl TerminalCleanupGuard {
    fn new(peer: Arc<Peer>, session_id: acp::SessionId, terminal_id: acp::TerminalId) -> Self {
        Self {
            peer,
            session_id,
            terminal_id: Some(terminal_id),
        }
    }

    fn disarm(&mut self) {
        self.terminal_id = None;
    }
}

impl Drop for TerminalCleanupGuard {
    fn drop(&mut self) {
        let Some(terminal_id) = self.terminal_id.take() else {
            return;
        };
        let peer = self.peer.clone();
        let session_id = self.session_id.clone();
        let kill = acp::KillTerminalRequest::new(session_id.clone(), terminal_id.clone());
        let release = acp::ReleaseTerminalRequest::new(session_id, terminal_id);
        if peer.closed.is_cancelled() {
            peer.send_cleanup("terminal/kill", kill);
            peer.send_cleanup("terminal/release", release);
            return;
        }
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                let cleanup = CancelToken::new();
                let _ = peer
                    .request_with_timeout::<acp::KillTerminalResponse>(
                        "terminal/kill",
                        kill,
                        &cleanup,
                        Duration::from_secs(5),
                    )
                    .await;
                let _ = peer
                    .request_with_timeout::<acp::ReleaseTerminalResponse>(
                        "terminal/release",
                        release,
                        &cleanup,
                        Duration::from_secs(5),
                    )
                    .await;
            });
        } else {
            peer.send_cleanup("terminal/kill", kill);
            peer.send_cleanup("terminal/release", release);
        }
    }
}

struct Shell {
    program: &'static str,
    flag: &'static str,
}
impl Default for Shell {
    fn default() -> Self {
        if cfg!(windows) {
            Self {
                program: "cmd",
                flag: "/C",
            }
        } else {
            Self {
                program: "/bin/sh",
                flag: "-lc",
            }
        }
    }
}

struct IdeTool {
    original: Arc<dyn AgentTool>,
    bridge: Arc<Bridge>,
}

impl AgentTool for IdeTool {
    fn definition(&self) -> ToolDefinition {
        self.original.definition()
    }
    fn execution_mode(&self) -> ToolExecutionMode {
        self.original.execution_mode()
    }
    fn execute(
        &self,
        id: String,
        args: Value,
        cancel: CancelToken,
        on_update: ToolProgressCallback,
    ) -> BoxFuture<'_, Result<AgentToolResult, String>> {
        Box::pin(async move {
            let name = self.definition().name;
            match name.as_str() {
                "read" if self.bridge.capabilities.fs.read_text_file => {
                    let path = self.bridge.path(edits::string_arg(&args, "path")?);
                    let is_image =
                        path.extension()
                            .and_then(|ext| ext.to_str())
                            .is_some_and(|ext| {
                                matches!(
                                    ext.to_ascii_lowercase().as_str(),
                                    "png" | "jpg" | "jpeg" | "gif" | "webp"
                                )
                            })
                            || jimu_tools::ReadTool::is_image_file(&path);
                    let number = |field: &str| {
                        args[field]
                            .as_u64()
                            .and_then(|value| u32::try_from(value).ok())
                    };
                    if !is_image
                        && let Some(result) = self
                            .bridge
                            .read_ide(&path, number("offset"), number("limit"), &cancel)
                            .await
                    {
                        match result {
                            Ok(content) => {
                                let clipped: String = content
                                    .lines()
                                    .map(|line| {
                                        if line.len() > 2_000 && line.chars().nth(2_000).is_some() {
                                            let total = line.chars().count();
                                            let cut = line
                                                .char_indices()
                                                .nth(2_000)
                                                .map_or(line.len(), |(idx, _)| idx);
                                            format!(
                                                "{} ... [line truncated, {total} chars]",
                                                &line[..cut]
                                            )
                                        } else {
                                            line.to_owned()
                                        }
                                    })
                                    .collect::<Vec<_>>()
                                    .join("\n");
                                let trunc = jimu_tools::truncate_head(
                                    &clipped,
                                    jimu_tools::DEFAULT_MAX_OUTPUT_BYTES,
                                    jimu_tools::DEFAULT_MAX_OUTPUT_LINES,
                                );
                                return Ok(AgentToolResult::text(trunc.text));
                            }
                            Err(_) if cancel.is_cancelled() => {
                                return Err("Operation cancelled.".into());
                            }
                            Err(_) if self.bridge.is_skill_path(&path) => {
                                // Fallback to local workspace read when the client rejects reading
                                // a discovered skill outside its workspace roots (e.g. symlinked skills).
                            }
                            Err(err) => return Err(err.message),
                        }
                    }
                }
                "write" | "edit" => {
                    let changes = self
                        .bridge
                        .calls
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .get_mut(&id)
                        .map(|call| std::mem::take(&mut call.changes))
                        .ok_or("The edit was not approved.")?;
                    return edits::apply(&self.bridge, &changes, &cancel).await;
                }
                "web_fetch" => {
                    let origin = self
                        .bridge
                        .calls
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .get_mut(&id)
                        .and_then(|call| call.private_origin.take());
                    if let (Some(origin), Some(tool)) = (origin, &self.bridge.web_fetch) {
                        return tool
                            .as_ref()
                            .clone()
                            .with_private_origin(origin)
                            .execute(id, args, cancel, on_update)
                            .await;
                    }
                }
                "exec_command"
                    if self.bridge.capabilities.terminal
                        && !self.bridge.env.requires_host_shell()
                        && !args["tty"].as_bool().unwrap_or(false)
                        && !args["background"].as_bool().unwrap_or(false)
                        && args.get("yield_time_ms").is_none() =>
                {
                    return self.bridge.terminal(&id, &args, &cancel).await;
                }
                _ => {}
            }
            let bridge = self.bridge.clone();
            let progress_id = id.clone();
            let progress = Arc::new(move |result: AgentToolResult| {
                bridge.progress(&progress_id, &result);
                on_update(result);
            });
            self.original.execute(id, args, cancel, progress).await
        })
    }
}

impl ApprovalBroker for Bridge {
    fn prepare_tool<'a>(
        &'a self,
        tool_call_id: &'a str,
        tool_name: &'a str,
        args: &'a Value,
        mode: PermissionMode,
        cancel: CancelToken,
    ) -> BoxFuture<'a, ToolPrepareOutcome> {
        Box::pin(async move {
            let is_edit = classify_tool_permission(tool_name) == ToolPermissionClass::Edit
                && self.is_builtin(tool_name);
            if mode == PermissionMode::Plan || !is_edit {
                self.begin(tool_call_id, tool_name, args, Vec::new(), true);
                return ToolPrepareOutcome::default();
            }
            let (changes, abort_reason) = match edits::preview(self, tool_name, args, &cancel).await
            {
                Ok(changes) => (changes, None),
                Err(error) => (Vec::new(), Some(error)),
            };
            let inside = changes.iter().all(|change| {
                change
                    .target
                    .as_ref()
                    .is_some_and(|target| self.roots.iter().any(|root| target.starts_with(root)))
            });
            self.begin(tool_call_id, tool_name, args, changes, inside);
            ToolPrepareOutcome {
                abort_reason,
                allow_auto_accept_edit: Some(inside),
            }
        })
    }

    fn check_cached_approval(&self, req: &ToolApprovalRequest<'_>) -> Option<CachedApproval> {
        let scope = self.permission_scope(req).ok()?;
        let allowed = self
            .permissions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&scope)
            .copied()?;
        Some(if allowed {
            CachedApproval::Allow
        } else {
            CachedApproval::Deny
        })
    }

    fn check_cached_server_approval(&self, request: &ServerToolApproval) -> Option<CachedApproval> {
        let scope = Self::remote_scope(request);
        let allowed = self
            .permissions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&scope)
            .copied()?;
        Some(if allowed {
            CachedApproval::Allow
        } else {
            CachedApproval::Deny
        })
    }

    fn approve_tool<'a>(
        &'a self,
        req: ToolApprovalRequest<'a>,
        cancel: CancelToken,
    ) -> BoxFuture<'a, ApprovalDecision> {
        Box::pin(async move {
            let scope = match self.permission_scope(&req) {
                Ok(scope) => scope,
                Err(reason) => {
                    return ApprovalDecision::Deny {
                        reason: Some(reason),
                        interrupt: false,
                    };
                }
            };
            match self
                .prompt_client_permission(req.tool_call_id, scope, &cancel)
                .await
            {
                Ok(()) => ApprovalDecision::Allow,
                Err(reason) => ApprovalDecision::Deny {
                    reason: Some(reason),
                    interrupt: false,
                },
            }
        })
    }

    fn approve_server_tool<'a>(
        &'a self,
        request: &'a ServerToolApproval,
        _parsed_args: &'a Value,
        cancel: CancelToken,
    ) -> BoxFuture<'a, bool> {
        Box::pin(async move {
            let scope = Self::remote_scope(request);
            self.prompt_client_permission(&request.id, scope, &cancel)
                .await
                .is_ok()
        })
    }

    fn post_approval_check<'a>(
        &'a self,
        tool_call_id: &'a str,
        tool_name: &'a str,
        args: &'a Value,
        hook_allowed: bool,
        cancel: CancelToken,
    ) -> BoxFuture<'a, Result<Option<String>, String>> {
        Box::pin(async move {
            let Some(web_fetch) = self.web_fetch.as_ref().filter(|_| tool_name == "web_fetch")
            else {
                return Ok(None);
            };
            let url = args["url"]
                .as_str()
                .ok_or_else(|| "Enter an HTTP or HTTPS URL".to_owned())?;
            let Some(origin) = web_fetch
                .private_origin(url, &cancel)
                .await
                .map_err(|error| error.to_string())?
            else {
                return Ok(None);
            };
            {
                let mut calls = self.calls.lock().unwrap_or_else(|e| e.into_inner());
                let call = calls
                    .get_mut(tool_call_id)
                    .ok_or_else(|| "Tool call state missing.".to_owned())?;
                call.private_origin = Some(origin.clone());
            }
            Ok((!hook_allowed).then(|| format!("web_fetch:{}", origin.ascii_serialization())))
        })
    }

    fn on_tool_approved(&self, tool_call_id: &str, _tool_name: &str) {
        self.tool_update(
            tool_call_id,
            acp::ToolCallUpdateFields::new().status(acp::ToolCallStatus::InProgress),
        );
    }

    fn on_tool_denied(&self, tool_call_id: &str, _tool_name: &str, reason: &str) {
        self.finish(tool_call_id, &AgentToolResult::error(reason));
    }

    fn on_server_tool_begin(&self, request: &ServerToolApproval, parsed_args: &Value) {
        let name = format!("{} / {}", request.server_label, request.name);
        self.begin(&request.id, &name, parsed_args, Vec::new(), false);
    }

    fn on_server_tool_end(
        &self,
        request: &ServerToolApproval,
        allowed: bool,
        reason: Option<&str>,
    ) {
        let result = if allowed {
            AgentToolResult::text("")
        } else {
            AgentToolResult::error(reason.unwrap_or("Permission was denied."))
        };
        self.finish(&request.id, &result);
    }

    fn on_after_tool_call(&self, ctx: &AfterToolCallCtx<'_>) {
        let id = &ctx.tool_call.id;
        if !self
            .calls
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains_key(id)
        {
            let (name, args) = delegated(&ctx.tool_call.name, ctx.args, &ctx.result.details);
            self.begin(id, name, args, Vec::new(), false);
        }
        self.finish(id, ctx.result);
    }

    fn on_finish_turn(&self, ctx: &FinishTurnCtx<'_>) {
        // Validation failures are produced before the before-tool middleware runs.
        for result in ctx.tool_results {
            if !self
                .calls
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .contains_key(&result.tool_call_id)
                && let Some(call) = ctx
                    .assistant_message
                    .tool_calls()
                    .into_iter()
                    .find(|call| call.id == result.tool_call_id)
            {
                self.begin(
                    &call.id,
                    &call.name,
                    &Value::Object(call.arguments.clone()),
                    Vec::new(),
                    false,
                );
            }
            let mut completed = AgentToolResult::text("");
            completed.content.clone_from(&result.content);
            completed.is_error = result.is_error;
            self.finish(&result.tool_call_id, &completed);
        }
    }
}

pub(crate) fn delegated<'a>(
    name: &'a str,
    args: &'a Value,
    details: &'a Value,
) -> (&'a str, &'a Value) {
    let delegated = &details["delegated_tool"];
    if let Some(name) = delegated["name"].as_str() {
        return (name, &delegated["arguments"]);
    }
    if name == "call_tool"
        && let Some(name) = args["name"].as_str()
    {
        return (name, &args["arguments"]);
    }
    (name, args)
}

pub(crate) fn presentation(name: &str) -> (acp::ToolKind, &str) {
    use acp::ToolKind::*;
    match name {
        "read" => (Read, "Read file"),
        "find" | "grep" => (Search, "Search workspace"),
        "write" => (Edit, "Write file"),
        "edit" => (Edit, "Edit file"),
        "exec_command" => (Execute, "Run command"),
        "write_stdin" => (Execute, "Send terminal input"),
        "monitor" => (Execute, "Monitor command"),
        "web_fetch" => (Fetch, "Open webpage"),
        "tool_search" => (Search, "Find tools"),
        "exec" => (Execute, "Run tools"),
        _ => (Other, name),
    }
}
