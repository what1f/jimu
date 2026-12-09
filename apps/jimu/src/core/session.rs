//! Unified host runtime assembly shared across TUI, ACP, RPC, and one-shot (`-p`) modes.
//!
//! Every mode constructs its session through this single pipeline so built-in tools, deferred
//! gateway (`tool_search` / `call_tool`), command tools, lifecycle hooks, MCP servers, skills,
//! instructions, and default system prompts stay 100% consistent regardless of interaction surface.

use crate::{
    command_tools::build_command_tools,
    hooks::HookRuntime,
    mcp::{McpServerConfig, McpServerEntry, resolve_mcp_entries},
    providers::{
        AuthStreamProvider, ProviderStore, ProviderStoreConfig, clamp_thinking_level_for_model,
        now_ms, parse_base_url, save,
    },
    tools::{ALL_BUILTIN_TOOL_NAMES, ToolSelection},
};
use jimu_agent::{AgentMiddleware, AgentTool};
use jimu_ai::{ApiKind, Client, HttpTransport, Model, StreamProvider, ThinkingLevel};
use jimu_kit::{
    BackgroundEventSender, BackgroundNotification, CALL_TOOL_NAME, CODEMODE_EXEC_TOOL_NAME,
    InstructionDiscoveryConfig, KitSession, KitSessionConfig, KitToolSpec, ModelResolver,
    SkillDiscoveryConfig, WalkBoundary,
};
use jimu_session::{SessionEntry, SessionEntryPayload, SessionHeader, SessionModelMetadata};
use jimu_tools::{
    BackgroundEventCallback, BackgroundToolEvent, BuiltinToolSet, SleepTool, WakeGate,
    WebFetchConfig, WebFetchTool, WorkspaceTools, WorkspaceToolsConfig,
    format_background_events_xml,
};
#[cfg(not(target_os = "ios"))]
use jimu_tools::{
    ExecCommandTool, MonitorManager, MonitorTool, ProcessSessionManager, WriteStdinTool,
};
use serde::Deserialize;
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
    sync::Arc,
    time::UNIX_EPOCH,
};
use uuid::Uuid;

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

    pub fn build_command_tools(
        &self,
        cwd: &Path,
        existing_names: &HashSet<String>,
    ) -> Result<Vec<Arc<dyn AgentTool>>, String> {
        build_command_tools(
            &self.command_tools,
            cwd,
            &self.env,
            &reserved_custom_tool_names(existing_names),
        )
    }

    /// Explicit CLI `--thinking` override, if passed on the command line.
    pub fn explicit_thinking(&self) -> Option<ThinkingLevel> {
        self.loader
            .flags
            .get("thinking")
            .and_then(|value| serde_json::from_value(value.clone()).ok())
    }

    /// Explicit CLI `--fast` override, if passed on the command line.
    pub fn explicit_fast(&self) -> Option<bool> {
        self.loader
            .flags
            .get("fast")
            .and_then(serde_json::Value::as_bool)
    }

    /// Collect all explicit CLI model/thinking/fast overrides for opening or resuming a session.
    pub fn open_overrides(&self) -> SessionOpenOverrides {
        SessionOpenOverrides {
            api: self.api.clone(),
            base_url: self.base_url.clone(),
            context_window: self.context_window,
            max_output_tokens: self.max_output_tokens,
            thinking: self.explicit_thinking(),
            fast: self.explicit_fast(),
        }
    }
}

pub async fn login(config: &HostConfig) -> Result<(), String> {
    let http = config.env.transport();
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

/// Read ONLY the first non-empty JSONL record to extract `SessionHeader` without parsing or
/// allocating any subsequent message/image entries.
fn read_session_header_only(path: &Path) -> Result<Option<SessionHeader>, String> {
    use std::io::{BufRead, BufReader};
    #[derive(Deserialize)]
    #[serde(tag = "record", rename_all = "snake_case")]
    enum HeaderOnlyRecord {
        Header(Box<SessionHeader>),
        Entry(serde::de::IgnoredAny),
    }

    let file = fs::File::open(path).map_err(|err| err.to_string())?;
    let mut reader = BufReader::new(file);
    let mut line = String::new();
    loop {
        line.clear();
        let n = reader.read_line(&mut line).map_err(|err| err.to_string())?;
        if n == 0 {
            return Ok(None);
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let parsed: HeaderOnlyRecord =
            serde_json::from_str(trimmed).map_err(|err| format!("line 1: {err}"))?;
        return match parsed {
            HeaderOnlyRecord::Header(h) => Ok(Some(*h)),
            HeaderOnlyRecord::Entry(_) => Ok(None),
        };
    }
}

/// Read the recorded working directory from a persisted JSONL session header, if present.
pub fn read_session_cwd(jsonl_path: &Path) -> Option<PathBuf> {
    let real = canonical_jsonl_path(jsonl_path);
    let header = read_session_header_only(&real).ok()?;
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
    let header = read_session_header_only(&real).map_err(|err| {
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

/// Resolve persisted [`SessionModelMetadata`] into a runnable [`Model`] using `store`'s
/// configured model as base so display name, cost, headers, compat, and server_tools survive
/// resume cleanly (while never leaking host headers or server_tools across API or origin changes).
pub fn resolve_model_metadata(
    meta: Option<&SessionModelMetadata>,
    store: &ProviderStore,
) -> Option<Model> {
    let meta = meta?;
    let configured = store.model(&meta.provider, &meta.model_id);
    meta.resolve_model(Some(&configured))
}

/// Construct a [`ModelResolver`] backed by `store` so [`KitSession::new`] and [`KitSession::fork`]
/// share the exact same host model resolution pipeline.
pub fn make_model_resolver(store: Arc<ProviderStore>) -> ModelResolver {
    Arc::new(move |meta| resolve_model_metadata(Some(meta), &store))
}

/// Apply optional `api` / `base_url` overrides onto `model`, clearing `server_tools` and `headers`
/// whenever the API protocol or HTTP origin changes and re-syncing `server_tools` from `store`
/// when the resulting endpoint matches the configured provider route.
pub fn apply_model_endpoint_overrides(
    model: &mut Model,
    store: &ProviderStore,
    api: Option<&ApiKind>,
    base_url: Option<&str>,
) {
    let api_changed = api.is_some_and(|a| *a != model.api);
    let origin_changed =
        base_url.is_some_and(|url| !crate::providers::same_origin(&model.base_url, url));
    if let Some(a) = api {
        model.api = a.clone();
    }
    if let Some(url) = base_url {
        model.base_url = url.to_owned();
    }
    if api_changed || origin_changed {
        model.server_tools.clear();
        model.headers.clear();
        let configured = store.model(&model.provider, &model.id);
        if configured.api == model.api
            && crate::providers::same_origin(&configured.base_url, &model.base_url)
        {
            model.server_tools = configured.server_tools;
        }
    }
}

/// Explicit per-open overrides applied on top of a newly opened or resumed session.
#[derive(Clone, Debug, Default)]
pub struct SessionOpenOverrides {
    pub api: Option<ApiKind>,
    pub base_url: Option<String>,
    pub context_window: Option<u32>,
    pub max_output_tokens: Option<u32>,
    pub thinking: Option<ThinkingLevel>,
    pub fast: Option<bool>,
}

/// Resolve effective model and thinking/fast preferences from a lightweight [`SessionRecord`]
/// without needing full deserialized `SessionEntry` history.
pub fn restore_record_preferences(
    record: &SessionRecord,
    store: &ProviderStore,
) -> BranchPreferences {
    let latest_model = record.latest_model.as_ref().or_else(|| {
        record
            .header
            .as_ref()
            .and_then(|h| h.initial_model.as_ref())
    });
    let latest_thinking = record.latest_thinking.or_else(|| {
        record.header.as_ref().and_then(|h| {
            h.initial_thinking
                .map(|level| (level, h.initial_fast.unwrap_or(false)))
        })
    });
    BranchPreferences {
        model: resolve_model_metadata(latest_model, store),
        thinking: latest_thinking,
    }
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
            SessionEntryPayload::ModelChange { .. } => {
                latest_model = entry.payload.model_change_metadata();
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

/// Synchronize a newly opened or reopened session's active model, thinking level, and fast mode
/// with either the active branch's recorded state (plus optional CLI/request overrides) or an
/// explicit `--provider`/`--model` selection.
pub fn apply_session_model_on_open(
    session: &KitSession,
    provider_store: &ProviderStore,
    requested_model: &Model,
    restore_from_branch: bool,
    overrides: &SessionOpenOverrides,
) -> Result<(), String> {
    if restore_from_branch {
        if let Some(restored) = restore_branch_model(session, provider_store) {
            let mut effective = restored.clone();
            apply_model_endpoint_overrides(
                &mut effective,
                provider_store,
                overrides.api.as_ref(),
                overrides.base_url.as_deref(),
            );
            if let Some(cw) = overrides.context_window {
                effective.context_window = cw;
            }
            if let Some(mot) = overrides.max_output_tokens {
                effective.max_output_tokens = mot;
            }
            let overridden = effective.api != restored.api
                || effective.base_url != restored.base_url
                || effective.context_window != restored.context_window
                || effective.max_output_tokens != restored.max_output_tokens;
            if overridden {
                set_model_atomic(session, effective)?;
            } else if session.model() != restored {
                session.restore_model(restored).map_err(|e| e.to_string())?;
            }
        }
    } else {
        let mut target = requested_model.clone();
        apply_model_endpoint_overrides(
            &mut target,
            provider_store,
            overrides.api.as_ref(),
            overrides.base_url.as_deref(),
        );
        if let Some(cw) = overrides.context_window {
            target.context_window = cw;
        }
        if let Some(mot) = overrides.max_output_tokens {
            target.max_output_tokens = mot;
        }
        let same_route = restore_branch_model(session, provider_store).is_some_and(|recorded| {
            recorded.provider == target.provider
                && recorded.id == target.id
                && recorded.api == target.api
                && recorded.base_url == target.base_url
                && recorded.context_window == target.context_window
                && recorded.max_output_tokens == target.max_output_tokens
        });
        if !same_route && !target.id.trim().is_empty() {
            set_model_atomic(session, target)?;
        }
    }

    let active_model = session.model();
    let desired_thinking = overrides
        .thinking
        .unwrap_or_else(|| session.thinking_level());
    let clamped_thinking =
        clamp_thinking_level_for_model(provider_store, &active_model, desired_thinking);
    if clamped_thinking != session.thinking_level() {
        session
            .set_thinking_level(clamped_thinking)
            .map_err(|e| e.to_string())?;
    }
    if let Some(fast) = overrides.fast
        && fast != session.fast()
    {
        session.set_fast(fast).map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// Build the shared HTTP transport (or reuse an injected test override).
pub fn build_http_transport(
    override_transport: Option<Arc<dyn HttpTransport>>,
    env: &super::env::ResolvedEnv,
) -> Arc<dyn HttpTransport> {
    override_transport.unwrap_or_else(|| Arc::new(env.transport()))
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

/// Build the configured subset of built-in workspace tools (`read`, `write`, `edit`,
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

/// Reserved names that custom command tools may never claim (gateway tools + all built-in tools,
/// even when a built-in tool is disabled via `--tools`).
pub fn reserved_custom_tool_names(extra_existing: &HashSet<String>) -> HashSet<String> {
    let mut forbidden = extra_existing.clone();
    forbidden.extend(["call_tool", "tool_search"].map(str::to_owned));
    forbidden.extend(ALL_BUILTIN_TOOL_NAMES.iter().map(|name| (*name).to_owned()));
    forbidden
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

/// Consistent deferred gateway policy shared by all modes:
/// expose resident `tool_search` & `call_tool` whenever built-in tools, codemode, command
/// tools, or MCP are enabled; omit them in pure `--no-tools` chat-only runs.
pub fn should_enable_deferred_gateway(
    selection: &ToolSelection,
    has_command_tools: bool,
    has_mcp: bool,
) -> bool {
    !selection.is_empty() || has_command_tools || has_mcp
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
    _catalog: crate::providers::CatalogRefresh,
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
        let transport = build_http_transport(host.transport_override.clone(), &host.env);
        let provider_store = Arc::new(ProviderStore::new(host.provider_store_config()));
        let catalog = provider_store.refresh_in_background(transport.clone());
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
                _catalog: catalog,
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
    pub provider_store: Option<Arc<ProviderStore>>,
    pub additional_directories: &'a [PathBuf],
    pub web_fetch: Option<Arc<WebFetchTool>>,
    pub wrap_tool: Option<&'a ToolWrapper<'a>>,
    pub hook_runtime: Option<Arc<HookRuntime>>,
    pub has_mcp: bool,
}

pub struct OpenSession {
    pub session: Arc<KitSession>,
    pub built_tools: BuiltWorkspaceTools,
    pub command_tool_names: Vec<String>,
    pub hook_runtime: Option<Arc<HookRuntime>>,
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

        let existing_names: HashSet<String> = opts
            .tools
            .iter()
            .map(|t| t.tool.definition().name)
            .collect();
        let command_tools = self.build_command_tools(cwd, &existing_names)?;
        let command_tool_names: Vec<String> =
            command_tools.iter().map(|t| t.definition().name).collect();
        for tool in command_tools {
            let tool = match resources.wrap_tool {
                Some(wrap) => wrap(tool),
                None => tool,
            };
            opts.tools.push(KitToolSpec::deferred(tool));
        }

        let hook_runtime = resources.hook_runtime.or_else(|| {
            (!self.hooks.is_empty()).then(|| {
                let runtime = Arc::new(HookRuntime::new(
                    self.hooks.clone(),
                    cwd.to_path_buf(),
                    self.env.clone(),
                    resources.transport.clone(),
                ));
                runtime.set_permission_mode(&self.initial_mode);
                runtime
            })
        });
        if let Some(hooks) = &hook_runtime {
            opts.middlewares
                .insert(0, hooks.clone() as Arc<dyn AgentMiddleware>);
            opts.lifecycle_hooks
                .insert(0, hooks.clone() as Arc<dyn jimu_kit::SessionLifecycleHook>);
        }

        opts.enable_deferred_gateway = should_enable_deferred_gateway(
            &self.tools,
            !command_tool_names.is_empty(),
            resources.has_mcp,
        );
        opts.system_prompt = resolve_system_prompt(
            self.system_prompt.as_deref(),
            cwd,
            &self.jimu_home,
            &self.tools,
            opts.enable_deferred_gateway,
        );
        if let Some(store) = resources.provider_store {
            opts = opts.with_model_resolver(make_model_resolver(store));
        }
        let system_prompt = opts.system_prompt.clone();
        let session = Arc::new(
            KitSession::new(provider, opts).map_err(|e| format!("Could not open session: {e}"))?,
        );
        if let Some(hooks) = &hook_runtime {
            let weak = Arc::downgrade(&session);
            hooks.bind_session(
                session.session_id(),
                Arc::new(move |reason| {
                    if let Some(s) = weak.upgrade() {
                        s.follow_up_meta(format!("stop_hook_{}", Uuid::now_v7()), reason);
                    }
                }),
            );
        }
        let _ = sender.set(session.background_sender());
        Ok(OpenSession {
            session,
            built_tools,
            command_tool_names,
            hook_runtime,
            system_prompt,
        })
    }
}

/// Result of hot-reloading dynamic extensions (`command_tools`, `hooks`, `skills`) on a live session.
#[derive(Debug, Clone)]
pub struct ReloadExtensionsResult {
    pub command_tool_names: Vec<String>,
    pub hook_count: usize,
    pub warnings: Vec<String>,
}

/// Hot-reload command tools, lifecycle hooks, and skills onto a live [`KitSession`] from a freshly
/// resolved [`HostConfig`].
///
/// `tracked_command_tools` is updated immediately after removing old command tools so a failed
/// `upsert_tools` never leaves stale removed names behind.
pub fn reload_session_extensions(
    session: &KitSession,
    next_host: &HostConfig,
    cwd: &Path,
    tracked_command_tools: &mut Vec<String>,
    hook_runtime: Option<&HookRuntime>,
    wrap_tool: Option<&ToolWrapper<'_>>,
) -> Result<ReloadExtensionsResult, String> {
    let old_name_set: HashSet<&str> = tracked_command_tools.iter().map(String::as_str).collect();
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

    let new_tools = next_host.build_command_tools(cwd, &existing_names)?;
    let old_refs: Vec<&str> = tracked_command_tools.iter().map(String::as_str).collect();
    if !old_refs.is_empty() {
        session.remove_tools(&old_refs).map_err(|e| e.to_string())?;
        tracked_command_tools.clear();
    }

    let has_gateway = session
        .resident_tool_definitions()
        .into_iter()
        .any(|def| def.name == CALL_TOOL_NAME || def.name == CODEMODE_EXEC_TOOL_NAME);
    let mut warnings = Vec::new();
    if !new_tools.is_empty() {
        if has_gateway {
            let names: Vec<String> = new_tools.iter().map(|t| t.definition().name).collect();
            let wrapped: Vec<Arc<dyn AgentTool>> = match wrap_tool {
                Some(wrap) => new_tools.into_iter().map(wrap).collect(),
                None => new_tools,
            };
            session.upsert_tools(wrapped).map_err(|e| e.to_string())?;
            *tracked_command_tools = names;
        } else {
            warnings.push(
                "command_tools require a deferred tool gateway (disabled by --no-tools)".to_owned(),
            );
        }
    }

    let hook_count = if let Some(hooks) = hook_runtime {
        hooks.replace_config(next_host.hooks.clone(), next_host.env.clone());
        hooks.handler_count()
    } else {
        0
    };
    let _ = session.reload_skills();

    Ok(ReloadExtensionsResult {
        command_tool_names: tracked_command_tools.clone(),
        hook_count,
        warnings,
    })
}

/// Reconstruct the root-to-latest-leaf active branch from a flat list of [`SessionEntry`] records.
pub fn active_branch_from_entries(entries: Vec<SessionEntry>) -> Vec<SessionEntry> {
    let mut tip = entries.last().map(|entry| entry.id.clone());
    let mut by_id: HashMap<_, _> = entries
        .into_iter()
        .map(|entry| (entry.id.clone(), entry))
        .collect();
    let mut path = Vec::new();
    while let Some(id) = tip.take() {
        let Some(entry) = by_id.remove(&id) else {
            break;
        };
        tip.clone_from(&entry.parent_id);
        path.push(entry);
    }
    path.reverse();
    path
}

/// Summary of a persisted JSONL session discovered under a sessions directory.
#[derive(Debug, Clone)]
pub struct SessionRecord {
    pub id: String,
    pub path: PathBuf,
    pub meta_path: PathBuf,
    pub cwd: Option<PathBuf>,
    pub header: Option<SessionHeader>,
    pub latest_model: Option<SessionModelMetadata>,
    pub latest_thinking: Option<(ThinkingLevel, bool)>,
    pub title: Option<String>,
    pub archived: bool,
    pub message_count: usize,
    pub created_at: u64,
    pub updated_at: u64,
}

#[derive(Default, Deserialize)]
struct SessionSidecarMeta {
    #[serde(default)]
    session_id: Option<String>,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    archived: bool,
    #[serde(default)]
    created_at: Option<u64>,
    #[serde(default)]
    updated_at: Option<u64>,
}

fn read_sidecar_meta(path: &Path, expected_id: &str) -> SessionSidecarMeta {
    let Ok(raw) = fs::read_to_string(path) else {
        return SessionSidecarMeta::default();
    };
    let Ok(parsed) = serde_json::from_str::<SessionSidecarMeta>(&raw) else {
        return SessionSidecarMeta::default();
    };
    if parsed
        .session_id
        .as_deref()
        .is_some_and(|sid| sid != expected_id)
    {
        return SessionSidecarMeta::default();
    }
    parsed
}

fn collapse_session_preview(raw: &str, max_chars: usize) -> Option<String> {
    let collapsed = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() {
        return None;
    }
    Some(collapsed.chars().take(max_chars).collect())
}

/// Derive the `.meta.json` sidecar path for a persisted `.jsonl` session transcript.
pub fn session_meta_path(transcript_path: &Path) -> Option<PathBuf> {
    let file_name = transcript_path.file_name()?.to_str()?;
    let stem = file_name.strip_suffix(".jsonl")?;
    if stem.is_empty() {
        return None;
    }
    Some(transcript_path.with_file_name(format!("{stem}.meta.json")))
}

/// Persist a custom title into the session's `.meta.json` sidecar while preserving existing fields.
pub fn update_session_title(
    transcript_path: &Path,
    session_id: &str,
    raw_title: &str,
) -> Result<String, String> {
    let title = jimu_session::normalize_session_name(raw_title)
        .ok_or_else(|| "Usage: /rename <name>".to_owned())?;
    let meta_path = session_meta_path(transcript_path)
        .ok_or_else(|| "Current session cannot be renamed.".to_owned())?;
    let mut obj = fs::read_to_string(&meta_path)
        .ok()
        .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok())
        .and_then(|val| val.as_object().cloned())
        .unwrap_or_default();
    obj.insert(
        "session_id".to_owned(),
        serde_json::Value::String(session_id.to_owned()),
    );
    obj.insert("title".to_owned(), serde_json::Value::String(title.clone()));
    obj.insert(
        "updated_at".to_owned(),
        serde_json::Value::Number(now_ms().into()),
    );
    save(&meta_path, &serde_json::Value::Object(obj))
        .map_err(|err| format!("Failed to save session title: {err}"))?;
    Ok(title)
}

/// Flat, non-flattened serde descriptor for fast single-pass JSONL line scanning.
///
/// Crucially avoids `#[serde(tag)]` and `#[serde(flatten)]` (which force serde to buffer an entire
/// multi-MB JSON line into an intermediate `serde::Content` DOM before discarding ignored fields).
/// Unknown fields like multi-MB `message` / `toolResult` / base64 images are skipped in-place with
/// zero heap allocation.
#[derive(Deserialize)]
struct FlatJsonlMeta<'a> {
    #[serde(borrow, default)]
    record: std::borrow::Cow<'a, str>,
    #[serde(default)]
    id: String,
    #[serde(default)]
    parent_id: Option<String>,
    #[serde(default)]
    timestamp: u64,
    #[serde(borrow, default, rename = "type")]
    entry_type: std::borrow::Cow<'a, str>,
    #[serde(default)]
    level: Option<ThinkingLevel>,
    #[serde(default)]
    fast: bool,
    #[serde(default)]
    name: Option<String>,
}

#[derive(Deserialize)]
struct HeaderEnvelope {
    #[serde(flatten)]
    header: SessionHeader,
}

#[derive(Deserialize)]
struct ModelChangeEnvelope {
    #[serde(flatten)]
    meta: SessionModelMetadata,
}

#[derive(Deserialize)]
struct UserMessageEnvelope {
    message: LightUserMessageKind,
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum LightUserMessageKind {
    Llm(LightUserRole),
    #[serde(other)]
    Other,
}

#[derive(Deserialize)]
#[serde(tag = "role", rename_all = "camelCase")]
enum LightUserRole {
    User {
        #[serde(default)]
        content: Vec<LightContentPart>,
        #[serde(default, rename = "isMeta")]
        is_meta: bool,
    },
    #[serde(other)]
    Other,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum LightContentPart {
    Text {
        #[serde(default)]
        text: String,
    },
    Image {
        #[serde(default, rename = "data")]
        _ignored_data: serde::de::IgnoredAny,
    },
    #[serde(other)]
    Other,
}

struct LightEntryMeta {
    id: String,
    parent_id: Option<String>,
    is_message: bool,
    model_change: Option<SessionModelMetadata>,
    thinking_change: Option<(ThinkingLevel, bool)>,
    /// Byte offset and length of a candidate user message line, resolved lazily on the active branch.
    user_loc: Option<(u64, usize)>,
}

struct ScannedSessionFile {
    header: Option<SessionHeader>,
    cwd: Option<PathBuf>,
    max_entry_ts: u64,
    message_count: usize,
    session_name: Option<String>,
    first_preview: Option<String>,
    latest_model: Option<SessionModelMetadata>,
    latest_thinking: Option<(ThinkingLevel, bool)>,
}

fn extract_user_preview_from_line(trimmed: &str) -> Option<String> {
    let env = serde_json::from_str::<UserMessageEnvelope>(trimmed).ok()?;
    let LightUserMessageKind::Llm(LightUserRole::User {
        content,
        is_meta: false,
    }) = env.message
    else {
        return None;
    };
    let mut combined = String::new();
    for part in content {
        match part {
            LightContentPart::Text { text } => {
                let t = text.trim();
                if !t.is_empty() {
                    if !combined.is_empty() {
                        combined.push(' ');
                    }
                    combined.push_str(t);
                }
            }
            LightContentPart::Image { .. } => {
                if !combined.is_empty() {
                    combined.push(' ');
                }
                combined.push_str("[image]");
            }
            LightContentPart::Other => {}
        }
    }
    collapse_session_preview(&combined, 80)
}

/// Stream-scan a single JSONL session file extracting ONLY header + lightweight entry metadata
/// without buffering or deserializing assistant/toolResult bodies or base64 image payloads.
fn scan_single_session_file(
    path: &Path,
    cwd_filter: Option<&Path>,
    need_user_preview: bool,
    line_buf: &mut Vec<u8>,
) -> Option<ScannedSessionFile> {
    use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
    let file = fs::File::open(path).ok()?;
    let mut reader = BufReader::with_capacity(16 * 1024, file);
    let mut header: Option<SessionHeader> = None;
    let mut cwd: Option<PathBuf> = None;
    let mut header_checked = false;
    let mut max_entry_ts: u64 = 0;
    let mut session_name: Option<String> = None;
    let mut entries: Vec<LightEntryMeta> = Vec::new();
    let mut offset: u64 = 0;

    loop {
        line_buf.clear();
        let line_offset = offset;
        let bytes = reader.read_until(b'\n', line_buf).ok()?;
        if bytes == 0 {
            break;
        }
        offset = offset.saturating_add(bytes as u64);
        let line = std::str::from_utf8(line_buf).ok()?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let meta: FlatJsonlMeta<'_> = serde_json::from_str(trimmed).ok()?;
        match meta.record.as_ref() {
            "header" => {
                if header.is_none() {
                    let parsed: HeaderEnvelope = serde_json::from_str(trimmed).ok()?;
                    cwd = parsed.header.cwd.as_deref().map(PathBuf::from);
                    header = Some(parsed.header);
                }
                if !header_checked {
                    header_checked = true;
                    if let Some(target_cwd) = cwd_filter
                        && cwd
                            .as_deref()
                            .is_none_or(|candidate| !paths_same_dir(candidate, target_cwd))
                    {
                        return None;
                    }
                }
            }
            "entry" => {
                if !header_checked {
                    header_checked = true;
                    if cwd_filter.is_some() {
                        return None;
                    }
                }
                max_entry_ts = max_entry_ts.max(meta.timestamp);
                let mut is_message = false;
                let mut model_change = None;
                let mut thinking_change = None;
                let mut user_loc = None;
                match meta.entry_type.as_ref() {
                    "message" => {
                        is_message = true;
                        // Defer preview parsing until active branch is known so abandoned sibling
                        // branches can never shadow the active branch's first visible user turn.
                        if need_user_preview
                            && (trimmed.contains("\"role\":\"user\"")
                                || trimmed.contains("\"role\": \"user\""))
                        {
                            user_loc = Some((line_offset, bytes));
                        }
                    }
                    "model_change" => {
                        if let Ok(env) = serde_json::from_str::<ModelChangeEnvelope>(trimmed) {
                            model_change = Some(env.meta);
                        }
                    }
                    "thinking_change" => {
                        if let Some(level) = meta.level {
                            thinking_change = Some((level, meta.fast));
                        }
                    }
                    "session_info" => {
                        if let Some(name) = meta
                            .name
                            .as_deref()
                            .and_then(|raw| collapse_session_preview(raw, 80))
                        {
                            session_name = Some(name);
                        }
                    }
                    _ => {}
                }
                entries.push(LightEntryMeta {
                    id: meta.id,
                    parent_id: meta.parent_id,
                    is_message,
                    model_change,
                    thinking_change,
                    user_loc,
                });
            }
            _ => {}
        }
        if line_buf.capacity() > 64 * 1024 {
            line_buf.shrink_to(8192);
        }
    }

    if !header_checked && cwd_filter.is_some() {
        return None;
    }

    // Walk active branch (root -> latest entry) via index pointers without cloning payloads.
    let mut by_id: HashMap<&str, usize> = HashMap::with_capacity(entries.len());
    for (idx, item) in entries.iter().enumerate() {
        by_id.insert(item.id.as_str(), idx);
    }
    let mut branch_indices = Vec::new();
    let mut cur = entries.last().map(|e| e.id.as_str());
    let mut steps = 0;
    while let Some(id) = cur {
        let Some(&idx) = by_id.get(id) else {
            break;
        };
        branch_indices.push(idx);
        cur = entries[idx].parent_id.as_deref();
        steps += 1;
        if steps > entries.len() {
            break;
        }
    }
    branch_indices.reverse();

    let mut message_count = 0usize;
    let mut first_preview: Option<String> = None;
    let mut latest_model: Option<SessionModelMetadata> = None;
    let mut latest_thinking: Option<(ThinkingLevel, bool)> = None;
    let mut file = reader.into_inner();
    for &idx in &branch_indices {
        let item = &entries[idx];
        if item.is_message {
            message_count += 1;
        }
        if first_preview.is_none()
            && let Some((off, len)) = item.user_loc
        {
            line_buf.resize(len, 0);
            if file.seek(SeekFrom::Start(off)).is_ok()
                && file.read_exact(line_buf).is_ok()
                && let Ok(raw) = std::str::from_utf8(line_buf)
            {
                first_preview = extract_user_preview_from_line(raw.trim());
            }
            if line_buf.capacity() > 64 * 1024 {
                line_buf.clear();
                line_buf.shrink_to(8192);
            }
        }
        if let Some(m) = &item.model_change {
            latest_model = Some(m.clone());
        }
        if let Some(t) = item.thinking_change {
            latest_thinking = Some(t);
        }
    }

    Some(ScannedSessionFile {
        header,
        cwd,
        max_entry_ts,
        message_count,
        session_name,
        first_preview,
        latest_model,
        latest_thinking,
    })
}

/// Scan `sessions_dir` for persisted `*.jsonl` sessions, merging optional `.meta.json` sidecars
/// (`archived`, `title`, timestamps) and sorting newest-first by `updated_at`.
pub fn scan_session_records(
    sessions_dir: &Path,
    cwd_filter: Option<&Path>,
    include_archived: bool,
) -> Vec<SessionRecord> {
    let Ok(entries) = fs::read_dir(sessions_dir) else {
        return Vec::new();
    };
    let mut records = Vec::new();
    let mut line_buf = Vec::with_capacity(8192);
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let Some(id) = name.strip_suffix(".jsonl") else {
            continue;
        };
        // Check cheap `.meta.json` sidecar BEFORE opening/scanning the potentially multi-MB `.jsonl`.
        let meta_path = sessions_dir.join(format!("{id}.meta.json"));
        let sidecar = read_sidecar_meta(&meta_path, id);
        if !include_archived && sidecar.archived {
            continue;
        }
        let sidecar_title = sidecar
            .title
            .as_deref()
            .and_then(|raw| collapse_session_preview(raw, 80));
        let Some(ScannedSessionFile {
            header,
            cwd,
            max_entry_ts,
            message_count,
            session_name,
            first_preview,
            latest_model,
            latest_thinking,
        }) = scan_single_session_file(&path, cwd_filter, sidecar_title.is_none(), &mut line_buf)
        else {
            continue;
        };
        let header_created_at = header.as_ref().map_or(0, |h| h.created_at);
        let created_at = sidecar
            .created_at
            .filter(|&ts| ts > 0)
            .or_else(|| (header_created_at > 0).then_some(header_created_at))
            .unwrap_or(0);
        let mut updated_at = max_entry_ts
            .max(header_created_at)
            .max(sidecar.updated_at.unwrap_or(0));
        if updated_at == 0 {
            updated_at = fs::metadata(&path)
                .ok()
                .and_then(|m| m.modified().ok())
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0);
        }
        let title = sidecar_title.or(session_name).or(first_preview);
        records.push(SessionRecord {
            id: id.to_owned(),
            path,
            meta_path,
            cwd,
            header,
            latest_model,
            latest_thinking,
            title,
            archived: sidecar.archived,
            message_count,
            created_at,
            updated_at,
        });
    }
    records.sort_by(|a, b| {
        b.updated_at
            .cmp(&a.updated_at)
            .then_with(|| b.id.cmp(&a.id))
    });
    records
}
