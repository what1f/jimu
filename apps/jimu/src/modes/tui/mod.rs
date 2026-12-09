//! Interactive terminal UI host (`--features tui`), built on the shared [`HostConfig`]
//! assembly pipeline used across TUI, ACP, RPC, and one-shot (`-p`) modes.

pub mod status_line;
pub mod themes;
use crate::session::HostConnections;
use crate::{
    config::save_preference,
    hooks::{HookPermissionOverride, HookRuntime, PermissionRequestDecision},
    providers::{clamp_thinking_level_for_model, model_key},
    session::{
        BuiltWorkspaceTools, HostConfig, SessionOpenOverrides, apply_session_model_on_open,
        canonical_jsonl_path, paths_same_dir, reload_session_extensions,
        resolve_existing_session_cwd, resolve_model_metadata, scan_session_records,
        update_session_title,
    },
    tools::{
        PermissionMode, ToolPermissionClass, classify_tool_permission, tool_requires_approval,
    },
    tui::status_line::{
        ModelTokenUsage, StatusLinePerformance, StatusLineRunner, StatusLineSnapshot,
    },
};
use jimu_agent::{AgentMiddleware, BeforeToolCallCtx, BeforeToolCallResult};
use jimu_ai::{BoxFuture, CancelToken};
use jimu_kit::KitSession;
#[cfg(not(target_os = "ios"))]
use jimu_kit::SkillWatcher;
use jimu_session::{JsonlSessionStore, SessionStore};
#[cfg(not(target_os = "ios"))]
use jimu_tools::{MonitorManager, ProcessSessionManager};
use jimu_tui::{
    app::{ResumeCommandProvider, ScreenMode, TuiApp, TuiAppConfig},
    engine::{
        terminal::osc7577::{ProgramResumeCommand, resolve_executable_arg0},
        theme::{ThemeKind, ThemeOverrides},
    },
    harness::{
        BoxFuture as TuiBoxFuture, ChromeConfig, ChromeSlots, ChromeState, CompletionItem, McpCap,
        McpServerSummary, NoticeLevel, PermissionModeCap, PermissionModeOption, PixelArtLogo,
        RewindFilter, SessionOption, SlashCommand, SlashContext, TuiController, WelcomeBrandLogo,
    },
    jimu::{JimuApprovalMiddleware, JimuHarness, JimuInteractionSink, JimuSessionController},
};
use ratatui::{style::Color, text::Line};
use std::{
    collections::{BTreeMap, HashSet},
    ffi::OsString,
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, RwLock},
    time::Instant,
};
use themes::discover_custom_themes;
use uuid::Uuid;

/// Launch configuration for interactive TUI mode, embedding [`HostConfig`] so TUI, ACP, RPC,
/// and `-p` share one model, auth, tool, MCP, skill, instruction, and session pipeline.
#[derive(Clone)]
pub struct TuiLaunchConfig {
    pub host: HostConfig,
    pub session_file: Option<PathBuf>,
    pub continue_last: bool,
    pub open_resume_picker: bool,
    pub initial_prompt: Option<String>,
    pub executable_arg0: Option<OsString>,
    pub osc7577_token: Option<String>,
    pub resume_passthrough_args: Vec<String>,
    pub resume_initial_model_args: Vec<String>,
}

/// Bundled Retina inline PNG of the finalized `JM` building-block emblem (`assets/logo-inline.png`),
/// paired with a crisp 4-row half-block lowercase `jimu` fallback for plain/SSH/tmux terminals.
fn jimu_welcome_logo() -> WelcomeBrandLogo {
    const LOGO_INLINE_PNG: &[u8] = include_bytes!("../../../../../assets/logo-inline.png");
    WelcomeBrandLogo {
        inline_png: Some(Arc::from(LOGO_INLINE_PNG)),
        inline_size: Some((357, 256)),
        pixel_art: Some(PixelArtLogo {
            rows: vec![
                "...AA..WW..................".into(),
                "...AA..WW..................".into(),
                "...........................".into(),
                "...WW..WW..WWWWWWW...WW..WW".into(),
                "...WW..WW..WWWWWWWW..WW..WW".into(),
                "...WW..WW..WW.WW.WW..WW..WW".into(),
                "WWWWW..WW..WW.WW.WW...WWWWW".into(),
                "WWWW.......................".into(),
            ],
            palette: vec![
                ('A', Color::Rgb(229, 177, 115), Color::Rgb(186, 118, 48)),
                ('W', Color::Rgb(241, 238, 232), Color::Rgb(30, 29, 27)),
            ],
            replaces_title: true,
        }),
    }
}

impl McpCap for TuiSessionManager {
    fn list_mcp_servers(&self) -> Vec<McpServerSummary> {
        self.connections()
            .mcp_hub
            .summaries()
            .into_iter()
            .map(|(name, tool_count)| McpServerSummary {
                name,
                status: "●".into(),
                tool_count,
            })
            .collect()
    }
}

struct SharedPermissionMode {
    mode: Arc<Mutex<PermissionMode>>,
    jimu_home: PathBuf,
    hook_runtime: Arc<HookRuntime>,
}

impl PermissionModeCap for SharedPermissionMode {
    fn current_mode(&self) -> String {
        self.mode
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_str()
            .to_owned()
    }

    fn available_modes(&self) -> Vec<PermissionModeOption> {
        PermissionMode::ALL
            .iter()
            .map(|m| PermissionModeOption {
                id: m.as_str().to_owned(),
                description: m.description().to_owned(),
            })
            .collect()
    }

    fn set_mode(&self, mode: &str) -> Result<(), String> {
        let parsed = PermissionMode::parse(mode)?;
        *self.mode.lock().unwrap_or_else(|e| e.into_inner()) = parsed;
        self.hook_runtime.set_permission_mode(parsed.as_str());
        let _ = save_preference(
            &self.jimu_home,
            None,
            "permission_mode",
            parsed.as_str().to_owned(),
        );
        Ok(())
    }
}

/// Per-session permission middleware supporting live `/permissions` and `Shift+Tab` switching
/// while keeping "always allow" grants scoped to the active session.
struct DynamicPermissionMiddleware {
    mode: Arc<Mutex<PermissionMode>>,
    enabled_builtins: Arc<HashSet<String>>,
    hook_runtime: Arc<HookRuntime>,
    approval: JimuApprovalMiddleware,
}

impl DynamicPermissionMiddleware {
    fn new(
        mode: Arc<Mutex<PermissionMode>>,
        enabled_builtins: Arc<HashSet<String>>,
        hook_runtime: Arc<HookRuntime>,
        sink: JimuInteractionSink,
    ) -> Self {
        let approval = JimuApprovalMiddleware::new(sink, |_| true);
        Self {
            mode,
            enabled_builtins,
            hook_runtime,
            approval,
        }
    }

    fn needs_approval(&self, ctx: &BeforeToolCallCtx<'_>) -> bool {
        match self
            .hook_runtime
            .permission_overrides()
            .take(&ctx.tool_call.id)
        {
            Some(HookPermissionOverride::Allow) => false,
            Some(HookPermissionOverride::Ask) => true,
            None => {
                let current = *self.mode.lock().unwrap_or_else(|e| e.into_inner());
                let name = ctx.tool_call.name.as_str();
                if matches!(classify_tool_permission(name), ToolPermissionClass::Gateway) {
                    false
                } else if self.enabled_builtins.contains(name) {
                    tool_requires_approval(name, current)
                } else {
                    !matches!(current, PermissionMode::BypassPermissions)
                }
            }
        }
    }
}

impl AgentMiddleware for DynamicPermissionMiddleware {
    fn approve_server_tool<'a>(
        &'a self,
        request: &'a jimu_ai::ServerToolApproval,
        cancel: CancelToken,
    ) -> BoxFuture<'a, Option<bool>> {
        Box::pin(async move {
            let input = serde_json::from_str::<serde_json::Value>(&request.arguments)
                .unwrap_or_else(|_| serde_json::Value::String(request.arguments.clone()));
            match self
                .hook_runtime
                .run_permission_request(&request.name, &request.id, &input, cancel.clone())
                .await
            {
                PermissionRequestDecision::Allow { .. } => return Some(true),
                PermissionRequestDecision::Deny { .. } => return Some(false),
                PermissionRequestDecision::Ask => {}
            }
            self.hook_runtime
                .run_notification(
                    "permission_prompt",
                    &format!(
                        "Approval required for remote tool `{} / {}`",
                        request.server_label, request.name
                    ),
                    Some("Permission Required"),
                    cancel.clone(),
                )
                .await;
            self.approval.approve_server_tool(request, cancel).await
        })
    }

    fn before_tool_call<'a>(
        &'a self,
        ctx: BeforeToolCallCtx<'a>,
        cancel: CancelToken,
    ) -> BoxFuture<'a, Option<BeforeToolCallResult>> {
        Box::pin(async move {
            if !self.needs_approval(&ctx) {
                return None;
            }
            match self
                .hook_runtime
                .run_permission_request(
                    &ctx.tool_call.name,
                    &ctx.tool_call.id,
                    ctx.args,
                    cancel.clone(),
                )
                .await
            {
                PermissionRequestDecision::Allow { updated_input } => {
                    return updated_input.map(|args| BeforeToolCallResult {
                        block: false,
                        reason: None,
                        terminate: false,
                        args_override: Some(args),
                    });
                }
                PermissionRequestDecision::Deny { message, interrupt } => {
                    return Some(BeforeToolCallResult {
                        block: true,
                        reason: Some(message),
                        terminate: interrupt,
                        args_override: None,
                    });
                }
                PermissionRequestDecision::Ask => {}
            }
            self.hook_runtime
                .run_notification(
                    "permission_prompt",
                    &format!("Approval required for tool `{}`", ctx.tool_call.name),
                    Some("Permission Required"),
                    cancel.clone(),
                )
                .await;
            self.approval.before_tool_call(ctx, cancel).await
        })
    }
}

struct CachedUsageSummary {
    session_id: String,
    entry_count: usize,
    summary: jimu_kit::SessionUsageSummary,
}

struct DynamicChromeSlots {
    active_session: Arc<RwLock<Arc<KitSession>>>,
    transcript_path: Arc<RwLock<Option<PathBuf>>>,
    project_dir: PathBuf,
    started_at: Instant,
    status_line_runner: Arc<RwLock<Option<StatusLineRunner>>>,
    usage_cache: std::sync::Mutex<Option<CachedUsageSummary>>,
}

impl DynamicChromeSlots {
    fn session_usage_summary(&self, session: &KitSession) -> jimu_kit::SessionUsageSummary {
        let session_id = session.session_id();
        let entry_count = session.entry_count();
        let mut cache = self.usage_cache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(cached) = cache.as_ref()
            && cached.session_id == session_id
            && cached.entry_count == entry_count
        {
            return cached.summary.clone();
        }
        let summary = session.usage_summary();
        *cache = Some(CachedUsageSummary {
            session_id,
            entry_count,
            summary: summary.clone(),
        });
        summary
    }

    fn build_status_line_snapshot(&self, state: &ChromeState<'_>) -> StatusLineSnapshot {
        let session = self
            .active_session
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let model = session.model();
        let usage_summary = self.session_usage_summary(&session);
        let transcript_path = self
            .transcript_path
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default();
        let (context_window_size, used_percentage) = match state.context {
            Some(ctx) => (u64::from(ctx.context_window), ctx.used_percent()),
            None => (u64::from(model.context_window), 0.0),
        };
        let has_last = usage_summary.last_input_tokens > 0
            || usage_summary.last_output_tokens > 0
            || usage_summary.last_cache_read_input_tokens > 0
            || usage_summary.last_cache_creation_input_tokens > 0;
        let (input_tokens, output_tokens, cache_read_input_tokens, cache_creation_input_tokens) =
            if has_last {
                (
                    usage_summary.last_input_tokens,
                    usage_summary.last_output_tokens,
                    usage_summary.last_cache_read_input_tokens,
                    usage_summary.last_cache_creation_input_tokens,
                )
            } else {
                (
                    state.usage.input_tokens,
                    state.usage.output_tokens,
                    state.usage.cache_read_tokens,
                    state.usage.cache_write_tokens,
                )
            };
        let usage_by_model = usage_summary
            .by_model
            .into_iter()
            .map(|entry| ModelTokenUsage {
                model_id: entry.model_id,
                input_tokens: entry.input_tokens,
                output_tokens: entry.output_tokens,
                cache_read_input_tokens: entry.cache_read_input_tokens,
                cache_creation_input_tokens: entry.cache_creation_input_tokens,
            })
            .collect();
        StatusLineSnapshot {
            version: env!("CARGO_PKG_VERSION").to_owned(),
            session_id: state.session_id.unwrap_or_default().to_owned(),
            transcript_path,
            model_id: model.id.clone(),
            model_display_name: state.model_name.unwrap_or(&model.name).to_owned(),
            current_dir: state.cwd.to_string_lossy().into_owned(),
            project_dir: self.project_dir.to_string_lossy().into_owned(),
            git_branch: state.git_branch.unwrap_or_default().to_owned(),
            context_window_size,
            used_percentage,
            input_tokens,
            output_tokens,
            cache_read_input_tokens,
            cache_creation_input_tokens,
            total_input_tokens: usage_summary.total_input_tokens,
            total_output_tokens: usage_summary.total_output_tokens,
            total_cache_read_input_tokens: usage_summary.total_cache_read_input_tokens,
            total_cache_creation_input_tokens: usage_summary.total_cache_creation_input_tokens,
            usage_by_model,
            total_cost_usd: if usage_summary.total_cost_usd > 0.0 {
                usage_summary.total_cost_usd
            } else {
                state.usage.cost_usd
            },
            total_duration_ms: self.started_at.elapsed().as_millis() as u64,
            total_api_duration_ms: state.performance.total_api_duration_ms,
            performance: StatusLinePerformance {
                ttft_ms: state.performance.ttft_ms,
                tps: state.performance.tps,
                api_duration_ms: state.performance.api_duration_ms,
                output_tokens: state.performance.output_tokens,
                avg_ttft_ms: state.performance.avg_ttft_ms,
                avg_tps: state.performance.avg_tps,
                requests: state.performance.requests,
            },
            effort: state.effort.unwrap_or_default().to_owned(),
            fast_mode: state.fast_mode || session.fast(),
            permission_mode: state.permission_mode.unwrap_or_default().to_owned(),
            running: state.running,
            terminal_width: state.width,
        }
    }
}

impl ChromeSlots for DynamicChromeSlots {
    fn status_line(&self, state: &ChromeState<'_>) -> Option<Vec<Line<'static>>> {
        if let Some(runner) = self
            .status_line_runner
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
        {
            runner.update_snapshot(self.build_status_line_snapshot(state));
            runner.current_lines()
        } else {
            None
        }
    }

    fn status_flags(&self, state: &ChromeState<'_>) -> Vec<String> {
        if state.fast_mode {
            return vec!["fast".into()];
        }
        let session = self
            .active_session
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if session.fast() {
            vec!["fast".into()]
        } else {
            Vec::new()
        }
    }
}

struct ReloadCommand {
    active_session: Arc<RwLock<Arc<KitSession>>>,
    hook_runtime: Arc<HookRuntime>,
    command_tool_names: Arc<Mutex<Vec<String>>>,
    jimu_home: PathBuf,
    cwd: PathBuf,
    sessions: Arc<TuiSessionManager>,
    status_line_runner: Arc<RwLock<Option<StatusLineRunner>>>,
    on_chrome_update: Arc<dyn Fn() + Send + Sync>,
}

impl SlashCommand for ReloadCommand {
    fn name(&self) -> &str {
        "reload"
    }

    fn description(&self) -> &str {
        "Hot-reload command tools, hooks, status line, and custom themes"
    }

    fn run(&self, ctx: SlashContext) -> TuiBoxFuture<'_, ()> {
        Box::pin(async move {
            let _switch = self.sessions.switch_lock.lock().await;
            let session = self
                .active_session
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .clone();

            // Rescan custom JSON themes off the UI event loop.
            let theme_home = self.jimu_home.clone();
            let theme_cwd = self.cwd.clone();
            let (themes, theme_warnings) = match tokio::task::spawn_blocking(move || {
                discover_custom_themes(&theme_home, &theme_cwd)
            })
            .await
            {
                Ok(res) => res,
                Err(err) => {
                    ctx.controller.push_notice(
                        NoticeLevel::Error,
                        format!("Failed to reload custom themes: {err}"),
                    );
                    return;
                }
            };
            let theme_count = themes.len();
            ctx.controller.replace_custom_themes(themes);
            for warning in theme_warnings {
                ctx.controller.push_notice(NoticeLevel::Warning, warning);
            }

            if session.is_running() {
                ctx.controller.push_notice(
                    NoticeLevel::Warning,
                    "Cannot reload tools and hooks while a turn is running",
                );
                ctx.controller.invalidate_history_layout();
                return;
            }

            let mut host = self.sessions.connections().host.clone();
            let reload_result = tokio::task::spawn_blocking(move || {
                host.resolve();
                host
            })
            .await;

            let host = match reload_result {
                Ok(host) => host,
                Err(err) => {
                    ctx.controller.push_notice(
                        NoticeLevel::Error,
                        format!("Failed to reload settings: {err}"),
                    );
                    ctx.controller.invalidate_history_layout();
                    return;
                }
            };

            for warning in &host.warnings {
                ctx.controller
                    .push_notice(NoticeLevel::Warning, warning.clone());
            }

            let mut tracked = self
                .command_tool_names
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let reloaded = match reload_session_extensions(
                &session,
                &host,
                &self.cwd,
                &mut tracked,
                Some(&self.hook_runtime),
                None,
            ) {
                Ok(reloaded) => reloaded,
                Err(err) => {
                    ctx.controller.push_notice(NoticeLevel::Error, err);
                    ctx.controller.invalidate_history_layout();
                    return;
                }
            };
            drop(tracked);

            for warning in &reloaded.warnings {
                ctx.controller
                    .push_notice(NoticeLevel::Info, warning.clone());
            }
            let tool_count = reloaded.command_tool_names.len();
            let hook_count = reloaded.hook_count;

            *self
                .status_line_runner
                .write()
                .unwrap_or_else(|e| e.into_inner()) = host.tui.status_line.clone().map(|cfg| {
                StatusLineRunner::spawn(
                    cfg,
                    host.env.clone(),
                    host.cwd.clone(),
                    self.on_chrome_update.clone(),
                )
            });
            ctx.controller.set_rewind_filter(if host.tui.tree_show_all {
                RewindFilter::All
            } else {
                RewindFilter::UserOnly
            });
            *self
                .sessions
                .pending_config
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = Some(host);

            ctx.controller.show_toast(format!(
                "Reloaded {tool_count} command tool(s), {hook_count} hook(s), {theme_count} theme(s)"
            ));
            ctx.controller.invalidate_history_layout();
        })
    }
}

struct FastCommand {
    active_session: Arc<RwLock<Arc<KitSession>>>,
    jimu_home: PathBuf,
}

impl SlashCommand for FastCommand {
    fn name(&self) -> &str {
        "fast"
    }

    fn description(&self) -> &str {
        "Toggle fast mode (/fast [on|off])"
    }

    fn completions(&self, query: &str) -> Vec<CompletionItem> {
        let q = query.to_ascii_lowercase();
        let active = self
            .active_session
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .fast();
        [("on", active), ("off", !active)]
            .into_iter()
            .filter(|(label, _)| label.contains(&q))
            .map(|(label, is_cur)| CompletionItem {
                token: label.to_owned(),
                description: is_cur.then(|| "●".to_owned()),
            })
            .collect()
    }

    fn run(&self, ctx: SlashContext) -> TuiBoxFuture<'_, ()> {
        Box::pin(async move {
            let session = self
                .active_session
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            let next = match ctx.args.trim().to_ascii_lowercase().as_str() {
                "" => !session.fast(),
                "on" | "true" | "1" => true,
                "off" | "false" | "0" => false,
                other => {
                    ctx.controller.push_notice(
                        NoticeLevel::Warning,
                        format!("invalid /fast argument `{other}` (use on or off)"),
                    );
                    return;
                }
            };
            match session.set_fast(next) {
                Ok(()) => {
                    let _ = save_preference(&self.jimu_home, None, "fast", next);
                    ctx.controller.push_notice(
                        NoticeLevel::Info,
                        if next {
                            "Fast mode: on"
                        } else {
                            "Fast mode: off"
                        },
                    );
                    ctx.controller.request_redraw();
                }
                Err(err) => ctx
                    .controller
                    .push_notice(NoticeLevel::Error, err.to_string()),
            }
        })
    }
}

struct RenameCommand {
    active_session: Arc<RwLock<Arc<KitSession>>>,
    transcript_path: Arc<RwLock<Option<PathBuf>>>,
}

impl SlashCommand for RenameCommand {
    fn name(&self) -> &str {
        "rename"
    }

    fn description(&self) -> &str {
        "Rename current session (/rename <name>)"
    }

    fn run(&self, ctx: SlashContext) -> TuiBoxFuture<'_, ()> {
        Box::pin(async move {
            let trimmed = ctx.args.trim();
            if trimmed.is_empty() {
                ctx.controller
                    .push_notice(NoticeLevel::Warning, "Usage: /rename <name>");
                return;
            }
            let session = self
                .active_session
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            let title = match session.set_session_name(trimmed) {
                Ok(title) => title,
                Err(err) => {
                    ctx.controller
                        .push_notice(NoticeLevel::Error, err.to_string());
                    return;
                }
            };
            if let Some(path) = self
                .transcript_path
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .clone()
            {
                let session_id = session.session_id();
                if let Err(err) = update_session_title(&path, &session_id, &title) {
                    ctx.controller.push_notice(NoticeLevel::Error, err);
                    return;
                }
            }
            ctx.controller
                .push_notice(NoticeLevel::Info, format!("Session renamed: {title}"));
            ctx.controller.request_redraw();
        })
    }
}

struct BuiltTuiSession {
    session: Arc<KitSession>,
    built_tools: Arc<BuiltWorkspaceTools>,
    attached_command_tools: Vec<String>,
    warnings: Vec<String>,
}

struct SessionTemplate {
    shared_mode: Arc<Mutex<PermissionMode>>,
    sink: JimuInteractionSink,
    hook_runtime: Arc<HookRuntime>,
}

impl SessionTemplate {
    async fn build(
        &self,
        connections: &HostConnections,
        store: Option<Arc<dyn SessionStore>>,
        restore_model: bool,
        overrides: &SessionOpenOverrides,
    ) -> Result<BuiltTuiSession, String> {
        let host = &connections.host;
        let cwd = &host.cwd;

        let mut opts = host.session_options(
            connections
                .provider_store
                .startup_model()
                .unwrap_or_else(|| connections.provider_store.unconfigured_placeholder_model()),
        );
        opts.store = store;
        let enabled_builtins = Arc::new(
            crate::tools::ALL_BUILTIN_TOOL_NAMES
                .iter()
                .filter(|name| host.tools.is_enabled(name))
                .map(|s| (*s).to_owned())
                .collect(),
        );
        opts.middlewares
            .push(Arc::new(DynamicPermissionMiddleware::new(
                self.shared_mode.clone(),
                enabled_builtins,
                Arc::clone(&self.hook_runtime),
                self.sink.clone(),
            )));
        let requested_model = opts.model.clone();
        let opened = host.open_session(
            connections.provider.clone(),
            opts,
            crate::session::SessionResources {
                cwd,
                transport: &connections.transport,
                provider_store: Some(Arc::clone(&connections.provider_store)),
                additional_directories: &[],
                web_fetch: None,
                wrap_tool: None,
                hook_runtime: Some(Arc::clone(&self.hook_runtime)),
                has_mcp: !connections.mcp_hub.is_empty(),
            },
        )?;
        let session = opened.session;
        let built_tools = opened.built_tools;
        let attached_command_tools = opened.command_tool_names;

        if let Err(err) = apply_session_model_on_open(
            &session,
            &connections.provider_store,
            &requested_model,
            restore_model && host.explicit_model.is_none() && host.provider.is_none(),
            overrides,
        ) {
            built_tools.shutdown().await;
            return Err(err);
        }

        let warnings = if !connections.mcp_hub.is_empty() {
            match connections
                .mcp_hub
                .attach_to_session(&session, CancelToken::new())
                .await
            {
                Ok(warnings) => warnings,
                Err(err) => {
                    built_tools.shutdown().await;
                    return Err(err.to_string());
                }
            }
        } else {
            Vec::new()
        };

        Ok(BuiltTuiSession {
            session,
            built_tools: Arc::new(built_tools),
            attached_command_tools,
            warnings,
        })
    }
}

struct ActiveSessionState {
    id: String,
    path: Option<PathBuf>,
    auto_created: bool,
    built_tools: Arc<BuiltWorkspaceTools>,
}

struct TuiSessionManager {
    template: SessionTemplate,
    active_connections: RwLock<Arc<HostConnections>>,
    pending_config: Mutex<Option<HostConfig>>,
    sessions_dir: Option<PathBuf>,
    cwd: PathBuf,
    active_session: Arc<RwLock<Arc<KitSession>>>,
    transcript_path: Arc<RwLock<Option<PathBuf>>>,
    command_tool_names: Arc<Mutex<Vec<String>>>,
    #[cfg(not(target_os = "ios"))]
    skill_watcher: Mutex<Option<SkillWatcher>>,
    state: Mutex<ActiveSessionState>,
    switch_lock: tokio::sync::Mutex<()>,
}

impl TuiSessionManager {
    fn connections(&self) -> Arc<HostConnections> {
        self.active_connections
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    // Called under switch_lock. Keep the previous connections until the next session opens.
    async fn build_next(
        &self,
        store: Option<Arc<dyn SessionStore>>,
        restore: bool,
    ) -> Result<(BuiltTuiSession, Arc<HostConnections>), String> {
        let pending = self
            .pending_config
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let overrides = SessionOpenOverrides::default();
        if let Some(host) = pending {
            let (connections, warnings) = HostConnections::open(host, CancelToken::new()).await?;
            match self
                .template
                .build(&connections, store, restore, &overrides)
                .await
            {
                Ok(mut built) => {
                    built.warnings.extend(warnings);
                    Ok((built, Arc::new(connections)))
                }
                Err(e) => {
                    connections.mcp_hub.shutdown().await;
                    Err(e)
                }
            }
        } else {
            let connections = self.connections();
            let built = self
                .template
                .build(&connections, store, restore, &overrides)
                .await?;
            Ok((built, connections))
        }
    }

    fn cleanup_empty_session(session: &KitSession, state: &ActiveSessionState) {
        if !state.auto_created {
            return;
        }
        let Some(path) = &state.path else {
            return;
        };
        // Check the entire session tree rather than `visible_messages()` so rewinding before the
        // first user turn never deletes a file containing sibling branches. Keep the advisory
        // `.lock` file stable on disk so concurrent Unix `flock` callers never race on inodes.
        if !session.has_messages() {
            let _ = fs::remove_file(path);
        }
    }

    async fn shutdown_current(&self) {
        let _guard = self.switch_lock.lock().await;
        let session = self
            .active_session
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        self.template
            .hook_runtime
            .run_session_end("exit", CancelToken::new())
            .await;
        self.template.hook_runtime.shutdown().await;
        let tools = {
            let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            Self::cleanup_empty_session(&session, &state);
            Arc::clone(&state.built_tools)
        };
        tools.shutdown().await;
        self.connections().mcp_hub.shutdown().await;
    }

    async fn activate(
        &self,
        next_session: Arc<KitSession>,
        next_state: ActiveSessionState,
        connections: Arc<HostConnections>,
        next_extension_tools: Vec<String>,
        end_reason: &str,
        start_source: &str,
    ) {
        self.template
            .hook_runtime
            .run_session_end(end_reason, CancelToken::new())
            .await;
        // Shut down the outgoing session's background tools BEFORE mutating active state so
        // cancelling the switch future at the await point never leaves active_session, file lock,
        // and harness diverged. The actual swap below is synchronous with zero await points.
        let prev_tools = Arc::clone(
            &self
                .state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .built_tools,
        );
        prev_tools.shutdown().await;
        let previous = self.connections();
        if !Arc::ptr_eq(&previous, &connections) {
            previous.mcp_hub.shutdown().await;
            if let Ok(mode) = PermissionMode::parse(&connections.host.initial_mode) {
                *self
                    .template
                    .shared_mode
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()) = mode;
                self.template
                    .hook_runtime
                    .set_permission_mode(mode.as_str());
            }
            *self
                .active_connections
                .write()
                .unwrap_or_else(|e| e.into_inner()) = connections;
            self.pending_config
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take();
        }

        let prev_session = {
            let mut slot = self
                .active_session
                .write()
                .unwrap_or_else(|e| e.into_inner());
            std::mem::replace(&mut *slot, Arc::clone(&next_session))
        };
        let next_path = next_state.path.clone();
        let prev_state = {
            let mut slot = self.state.lock().unwrap_or_else(|e| e.into_inner());
            std::mem::replace(&mut *slot, next_state)
        };
        *self
            .transcript_path
            .write()
            .unwrap_or_else(|e| e.into_inner()) = next_path.clone();
        self.template.hook_runtime.set_transcript_path(next_path);
        *self
            .command_tool_names
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = next_extension_tools;
        #[cfg(not(target_os = "ios"))]
        {
            *self.skill_watcher.lock().unwrap_or_else(|e| e.into_inner()) =
                next_session.watch_skills(|_| {}).ok();
        }
        Self::cleanup_empty_session(&prev_session, &prev_state);
        let next_model_id = next_session.model().id;
        self.template
            .hook_runtime
            .run_session_start(
                start_source,
                (!next_model_id.is_empty()).then_some(next_model_id.as_str()),
                Some(&next_session),
                CancelToken::new(),
            )
            .await;
    }
}

impl JimuSessionController for TuiSessionManager {
    fn current_session_id(&self) -> Option<String> {
        Some(
            self.state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .id
                .clone(),
        )
    }

    #[cfg(not(target_os = "ios"))]
    fn active_process_manager(&self) -> Option<ProcessSessionManager> {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .built_tools
            .processes
            .clone()
    }

    #[cfg(not(target_os = "ios"))]
    fn active_monitor_manager(&self) -> Option<MonitorManager> {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .built_tools
            .monitors
            .clone()
    }

    fn list_sessions(&self) -> TuiBoxFuture<'_, Result<Vec<SessionOption>, String>> {
        Box::pin(async move {
            let Some(dir) = self.sessions_dir.clone() else {
                return Ok(Vec::new());
            };
            let current_id = self
                .state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .id
                .clone();
            let cwd = self.cwd.clone();
            tokio::task::spawn_blocking(move || scan_sessions(&dir, &current_id, &cwd))
                .await
                .map_err(|err| format!("failed to scan sessions: {err}"))
        })
    }

    fn open_session(&self, session_id: &str) -> TuiBoxFuture<'_, Result<Arc<KitSession>, String>> {
        let id = session_id.to_owned();
        Box::pin(async move {
            let _guard = self.switch_lock.lock().await;
            let dir = self
                .sessions_dir
                .as_ref()
                .ok_or_else(|| "session persistence is disabled".to_owned())?;
            let raw_path = dir.join(format!("{id}.jsonl"));
            let path = canonical_jsonl_path(&raw_path);
            if !path.is_file() {
                return Err(format!("session `{id}` not found"));
            }
            // If reopening the already-active session, return it directly.
            {
                let cur = self.state.lock().unwrap_or_else(|e| e.into_inner());
                if cur.id == id {
                    return Ok(self
                        .active_session
                        .read()
                        .unwrap_or_else(|e| e.into_inner())
                        .clone());
                }
            }
            let recorded_cwd = resolve_existing_session_cwd(&path, &self.cwd)?;
            if !paths_same_dir(&recorded_cwd, &self.cwd) {
                return Err(format!(
                    "session `{id}` belongs to a different directory (`{}`); reopen jimu with `-C`",
                    recorded_cwd.display()
                ));
            }
            let store: Arc<dyn SessionStore> = Arc::new(JsonlSessionStore::new(&path));
            let (built, connections) = self.build_next(Some(store), true).await?;
            for warning in &built.warnings {
                eprintln!("warning: {warning}");
            }
            self.activate(
                Arc::clone(&built.session),
                ActiveSessionState {
                    id,
                    path: Some(path),
                    auto_created: false,
                    built_tools: built.built_tools,
                },
                connections,
                built.attached_command_tools,
                "resume",
                "resume",
            )
            .await;
            Ok(built.session)
        })
    }

    fn create_session(&self) -> TuiBoxFuture<'_, Result<Arc<KitSession>, String>> {
        Box::pin(async move {
            let _guard = self.switch_lock.lock().await;
            let id = Uuid::now_v7().to_string();
            let (store, path, auto_created) = if let Some(dir) = &self.sessions_dir {
                fs::create_dir_all(dir)
                    .map_err(|err| format!("failed to open session directory: {err}"))?;
                let file = dir.join(format!("{id}.jsonl"));
                (
                    Some(Arc::new(JsonlSessionStore::new(&file)) as Arc<dyn SessionStore>),
                    Some(file),
                    true,
                )
            } else {
                (None, None, false)
            };
            let (built, connections) = self.build_next(store, false).await?;
            for warning in &built.warnings {
                eprintln!("warning: {warning}");
            }
            self.activate(
                Arc::clone(&built.session),
                ActiveSessionState {
                    id,
                    path,
                    auto_created,
                    built_tools: built.built_tools,
                },
                connections,
                built.attached_command_tools,
                "clear",
                "clear",
            )
            .await;
            Ok(built.session)
        })
    }
}

fn scan_sessions(dir: &Path, current_id: &str, cwd: &Path) -> Vec<SessionOption> {
    scan_session_records(dir, Some(cwd), false)
        .into_iter()
        .filter(|rec| rec.message_count > 0 || rec.id == current_id)
        .map(|rec| {
            let title = rec
                .title
                .unwrap_or_else(|| rec.id.chars().take(12).collect());
            SessionOption {
                id: rec.id,
                title,
                updated_at: format_session_time(rec.updated_at),
                message_count: Some(rec.message_count),
            }
        })
        .collect()
}

fn format_session_time(ms: u64) -> Option<String> {
    if ms == 0 {
        return None;
    }
    let dt = chrono::DateTime::from_timestamp_millis(ms as i64)?;
    Some(
        dt.with_timezone(&chrono::Local)
            .format("%m-%d %H:%M")
            .to_string(),
    )
}

fn find_custom_theme_name(
    custom_themes: &BTreeMap<String, ThemeOverrides>,
    raw: &str,
) -> Option<String> {
    let trimmed = raw.trim();
    if custom_themes.contains_key(trimmed) {
        return Some(trimmed.to_owned());
    }
    let lower = trimmed.to_ascii_lowercase();
    custom_themes
        .keys()
        .find(|k| k.to_ascii_lowercase() == lower)
        .cloned()
}

fn confirm_project(host: &HostConfig) -> Result<bool, String> {
    use std::io::{IsTerminal, Write};
    if !std::io::stdin().is_terminal() || !std::io::stderr().is_terminal() {
        return Ok(false);
    }
    eprint!(
        "{} ",
        crate::core::trust::prompt(&host.project_root, &host.pending_trust)
    );
    std::io::stderr().flush().map_err(|e| e.to_string())?;
    let mut answer = String::new();
    std::io::stdin()
        .read_line(&mut answer)
        .map_err(|e| e.to_string())?;
    Ok(matches!(
        answer.trim().to_ascii_lowercase().as_str(),
        "y" | "yes"
    ))
}

/// Run the interactive TUI with full shared host capabilities (tools, MCP, extensions, skills).
pub async fn run(config: TuiLaunchConfig) -> Result<(), String> {
    let mut host = config.host;
    if !host.pending_trust.is_empty() && confirm_project(&host)? {
        crate::core::trust::remember(&host.jimu_home, &host.project_root)
            .map_err(|e| e.to_string())?;
        host.resolve();
    }
    let initial_mode = PermissionMode::parse(&host.initial_mode)?;
    let cwd = host.cwd.clone();

    let saved_settings = host.tui.clone();
    let settings_warnings = host.warnings.clone();
    let env = host.env.clone();
    let (custom_themes, theme_warnings) = discover_custom_themes(&host.jimu_home, &cwd);

    let mut startup_warnings = settings_warnings;
    startup_warnings.extend(theme_warnings);

    let (theme_kind, initial_custom_theme) = if let Some(raw) = saved_settings.theme.as_deref() {
        if let Some(custom_key) = find_custom_theme_name(&custom_themes, raw) {
            (ThemeKind::Auto, Some(custom_key))
        } else if let Some(kind) = ThemeKind::from_name(raw) {
            (kind, None)
        } else {
            if host
                .loader
                .flags
                .get("tui")
                .is_some_and(|v| v.get("theme").is_some())
            {
                return Err(format!("unknown --theme `{raw}`"));
            }
            startup_warnings.push(format!(
                "settings.json `theme` ignored: unknown theme `{raw}`"
            ));
            (ThemeKind::Auto, None)
        }
    } else {
        (ThemeKind::Auto, None)
    };

    let (connections, warnings) = HostConnections::open(host, CancelToken::new()).await?;
    startup_warnings.extend(warnings);
    let connections = Arc::new(connections);
    let host = &connections.host;
    let mcp_hub = &connections.mcp_hub;
    let provider_store = &connections.provider_store;
    let selectable_models = provider_store.models();
    let hook_runtime = Arc::new(HookRuntime::new(
        host.hooks.clone(),
        cwd.clone(),
        host.env.clone(),
        connections.transport.clone(),
    ));

    let sink = JimuInteractionSink::new();
    let shared_mode = Arc::new(Mutex::new(initial_mode));
    let jimu_home = host.jimu_home.clone();
    let sessions_dir = host
        .persist_sessions
        .then(|| host.jimu_home.join("sessions"));

    let template = SessionTemplate {
        shared_mode: Arc::clone(&shared_mode),
        sink: sink.clone(),
        hook_runtime: Arc::clone(&hook_runtime),
    };

    let (initial_store, initial_id, initial_path, initial_auto_created, should_restore) =
        if let Some(explicit) = config.session_file.clone()
            && host.persist_sessions
        {
            let resolved_explicit = canonical_jsonl_path(&explicit);
            let recorded_cwd = match resolve_existing_session_cwd(&resolved_explicit, &cwd) {
                Ok(dir) => dir,
                Err(err) => {
                    mcp_hub.shutdown().await;
                    return Err(err);
                }
            };
            if !paths_same_dir(&recorded_cwd, &cwd) {
                mcp_hub.shutdown().await;
                return Err(format!(
                    "session `{}` belongs to `{}`; pass `-C {}` to open it safely",
                    explicit.display(),
                    recorded_cwd.display(),
                    recorded_cwd.display()
                ));
            }
            let id = resolved_explicit
                .file_stem()
                .and_then(|s| s.to_str())
                .map(ToOwned::to_owned)
                .unwrap_or_else(|| Uuid::now_v7().to_string());
            (
                Some(Arc::new(JsonlSessionStore::new(&resolved_explicit)) as Arc<dyn SessionStore>),
                id,
                Some(resolved_explicit),
                false,
                true,
            )
        } else if config.continue_last
            && let Some(dir) = &sessions_dir
            && let Some((id, file)) = crate::find_latest_session_for_cwd(dir, &cwd)
        {
            (
                Some(Arc::new(JsonlSessionStore::new(&file)) as Arc<dyn SessionStore>),
                id,
                Some(file),
                false,
                true,
            )
        } else if let Some(dir) = &sessions_dir {
            if let Err(err) = fs::create_dir_all(dir) {
                mcp_hub.shutdown().await;
                return Err(format!("failed to open session directory: {err}"));
            }
            let id = Uuid::now_v7().to_string();
            let file = dir.join(format!("{id}.jsonl"));
            (
                Some(Arc::new(JsonlSessionStore::new(&file)) as Arc<dyn SessionStore>),
                id,
                Some(file),
                true,
                false,
            )
        } else {
            (None, Uuid::now_v7().to_string(), None, false, false)
        };

    let initial_overrides = host.open_overrides();
    let initial_built = match template
        .build(
            &connections,
            initial_store,
            should_restore,
            &initial_overrides,
        )
        .await
    {
        Ok(built) => built,
        Err(err) => {
            mcp_hub.shutdown().await;
            return Err(err);
        }
    };
    startup_warnings.extend(initial_built.warnings);

    let session = initial_built.session;
    hook_runtime.set_transcript_path(initial_path.clone());
    hook_runtime.set_permission_mode(initial_mode.as_str());
    let initial_start_source = if should_restore { "resume" } else { "startup" };
    let initial_model_id = session.model().id;
    hook_runtime
        .run_session_start(
            initial_start_source,
            (!initial_model_id.is_empty()).then_some(initial_model_id.as_str()),
            Some(&session),
            CancelToken::new(),
        )
        .await;
    startup_warnings.extend(hook_runtime.take_errors());
    #[cfg(not(target_os = "ios"))]
    let initial_watcher = session.watch_skills(|_| {}).ok();

    let initial_session_id = initial_id.clone();
    let active_session = Arc::new(RwLock::new(Arc::clone(&session)));
    let transcript_path = Arc::new(RwLock::new(initial_path.clone()));
    let command_tool_names = Arc::new(Mutex::new(initial_built.attached_command_tools));
    let session_manager = Arc::new(TuiSessionManager {
        template,
        active_connections: RwLock::new(connections.clone()),
        pending_config: Mutex::default(),
        sessions_dir: sessions_dir.clone(),
        cwd: cwd.clone(),
        active_session: Arc::clone(&active_session),
        transcript_path: Arc::clone(&transcript_path),
        command_tool_names: Arc::clone(&command_tool_names),
        #[cfg(not(target_os = "ios"))]
        skill_watcher: Mutex::new(initial_watcher),
        state: Mutex::new(ActiveSessionState {
            id: initial_id,
            path: initial_path,
            auto_created: initial_auto_created,
            built_tools: initial_built.built_tools,
        }),
        switch_lock: tokio::sync::Mutex::new(()),
    });

    let catalog = Arc::clone(&session_manager);
    let resolver = Arc::clone(&session_manager);
    let branch_resolver = Arc::clone(&session_manager);
    let shell_env = Arc::clone(&session_manager);
    let levels = Arc::clone(&session_manager);
    let clamp_sessions = Arc::clone(&session_manager);
    let clamp_active = Arc::clone(&active_session);
    let model_home = jimu_home.clone();
    let effort_home = jimu_home.clone();
    let clamp_effort_home = jimu_home.clone();
    let theme_home = jimu_home.clone();
    let rewind_filter = if saved_settings.tree_show_all {
        RewindFilter::All
    } else {
        RewindFilter::UserOnly
    };
    let harness = JimuHarness::with_interaction_sink(Arc::clone(&session), sink)
        .with_rewind_filter(rewind_filter)
        .with_models(selectable_models)
        .with_model_catalog(Arc::new(move || {
            catalog.connections().provider_store.models()
        }))
        .with_model_resolver(Arc::new(move |key, current_provider| {
            resolver
                .connections()
                .provider_store
                .select_model(key, current_provider)
        }))
        .with_branch_model_resolver(Arc::new(move |meta| {
            let store = branch_resolver.connections().provider_store.clone();
            resolve_model_metadata(Some(meta), &store)
        }))
        .with_thinking_levels_resolver(Arc::new(move |provider, id| {
            levels
                .connections()
                .provider_store
                .thinking_levels(provider, id)
        }))
        .with_on_model_change(Arc::new(move |model| {
            let key = model_key(model);
            let _ = save_preference(&model_home, None, "model", key);
            let store = clamp_sessions.connections().provider_store.clone();
            let active = clamp_active
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            let current_level = active.thinking_level();
            let clamped = clamp_thinking_level_for_model(&store, model, current_level);
            if clamped != current_level && active.set_thinking_level(clamped).is_ok() {
                let _ = save_preference(&clamp_effort_home, None, "thinking", clamped);
            }
        }))
        .with_on_thinking_change(Arc::new(move |level| {
            let _ = save_preference(&effort_home, None, "thinking", level);
        }))
        .with_permission_mode(Arc::new(SharedPermissionMode {
            mode: Arc::clone(&shared_mode),
            jimu_home: jimu_home.clone(),
            hook_runtime: Arc::clone(&hook_runtime),
        }))
        .with_mcp(session_manager.clone())
        .with_session_controller(Arc::clone(&session_manager) as Arc<dyn JimuSessionController>)
        .with_shell_cwd(cwd.clone())
        .with_shell_env_provider(Arc::new(move || {
            let env = &shell_env.connections().host.env;
            (env.values().collect(), env.removed().cloned().collect())
        }));

    let effective_model = session.model();
    let auth_hint = if effective_model.id.is_empty() {
        Some(
            "No model configured — run `/model <provider/id>` or edit ~/.jimu/providers.json"
                .into(),
        )
    } else if provider_store.authenticated_for(&effective_model) {
        None
    } else {
        Some(format!(
            "No credentials for {} — set API key or run `jimu login`",
            effective_model.provider
        ))
    };

    let redraw_handle: Arc<RwLock<Option<TuiController>>> = Arc::new(RwLock::new(None));
    let on_chrome_update: Arc<dyn Fn() + Send + Sync> = {
        let handle = Arc::clone(&redraw_handle);
        Arc::new(move || {
            if let Some(ctrl) = handle.read().unwrap_or_else(|e| e.into_inner()).as_ref() {
                ctrl.request_redraw();
            }
        })
    };
    let status_line_runner =
        Arc::new(RwLock::new(saved_settings.status_line.clone().map(|cfg| {
            StatusLineRunner::spawn(cfg, env, cwd.clone(), on_chrome_update.clone())
        })));

    let chrome = ChromeConfig {
        slots: Arc::new(DynamicChromeSlots {
            active_session: Arc::clone(&active_session),
            transcript_path: Arc::clone(&transcript_path),
            project_dir: cwd.clone(),
            started_at: Instant::now(),
            status_line_runner: status_line_runner.clone(),
            usage_cache: std::sync::Mutex::new(None),
        }),
        show_header: saved_settings.show_header,
        app_name: Some("jimu".into()),
        app_version: Some(env!("CARGO_PKG_VERSION").into()),
        welcome_logo: Some(jimu_welcome_logo()),
        footer_hint: auth_hint,
        osc7501_enabled: true,
        osc7577_enabled: true,
        ..ChromeConfig::default()
    };

    let slash_commands: Vec<Arc<dyn SlashCommand>> = vec![
        Arc::new(FastCommand {
            active_session: Arc::clone(&active_session),
            jimu_home: jimu_home.clone(),
        }),
        Arc::new(RenameCommand {
            active_session: Arc::clone(&active_session),
            transcript_path: Arc::clone(&transcript_path),
        }),
        Arc::new(ReloadCommand {
            active_session: Arc::clone(&active_session),
            hook_runtime,
            command_tool_names,
            jimu_home: jimu_home.clone(),
            cwd: cwd.clone(),
            sessions: session_manager.clone(),
            status_line_runner,
            on_chrome_update: on_chrome_update.clone(),
        }),
    ];

    let initial_notices = startup_warnings
        .into_iter()
        .map(|msg| (NoticeLevel::Warning, msg))
        .collect();

    let current_exe = std::env::current_exe().ok();
    let resolved_arg0 =
        resolve_executable_arg0(config.executable_arg0.as_deref(), current_exe.as_deref());
    let resume_cwd = fs::canonicalize(&cwd).unwrap_or_else(|_| cwd.clone());
    let resume_passthrough = config.resume_passthrough_args;
    let resume_initial_model = config.resume_initial_model_args;
    let resume_transcript_path = Arc::clone(&transcript_path);
    let resume_active_session = Arc::clone(&active_session);
    let resume_session_manager = Arc::clone(&session_manager);
    let resume_sessions_dir = sessions_dir.clone();
    let resume_command: Option<ResumeCommandProvider> = resolved_arg0.map(|arg0| {
        Arc::new(move || {
            let mut argv =
                Vec::with_capacity(3 + resume_passthrough.len() + resume_initial_model.len());
            argv.push(arg0.clone());
            argv.extend(resume_passthrough.iter().cloned());

            let active_path = resume_transcript_path
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            if let Some(path) = active_path {
                let is_untouched_initial = resume_session_manager
                    .current_session_id()
                    .is_some_and(|id| id == initial_session_id)
                    && !resume_active_session
                        .read()
                        .unwrap_or_else(|e| e.into_inner())
                        .has_messages();
                if is_untouched_initial {
                    argv.extend(resume_initial_model.iter().cloned());
                }
                let abs_path = canonical_jsonl_path(&path);
                let session_id_in_default_dir = resume_sessions_dir.as_ref().and_then(|dir| {
                    let parent = abs_path.parent()?;
                    if !paths_same_dir(parent, dir) {
                        return None;
                    }
                    let name = abs_path.file_name()?.to_str()?;
                    let id = name.strip_suffix(".jsonl")?;
                    (!id.is_empty()).then(|| id.to_owned())
                });
                if let Some(session_id) = session_id_in_default_dir {
                    argv.push("--resume".to_owned());
                    argv.push(session_id);
                } else {
                    let path_str = abs_path.to_str()?;
                    argv.push("--session".to_owned());
                    argv.push(path_str.to_owned());
                }
            } else {
                argv.extend(resume_initial_model.iter().cloned());
                argv.push("--no-session".to_owned());
            }

            let mut cmd = ProgramResumeCommand::new(argv);
            if resume_cwd.is_absolute() {
                cmd = cmd.with_cwd(resume_cwd.clone());
            }
            Some(cmd)
        }) as ResumeCommandProvider
    });

    let tui_cfg = TuiAppConfig {
        screen_mode: ScreenMode::Fullscreen,
        theme_kind,
        chrome,
        slash_commands,
        directory: Some(cwd),
        prompt_history_path: Some(jimu_home.join("history.jsonl")),
        initial_prompt: config.initial_prompt,
        open_resume_picker: config.open_resume_picker,
        initial_notices,
        on_theme_name_change: Some(Arc::new(move |name| {
            let owned = name.to_owned();
            let _ = save_preference(&theme_home, Some("tui"), "theme", owned);
        })),
        custom_themes,
        initial_custom_theme,
        resume_command,
        rewind_filter,
        osc7577_token: config.osc7577_token,
        ..Default::default()
    };

    let app = TuiApp::new(Arc::new(harness), tui_cfg);
    let controller = app.controller();
    *redraw_handle.write().unwrap_or_else(|e| e.into_inner()) = Some(controller.clone());
    #[cfg(unix)]
    let signal_task = {
        let ctrl = controller.clone();
        tokio::spawn(async move {
            use tokio::signal::unix::{SignalKind, signal};
            let mut sigterm = signal(SignalKind::terminate()).ok();
            let mut sighup = signal(SignalKind::hangup()).ok();
            let term = async {
                if let Some(s) = sigterm.as_mut() {
                    let _ = s.recv().await;
                } else {
                    std::future::pending::<()>().await;
                }
            };
            let hup = async {
                if let Some(s) = sighup.as_mut() {
                    let _ = s.recv().await;
                } else {
                    std::future::pending::<()>().await;
                }
            };
            tokio::select! {
                () = term => {}
                () = hup => {}
            }
            // Terminate gracefully (cleaning up background tool process groups and MCP servers)
            // without emitting OSC 7577 `clear=1` so the host terminal preserves our resume record.
            ctrl.terminate();
        })
    };
    let result = app.run().await.map_err(|err| err.to_string());
    #[cfg(unix)]
    signal_task.abort();
    *redraw_handle.write().unwrap_or_else(|e| e.into_inner()) = None;

    session_manager.shutdown_current().await;

    result
}
