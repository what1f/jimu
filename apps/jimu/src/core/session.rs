//! Unified host runtime assembly shared across TUI, ACP, RPC, and one-shot (`-p`) modes.
//!
//! Every mode constructs its session through this single pipeline so built-in tools, deferred
//! gateway (`tool_search` / `call_tool`), QuickJS extensions, MCP servers, skills, instructions,
//! session file locking, and default system prompts stay 100% consistent regardless of interaction
//! surface.

use crate::{
    mcp::{McpServerConfig, McpServerEntry, resolve_mcp_entries},
    providers::{AuthStreamProvider, ProviderStore, ProviderStoreConfig, now_ms, parse_base_url},
    tools::{ALL_BUILTIN_TOOL_NAMES, ToolSelection},
};
use jimu_agent::{AgentMiddleware, AgentTool};
use jimu_ai::{ApiKind, Client, HttpTransport, Model, StreamProvider, ThinkingLevel};
use jimu_js::{JsExtensionConfig, JsExtensionRuntime};
use jimu_kit::{
    BackgroundEventSender, BackgroundNotification, InstructionDiscoveryConfig, KitSession,
    KitSessionConfig, KitToolSpec, SkillDiscoveryConfig, WalkBoundary,
};
use jimu_session::{
    JsonlSessionStore, SessionEntry, SessionEntryPayload, SessionHeader, SessionModelMetadata,
    SessionStore,
};
use jimu_tools::{
    BackgroundEventCallback, BackgroundToolEvent, BuiltinToolSet, SleepTool, WakeGate,
    WebFetchConfig, WebFetchTool, WorkspaceTools, WorkspaceToolsConfig,
    format_background_events_xml,
};
#[cfg(not(target_os = "ios"))]
use jimu_tools::{
    ExecCommandTool, MonitorManager, MonitorTool, ProcessSessionManager, WriteStdinTool,
};
use std::{
    collections::{BTreeMap, HashSet},
    fs::{self, File, TryLockError},
    io::ErrorKind,
    path::{Path, PathBuf},
    sync::Arc,
};

/// Shared configuration for launching any Jimu front-end (TUI, ACP, RPC, or one-shot `-p`).
#[derive(Clone)]
pub struct HostConfig {
    pub cwd: PathBuf,
    pub jimu_home: PathBuf,
    pub provider: Option<String>,
    pub explicit_model: Option<String>,
    pub api: Option<ApiKind>,
    pub base_url: Option<String>,
    pub api_key_env: Option<String>,
    pub persist_sessions: bool,
    pub loader: super::config::ConfigLoader,
    pub resolved: super::config::ResolvedConfig,
    pub context_window: Option<u32>,
    pub max_output_tokens: Option<u32>,
    pub mcp_configs: Vec<PathBuf>,
    pub cli_servers: BTreeMap<String, McpServerConfig>,
    pub provider_override: Option<Arc<dyn StreamProvider>>,
    pub transport_override: Option<Arc<dyn HttpTransport>>,
}

impl Default for HostConfig {
    fn default() -> Self {
        let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/"));
        let home = std::env::home_dir().unwrap_or_else(|| cwd.clone());
        Self {
            cwd,
            jimu_home: std::env::var_os("JIMU_HOME")
                .map_or_else(|| home.join(".jimu"), PathBuf::from),
            provider: None,
            explicit_model: None,
            api: None,
            base_url: None,
            api_key_env: None,
            persist_sessions: true,
            loader: Default::default(),
            resolved: Default::default(),
            context_window: None,
            max_output_tokens: None,
            mcp_configs: Vec::new(),
            cli_servers: BTreeMap::new(),
            provider_override: None,
            transport_override: None,
        }
    }
}

impl std::ops::Deref for HostConfig {
    type Target = super::config::ResolvedConfig;
    fn deref(&self) -> &Self::Target {
        &self.resolved
    }
}

impl HostConfig {
    pub fn resolve(&mut self) {
        self.resolved = self.loader.resolve(&self.jimu_home, &self.cwd);
    }

    pub fn for_workspace(&self, cwd: &Path) -> Self {
        let mut host = self.clone();
        host.cwd = cwd.to_owned();
        if super::trust::project_root(cwd) != self.project_root {
            host.resolve();
            for warning in &host.warnings {
                eprintln!("warning: {warning}");
            }
        }
        host
    }

    pub fn load_extensions(&self) -> Result<(Vec<PathBuf>, Option<LoadedExtensions>), String> {
        self.reload_extensions(&[], None, &HashSet::new())
    }

    pub fn reload_extensions(
        &self,
        old_paths: &[PathBuf],
        runtime: Option<Arc<JsExtensionRuntime>>,
        existing: &HashSet<String>,
    ) -> Result<(Vec<PathBuf>, Option<LoadedExtensions>), String> {
        let paths = self.resolve_extension_paths();
        let loaded = if paths == old_paths
            && let Some(runtime) = runtime
        {
            runtime
                .reload_excluding(reserved_extension_tool_names(existing))
                .map_err(|e| e.to_string())?;
            Some(LoadedExtensions {
                tools: runtime.tools(),
                runtime,
            })
        } else {
            load_js_extensions(&paths, existing)?
        };
        Ok((paths, loaded))
    }

    pub fn provider_store_config(&self) -> ProviderStoreConfig {
        ProviderStoreConfig {
            env: self.env.clone(),
            settings_model: self.resolved.model.clone(),
            jimu_home: self.jimu_home.clone(),
            provider: self.provider.clone(),
            model: self.explicit_model.clone(),
            api: self.api.clone(),
            base_url: self.base_url.clone(),
            api_key_env: self.api_key_env.clone(),
            context_window: self.context_window,
            max_output_tokens: self.max_output_tokens,
            provider_override: self.provider_override.is_some(),
        }
    }

    pub fn resolve_mcp_entries(
        &self,
        extra_explicit: &[(String, McpServerConfig)],
    ) -> Result<Vec<McpServerEntry>, String> {
        resolve_mcp_entries(
            &self.resolved.mcp_servers,
            &self.mcp_configs,
            &self.cli_servers,
            extra_explicit,
        )
    }

    /// Resolve the full ordered list of QuickJS extension files for a specific workspace `cwd`,
    /// combining auto-discovered user/trusted-project extensions with resolved settings and CLI paths.
    pub fn resolve_extension_paths(&self) -> Vec<PathBuf> {
        discover_extension_paths(
            &self.jimu_home,
            self.project_trusted.then_some(self.project_root.as_path()),
            &self.extensions,
        )
    }
}

pub async fn login(config: &HostConfig) -> Result<(), String> {
    let http = config.env.transport()?;
    crate::providers::login(&config.jimu_home, &http).await?;
    let store = ProviderStore::new(config.provider_store_config());
    store
        .refresh_catalog(&http, jimu_ai::CancelToken::new())
        .await;
    Ok(())
}

pub async fn logout(config: &HostConfig) -> Result<(), String> {
    ProviderStore::new(config.provider_store_config())
        .logout()
        .await?;
    eprintln!("Signed out of ChatGPT.");
    Ok(())
}

/// Active-branch preferences restored from a persisted JSONL session.
#[derive(Clone, Debug, Default)]
pub struct BranchPreferences {
    pub model: Option<Model>,
    pub thinking: Option<(ThinkingLevel, bool)>,
}

/// Compare two directory paths canonically (falling back to lexical equality when absent).
pub fn paths_same_dir(a: &Path, b: &Path) -> bool {
    let ca = fs::canonicalize(a).unwrap_or_else(|_| a.to_path_buf());
    let cb = fs::canonicalize(b).unwrap_or_else(|_| b.to_path_buf());
    ca == cb
}

/// Canonicalize a JSONL session path using OS path resolution (canonicalizing the file when it
/// exists, or its parent directory + file name when it has not been created yet).
pub fn canonical_jsonl_path(jsonl_path: &Path) -> PathBuf {
    if let Ok(canon) = fs::canonicalize(jsonl_path) {
        return canon;
    }
    if let Ok(target) = fs::read_link(jsonl_path) {
        let joined = if target.is_absolute() {
            target
        } else {
            jsonl_path
                .parent()
                .map_or_else(|| target.clone(), |p| p.join(&target))
        };
        if let Ok(canon) = fs::canonicalize(&joined) {
            return canon;
        }
        if let (Some(parent), Some(name)) = (joined.parent(), joined.file_name()) {
            let base = if parent.as_os_str().is_empty() {
                Path::new(".")
            } else {
                parent
            };
            if let Ok(canon_parent) = fs::canonicalize(base) {
                return canon_parent.join(name);
            }
        }
        return joined;
    }
    if let (Some(parent), Some(name)) = (jsonl_path.parent(), jsonl_path.file_name()) {
        let base = if parent.as_os_str().is_empty() {
            Path::new(".")
        } else {
            parent
        };
        if let Ok(canon_parent) = fs::canonicalize(base) {
            return canon_parent.join(name);
        }
    }
    jsonl_path.to_path_buf()
}

/// Error returned when acquiring an exclusive session file lock fails.
#[derive(Debug)]
pub enum SessionLockError {
    Busy(String),
    Io(String),
}

impl std::fmt::Display for SessionLockError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Busy(msg) | Self::Io(msg) => f.write_str(msg),
        }
    }
}

/// Exclusive advisory OS file lock guarding a persisted JSONL session file across TUI, RPC, and ACP.
///
/// Resolves symlinks (including dangling symlinks) before locking `<real_dir>/<real_stem>.lock`,
/// and intentionally keeps the lock file stable on disk (never unlinking while active/closing) so
/// concurrent Unix `flock` contenders always synchronize on the same inode.
pub struct SessionFileLock {
    _file: File,
}

impl SessionFileLock {
    pub fn lock_path_for(jsonl_path: &Path) -> PathBuf {
        let real = canonical_jsonl_path(jsonl_path);
        let stem = real
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("session");
        match real.parent() {
            Some(dir) if !dir.as_os_str().is_empty() => dir.join(format!("{stem}.lock")),
            _ => PathBuf::from(format!("{stem}.lock")),
        }
    }

    pub fn try_acquire_typed(jsonl_path: &Path) -> Result<Self, SessionLockError> {
        let lock_path = Self::lock_path_for(jsonl_path);
        if let Some(dir) = lock_path.parent()
            && !dir.as_os_str().is_empty()
        {
            fs::create_dir_all(dir).map_err(|err| {
                SessionLockError::Io(format!("failed to open session directory: {err}"))
            })?;
        }
        let mut options = fs::OpenOptions::new();
        options.create(true).truncate(false).read(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let file = options.open(&lock_path).map_err(|err| {
            SessionLockError::Io(format!(
                "failed to lock session `{}`: {err}",
                jsonl_path.display()
            ))
        })?;
        match file.try_lock() {
            Ok(()) => Ok(Self { _file: file }),
            Err(TryLockError::WouldBlock) => Err(SessionLockError::Busy(format!(
                "session `{}` is already open in another jimu instance",
                jsonl_path.display()
            ))),
            Err(err) => Err(SessionLockError::Io(format!(
                "failed to lock session `{}`: {err}",
                jsonl_path.display()
            ))),
        }
    }

    pub fn try_acquire(jsonl_path: &Path) -> Result<Self, String> {
        Self::try_acquire_typed(jsonl_path).map_err(|err| err.to_string())
    }
}

/// Returns `Ok(true)` if the resolved JSONL session file already exists and has non-empty content,
/// `Ok(false)` for non-existent or 0-byte placeholder files, or `Err` on I/O/type errors.
pub fn has_existing_session_content(jsonl_path: &Path) -> Result<bool, String> {
    let real = canonical_jsonl_path(jsonl_path);
    match fs::metadata(&real) {
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(false),
        Err(err) => Err(format!(
            "failed to inspect session `{}`: {err}",
            jsonl_path.display()
        )),
        Ok(meta) if !meta.is_file() => Err(format!(
            "session path `{}` is not a regular file",
            jsonl_path.display()
        )),
        Ok(meta) => Ok(meta.len() > 0),
    }
}

/// Read the recorded working directory from a persisted JSONL session header, if present.
pub fn read_session_cwd(jsonl_path: &Path) -> Option<PathBuf> {
    let real = canonical_jsonl_path(jsonl_path);
    let store = JsonlSessionStore::new(&real);
    let (header, _) = store.load().ok()?;
    header.and_then(|h| h.cwd).map(PathBuf::from)
}

/// Resolve and validate the working directory for a target JSONL session file.
///
/// Only confirmed non-existent (or 0-byte empty) new files fall back to `fallback_cwd`. Any
/// existing non-empty session file MUST be readable, MUST include a `cwd` header, and that
/// directory MUST exist — otherwise an error is returned rather than silently binding workspace
/// tools to the caller's directory.
pub fn resolve_existing_session_cwd(
    jsonl_path: &Path,
    fallback_cwd: &Path,
) -> Result<PathBuf, String> {
    let real = canonical_jsonl_path(jsonl_path);
    if !has_existing_session_content(&real)? {
        return Ok(fallback_cwd.to_path_buf());
    }
    let store = JsonlSessionStore::new(&real);
    let (header, _) = store.load().map_err(|err| {
        format!(
            "failed to read existing session `{}`: {err}",
            jsonl_path.display()
        )
    })?;
    let Some(recorded) = header.and_then(|h| h.cwd).map(PathBuf::from) else {
        return Err(format!(
            "existing session `{}` is missing a working directory (`cwd`) header",
            jsonl_path.display()
        ));
    };
    if !recorded.is_absolute() {
        return Err(format!(
            "existing session `{}` records a relative working directory `{}`; an absolute path is required",
            jsonl_path.display(),
            recorded.display()
        ));
    }
    if !recorded.is_dir() {
        return Err(format!(
            "session `{}` references unavailable working directory `{}`",
            jsonl_path.display(),
            recorded.display()
        ));
    }
    Ok(recorded)
}

/// Resolve persisted [`SessionModelMetadata`] into a runnable [`Model`], using full recorded
/// non-secret routing (`api`, `base_url`, capabilities) when present and falling back to `store`
/// only for legacy bare `(provider, model_id)` records.
pub fn resolve_model_metadata(
    meta: Option<&SessionModelMetadata>,
    store: &ProviderStore,
) -> Option<Model> {
    let meta = meta?;
    let configured = store.model(&meta.provider, &meta.model_id);
    let Some(mut recorded) = meta.to_full_model() else {
        return Some(configured);
    };
    if recorded.api == configured.api
        && crate::providers::same_origin(&recorded.base_url, &configured.base_url)
    {
        recorded.server_tools = configured.server_tools;
    }
    Some(recorded)
}

/// Restore the latest effective model (preserving explicit custom endpoints) and thinking/fast
/// settings recorded on the session root header and active branch.
pub fn restore_branch_preferences(
    header: Option<&SessionHeader>,
    branch_entries: &[SessionEntry],
    store: &ProviderStore,
) -> BranchPreferences {
    let mut latest_model = header.and_then(|h| h.initial_model.clone());
    let mut latest_thinking = header.and_then(|h| {
        h.initial_thinking
            .map(|level| (level, h.initial_fast.unwrap_or(false)))
    });

    for entry in branch_entries {
        match &entry.payload {
            SessionEntryPayload::ModelChange {
                provider,
                model_id,
                api,
                base_url,
                context_window,
                max_output_tokens,
                supports_images,
                supports_reasoning,
            } => {
                latest_model = Some(SessionModelMetadata {
                    provider: provider.clone(),
                    model_id: model_id.clone(),
                    api: api.clone(),
                    base_url: base_url.clone(),
                    context_window: *context_window,
                    max_output_tokens: *max_output_tokens,
                    supports_images: *supports_images,
                    supports_reasoning: *supports_reasoning,
                });
            }
            SessionEntryPayload::ThinkingChange { level, fast } => {
                latest_thinking = Some((*level, *fast));
            }
            _ => {}
        }
    }

    BranchPreferences {
        model: resolve_model_metadata(latest_model.as_ref(), store),
        thinking: latest_thinking,
    }
}

/// Restore the latest model (including custom `api`/`base_url` if recorded) on `session`'s active branch.
pub fn restore_branch_model(session: &KitSession, store: &ProviderStore) -> Option<Model> {
    resolve_model_metadata(session.reconstructed_model_metadata().as_ref(), store)
}

/// Validate that a custom model endpoint URL is `http`/`https` with no embedded credentials,
/// query string, or fragment so secrets are never persisted into session history.
pub fn validate_base_url(raw: &str) -> Result<String, String> {
    parse_base_url(raw).map(|_| raw.to_owned()).ok_or_else(|| {
        "invalid base_url: must be an http/https URL without credentials, query string, or fragment"
            .to_owned()
    })
}

/// Atomically persist ONE complete non-secret `ModelChange` record and switch the active model
/// only after persistence succeeds.
pub fn set_model_atomic(session: &KitSession, model: Model) -> Result<(), String> {
    if !model.base_url.is_empty() {
        validate_base_url(&model.base_url)?;
    }
    session.set_model(model).map_err(|err| err.to_string())
}

/// Synchronize a newly opened or reopened session's active model with either the active branch's
/// recorded route (plus optional CLI `--api`/`--base-url`/`--context-window` overrides) or an
/// explicit `--provider`/`--model` override.
pub fn apply_session_model_on_open(
    session: &KitSession,
    provider_store: &ProviderStore,
    requested_model: &Model,
    restore_from_branch: bool,
    api_override: Option<ApiKind>,
    base_url_override: Option<String>,
    context_window_override: Option<u32>,
) -> Result<(), String> {
    if restore_from_branch {
        if let Some(restored) = restore_branch_model(session, provider_store) {
            let mut effective = restored.clone();
            if let Some(api) = api_override {
                effective.api = api;
            }
            if let Some(url) = base_url_override {
                effective.base_url = url;
            }
            if let Some(cw) = context_window_override {
                effective.context_window = cw;
            }
            let overridden = effective.api != restored.api
                || effective.base_url != restored.base_url
                || effective.context_window != restored.context_window;
            if overridden {
                set_model_atomic(session, effective)?;
            } else {
                session.restore_model(restored).map_err(|e| e.to_string())?;
            }
        }
    } else {
        let same_route = restore_branch_model(session, provider_store).is_some_and(|recorded| {
            recorded.provider == requested_model.provider
                && recorded.id == requested_model.id
                && recorded.api == requested_model.api
                && recorded.base_url == requested_model.base_url
                && recorded.context_window == requested_model.context_window
        });
        if !same_route && !requested_model.id.trim().is_empty() {
            set_model_atomic(session, requested_model.clone())?;
        }
    }
    Ok(())
}

/// Build the shared HTTP transport (or reuse an injected test override).
pub fn build_http_transport(
    override_transport: Option<Arc<dyn HttpTransport>>,
    env: &super::env::ResolvedEnv,
) -> Result<Arc<dyn HttpTransport>, String> {
    match override_transport {
        Some(transport) => Ok(transport),
        None => Ok(Arc::new(env.transport()?)),
    }
}

/// Wrap the base streaming client with shared `providers.json` + `auth.json` resolution.
pub fn build_auth_provider(
    store: Arc<ProviderStore>,
    transport: Arc<dyn HttpTransport>,
    provider_override: Option<Arc<dyn StreamProvider>>,
    allow_override: bool,
    preserve_explicit_endpoint: bool,
) -> Arc<dyn StreamProvider> {
    let inner_provider: Arc<dyn StreamProvider> =
        provider_override.unwrap_or_else(|| Arc::new(Client::new(Arc::clone(&transport))));
    Arc::new(AuthStreamProvider {
        store,
        provider: inner_provider,
        transport,
        allow_override,
        preserve_explicit_endpoint,
    })
}

/// Build unified [`SkillDiscoveryConfig`] including `.jimu/skills`, `~/.jimu/skills`, CLI roots,
/// and any extra workspace directories.
pub fn build_skill_discovery(
    cwd: &Path,
    jimu_home: &Path,
    walk_boundary: WalkBoundary,
    extra_skill_dirs: &[PathBuf],
    additional_directories: &[PathBuf],
) -> SkillDiscoveryConfig {
    SkillDiscoveryConfig {
        cwd: Some(cwd.to_path_buf()),
        walk_boundary,
        project_skill_dirs: vec![".jimu/skills".into()],
        user_skill_dirs: vec![jimu_home.join("skills")],
        extra_roots: extra_skill_dirs
            .iter()
            .cloned()
            .chain(
                additional_directories
                    .iter()
                    .flat_map(|path| [path.join(".agents/skills"), path.join(".jimu/skills")]),
            )
            .collect(),
        ..SkillDiscoveryConfig::default()
    }
}

/// Build unified [`InstructionDiscoveryConfig`] with `~/.jimu` prioritized first in `user_dirs`.
pub fn build_instruction_discovery(
    base: Option<&InstructionDiscoveryConfig>,
    cwd: &Path,
    jimu_home: &Path,
    additional_directories: &[PathBuf],
) -> Option<InstructionDiscoveryConfig> {
    base.cloned().map(|mut discovery| {
        discovery.cwd = Some(cwd.to_path_buf());
        discovery
            .additional_directories
            .extend(additional_directories.iter().cloned());
        if !discovery.user_dirs.iter().any(|dir| dir == jimu_home) {
            discovery.user_dirs.insert(0, jimu_home.to_path_buf());
        }
        discovery
    })
}

/// Format workspace background tool events into [`BackgroundNotification`]s for a session inbox.
pub fn make_background_callback<F>(resolve_sender: F) -> BackgroundEventCallback
where
    F: Fn() -> Option<BackgroundEventSender> + Send + Sync + 'static,
{
    Arc::new(move |event: BackgroundToolEvent| {
        let Some(sender) = resolve_sender() else {
            return;
        };
        let (source_id, kind, summary) = match &event {
            BackgroundToolEvent::MonitorLines { id, name, .. } => (
                id.clone(),
                "monitor_lines".to_string(),
                format!("Monitor {name} produced output"),
            ),
            BackgroundToolEvent::MonitorExited { id, name, .. } => (
                id.clone(),
                "monitor_exited".to_string(),
                format!("Monitor {name} exited"),
            ),
            BackgroundToolEvent::ShellExited {
                session_id,
                command,
                ..
            } => (
                session_id.to_string(),
                "shell_exited".to_string(),
                format!("Shell command exited: {command}"),
            ),
        };
        let xml_payload = format_background_events_xml(&[event]);
        sender.send(BackgroundNotification {
            source_id,
            kind,
            summary,
            xml_payload,
            timestamp_ms: now_ms(),
        });
    })
}

/// Built-in tools and managed background process handles produced by [`build_workspace_tools`].
#[derive(Default)]
pub struct BuiltWorkspaceTools {
    pub tools: Vec<Arc<dyn AgentTool>>,
    #[cfg(not(target_os = "ios"))]
    pub processes: Option<ProcessSessionManager>,
    #[cfg(not(target_os = "ios"))]
    pub monitors: Option<MonitorManager>,
}

impl BuiltWorkspaceTools {
    pub async fn shutdown(&self) {
        #[cfg(not(target_os = "ios"))]
        {
            if let Some(processes) = &self.processes {
                processes.shutdown().await;
            }
            if let Some(monitors) = &self.monitors {
                monitors.shutdown().await;
            }
        }
    }
}

/// Build the configured subset of built-in workspace tools (`read`, `write`, `edit`, `apply_patch`,
/// `find`, `grep`, `exec_command`, `write_stdin`, `monitor`, optional `sleep`, and `web_fetch`).
pub fn build_workspace_tools(
    cwd: &Path,
    transport: &Arc<dyn HttpTransport>,
    selection: &ToolSelection,
    env: &super::env::ResolvedEnv,
    #[cfg_attr(target_os = "ios", allow(unused_variables))] bg_callback: Option<
        BackgroundEventCallback,
    >,
    existing_web_fetch: Option<Arc<WebFetchTool>>,
) -> BuiltWorkspaceTools {
    if selection.is_empty() {
        return BuiltWorkspaceTools::default();
    }

    let enabled = selection.workspace_tool_set();
    let mut child_values: Vec<_> = env.values().collect();
    if env.get("AI_AGENT").is_none() && !env.removed().any(|key| key == "AI_AGENT") {
        child_values.push(("AI_AGENT".into(), "jimu".into()));
    }
    let mut workspace = WorkspaceToolsConfig::new(cwd)
        .with_enabled_tools(enabled.clone())
        .with_env_provider(Arc::new(move || {
            let values = child_values.clone();
            Box::pin(async move { values })
        }));
    workspace.remove_env = env.removed().cloned().collect();

    let mut tools: Vec<Arc<dyn AgentTool>> = if enabled == BuiltinToolSet::empty() {
        Vec::new()
    } else {
        WorkspaceTools::build(workspace.clone())
    };

    let wake_gate = WakeGate::new();

    #[cfg(not(target_os = "ios"))]
    let mut local_processes = None;
    #[cfg(not(target_os = "ios"))]
    let mut local_monitors = None;

    #[cfg(not(target_os = "ios"))]
    {
        let workspace = Arc::new(workspace);
        if selection.uses_process_manager() {
            let processes = ProcessSessionManager::new(
                Arc::clone(&workspace),
                wake_gate.clone(),
                bg_callback.clone(),
            );
            if selection.is_enabled("exec_command") {
                tools.push(Arc::new(ExecCommandTool::new(processes.clone())));
            }
            if selection.is_enabled("write_stdin") {
                tools.push(Arc::new(WriteStdinTool::new(processes.clone())));
            }
            local_processes = Some(processes);
        }

        if selection.uses_monitor_manager() {
            let monitors = MonitorManager::new(workspace, wake_gate.clone(), bg_callback);
            tools.push(Arc::new(MonitorTool::new(monitors.clone())));
            local_monitors = Some(monitors);
        }
    }

    if selection.is_enabled("sleep") {
        tools.push(Arc::new(SleepTool::new(wake_gate)));
    }

    if selection.is_enabled("web_fetch") {
        let tool = existing_web_fetch.unwrap_or_else(|| {
            Arc::new(WebFetchTool::new(
                Arc::clone(transport),
                WebFetchConfig::default(),
            ))
        });
        tools.push(tool);
    }

    BuiltWorkspaceTools {
        tools,
        #[cfg(not(target_os = "ios"))]
        processes: local_processes,
        #[cfg(not(target_os = "ios"))]
        monitors: local_monitors,
    }
}

/// Loaded QuickJS extensions runtime and its validated tools.
pub struct LoadedExtensions {
    pub runtime: Arc<JsExtensionRuntime>,
    pub tools: Vec<Arc<dyn AgentTool>>,
}

/// Reserved names that QuickJS extensions may never claim (gateway tools + all built-in tools,
/// even when a built-in tool is disabled via `--tools`).
pub fn reserved_extension_tool_names(extra_existing: &HashSet<String>) -> HashSet<String> {
    let mut forbidden = extra_existing.clone();
    forbidden.extend(["call_tool", "tool_search"].map(str::to_owned));
    forbidden.extend(ALL_BUILTIN_TOOL_NAMES.iter().map(|name| (*name).to_owned()));
    forbidden
}

/// Validate extension tool names against reserved gateway/built-in names and existing tools.
pub fn validate_extension_tools(
    tools: &[Arc<dyn AgentTool>],
    existing_names: &HashSet<String>,
) -> Result<(), String> {
    let mut seen = reserved_extension_tool_names(existing_names);
    for tool in tools {
        let name = tool.definition().name;
        if !seen.insert(name.clone()) {
            return Err(format!(
                "extension tool `{name}` uses a reserved or duplicate name"
            ));
        }
    }
    Ok(())
}

/// Discover user and trusted project extensions. Project files override user files of the same
/// name. Append the resolved explicit entries, expand directories, and deduplicate by canonical path.
pub fn discover_extension_paths(
    jimu_home: &Path,
    project_root: Option<&Path>,
    explicit: &[PathBuf],
) -> Vec<PathBuf> {
    let mut by_name: std::collections::BTreeMap<String, PathBuf> =
        std::collections::BTreeMap::new();

    let user_dir = jimu_home.join("extensions");
    let project_dir = project_root.map(|p| p.join(".jimu/extensions"));

    let mut auto_dirs = vec![user_dir.clone()];
    if let Some(project_dir) = project_dir
        && !paths_same_dir(&user_dir, &project_dir)
    {
        auto_dirs.push(project_dir);
    }

    for dir in auto_dirs {
        let Ok(read_dir) = fs::read_dir(&dir) else {
            continue;
        };
        let mut files: Vec<PathBuf> = read_dir
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| path.is_file() && is_js_extension_file(path))
            .collect();
        files.sort();
        for path in files {
            if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
                by_name.insert(name.to_owned(), path);
            }
        }
    }

    let mut result = Vec::new();
    let mut seen: HashSet<PathBuf> = HashSet::new();
    let mut push_unique = |path: PathBuf| {
        let key = fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
        if seen.insert(key) {
            result.push(path);
        }
    };

    for (_, path) in by_name {
        push_unique(path);
    }
    for path in explicit {
        push_expanded_extension_path(path.clone(), &mut push_unique);
    }

    result
}

pub(super) fn is_js_extension_file(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("js") || ext.eq_ignore_ascii_case("mjs"))
}

fn push_expanded_extension_path(path: PathBuf, push_unique: &mut impl FnMut(PathBuf)) {
    if path.is_dir() {
        let Ok(read_dir) = fs::read_dir(&path) else {
            return;
        };
        let mut files: Vec<PathBuf> = Vec::new();
        for entry in read_dir.flatten() {
            let entry_path = entry.path();
            if entry_path.is_file() && is_js_extension_file(&entry_path) {
                files.push(entry_path);
            } else if entry_path.is_dir() {
                let index_js = entry_path.join("index.js");
                let index_mjs = entry_path.join("index.mjs");
                if index_js.is_file() {
                    files.push(index_js);
                } else if index_mjs.is_file() {
                    files.push(index_mjs);
                }
            }
        }
        files.sort();
        for file in files {
            push_unique(file);
        }
    } else {
        push_unique(path);
    }
}

pub(super) fn expand_user_path(path: &Path, base_dir: &Path) -> PathBuf {
    if let Some(s) = path.to_str()
        && let Some(rest) = s.strip_prefix("~/")
        && let Some(home) = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"))
    {
        return PathBuf::from(home).join(rest);
    }
    if path.is_relative() {
        base_dir.join(path)
    } else {
        path.to_path_buf()
    }
}

/// Load QuickJS extensions and validate their registered tool names.
pub fn load_js_extensions(
    paths: &[PathBuf],
    existing_names: &HashSet<String>,
) -> Result<Option<LoadedExtensions>, String> {
    if paths.is_empty() {
        return Ok(None);
    }
    let js_cfg = paths
        .iter()
        .fold(JsExtensionConfig::new(), |cfg, path| cfg.with_file(path));
    let runtime = Arc::new(
        JsExtensionRuntime::new(js_cfg)
            .map_err(|err| format!("failed to load JS extensions: {err}"))?,
    );
    let tools = runtime.tools();
    validate_extension_tools(&tools, existing_names)?;
    Ok(Some(LoadedExtensions { runtime, tools }))
}

/// Consistent deferred gateway policy shared by all modes:
/// expose resident `tool_search` & `call_tool` whenever built-in tools, codemode, extension
/// tools, or MCP are enabled; omit them in pure `--no-tools` chat-only runs (including runs that
/// only load UI-only / hook-only JS extensions with zero registered tools).
pub fn should_enable_deferred_gateway(
    selection: &ToolSelection,
    has_extension_tools: bool,
    has_mcp: bool,
) -> bool {
    !selection.is_empty() || has_extension_tools || has_mcp
}

/// Materialize built-in user docs (when `read` is enabled and no custom prompt was provided) and
/// resolve the base system prompt.
pub fn resolve_system_prompt(
    explicit: Option<&str>,
    cwd: &Path,
    jimu_home: &Path,
    selection: &ToolSelection,
    has_any_tools: bool,
) -> String {
    if let Some(prompt) = explicit {
        return prompt.to_owned();
    }
    let docs_dir = if selection.is_enabled("read") {
        crate::docs::ensure_user_docs(jimu_home)
    } else {
        None
    };
    crate::prompt::build_default_system_prompt(cwd, has_any_tools, docs_dir.as_deref())
}

pub type ToolWrapper<'a> = dyn Fn(Arc<dyn AgentTool>) -> Arc<dyn AgentTool> + 'a;

/// Provider and MCP connections for one resolved configuration snapshot.
pub struct HostConnections {
    pub host: HostConfig,
    pub transport: Arc<dyn HttpTransport>,
    pub provider_store: Arc<ProviderStore>,
    pub provider: Arc<dyn StreamProvider>,
    pub mcp_hub: Arc<super::mcp::McpHub>,
}

impl HostConnections {
    pub async fn open(
        host: HostConfig,
        cancel: jimu_ai::CancelToken,
    ) -> Result<(Self, Vec<String>), String> {
        let transport = build_http_transport(host.transport_override.clone(), &host.env)?;
        let provider_store = Arc::new(ProviderStore::new(host.provider_store_config()));
        provider_store
            .refresh_catalog(&*transport, cancel.clone())
            .await;
        let mut warnings = provider_store.warnings();
        let provider = build_auth_provider(
            provider_store.clone(),
            transport.clone(),
            host.provider_override.clone(),
            host.provider_override.is_some(),
            true,
        );
        let (hub, mcp_warnings) = super::mcp::McpHub::connect(
            host.resolve_mcp_entries(&[])?,
            &host.env,
            &host.cwd,
            transport.clone(),
            cancel,
        )
        .await
        .map_err(|e| e.to_string())?;
        warnings.extend(mcp_warnings);
        Ok((
            Self {
                host,
                transport,
                provider_store,
                provider,
                mcp_hub: Arc::new(hub),
            },
            warnings,
        ))
    }
}

/// Per-session resources and protocol hooks supplied by the front end.
pub struct SessionResources<'a> {
    pub cwd: &'a Path,
    pub transport: &'a Arc<dyn HttpTransport>,
    pub additional_directories: &'a [PathBuf],
    pub web_fetch: Option<Arc<WebFetchTool>>,
    pub wrap_tool: Option<&'a ToolWrapper<'a>>,
    pub extensions: Option<&'a LoadedExtensions>,
    pub extension_middleware: Option<Arc<dyn AgentMiddleware>>,
    pub has_mcp: bool,
}

pub struct OpenSession {
    pub session: KitSession,
    pub built_tools: BuiltWorkspaceTools,
    pub system_prompt: String,
}

impl HostConfig {
    pub fn session_options(&self, model: Model) -> KitSessionConfig {
        let mut options = KitSessionConfig::new(model);
        options.thinking_level = self.thinking;
        options.fast = self.fast;
        options.steering_mode = jimu_agent::QueueMode::All;
        options.compaction.compaction_reserve_tokens = self.compact_tokens;
        options
    }

    pub fn open_session(
        &self,
        provider: Arc<dyn StreamProvider>,
        mut opts: KitSessionConfig,
        resources: SessionResources<'_>,
    ) -> Result<OpenSession, String> {
        let cwd = resources.cwd;
        opts.cwd = Some(cwd.to_string_lossy().into_owned());
        opts.enable_codemode = self.tools.is_enabled("exec");
        opts.skill_discovery = build_skill_discovery(
            cwd,
            &self.jimu_home,
            self.skill_walk_boundary,
            &self.skill_dirs,
            resources.additional_directories,
        );
        opts.instruction_discovery = build_instruction_discovery(
            (!self.instructions_disabled).then_some(&self.instructions),
            cwd,
            &self.jimu_home,
            resources.additional_directories,
        );
        let sender = Arc::new(std::sync::OnceLock::<BackgroundEventSender>::new());
        let slot = sender.clone();
        let built_tools = build_workspace_tools(
            cwd,
            resources.transport,
            &self.tools,
            &self.env,
            Some(make_background_callback(move || slot.get().cloned())),
            resources.web_fetch,
        );
        for tool in &built_tools.tools {
            let tool = match resources.wrap_tool {
                Some(wrap) => wrap(tool.clone()),
                None => tool.clone(),
            };
            opts.tools.push(KitToolSpec::resident(tool));
        }
        let mut js_middleware = resources.extension_middleware;
        if let Some(ext) = resources.extensions {
            validate_extension_tools(
                &ext.tools,
                &opts
                    .tools
                    .iter()
                    .map(|t| t.tool.definition().name)
                    .collect(),
            )?;
            opts.tools
                .extend(ext.tools.iter().cloned().map(KitToolSpec::deferred));
            js_middleware.get_or_insert_with(|| ext.runtime.clone());
        }
        if let Some(hook) = js_middleware {
            opts.middlewares.insert(0, hook);
        }
        opts.enable_deferred_gateway = should_enable_deferred_gateway(
            &self.tools,
            resources.extensions.is_some_and(|e| !e.tools.is_empty()),
            resources.has_mcp,
        );
        opts.system_prompt = resolve_system_prompt(
            self.system_prompt.as_deref(),
            cwd,
            &self.jimu_home,
            &self.tools,
            opts.enable_deferred_gateway,
        );
        let system_prompt = opts.system_prompt.clone();
        let session =
            KitSession::new(provider, opts).map_err(|e| format!("Could not open session: {e}"))?;
        let _ = sender.set(session.background_sender());
        Ok(OpenSession {
            session,
            built_tools,
            system_prompt,
        })
    }
}
