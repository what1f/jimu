//! CLI-specific host assembly (`~/.jimu`, 4-layer settings, bundled user docs, and `jimu-http`
//! transport bridge) layered directly on top of [`jimu_host::session`].

pub use jimu_host::session::{
    BranchPreferences, BuiltWorkspaceTools, HostSession, HostSessionConfig, ReloadExtensionsResult,
    SessionOpenOverrides, SessionRecord, ToolWrapper, active_branch_from_entries,
    apply_model_endpoint_overrides, apply_session_model_on_open, build_auth_provider,
    build_workspace_tools, canonical_jsonl_path, expand_user_path, has_existing_session_content,
    make_background_callback, make_model_resolver, paths_same_dir, project_root, read_session_cwd,
    rename_session, reserved_custom_tool_names, resolve_existing_session_cwd,
    resolve_model_metadata, restore_branch_model, restore_branch_preferences,
    restore_record_preferences, scan_session_records, session_meta_path, set_model_atomic,
    should_enable_deferred_gateway, update_session_title, validate_base_url,
};

use crate::{
    command_tools::build_command_tools,
    env::ResolvedEnv,
    hooks::HookRuntime,
    mcp::{McpHub, McpServerConfig, McpServerEntry, resolve_mcp_entries},
    providers::{CatalogRefresh, ProviderStore, ProviderStoreConfig},
    tools::ToolSelection,
};
use futures_util::{FutureExt, future::Shared};
use jimu_agent::{AgentMiddleware, AgentTool};
use jimu_ai::{
    ApiKind, BoxFuture, CancelToken, HttpRequest, HttpStreamResponse, HttpTransport, Model,
    StreamProvider, ThinkingLevel, TransportError,
};
use jimu_host::WorkspaceFileRestorer;
use jimu_http::{ProxyConfig, ReqwestTransport};
use jimu_kit::{
    BackgroundEventSender, InstructionDiscoveryConfig, KitSession, KitSessionConfig, KitToolSpec,
    SkillDiscoveryConfig, WalkBoundary,
};
use jimu_tools::WebFetchTool;
use std::{
    collections::{BTreeMap, HashSet},
    path::{Path, PathBuf},
    sync::Arc,
};
use uuid::Uuid;

// The workspace retains the future so cancelling the first waiter cannot start a second
// certificate load while the blocking constructor is still running.
struct SessionHttp(Shared<BoxFuture<'static, Result<Arc<ReqwestTransport>, TransportError>>>);

impl HttpTransport for SessionHttp {
    fn send(
        &self,
        request: HttpRequest,
        cancel: CancelToken,
    ) -> BoxFuture<'_, Result<HttpStreamResponse, TransportError>> {
        Box::pin(async move {
            let client = tokio::select! {
                biased;
                () = cancel.cancelled() => return Err(TransportError::Aborted),
                client = self.0.clone() => client?,
            };
            client.send(request, cancel).await
        })
    }
}

/// Build a `jimu-http` transport configured with the proxy settings captured in `env`.
pub fn env_http_transport(env: &ResolvedEnv) -> impl HttpTransport + use<> {
    let proxy = env.proxy_settings().map(|p| ProxyConfig {
        http_proxy: p.http_proxy.clone(),
        https_proxy: p.https_proxy.clone(),
        all_proxy: p.all_proxy.clone(),
        no_proxy: p.no_proxy.clone(),
    });
    SessionHttp(
        async move {
            tokio::task::spawn_blocking(move || match proxy {
                Some(proxy) => ReqwestTransport::with_proxy_config(proxy),
                None => ReqwestTransport::new(),
            })
            .await
            .ok()
            .and_then(Result::ok)
            .map(Arc::new)
            .ok_or_else(|| {
                TransportError::Network("Could not configure the network connection.".into())
            })
        }
        .boxed()
        .shared(),
    )
}

/// Build the shared HTTP transport (or reuse an injected test override).
pub fn build_http_transport(
    override_transport: Option<Arc<dyn HttpTransport>>,
    env: &ResolvedEnv,
) -> Arc<dyn HttpTransport> {
    override_transport.unwrap_or_else(|| Arc::new(env_http_transport(env)))
}

/// Build CLI [`SkillDiscoveryConfig`] including `.jimu/skills`, `<jimu_home>/skills`, CLI roots,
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

/// Build CLI [`InstructionDiscoveryConfig`] with `<jimu_home>` prioritized first in `user_dirs`.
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

/// Shared CLI configuration for launching any Jimu front-end (TUI, ACP, RPC, or one-shot `-p`).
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
            store_dir: self.jimu_home.clone(),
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

    pub fn session_options(&self, model: Model) -> KitSessionConfig {
        let mut options = KitSessionConfig::new(model);
        options.thinking_level = self.thinking;
        options.fast = self.fast;
        options.steering_mode = jimu_agent::QueueMode::All;
        options.compaction = self.compaction_config();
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
        if !self.tools.is_enabled("read") {
            opts.compaction.include_transcript_path = false;
        } else if self.compact_restore_files {
            opts = opts.with_post_compact_restorer(Arc::new(WorkspaceFileRestorer::new(
                cwd.to_path_buf(),
            )));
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

pub async fn login(config: &HostConfig) -> Result<(), String> {
    let http = env_http_transport(&config.env);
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

/// Provider and MCP connections for one resolved CLI configuration snapshot.
pub struct HostConnections {
    _catalog: CatalogRefresh,
    pub host: HostConfig,
    pub transport: Arc<dyn HttpTransport>,
    pub provider_store: Arc<ProviderStore>,
    pub provider: Arc<dyn StreamProvider>,
    pub mcp_hub: Arc<McpHub>,
}

impl HostConnections {
    pub async fn open(
        host: HostConfig,
        cancel: CancelToken,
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
        let (hub, mcp_warnings) = McpHub::connect(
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

/// Hot-reload command tools, lifecycle hooks, and skills onto a live [`KitSession`] from a freshly
/// resolved [`HostConfig`].
pub fn reload_session_extensions(
    session: &KitSession,
    next_host: &HostConfig,
    cwd: &Path,
    tracked_command_tools: &mut Vec<String>,
    hook_runtime: Option<&HookRuntime>,
    wrap_tool: Option<&ToolWrapper<'_>>,
) -> Result<ReloadExtensionsResult, String> {
    jimu_host::session::reload_session_extensions(
        session,
        &next_host.command_tools,
        &next_host.hooks,
        &next_host.env,
        cwd,
        tracked_command_tools,
        hook_runtime,
        wrap_tool,
    )
}
