use crate::{
    acp::{
        AcpServer,
        auth::{Auth, model_key, now_ms, read_optional, save},
        rpc::{Result, failed, invalid},
        schema::v1 as acp,
        server::Connection,
        tools_bridge::Bridge,
        turn::{Compaction, ModelStream, TurnSlot},
    },
    approval::UnifiedApprovalMiddleware,
    hooks::HookRuntime,
    mcp::{McpConnectError, McpHub, McpServerConfig, sanitize_mcp_prefix},
    providers::clamp_thinking_level_for_model,
    session::{
        BuiltWorkspaceTools, ReloadExtensionsResult, SessionOpenOverrides,
        active_branch_from_entries, apply_model_endpoint_overrides, apply_session_model_on_open,
        reload_session_extensions, restore_record_preferences, scan_session_records,
        set_model_atomic,
    },
    tools::PermissionMode,
};
use futures_util::StreamExt;
use jimu_ai::{ApiKind, CancelToken, Model, ThinkingLevel};
#[cfg(not(target_os = "ios"))]
use jimu_kit::SkillWatcher;
use jimu_kit::{KitSession, SkillCatalog};
use jimu_session::{
    CURRENT_SESSION_VERSION, JsonlSessionStore, MemorySessionStore, SessionEntry, SessionHeader,
    SessionModelMetadata, SessionStore,
};
use jimu_tools::{WebFetchConfig, WebFetchTool};
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, HashSet},
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};
use uuid::Uuid;

pub(crate) fn mode_state(mode: PermissionMode) -> acp::SessionModeState {
    acp::SessionModeState::new(
        mode.as_str(),
        PermissionMode::ALL
            .into_iter()
            .map(|entry| acp::SessionMode::new(entry.as_str(), entry.display_name()))
            .collect(),
    )
}

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Metadata {
    pub(crate) session_id: String,
    pub(crate) cwd: PathBuf,
    pub(crate) additional_directories: Vec<PathBuf>,
    pub(crate) title: Option<String>,
    pub(crate) created_at: u64,
    pub(crate) updated_at: u64,
    pub(crate) archived: bool,
    pub(crate) mode: PermissionMode,
    pub(crate) provider: String,
    pub(crate) model_id: String,
    pub(crate) api: ApiKind,
    pub(crate) base_url: String,
    pub(crate) thinking_level: ThinkingLevel,
    pub(crate) fast: bool,
}

impl Metadata {
    pub(crate) fn new(
        server: &AcpServer,
        cwd: PathBuf,
        additional_directories: Vec<PathBuf>,
    ) -> Self {
        let model = server.auth.startup_model();
        let thinking_level =
            clamp_thinking_level_for_model(server.auth.store(), &model, server.config.thinking);
        let now = now_ms();
        Self {
            session_id: Uuid::now_v7().to_string(),
            cwd,
            additional_directories,
            title: None,
            created_at: now,
            updated_at: now,
            archived: false,
            mode: server.mode,
            provider: model.provider,
            model_id: model.id,
            api: model.api,
            base_url: model.base_url,
            thinking_level,
            fast: server.config.fast,
        }
    }

    pub(crate) fn info(&self) -> acp::SessionInfo {
        acp::SessionInfo::new(self.session_id.clone(), &self.cwd)
            .title(self.title.clone())
            .additional_directories(self.additional_directories.clone())
            .updated_at(iso_date(self.updated_at))
            .archived(self.archived)
    }

    pub(crate) fn options(
        &self,
        auth: &Auth,
        capabilities: &acp::ClientCapabilities,
    ) -> Vec<acp::SessionConfigOption> {
        use acp::{
            SessionConfigOption as Option, SessionConfigOptionCategory as Category,
            SessionConfigSelectOption as Item,
        };
        let model_id = format!("{}/{}", self.provider, self.model_id);
        let catalog = auth.models();
        let multi_provider = catalog
            .first()
            .is_some_and(|first| catalog.iter().any(|m| m.provider != first.provider));
        let mut models: Vec<_> = catalog
            .into_iter()
            .map(|model| {
                let label = if multi_provider {
                    format!("{} ({})", model.name, model.provider)
                } else {
                    model.name.clone()
                };
                Item::new(model_key(&model), label)
            })
            .collect();
        if !self.model_id.is_empty() && !models.iter().any(|item| item.value.0.as_ref() == model_id)
        {
            models.push(Item::new(model_id.clone(), self.model_id.clone()));
        }
        let modes = PermissionMode::ALL
            .into_iter()
            .map(|mode| Item::new(mode.as_str(), mode.display_name()))
            .collect::<Vec<_>>();
        let allowed_levels = auth
            .thinking_levels(&self.provider, &self.model_id)
            .unwrap_or_else(|| {
                vec![
                    ThinkingLevel::Off,
                    ThinkingLevel::Low,
                    ThinkingLevel::Medium,
                    ThinkingLevel::High,
                    ThinkingLevel::Xhigh,
                    ThinkingLevel::Max,
                ]
            });
        let effective_thinking = if allowed_levels.contains(&self.thinking_level) {
            self.thinking_level
        } else {
            allowed_levels[0]
        };
        let levels = allowed_levels
            .iter()
            .map(|&level| {
                let (id, name) = thinking_choice(level);
                Item::new(id, name)
            })
            .collect::<Vec<_>>();
        let speed = if supports_boolean(capabilities) {
            Option::boolean("fast", "Fast mode", self.fast)
        } else {
            Option::select(
                "fast",
                "Fast mode",
                if self.fast { "on" } else { "off" },
                vec![Item::new("off", "Off"), Item::new("on", "On")],
            )
        };
        vec![
            Option::select("mode", "Mode", self.mode.as_str(), modes).category(Category::Mode),
            Option::select("model", "Model", model_id, models).category(Category::Model),
            Option::select(
                "thought_level",
                "Thinking",
                thinking_choice(effective_thinking).0,
                levels,
            )
            .category(Category::ThoughtLevel),
            speed.category(Category::Speed),
        ]
    }

    pub(crate) fn set_option(
        &mut self,
        auth: &Auth,
        caps: &acp::ClientCapabilities,
        id: &str,
        value: &acp::SessionConfigOptionValue,
    ) -> bool {
        let text = value
            .as_value_id()
            .map(|id| id.0.as_ref())
            .unwrap_or_default();
        match id {
            "mode" => {
                let Some(mode) = PermissionMode::parse(text)
                    .ok()
                    .filter(|mode| mode.as_str() == text)
                else {
                    return false;
                };
                self.mode = mode;
            }
            "model" => {
                let Some(model) = auth.select_model(text, Some(&self.provider)) else {
                    return false;
                };
                self.thinking_level =
                    clamp_thinking_level_for_model(auth.store(), &model, self.thinking_level);
                self.provider = model.provider;
                self.model_id = model.id;
                self.api = model.api;
                self.base_url = model.base_url;
            }
            "thought_level" => {
                let next = match text {
                    "off" => ThinkingLevel::Off,
                    "minimal" => ThinkingLevel::Minimal,
                    "low" => ThinkingLevel::Low,
                    "medium" => ThinkingLevel::Medium,
                    "high" => ThinkingLevel::High,
                    "xhigh" => ThinkingLevel::Xhigh,
                    "max" => ThinkingLevel::Max,
                    _ => return false,
                };
                if let Some(allowed) = auth.thinking_levels(&self.provider, &self.model_id)
                    && !allowed.contains(&next)
                {
                    return false;
                }
                self.thinking_level = next;
            }
            "fast" => {
                self.fast = match (value.as_bool(), text) {
                    (Some(fast), _) if supports_boolean(caps) => fast,
                    (None, "on") => true,
                    (None, "off") => false,
                    _ => return false,
                };
            }
            _ => return false,
        }
        true
    }
}

fn supports_boolean(caps: &acp::ClientCapabilities) -> bool {
    caps.session
        .as_ref()
        .and_then(|s| s.config_options.as_ref())
        .is_some_and(|options| options.boolean.is_some())
}

fn thinking_choice(level: ThinkingLevel) -> (&'static str, &'static str) {
    match level {
        ThinkingLevel::Off | ThinkingLevel::None => ("off", "Off"),
        ThinkingLevel::Minimal => ("minimal", "Minimal"),
        ThinkingLevel::Low => ("low", "Low"),
        ThinkingLevel::Medium => ("medium", "Medium"),
        ThinkingLevel::High => ("high", "High"),
        ThinkingLevel::Xhigh => ("xhigh", "Extra high"),
        ThinkingLevel::Max => ("max", "Max"),
    }
}

pub(crate) fn iso_date(ms: u64) -> Option<String> {
    chrono::DateTime::from_timestamp_millis(i64::try_from(ms).ok()?)
        .map(|date| date.to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
}

pub(crate) fn validate_roots(cwd: &Path, extra: &[PathBuf]) -> Result<()> {
    if !cwd.is_absolute() || extra.iter().any(|path| !path.is_absolute()) {
        return Err(invalid("Workspace directories must be absolute paths."));
    }
    Ok(())
}

pub(crate) fn validate_prompt(prompt: Option<&acp::SystemPrompt>) -> Result<()> {
    let Some(prompt) = prompt else { return Ok(()) };
    if !matches!(
        prompt.mode,
        acp::SystemPromptMode::Append | acp::SystemPromptMode::Override
    ) {
        return Err(invalid("Unsupported system prompt mode."));
    }
    if prompt.content.is_empty()
        || prompt
            .content
            .iter()
            .any(|part| !matches!(part, acp::ContentBlock::Text(_)))
    {
        return Err(invalid("Enter system instructions as text."));
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct ExplicitOptions {
    pub(crate) model: bool,
    pub(crate) thinking: bool,
    pub(crate) fast: bool,
}

pub(crate) fn initial_options(
    meta: &mut Metadata,
    auth: &Auth,
    caps: &acp::ClientCapabilities,
    options: &[acp::InitialSessionConfigOption],
) -> Result<ExplicitOptions> {
    let mut seen = HashSet::new();
    let mut explicit = ExplicitOptions::default();
    for option in options {
        if !seen.insert(&option.config_id) {
            return Err(invalid("A session option was supplied more than once."));
        }
        let applied = meta.set_option(auth, caps, option.config_id.0.as_ref(), &option.value);
        if applied {
            match option.config_id.0.as_ref() {
                "model" => explicit.model = true,
                "thought_level" => explicit.thinking = true,
                "fast" => explicit.fast = true,
                _ => {}
            }
        }
    }
    Ok(explicit)
}

pub(crate) struct Record {
    pub(crate) metadata: Mutex<Metadata>,
    pub(crate) store: Arc<dyn SessionStore>,
    pub(crate) path: Option<PathBuf>,
}

pub(crate) struct Sessions {
    directory: Option<PathBuf>,
    records: Mutex<HashMap<String, Arc<Record>>>,
    leased: Mutex<HashSet<String>>,
}

struct LeaseInner {
    server: Arc<AcpServer>,
    id: String,
}

pub(crate) struct Lease {
    inner: Mutex<Option<LeaseInner>>,
}

impl Lease {
    pub(crate) fn release(&self) {
        if let Some(inner) = self.inner.lock().unwrap_or_else(|e| e.into_inner()).take() {
            inner
                .server
                .sessions
                .leased
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&inner.id);
        }
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        self.release();
    }
}

impl Sessions {
    pub(crate) fn new(
        directory: Option<PathBuf>,
        auth: &Auth,
        default_mode: PermissionMode,
        default_thinking: ThinkingLevel,
        default_fast: bool,
    ) -> std::result::Result<Self, String> {
        let mut records = HashMap::new();
        if let Some(dir) = &directory {
            fs::create_dir_all(dir).map_err(|_| "Could not open the session directory.")?;
            let _ = fs::read_dir(dir).map_err(|_| "Could not read the session directory.")?;
            for rec in scan_session_records(dir, None, true) {
                if !uuid_id(&rec.id) {
                    continue;
                }
                let store = Arc::new(JsonlSessionStore::new(&rec.path));
                let prefs = restore_record_preferences(&rec, auth.store());
                let meta = if let Ok(Some(mut sidecar)) = read_optional::<Metadata>(&rec.meta_path)
                    && sidecar.session_id == rec.id
                {
                    // Synchronize sidecar metadata against the live JSONL active branch so
                    // model/endpoint/effort changes made by TUI or RPC are never clobbered.
                    if let Some(model) = prefs.model {
                        sidecar.provider = model.provider;
                        sidecar.model_id = model.id;
                        sidecar.api = model.api;
                        sidecar.base_url = model.base_url;
                    }
                    if let Some((level, fast)) = prefs.thinking {
                        sidecar.thinking_level = level;
                        sidecar.fast = fast;
                    }
                    if sidecar.title.is_none() {
                        sidecar.title = rec.title;
                    }
                    sidecar
                } else {
                    let Some(cwd) = rec.cwd else {
                        continue;
                    };
                    let resolved = prefs.model.unwrap_or_else(|| auth.startup_model());
                    let (thinking_level, fast) =
                        prefs.thinking.unwrap_or((default_thinking, default_fast));
                    Metadata {
                        session_id: rec.id.clone(),
                        cwd,
                        additional_directories: Vec::new(),
                        title: rec.title,
                        created_at: rec.created_at,
                        updated_at: rec.updated_at,
                        archived: rec.archived,
                        mode: default_mode,
                        provider: resolved.provider,
                        model_id: resolved.id,
                        api: resolved.api,
                        base_url: resolved.base_url,
                        thinking_level,
                        fast,
                    }
                };
                records.insert(
                    rec.id,
                    Arc::new(Record {
                        metadata: Mutex::new(meta),
                        store,
                        path: Some(rec.path),
                    }),
                );
            }
        }
        Ok(Self {
            directory,
            records: Mutex::new(records),
            leased: Mutex::default(),
        })
    }

    pub(crate) fn claim(server: &Arc<AcpServer>, id: &str) -> Result<Lease> {
        if !server
            .sessions
            .leased
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id.into())
        {
            return Err(failed("This session is open in another connection."));
        }
        Ok(Lease {
            inner: Mutex::new(Some(LeaseInner {
                server: server.clone(),
                id: id.into(),
            })),
        })
    }

    pub(crate) fn is_open(&self, id: &str) -> bool {
        self.leased
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(id)
    }

    pub(crate) fn get(&self, id: &str) -> Result<Arc<Record>> {
        if !uuid_id(id) {
            return Err(invalid("Unknown session."));
        }
        self.records
            .lock()
            .unwrap()
            .get(id)
            .cloned()
            .ok_or_else(|| invalid("Unknown session."))
    }

    pub(crate) fn snapshots(&self) -> Vec<Metadata> {
        self.records
            .lock()
            .unwrap()
            .values()
            .map(|record| record.metadata.lock().unwrap().clone())
            .collect()
    }

    fn durable(&self, id: &str) -> Option<(PathBuf, PathBuf)> {
        let dir = self.directory.as_ref()?;
        Some((
            dir.join(format!("{id}.jsonl")),
            dir.join(format!("{id}.meta.json")),
        ))
    }

    pub(crate) fn prepare(
        &self,
        meta: Metadata,
        initial_model: &Model,
        parent: Option<&str>,
        inherited_header: Option<&SessionHeader>,
        entries: &[SessionEntry],
    ) -> Result<Arc<Record>> {
        let durable = self.durable(&meta.session_id);
        let path = durable.as_ref().map(|(p, _)| p.clone());
        let store: Arc<dyn SessionStore> = durable.map_or_else(
            || Arc::new(MemorySessionStore::new()) as Arc<_>,
            |(p, _)| Arc::new(JsonlSessionStore::new(p)) as Arc<_>,
        );
        let (header_model, header_thinking, header_fast) =
            if let Some(parent_hdr) = inherited_header {
                (
                    parent_hdr.initial_model.clone(),
                    parent_hdr.initial_thinking,
                    parent_hdr.initial_fast,
                )
            } else {
                (
                    Some(SessionModelMetadata::from_model(initial_model)),
                    Some(meta.thinking_level),
                    Some(meta.fast),
                )
            };
        let initialize = || {
            store.write_header(&SessionHeader {
                version: CURRENT_SESSION_VERSION,
                id: meta.session_id.clone(),
                created_at: meta.created_at,
                cwd: Some(meta.cwd.to_string_lossy().into_owned()),
                parent_session: parent.map(str::to_owned),
                initial_model: header_model.clone(),
                initial_thinking: header_thinking,
                initial_fast: header_fast,
            })?;
            for entry in entries {
                store.append_entry(entry)?;
            }
            Ok::<_, jimu_session::SessionError>(())
        };
        if initialize().is_err() {
            self.discard(&meta.session_id);
            return Err(failed("Could not create the session."));
        }
        Ok(Arc::new(Record {
            metadata: Mutex::new(meta),
            store,
            path,
        }))
    }

    pub(crate) fn register(&self, record: Arc<Record>) -> Result<()> {
        let meta = record.metadata.lock().unwrap();
        self.persist(&meta)?;
        let id = meta.session_id.clone();
        drop(meta);
        self.records.lock().unwrap().insert(id, record);
        Ok(())
    }

    pub(crate) fn update(
        &self,
        record: &Record,
        apply: impl FnOnce(&mut Metadata),
    ) -> Result<Metadata> {
        let records = self.records.lock().unwrap();
        let mut meta = record.metadata.lock().unwrap();
        if records
            .get(&meta.session_id)
            .is_none_or(|current| !std::ptr::eq(&**current, record))
        {
            return Err(invalid("Unknown session."));
        }
        let mut next = meta.clone();
        apply(&mut next);
        next.updated_at = now_ms();
        self.persist(&next)?;
        *meta = next.clone();
        Ok(next)
    }

    fn persist(&self, meta: &Metadata) -> Result<()> {
        if let Some((_, path)) = self.durable(&meta.session_id) {
            save(&path, meta).map_err(|_| failed("Could not save the session."))?;
        }
        Ok(())
    }

    pub(crate) fn discard(&self, id: &str) {
        if let Some((log, meta)) = self.durable(id) {
            let _ = fs::remove_file(meta);
            let _ = fs::remove_file(log);
        }
    }

    pub(crate) fn delete(&self, id: &str) -> Result<()> {
        let mut records = self.records.lock().unwrap_or_else(|e| e.into_inner());
        if !records.contains_key(id) {
            return Err(invalid("Unknown session."));
        }
        if let Some((log, meta)) = self.durable(id) {
            // Sidecar metadata is optional for sessions created by TUI/RPC.
            if let Err(err) = fs::remove_file(meta)
                && err.kind() != ErrorKind::NotFound
            {
                return Err(failed("Could not delete the session."));
            }
            if let Err(err) = fs::remove_file(log)
                && err.kind() != ErrorKind::NotFound
            {
                records.remove(id);
                return Err(failed("The session history file could not be removed."));
            }
        }
        records.remove(id);
        Ok(())
    }
}

fn uuid_id(id: &str) -> bool {
    Uuid::parse_str(id).is_ok_and(|uuid| uuid.to_string() == id)
}

pub(crate) fn branch(entries: Vec<SessionEntry>) -> Vec<SessionEntry> {
    active_branch_from_entries(entries)
}

fn map_mcp_error(err: McpConnectError) -> acp::Error {
    match err {
        McpConnectError::Invalid(msg) => invalid(&msg),
        McpConnectError::Failed(msg) => failed(&msg),
        McpConnectError::Cancelled => acp::Error::request_cancelled(),
    }
}

pub(crate) type SteeringOrder = (
    Option<tokio::sync::oneshot::Receiver<()>>,
    tokio::sync::oneshot::Sender<()>,
);

/// Convert an ACP `McpServer` descriptor into the shared [`McpServerConfig`].
fn mcp_descriptor(
    descriptor: &acp::McpServer,
) -> std::result::Result<(String, McpServerConfig), &'static str> {
    match descriptor {
        acp::McpServer::Stdio(spec) => {
            if !spec.command.is_absolute() {
                return Err("MCP stdio command path must be absolute.");
            }
            let command = spec
                .command
                .to_str()
                .ok_or("Invalid MCP command path.")?
                .to_owned();
            let env = spec
                .env
                .iter()
                .map(|item| (item.name.clone(), item.value.clone()))
                .collect();
            Ok((
                spec.name.clone(),
                McpServerConfig {
                    command: Some(command),
                    args: spec.args.clone(),
                    env,
                    ..McpServerConfig::default()
                },
            ))
        }
        acp::McpServer::Http(spec) => {
            let headers = spec
                .headers
                .iter()
                .map(|header| (header.name.clone(), header.value.clone()))
                .collect();
            Ok((
                spec.name.clone(),
                McpServerConfig {
                    url: Some(spec.url.clone()),
                    headers,
                    ..McpServerConfig::default()
                },
            ))
        }
        _ => Err("Unsupported MCP transport."),
    }
}

pub(crate) struct Session {
    pub(crate) workspace: Arc<AcpServer>,
    pub(crate) record: Arc<Record>,
    pub(crate) kit: Arc<KitSession>,
    pub(crate) bridge: Arc<Bridge>,
    pub(crate) hook_runtime: Arc<HookRuntime>,
    pub(crate) turn: Arc<TurnSlot>,
    pub(crate) compaction: Arc<Compaction>,
    pub(crate) steering: tokio::sync::Mutex<()>,
    last_steer: Mutex<Option<tokio::sync::oneshot::Receiver<()>>>,
    command_tool_names: Mutex<Vec<String>>,
    base_system_prompt: String,
    pub(crate) mcp_config: Vec<acp::McpServer>,
    mcp_hub: McpHub,
    built_tools: BuiltWorkspaceTools,
    #[cfg(not(target_os = "ios"))]
    _skill_watcher: Option<SkillWatcher>,
    wake_cancel: CancelToken,
    wake_task: Mutex<Option<tokio::task::JoinHandle<()>>>,
    lease: Arc<Lease>,
}

impl Drop for Session {
    fn drop(&mut self) {
        self.wake_cancel.cancel();
        if let Some(task) = self
            .wake_task
            .get_mut()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            task.abort();
        }
    }
}

impl Session {
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn open(
        connection: &Connection,
        workspace: Arc<AcpServer>,
        capabilities: acp::ClientCapabilities,
        record: Arc<Record>,
        meta: &Metadata,
        mcp_config: Vec<acp::McpServer>,
        lease: Arc<Lease>,
        explicit: ExplicitOptions,
        start_source: &str,
        cancel: &CancelToken,
    ) -> Result<Self> {
        let server = &workspace;
        let cfg = &server.config;

        // Convert and pre-check ACP-supplied MCP servers for uniqueness before session creation.
        let mut acp_mcp_servers = Vec::with_capacity(mcp_config.len());
        let mut acp_prefixes = HashSet::new();
        for descriptor in &mcp_config {
            let (name, spec) = mcp_descriptor(descriptor).map_err(invalid)?;
            let prefix = sanitize_mcp_prefix(&name);
            if prefix.is_empty() || !acp_prefixes.insert(prefix) {
                return Err(invalid("MCP server names must be unique."));
            }
            acp_mcp_servers.push((name, spec));
        }
        let mcp_entries = cfg
            .resolve_mcp_entries(&acp_mcp_servers)
            .map_err(|err| invalid(&err))?;
        let has_mcp = !mcp_entries.is_empty();

        let web_fetch = cfg.tools.is_enabled("web_fetch").then(|| {
            Arc::new(WebFetchTool::new(
                server.transport.clone(),
                WebFetchConfig::default(),
            ))
        });
        let hook_runtime = Arc::new(HookRuntime::new(
            cfg.hooks.clone(),
            meta.cwd.clone(),
            cfg.env.clone(),
            server.transport.clone(),
        ));
        hook_runtime.set_transcript_path(record.path.clone());
        hook_runtime.set_permission_mode(meta.mode.as_str());
        let bridge = Arc::new(Bridge::new(
            meta,
            cfg.env.clone(),
            capabilities,
            connection.peer.clone(),
            web_fetch.clone(),
        ));
        let turn = Arc::new(TurnSlot::default());
        let compaction = Arc::new(Compaction::new(bridge.clone(), turn.clone()));
        let mut requested_model = server.auth.model(&meta.provider, &meta.model_id);
        apply_model_endpoint_overrides(
            &mut requested_model,
            server.auth.store(),
            Some(&meta.api),
            (!meta.base_url.is_empty()).then_some(meta.base_url.as_str()),
        );

        let mut opts = cfg.session_options(requested_model.clone());
        opts.store = Some(record.store.clone());
        opts.thinking_level = meta.thinking_level;
        opts.fast = meta.fast;
        opts.compaction_strategy = Some(compaction.clone());
        opts.middlewares.push(Arc::new(
            UnifiedApprovalMiddleware::new(
                Arc::clone(&bridge.mode),
                bridge.clone(),
                Some(Arc::clone(&hook_runtime)),
            )
            .with_builtin_names(Arc::new(cfg.tools.enabled_names())),
        ));
        let model_stream = Arc::new(ModelStream::new(
            server,
            &bridge,
            turn.clone(),
            compaction.clone(),
        ));
        let opened = cfg
            .open_session(
                model_stream,
                opts,
                crate::session::SessionResources {
                    cwd: &meta.cwd,
                    transport: &server.transport,
                    provider_store: Some(Arc::clone(server.auth.store())),
                    additional_directories: &meta.additional_directories,
                    wrap_tool: Some(&|tool| bridge.wrap(tool)),
                    web_fetch,
                    hook_runtime: Some(Arc::clone(&hook_runtime)),
                    has_mcp,
                },
            )
            .map_err(|e| failed(&e))?;
        let kit = opened.session;
        let built_tools = opened.built_tools;
        let command_tool_names = opened.command_tool_names;
        let base_system_prompt = opened.system_prompt;
        bridge.update_skills(kit.skills());
        #[cfg(not(target_os = "ios"))]
        let skill_watcher = {
            let watcher_bridge = Arc::clone(&bridge);
            kit.watch_skills(move |catalog| {
                watcher_bridge.update_skills(catalog.clone());
                watcher_bridge.update(Self::commands_for_catalog(&catalog));
            })
            .ok()
        };

        let mut session = Self {
            workspace: workspace.clone(),
            record,
            kit,
            bridge,
            hook_runtime,
            turn,
            compaction,
            steering: tokio::sync::Mutex::new(()),
            last_steer: Mutex::default(),
            command_tool_names: Mutex::new(command_tool_names),
            base_system_prompt,
            mcp_config,
            mcp_hub: McpHub::default(),
            built_tools,
            #[cfg(not(target_os = "ios"))]
            _skill_watcher: skill_watcher,
            wake_cancel: CancelToken::new(),
            wake_task: Mutex::default(),
            lease,
        };

        let combined_cancel = CancelToken::new();
        let cancel_forward = {
            let req_cancel = cancel.clone();
            let peer_closed = session.bridge.peer.closed.clone();
            let target = combined_cancel.clone();
            tokio::spawn(async move {
                tokio::select! {
                    () = req_cancel.cancelled() => target.cancel(),
                    () = peer_closed.cancelled() => target.cancel(),
                }
            })
        };

        let setup = async {
            let (hub, connect_warnings) = McpHub::connect(
                mcp_entries,
                &cfg.env,
                &session.bridge.cwd,
                server.transport.clone(),
                combined_cancel.clone(),
            )
            .await
            .map_err(map_mcp_error)?;
            for warning in connect_warnings {
                eprintln!("warning: {warning}");
            }
            session.mcp_hub = hub;
            let attach_warnings = session
                .mcp_hub
                .attach_to_session(&session.kit, combined_cancel.clone())
                .await
                .map_err(map_mcp_error)?;
            for warning in attach_warnings {
                eprintln!("warning: {warning}");
            }
            let overrides = SessionOpenOverrides {
                thinking: explicit.thinking.then_some(meta.thinking_level),
                fast: explicit.fast.then_some(meta.fast),
                ..Default::default()
            };
            apply_session_model_on_open(
                &session.kit,
                server.auth.store(),
                &requested_model,
                !explicit.model,
                &overrides,
            )
            .map_err(|_| failed("Could not apply the session model settings."))?;
            Ok::<(), acp::Error>(())
        }
        .await;
        cancel_forward.abort();

        if let Err(error) = setup {
            session.shutdown().await;
            return Err(error);
        }
        {
            let active_model = session.kit.model();
            session
                .hook_runtime
                .run_session_start(
                    start_source,
                    (!active_model.id.is_empty()).then_some(active_model.id.as_str()),
                    Some(&session.kit),
                    combined_cancel.clone(),
                )
                .await;
            let mut slot = session
                .record
                .metadata
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let (title, archived) = (slot.title.clone(), slot.archived);
            *slot = meta.clone();
            slot.provider = active_model.provider;
            slot.model_id = active_model.id;
            slot.api = active_model.api;
            slot.base_url = active_model.base_url;
            slot.thinking_level = session.kit.thinking_level();
            slot.fast = session.kit.fast();
            slot.title = title;
            slot.archived = archived;
        }
        Ok(session)
    }

    pub(crate) fn order_steering(&self) -> SteeringOrder {
        let (done, next) = tokio::sync::oneshot::channel();
        let previous = self
            .last_steer
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .replace(next);
        (previous, done)
    }

    pub(crate) fn metadata(&self) -> Metadata {
        self.record
            .metadata
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub(crate) fn lease(&self) -> Arc<Lease> {
        self.lease.clone()
    }

    pub(crate) fn cancel(&self) {
        self.turn.cancel();
        self.kit.abort_now();
    }

    pub(crate) fn start_background_wakeup(self: &Arc<Self>) {
        let mut slot = self.wake_task.lock().unwrap_or_else(|e| e.into_inner());
        if slot.is_some() {
            return;
        }
        let weak = Arc::downgrade(self);
        let mut wake_rx = self.kit.subscribe_background_wakeups();
        let close_cancel = self.wake_cancel.clone();
        let peer_closed = self.bridge.peer.closed.clone();
        *slot = Some(tokio::spawn(async move {
            loop {
                tokio::select! {
                    biased;
                    () = close_cancel.cancelled() => break,
                    () = peer_closed.cancelled() => break,
                    item = wake_rx.next() => {
                        if item.is_none() {
                            break;
                        }
                    }
                }
                loop {
                    let Some(session) = weak.upgrade() else {
                        return;
                    };
                    if close_cancel.is_cancelled()
                        || peer_closed.is_cancelled()
                        || session.turn.is_closed()
                    {
                        return;
                    }
                    let guard = {
                        let _operation = session.steering.lock().await;
                        session.turn.begin()
                    };
                    match guard {
                        Ok(guard) => {
                            crate::acp::turn::run_background_turn(&session, guard).await;
                            break;
                        }
                        Err(_) => {
                            tokio::select! {
                                biased;
                                () = close_cancel.cancelled() => return,
                                () = peer_closed.cancelled() => return,
                                () = session.turn.wait() => {}
                            }
                        }
                    }
                }
            }
        }));
    }

    pub(crate) async fn shutdown(&self) {
        self.wake_cancel.cancel();
        self.turn.close();
        self.kit.abort_now();
        self.turn.wait().await;
        let wake_task = self
            .wake_task
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(task) = wake_task {
            let _ = task.await;
        }
        self.kit.abort().await;
        self.hook_runtime
            .run_session_end("exit", CancelToken::new())
            .await;
        self.hook_runtime.shutdown().await;
        self.built_tools.shutdown().await;
        self.mcp_hub.shutdown().await;
    }

    pub(crate) async fn close(&self) {
        self.shutdown().await;
        self.lease.release();
    }

    pub(crate) fn apply_metadata(&self, server: &AcpServer, next: &Metadata) -> Result<()> {
        let before = self.metadata();
        let set = |meta: &Metadata| -> Result<()> {
            if self.kit.model().provider != meta.provider
                || self.kit.model().id != meta.model_id
                || self.kit.model().api != meta.api
                || self.kit.model().base_url != meta.base_url
            {
                let mut model = server.auth.model(&meta.provider, &meta.model_id);
                apply_model_endpoint_overrides(
                    &mut model,
                    server.auth.store(),
                    Some(&meta.api),
                    (!meta.base_url.is_empty()).then_some(meta.base_url.as_str()),
                );
                set_model_atomic(&self.kit, model)
                    .map_err(|_| failed("Could not change the model."))?;
            }
            if self.kit.thinking_level() != meta.thinking_level {
                self.kit
                    .set_thinking_level(meta.thinking_level)
                    .map_err(|_| failed("Could not change the thinking level."))?;
            }
            if self.kit.fast() != meta.fast {
                self.kit
                    .set_fast(meta.fast)
                    .map_err(|_| failed("Could not change the speed."))?;
            }
            *self.bridge.mode.lock().unwrap() = meta.mode;
            self.hook_runtime.set_permission_mode(meta.mode.as_str());
            Ok(())
        };
        set(next)?;
        if let Err(error) = server.sessions.update(&self.record, |meta| {
            // Title and archive state can change independently of the turn configuration.
            meta.mode = next.mode;
            meta.provider.clone_from(&next.provider);
            meta.model_id.clone_from(&next.model_id);
            meta.api.clone_from(&next.api);
            meta.base_url.clone_from(&next.base_url);
            meta.thinking_level = next.thinking_level;
            meta.fast = next.fast;
        }) {
            let _ = set(&before);
            return Err(error);
        }
        Ok(())
    }

    pub(crate) fn apply_prompt(&self, prompt: Option<acp::SystemPrompt>) -> Result<()> {
        let Some(prompt) = prompt else { return Ok(()) };
        if !matches!(
            prompt.mode,
            acp::SystemPromptMode::Append | acp::SystemPromptMode::Override
        ) {
            return Err(invalid("Unsupported system prompt mode."));
        }
        let mut extra = String::new();
        for item in prompt.content {
            let acp::ContentBlock::Text(part) = item else {
                return Err(invalid("System instructions must be text."));
            };
            if !extra.is_empty() {
                extra.push_str("\n\n");
            }
            extra.push_str(&part.text);
        }
        let full = if prompt.mode == acp::SystemPromptMode::Append {
            let base_text = self.base_system_prompt.as_str();
            if base_text.is_empty() {
                extra.clone()
            } else if extra.is_empty() {
                base_text.to_string()
            } else {
                format!("{base_text}\n\n{extra}")
            }
        } else {
            extra.clone()
        };
        if full != self.kit.system_prompt() {
            // A newly opened session can set its baseline. Later append instructions stay at
            // the tail so a load/fork never rewrites the established model request prefix or
            // duplicates the base prompt.
            if self.kit.has_messages() {
                if prompt.mode == acp::SystemPromptMode::Override {
                    return Err(invalid(
                        "Start a new session to replace its system instructions.",
                    ));
                }
                if !extra.is_empty() {
                    self.kit.set_context("client_instructions", extra);
                }
            } else {
                self.kit
                    .set_system_prompt(full)
                    .map_err(|_| failed("Could not apply the system instructions."))?;
            }
        }
        Ok(())
    }

    pub(crate) fn commands(&self) -> acp::SessionUpdate {
        Self::commands_for_catalog(&self.kit.skills())
    }

    pub(crate) fn commands_for_catalog(catalog: &SkillCatalog) -> acp::SessionUpdate {
        let command = |name, description, hint: Option<&str>| {
            acp::AvailableCommand::new(name, description).input(
                hint.map(acp::UnstructuredCommandInput::new)
                    .map(acp::AvailableCommandInput::Unstructured),
            )
        };
        let mut commands = vec![
            command(
                "compact",
                "Summarize the conversation",
                Some("custom focus instructions"),
            ),
            command("plan", "Switch to Plan mode", Some("task to plan")),
            command("reload", "Reload tools, hooks, and skills", None::<&str>),
            command("reload-skills", "Reload skills", None::<&str>),
        ];
        for skill in catalog.skills() {
            if !commands.iter().any(|command| command.name == skill.name) {
                commands.push(acp::AvailableCommand::new(&skill.name, &skill.description));
            }
        }
        acp::SessionUpdate::AvailableCommandsUpdate(acp::AvailableCommandsUpdate::new(commands))
    }

    pub(crate) fn sync_skills(&self, force_notify: bool) {
        let previous = self.kit.skills();
        self.kit.reload_skills();
        let current = self.kit.skills();
        let changed = !previous.has_same_catalog_metadata(&current);
        self.bridge.update_skills(current.clone());
        if force_notify || changed {
            self.bridge.update(Self::commands_for_catalog(&current));
        }
    }

    pub(crate) fn reload_extensions(&self) -> std::result::Result<ReloadExtensionsResult, String> {
        let mut next_host = self.workspace.config.clone();
        next_host.cwd = self.bridge.cwd.clone();
        next_host.resolve();
        let mut tracked = self
            .command_tool_names
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let bridge = &self.bridge;
        let result = reload_session_extensions(
            &self.kit,
            &next_host,
            &self.bridge.cwd,
            &mut tracked,
            Some(&self.hook_runtime),
            Some(&|tool| bridge.wrap(tool)),
        )?;
        let current = self.kit.skills();
        self.bridge.update_skills(current.clone());
        self.bridge.update(Self::commands_for_catalog(&current));
        Ok(result)
    }

    pub(crate) fn notify_options(
        &self,
        server: &AcpServer,
        mode_changed: bool,
    ) -> Vec<acp::SessionConfigOption> {
        let meta = self.metadata();
        if mode_changed {
            self.bridge.update(acp::SessionUpdate::CurrentModeUpdate(
                acp::CurrentModeUpdate::new(meta.mode.as_str()),
            ));
        }
        let options = meta.options(&server.auth, &self.bridge.capabilities);
        self.bridge.update(acp::SessionUpdate::ConfigOptionUpdate(
            acp::ConfigOptionUpdate::new(options.clone()),
        ));
        options
    }

    pub(crate) fn notify_info(&self, meta: &Metadata) {
        self.bridge.update(acp::SessionUpdate::SessionInfoUpdate(
            acp::SessionInfoUpdate::new()
                .title(meta.title.clone())
                .updated_at(iso_date(meta.updated_at)),
        ));
    }
}
