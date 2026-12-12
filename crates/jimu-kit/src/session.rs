use crate::codemode::{CODEMODE_EXEC_TOOL_NAME, CodemodeExecTool};
use crate::deferred::{
    CALL_TOOL_NAME, CallToolGateway, DeferredToolRegistry, TOOL_SEARCH_NAME, ToolSearchTool,
};
use crate::error::KitError;
use crate::instructions::{
    InstructionCatalog, InstructionContextState, InstructionDiscoveryConfig,
};
use crate::mcp::{McpClient, McpToolRegistrationMode};
use crate::skills::{SkillCatalog, SkillDiscoveryConfig};
use crate::wakeup::{
    Activity, ActivityGuard, BackgroundEventSender, BackgroundInbox, KitTurnOrigin, SharedKitDriver,
};
use futures_channel::{mpsc, oneshot};
use futures_core::Stream;
use futures_util::StreamExt;
use jimu_agent::{
    Agent, AgentConfig, AgentEvent, AgentMessage, AgentMiddleware, AgentTool, AgentToolResult,
    ApiKeyResolver, PauseReason, QueueMode, QueuedInput, QueuedInputSummary, ToolExecutionMode,
    ToolProgressCallback,
};
use jimu_ai::{
    BoxFuture, CacheRetention, CancelToken, ContentPart, Message, Model, SimpleStreamOptions,
    StopReason, StreamProvider, ThinkingLevel, ToolDefinition, UserMessage,
    is_context_overflow_error,
};
use jimu_codemode::CodemodeSandboxOptions;
use jimu_session::{
    AutoCompactionGuard, BranchTranscriptItem, CompactionConfig, CompactionDetails,
    CompactionResult, CompactionStrategy, ContextUsage, MemorySessionStore,
    MidTurnCompactionMiddleware, SessionConfig, SessionEntry, SessionEntryPayload, SessionEvent,
    SessionHeader, SessionManager, SessionModelMetadata, SessionStore, SessionTreeNode,
    SessionUsageSummary, baseline_to_system_message, context_block_to_agent_message,
    estimate_agent_message_tokens,
};
use serde_json::{Map, Value};
use std::collections::{HashMap, HashSet};
use std::marker::PhantomData;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
use std::time::{SystemTime, UNIX_EPOCH};

use crate::skill_context::{
    POST_COMPACT_SKILLS_CONTEXT_NAME, SKILLS_CONTEXT_NAME, SkillContextState,
};
const DEFAULT_AUTO_DEFER_BYTES: usize = 8192;
const DEFERRED_TOOLS_CONTEXT_NAME: &str = "deferred_tools";

fn now_ms() -> u64 {
    #[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
    {
        0
    }
    #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
    {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0)
    }
}

/// Optional host callback resolving persisted [`SessionModelMetadata`] into a full [`Model`]
/// (e.g. enriching with host catalog headers or credentials) on session open and fork.
pub type ModelResolver = Arc<dyn Fn(&SessionModelMetadata) -> Option<Model> + Send + Sync>;

fn resolve_session_model(
    meta: &SessionModelMetadata,
    fallback_model: &Model,
    resolver: Option<&ModelResolver>,
) -> Model {
    if let Some(resolver) = resolver
        && let Some(resolved) = resolver(meta)
    {
        return resolved;
    }
    meta.resolve_model(Some(fallback_model))
        .unwrap_or_else(|| fallback_model.clone())
}

fn drain_next_queued_batch(agent: &Agent) -> Vec<AgentMessage> {
    let steering = agent.drain_next_steering();
    if !steering.is_empty() {
        return steering
            .into_iter()
            .map(QueuedInput::into_steered_agent_message)
            .collect();
    }
    agent
        .drain_next_follow_up()
        .into_iter()
        .map(QueuedInput::into_agent_message)
        .collect()
}

fn extract_user_texts(messages: &[AgentMessage], origin: KitTurnOrigin) -> Vec<String> {
    if origin != KitTurnOrigin::Foreground {
        return Vec::new();
    }
    messages
        .iter()
        .filter_map(|msg| match msg {
            AgentMessage::Llm(Message::User(user)) if !user.is_meta => {
                let text = user
                    .content
                    .iter()
                    .filter_map(|part| match part {
                        ContentPart::Text(t) => Some(t.text.as_str()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                (!text.is_empty()).then_some(text)
            }
            _ => None,
        })
        .collect()
}

/// Controls how a tool is exposed to the model.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KitToolRegistrationMode {
    Resident,
    Deferred,
    Auto,
}

#[derive(Clone)]
pub struct KitToolSpec {
    pub tool: Arc<dyn AgentTool>,
    pub mode: KitToolRegistrationMode,
}

impl KitToolSpec {
    pub fn resident(tool: Arc<dyn AgentTool>) -> Self {
        Self {
            tool,
            mode: KitToolRegistrationMode::Resident,
        }
    }

    pub fn deferred(tool: Arc<dyn AgentTool>) -> Self {
        Self {
            tool,
            mode: KitToolRegistrationMode::Deferred,
        }
    }

    pub fn auto(tool: Arc<dyn AgentTool>) -> Self {
        Self {
            tool,
            mode: KitToolRegistrationMode::Auto,
        }
    }
}

/// Configuration for building a [`KitSession`].
#[derive(Clone)]
pub struct KitSessionConfig {
    pub model: Model,
    pub system_prompt: String,
    pub tools: Vec<KitToolSpec>,
    pub thinking_level: ThinkingLevel,
    pub fast: bool,
    pub skill_roots: Vec<PathBuf>,
    pub skill_discovery: SkillDiscoveryConfig,
    /// Re-scan configured skill roots automatically before each turn (default: `true`).
    pub auto_reload_skills: bool,
    pub instruction_discovery: Option<InstructionDiscoveryConfig>,
    /// Resident schema budget for automatic placement. Explicit resident tools are pinned.
    /// When omitted, tools explicitly marked Auto use an 8 KiB budget.
    pub auto_defer_threshold_bytes: Option<usize>,
    /// Pause background turns after an error or abort, until a foreground turn succeeds
    /// or the host calls resume_background (default: true).
    pub pause_background_on_error: bool,
    /// Expose resident `tool_search` & `call_tool` gateway tools (default: `true`).
    pub enable_deferred_gateway: bool,
    /// Expose resident `exec` tool backed by `jimu_codemode::CodemodeSandbox` (default: `false`).
    pub enable_codemode: bool,
    pub codemode_options: CodemodeSandboxOptions,
    pub store: Option<Arc<dyn SessionStore>>,
    pub cwd: Option<String>,
    pub parent_session: Option<String>,
    pub compaction: CompactionConfig,
    pub compaction_strategy: Option<Arc<dyn CompactionStrategy>>,
    pub tool_execution_mode: ToolExecutionMode,
    pub steering_mode: QueueMode,
    pub follow_up_mode: QueueMode,
    pub middlewares: Vec<Arc<dyn AgentMiddleware>>,
    pub lifecycle_hooks: Vec<Arc<dyn SessionLifecycleHook>>,
    pub post_compact_restorers: Vec<Arc<dyn PostCompactRestorer>>,
    pub api_key: Option<String>,
    pub get_api_key: Option<ApiKeyResolver>,
    pub temperature: Option<f64>,
    pub max_tokens: Option<u32>,
    pub cache_retention: CacheRetention,
    pub headers: Vec<(String, Option<String>)>,
    pub metadata: Map<String, Value>,
    pub sampling_params: Map<String, Value>,
    /// Global byte ceiling applied to each LLM-facing tool result message.
    /// Defaults to `Some(jimu_agent::DEFAULT_MAX_TOOL_RESULT_BYTES)` (64 KiB).
    pub max_tool_result_bytes: Option<usize>,
    /// Optional host callback resolving persisted model metadata on open and fork.
    pub model_resolver: Option<ModelResolver>,
    /// Roll back the initial user message if the first model turn fails before executing any tool
    /// (forwarded to [`AgentConfig::with_rollback_first_turn_on_failure`]; default: `false`).
    pub rollback_first_turn_on_failure: bool,
}

impl KitSessionConfig {
    pub fn new(model: Model) -> Self {
        Self {
            model,
            system_prompt: String::new(),
            tools: Vec::new(),
            thinking_level: ThinkingLevel::Off,
            fast: false,
            skill_roots: Vec::new(),
            skill_discovery: SkillDiscoveryConfig::default(),
            auto_reload_skills: true,
            instruction_discovery: None,
            auto_defer_threshold_bytes: None,
            pause_background_on_error: true,
            enable_deferred_gateway: true,
            enable_codemode: false,
            codemode_options: CodemodeSandboxOptions::default(),
            store: None,
            cwd: None,
            parent_session: None,
            compaction: CompactionConfig::default(),
            compaction_strategy: None,
            tool_execution_mode: ToolExecutionMode::Parallel,
            steering_mode: QueueMode::OneAtATime,
            follow_up_mode: QueueMode::OneAtATime,
            middlewares: Vec::new(),
            lifecycle_hooks: Vec::new(),
            post_compact_restorers: Vec::new(),
            api_key: None,
            get_api_key: None,
            temperature: None,
            max_tokens: None,
            cache_retention: CacheRetention::default(),
            headers: Vec::new(),
            metadata: Map::new(),
            sampling_params: Map::new(),
            max_tool_result_bytes: Some(jimu_agent::DEFAULT_MAX_TOOL_RESULT_BYTES),
            model_resolver: None,
            rollback_first_turn_on_failure: false,
        }
    }

    pub fn with_system_prompt(mut self, prompt: impl Into<String>) -> Self {
        self.system_prompt = prompt.into();
        self
    }

    pub fn with_tool(mut self, spec: KitToolSpec) -> Self {
        self.tools.push(spec);
        self
    }

    pub fn with_resident_tool(mut self, tool: Arc<dyn AgentTool>) -> Self {
        self.tools.push(KitToolSpec::resident(tool));
        self
    }

    pub fn with_deferred_tool(mut self, tool: Arc<dyn AgentTool>) -> Self {
        self.tools.push(KitToolSpec::deferred(tool));
        self
    }

    pub fn with_skill_root(mut self, path: impl Into<PathBuf>) -> Self {
        self.skill_roots.push(path.into());
        self
    }

    pub fn with_skill_discovery(mut self, discovery: SkillDiscoveryConfig) -> Self {
        self.skill_discovery = discovery;
        self
    }

    pub fn with_auto_reload_skills(mut self, enabled: bool) -> Self {
        self.auto_reload_skills = enabled;
        self
    }

    pub fn with_instruction_discovery(mut self, discovery: InstructionDiscoveryConfig) -> Self {
        self.instruction_discovery = Some(discovery);
        self
    }

    pub fn with_codemode(mut self, enabled: bool) -> Self {
        self.enable_codemode = enabled;
        self
    }

    pub fn with_store(mut self, store: Arc<dyn SessionStore>) -> Self {
        self.store = Some(store);
        self
    }

    pub fn with_compaction(mut self, compaction: CompactionConfig) -> Self {
        self.compaction = compaction;
        self
    }

    pub fn with_compaction_strategy(mut self, strategy: Arc<dyn CompactionStrategy>) -> Self {
        self.compaction_strategy = Some(strategy);
        self
    }

    pub fn with_model_resolver(mut self, resolver: ModelResolver) -> Self {
        self.model_resolver = Some(resolver);
        self
    }

    pub fn with_rollback_first_turn_on_failure(mut self, rollback: bool) -> Self {
        self.rollback_first_turn_on_failure = rollback;
        self
    }

    pub fn with_lifecycle_hook(mut self, hook: Arc<dyn SessionLifecycleHook>) -> Self {
        self.lifecycle_hooks.push(hook);
        self
    }

    pub fn with_post_compact_restorer(mut self, restorer: Arc<dyn PostCompactRestorer>) -> Self {
        self.post_compact_restorers.push(restorer);
        self
    }
}

/// Origin of a context compaction run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompactionTrigger {
    Manual,
    Auto,
}

impl CompactionTrigger {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Manual => "manual",
            Self::Auto => "auto",
        }
    }
}

/// Context passed to [`SessionLifecycleHook::before_prompt`].
pub struct BeforePromptCtx<'a> {
    pub session_id: &'a str,
    pub prompt: &'a str,
}

/// Optional decision emitted by [`SessionLifecycleHook::before_prompt`].
#[derive(Debug, Clone, Default)]
pub struct BeforePromptResult {
    pub block: bool,
    pub reason: Option<String>,
    pub additional_context: Option<String>,
}

/// Context passed to [`SessionLifecycleHook::before_compaction`].
pub struct BeforeCompactionCtx<'a> {
    pub session_id: &'a str,
    pub trigger: CompactionTrigger,
    pub tokens_before: u64,
    pub custom_instructions: Option<&'a str>,
}

/// Optional decision emitted by [`SessionLifecycleHook::before_compaction`].
#[derive(Debug, Clone, Default)]
pub struct BeforeCompactionResult {
    pub block: bool,
    pub reason: Option<String>,
    pub custom_instructions: Option<String>,
}

/// Context passed to [`SessionLifecycleHook::after_compaction`].
pub struct AfterCompactionCtx<'a> {
    pub session_id: &'a str,
    pub trigger: CompactionTrigger,
    pub tokens_before: u64,
    pub summary: &'a str,
    pub first_kept_entry_id: &'a str,
}

/// Optional output emitted by [`SessionLifecycleHook::after_compaction`].
#[derive(Debug, Clone, Default)]
pub struct AfterCompactionResult {
    pub additional_context: Option<String>,
}

/// Library-neutral session lifecycle hook invoked around prompt submission and compaction.
pub trait SessionLifecycleHook: Send + Sync {
    fn before_prompt<'a>(
        &'a self,
        _ctx: BeforePromptCtx<'a>,
        _cancel: CancelToken,
    ) -> BoxFuture<'a, Option<BeforePromptResult>> {
        Box::pin(async { None })
    }

    fn before_compaction<'a>(
        &'a self,
        _ctx: BeforeCompactionCtx<'a>,
        _cancel: CancelToken,
    ) -> BoxFuture<'a, Option<BeforeCompactionResult>> {
        Box::pin(async { None })
    }

    fn after_compaction<'a>(
        &'a self,
        _ctx: AfterCompactionCtx<'a>,
        _cancel: CancelToken,
    ) -> BoxFuture<'a, Option<AfterCompactionResult>> {
        Box::pin(async { None })
    }
}

/// Context passed to [`PostCompactRestorer::restore`] immediately after compaction commits and
/// before restored context is flushed into the active agent transcript.
pub struct PostCompactRestoreCtx<'a> {
    pub session_id: &'a str,
    pub trigger: CompactionTrigger,
    pub model: &'a Model,
    pub summary: &'a str,
    pub first_kept_entry_id: &'a str,
    pub details: &'a CompactionDetails,
}

/// Named ephemeral context block emitted by a [`PostCompactRestorer`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestoredContextBlock {
    pub name: String,
    pub text: String,
}

/// Pluggable post-compaction working-state restorer (for example, re-injecting recently modified
/// workspace files within a bounded token pool).
pub trait PostCompactRestorer: Send + Sync {
    fn restore<'a>(
        &'a self,
        ctx: PostCompactRestoreCtx<'a>,
        cancel: CancelToken,
    ) -> BoxFuture<'a, Option<RestoredContextBlock>>;
}

/// Unified stream events yielded by [`KitSession::prompt_stream`].
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq)]
pub enum KitEvent {
    Agent(AgentEvent),
    Session(SessionEvent),
    Error(String),
}

/// Runtime-agnostic stream returned by [`KitSession::prompt_stream`].
pub struct KitEventStream<'a> {
    rx: mpsc::UnboundedReceiver<KitEvent>,
    driver: Arc<SharedKitDriver>,
    origin: KitTurnOrigin,
    _session: PhantomData<&'a ()>,
}

impl KitEventStream<'_> {
    pub fn origin(&self) -> KitTurnOrigin {
        self.origin
    }
}

impl Stream for KitEventStream<'_> {
    type Item = KitEvent;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        if let Poll::Ready(Some(ev)) = Pin::new(&mut this.rx).poll_next(cx) {
            return Poll::Ready(Some(ev));
        }

        if !this.driver.completed.load(Ordering::Acquire) {
            this.driver.register_stream_waker(cx.waker());
            match this.driver.poll_step(cx) {
                Poll::Ready(()) => {
                    return match Pin::new(&mut this.rx).poll_next(cx) {
                        Poll::Ready(item) => Poll::Ready(item),
                        Poll::Pending => Poll::Ready(None),
                    };
                }
                Poll::Pending => {
                    if let Poll::Ready(Some(ev)) = Pin::new(&mut this.rx).poll_next(cx) {
                        return Poll::Ready(Some(ev));
                    }
                    return Poll::Pending;
                }
            }
        }

        Pin::new(&mut this.rx).poll_next(cx)
    }
}

pub struct ToolSchemaBudget {
    remaining: usize,
}

impl ToolSchemaBudget {
    pub fn new(threshold: Option<usize>, pinned: &[ToolDefinition]) -> Self {
        let budget = threshold.unwrap_or(DEFAULT_AUTO_DEFER_BYTES);
        let occupied = pinned.iter().fold(0usize, |total, definition| {
            total.saturating_add(Self::size(definition))
        });
        Self {
            remaining: budget.saturating_sub(occupied),
        }
    }

    fn size(definition: &ToolDefinition) -> usize {
        serde_json::to_vec(definition).map_or(usize::MAX, |bytes| bytes.len())
    }

    pub fn admit(&mut self, definition: &ToolDefinition) -> bool {
        let Some(remaining) = self.remaining.checked_sub(Self::size(definition)) else {
            self.remaining = 0;
            return false;
        };
        self.remaining = remaining;
        true
    }
}

/// Compare two `ToolDefinition`s by their exact serialized JSON bytes (including object property
/// key order under `serde_json/preserve_order`, which `IndexMap::PartialEq` ignores).
fn tool_definition_bytes_eq(a: &ToolDefinition, b: &ToolDefinition) -> bool {
    match (serde_json::to_string(a), serde_json::to_string(b)) {
        (Ok(lhs), Ok(rhs)) => lhs == rhs,
        _ => false,
    }
}

/// Wrapper that advertises the exact persisted baseline `ToolDefinition` bytes while delegating
/// execution to the live host tool when only JSON object property key order drifted.
struct PinnedDefinitionTool {
    definition: ToolDefinition,
    inner: Arc<dyn AgentTool>,
}

impl PinnedDefinitionTool {
    fn new(definition: ToolDefinition, inner: Arc<dyn AgentTool>) -> Self {
        Self { definition, inner }
    }
}

impl AgentTool for PinnedDefinitionTool {
    fn definition(&self) -> ToolDefinition {
        self.definition.clone()
    }

    fn execute(
        &self,
        call_id: String,
        args: Value,
        cancel: CancelToken,
        on_update: ToolProgressCallback,
    ) -> BoxFuture<'_, Result<AgentToolResult, String>> {
        self.inner.execute(call_id, args, cancel, on_update)
    }

    fn execution_mode(&self) -> jimu_agent::ToolExecutionMode {
        self.inner.execution_mode()
    }
}

/// Placeholder executor occupying a persisted baseline tool slot on a reopened session when the
/// underlying server/tool is currently offline or its schema changed, preserving the exact
/// prompt-cache prefix byte-for-byte.
struct UnavailableBaselineTool {
    definition: ToolDefinition,
}

impl UnavailableBaselineTool {
    fn new(definition: ToolDefinition) -> Self {
        Self { definition }
    }
}

impl AgentTool for UnavailableBaselineTool {
    fn definition(&self) -> ToolDefinition {
        self.definition.clone()
    }

    fn execute(
        &self,
        _call_id: String,
        _args: Value,
        _cancel: CancelToken,
        _on_update: ToolProgressCallback,
    ) -> BoxFuture<'_, Result<AgentToolResult, String>> {
        let name = self.definition.name.clone();
        Box::pin(async move {
            Err(format!(
                "Tool `{name}` is currently unavailable (server disconnected or tool schema changed)"
            ))
        })
    }
}

/// High-level headless session facade combining `Agent`, `SessionManager`, `SkillCatalog`,
/// deferred tool gateway (`tool_search` + `call_tool`), optional `exec` codemode sandbox, and MCP.
pub struct KitSession {
    provider: Arc<dyn StreamProvider>,
    agent: Arc<Agent>,
    session: Arc<Mutex<SessionManager>>,
    /// Resident tools excluding `exec` so `CodemodeExecTool` never forms an `Arc` cycle.
    resident_tools: Arc<Mutex<Vec<Arc<dyn AgentTool>>>>,
    codemode_exec_tool: Option<Arc<dyn AgentTool>>,
    /// Persisted baseline slots currently backed by [`UnavailableBaselineTool`] placeholders.
    unavailable_baseline_tools: Mutex<HashSet<String>>,
    deferred_registry: Arc<DeferredToolRegistry>,
    skills: Arc<Mutex<SkillCatalog>>,
    skill_discovery: SkillDiscoveryConfig,
    auto_reload_skills: bool,
    known_skills: Arc<Mutex<SkillContextState>>,
    instructions: Mutex<InstructionContextState>,
    auto_defer_threshold_bytes: Option<usize>,
    pause_background_on_error: bool,
    inbox: BackgroundInbox,
    compacting: Arc<AtomicBool>,
    /// True when `SessionManager` is disk-backed and `Agent`'s in-memory message list has been
    /// cleared while idle; rehydrated transparently from JSONL before the next turn or read.
    agent_dehydrated: Arc<AtomicBool>,
    auto_compact_guard: Arc<AutoCompactionGuard>,
    had_deferred_catalog: Mutex<bool>,
    initial_model: Model,
    model_resolver: Option<ModelResolver>,
    initial_thinking_level: ThinkingLevel,
    initial_fast: bool,
    api_key: Arc<Mutex<Option<String>>>,
    get_api_key: Option<ApiKeyResolver>,
    cache_retention: CacheRetention,
    headers: Vec<(String, Option<String>)>,
    metadata: Map<String, Value>,
    lifecycle_hooks: Vec<Arc<dyn SessionLifecycleHook>>,
    post_compact_restorers: Vec<Arc<dyn PostCompactRestorer>>,
}

#[derive(Clone)]
struct KitRuntime {
    provider: Arc<dyn StreamProvider>,
    agent: Arc<Agent>,
    session: Arc<Mutex<SessionManager>>,
    deferred_registry: Arc<DeferredToolRegistry>,
    skills: Arc<Mutex<SkillCatalog>>,
    skill_discovery: SkillDiscoveryConfig,
    auto_reload_skills: bool,
    known_skills: Arc<Mutex<SkillContextState>>,
    compacting: Arc<AtomicBool>,
    agent_dehydrated: Arc<AtomicBool>,
    auto_compact_guard: Arc<AutoCompactionGuard>,
    api_key: Arc<Mutex<Option<String>>>,
    get_api_key: Option<ApiKeyResolver>,
    cache_retention: CacheRetention,
    headers: Vec<(String, Option<String>)>,
    metadata: Map<String, Value>,
    lifecycle_hooks: Vec<Arc<dyn SessionLifecycleHook>>,
    post_compact_restorers: Vec<Arc<dyn PostCompactRestorer>>,
}

struct CompactingFlagGuard(Arc<AtomicBool>);

impl CompactingFlagGuard {
    fn enter(flag: &Arc<AtomicBool>) -> Self {
        flag.store(true, Ordering::Release);
        Self(Arc::clone(flag))
    }
}

impl Drop for CompactingFlagGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

impl KitSession {
    /// Construct a new or reopened [`KitSession`].
    pub fn new(
        provider: Arc<dyn StreamProvider>,
        mut config: KitSessionConfig,
    ) -> Result<Self, KitError> {
        let deferred_registry = Arc::new(DeferredToolRegistry::new());
        let mut resident: Vec<Arc<dyn AgentTool>> = Vec::new();
        let mut deferred: Vec<Arc<dyn AgentTool>> = Vec::new();

        let mut skill_discovery = config.skill_discovery;
        skill_discovery.extra_roots.append(&mut config.skill_roots);
        if skill_discovery.cwd.is_none() {
            skill_discovery.cwd = config.cwd.as_ref().map(PathBuf::from);
        }
        let skills = Arc::new(Mutex::new(SkillCatalog::discover_with_config(
            &skill_discovery,
        )));

        let pinned: Vec<_> = config
            .tools
            .iter()
            .filter(|spec| spec.mode == KitToolRegistrationMode::Resident)
            .map(|spec| spec.tool.definition())
            .collect();
        let mut budget = ToolSchemaBudget::new(config.auto_defer_threshold_bytes, &pinned);
        for spec in config.tools {
            match spec.mode {
                KitToolRegistrationMode::Resident => resident.push(spec.tool),
                KitToolRegistrationMode::Auto if budget.admit(&spec.tool.definition()) => {
                    resident.push(spec.tool)
                }
                KitToolRegistrationMode::Auto | KitToolRegistrationMode::Deferred => {
                    deferred.push(spec.tool)
                }
            }
        }
        deferred_registry.upsert(deferred);

        // Always keep built-in deferred gateway resident (when enabled) so adding/removing
        // deferred tools later NEVER mutates the leading resident `tools` array!
        if config.enable_deferred_gateway {
            if !resident
                .iter()
                .any(|t| t.definition().name == TOOL_SEARCH_NAME)
            {
                resident.push(Arc::new(ToolSearchTool::new(Arc::clone(
                    &deferred_registry,
                ))));
            }
            if !resident
                .iter()
                .any(|t| t.definition().name == CALL_TOOL_NAME)
            {
                resident.push(Arc::new(
                    CallToolGateway::new(Arc::clone(&deferred_registry))
                        .with_middlewares(config.middlewares.clone()),
                ));
            }
        }

        // Keep `exec` out of `resident_tools_handle` so `CodemodeExecTool` never holds an
        // `Arc` cycle back to itself (which would leak user tools after `KitSession` drops).
        let resident_tools_handle = Arc::new(Mutex::new(
            resident
                .iter()
                .filter(|t| t.definition().name != CODEMODE_EXEC_TOOL_NAME)
                .cloned()
                .collect(),
        ));

        let codemode_exec_tool = if config.enable_codemode
            && !resident
                .iter()
                .any(|t| t.definition().name == CODEMODE_EXEC_TOOL_NAME)
        {
            let exec_tool: Arc<dyn AgentTool> = Arc::new(
                CodemodeExecTool::new(
                    Arc::clone(&resident_tools_handle),
                    Arc::clone(&deferred_registry),
                    config.codemode_options.clone(),
                )
                .with_middlewares(config.middlewares.clone()),
            );
            resident.push(Arc::clone(&exec_tool));
            Some(exec_tool)
        } else {
            resident
                .iter()
                .find(|t| t.definition().name == CODEMODE_EXEC_TOOL_NAME)
                .cloned()
        };

        let resident_defs: Vec<ToolDefinition> = resident.iter().map(|t| t.definition()).collect();
        let store = config
            .store
            .unwrap_or_else(|| Arc::new(MemorySessionStore::new()));

        let mut session_cfg = SessionConfig::new(&config.system_prompt, resident_defs)
            .with_compaction(config.compaction.clone());
        if let Some(cwd) = &config.cwd {
            #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
            let normalized_cwd = {
                let p = Path::new(cwd);
                if p.is_absolute() {
                    cwd.clone()
                } else {
                    std::env::current_dir()
                        .map(|base| base.join(p).to_string_lossy().into_owned())
                        .unwrap_or_else(|_| cwd.clone())
                }
            };
            #[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
            let normalized_cwd = cwd.clone();
            session_cfg = session_cfg.with_cwd(normalized_cwd);
        }
        session_cfg.parent_session = config.parent_session;
        if !config.model.id.trim().is_empty() {
            session_cfg.initial_model = Some(SessionModelMetadata::from_model(&config.model));
        }
        session_cfg.initial_thinking = Some(config.thinking_level);
        session_cfg.initial_fast = Some(config.fast);
        if let Some(strategy) = config.compaction_strategy.clone() {
            session_cfg = session_cfg.with_compaction_strategy(strategy);
        }

        let mut session_manager = SessionManager::open(store, session_cfg)?;
        let disk_backed = session_manager.is_disk_backed();
        let mut reconstructed = if disk_backed {
            session_manager.reconstruct_metadata()
        } else {
            session_manager.reconstruct_context()
        };
        let session_id = session_manager.session_id().to_string();

        // For any already-started persisted session with a SystemBaseline (including an empty
        // `tools: []` baseline from `--no-tools`), align the top-level resident tool slots to
        // `reconstructed.tools`:
        // - Live host tools matching byte-for-byte bind directly.
        // - Live host tools that are semantically equal (only JSON key order drifted) execute
        //   live while preserving the persisted baseline bytes via `PinnedDefinitionTool`.
        // - Live host tools whose schema/description genuinely changed (e.g. app upgrade) take
        //   effect immediately and advance `SystemBaseline` (accepted cache boundary) instead of
        //   locking built-in/host tools out.
        // - Persisted slots absent from the host (e.g. offline MCP tools awaiting attach) stay
        //   occupied by `UnavailableBaselineTool` so partial reconnects keep the prefix intact.
        let has_started = session_manager.has_messages();
        let has_persisted_baseline = session_manager.has_system_baseline();
        let mut unavailable_slots = HashSet::new();
        let (final_resident, final_codemode_exec_tool) = if has_started && has_persisted_baseline {
            let mut host_by_name: HashMap<String, Arc<dyn AgentTool>> = resident
                .into_iter()
                .map(|tool| (tool.definition().name, tool))
                .collect();
            let mut frozen: Vec<Arc<dyn AgentTool>> = Vec::with_capacity(reconstructed.tools.len());
            let mut resident_schema_changed = false;
            for saved_def in &reconstructed.tools {
                if let Some(tool) = host_by_name.remove(&saved_def.name) {
                    let live_def = tool.definition();
                    if tool_definition_bytes_eq(&live_def, saved_def) {
                        frozen.push(tool);
                    } else if live_def == *saved_def {
                        frozen.push(Arc::new(PinnedDefinitionTool::new(saved_def.clone(), tool)));
                    } else {
                        resident_schema_changed = true;
                        frozen.push(tool);
                    }
                } else {
                    unavailable_slots.insert(saved_def.name.clone());
                    frozen.push(Arc::new(UnavailableBaselineTool::new(saved_def.clone())));
                }
            }
            if resident_schema_changed {
                let updated_defs: Vec<ToolDefinition> =
                    frozen.iter().map(|tool| tool.definition()).collect();
                session_manager
                    .append_system_baseline(&reconstructed.system_prompt, updated_defs)?;
                reconstructed = if disk_backed {
                    session_manager.reconstruct_metadata()
                } else {
                    session_manager.reconstruct_context()
                };
            }
            let has_gateway = frozen.iter().any(|t| {
                let name = t.definition().name;
                name == CALL_TOOL_NAME || name == CODEMODE_EXEC_TOOL_NAME
            });
            if has_gateway {
                let overflow: Vec<Arc<dyn AgentTool>> = host_by_name
                    .into_values()
                    .filter(|tool| {
                        let name = tool.definition().name;
                        name != TOOL_SEARCH_NAME
                            && name != CALL_TOOL_NAME
                            && name != CODEMODE_EXEC_TOOL_NAME
                    })
                    .collect();
                if !overflow.is_empty() {
                    deferred_registry.upsert(overflow);
                }
            }
            *resident_tools_handle
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = frozen
                .iter()
                .filter(|t| t.definition().name != CODEMODE_EXEC_TOOL_NAME)
                .cloned()
                .collect();
            let exec_slot = frozen
                .iter()
                .find(|t| t.definition().name == CODEMODE_EXEC_TOOL_NAME)
                .cloned();
            (frozen, exec_slot)
        } else {
            (resident, codemode_exec_tool)
        };

        let initial_model = session_manager
            .header()
            .initial_model
            .as_ref()
            .map(|meta| resolve_session_model(meta, &config.model, config.model_resolver.as_ref()))
            .unwrap_or_else(|| config.model.clone());
        let effective_model = reconstructed
            .model_metadata
            .as_ref()
            .map(|meta| resolve_session_model(meta, &config.model, config.model_resolver.as_ref()))
            .unwrap_or_else(|| initial_model.clone());
        let initial_thinking_level = session_manager
            .header()
            .initial_thinking
            .unwrap_or(config.thinking_level);
        let initial_fast = session_manager.header().initial_fast.unwrap_or(config.fast);
        let effective_thinking = reconstructed
            .thinking
            .map(|(lvl, _)| lvl)
            .unwrap_or(initial_thinking_level);
        let effective_fast = reconstructed
            .thinking
            .map(|(_, f)| f)
            .unwrap_or(initial_fast);

        let known_skills = SkillContextState::from_branch(&session_manager);
        let instructions = InstructionContextState::new(
            config.instruction_discovery,
            config.cwd.as_deref().map(Path::new),
            &mut session_manager,
            &reconstructed,
        );

        let has_gateway = final_resident.iter().any(|t| {
            let name = t.definition().name;
            name == CALL_TOOL_NAME || name == CODEMODE_EXEC_TOOL_NAME
        });
        let mut had_deferred_catalog = false;
        if has_gateway && let Some(catalog) = deferred_registry.format_catalog() {
            session_manager.set_context(DEFERRED_TOOLS_CONTEXT_NAME, catalog);
            had_deferred_catalog = true;
        }

        // Active messages are either dehydrated on disk (`disk_backed`) or extracted into
        // `reconstructed` for in-memory `Agent`; evict any remaining disk-backed payloads from
        // `SessionManager` and release transient open-time heap pages.
        session_manager.evict_disk_backed_messages();
        if disk_backed && has_started {
            crate::reclaim_allocator_memory();
        }

        let session = Arc::new(Mutex::new(session_manager));
        let auto_compact_guard = Arc::new(AutoCompactionGuard::new());

        let mut agent_cfg = AgentConfig::new(effective_model)
            .with_system_prompt(reconstructed.system_prompt)
            .with_tools(final_resident)
            .with_thinking_level(effective_thinking)
            .with_fast(effective_fast)
            .with_tool_execution_mode(config.tool_execution_mode)
            .with_steering_mode(config.steering_mode)
            .with_follow_up_mode(config.follow_up_mode)
            .with_rollback_first_turn_on_failure(config.rollback_first_turn_on_failure)
            .with_pause_before_queued_input(true);
        let inbox = BackgroundInbox::default();
        agent_cfg.middlewares = config.middlewares;
        agent_cfg
            .middlewares
            .push(Arc::new(MidTurnCompactionMiddleware::new(
                Arc::clone(&session),
                Arc::clone(&auto_compact_guard),
            )));
        agent_cfg
            .middlewares
            .push(Arc::new(MidTurnBackgroundMiddleware {
                inbox: inbox.clone(),
            }));
        agent_cfg.api_key = config.api_key.clone();
        agent_cfg.get_api_key = config.get_api_key.clone();
        agent_cfg.temperature = config.temperature;
        agent_cfg.max_tokens = config.max_tokens;
        agent_cfg.max_tool_result_bytes = config.max_tool_result_bytes;
        agent_cfg.cache_retention = config.cache_retention;
        agent_cfg.session_id = Some(session_id);
        agent_cfg.headers = config.headers.clone();
        agent_cfg.metadata = config.metadata.clone();
        agent_cfg.sampling_params = config.sampling_params;
        agent_cfg.initial_messages = reconstructed.messages;

        let agent = Arc::new(Agent::new(Arc::clone(&provider), agent_cfg));

        Ok(Self {
            provider,
            agent,
            session,
            resident_tools: resident_tools_handle,
            codemode_exec_tool: final_codemode_exec_tool,
            unavailable_baseline_tools: Mutex::new(unavailable_slots),
            deferred_registry,
            skills,
            skill_discovery,
            auto_reload_skills: config.auto_reload_skills,
            known_skills: Arc::new(Mutex::new(known_skills)),
            instructions: Mutex::new(instructions),
            auto_defer_threshold_bytes: config.auto_defer_threshold_bytes,
            pause_background_on_error: config.pause_background_on_error,
            inbox,
            compacting: Arc::new(AtomicBool::new(false)),
            agent_dehydrated: Arc::new(AtomicBool::new(disk_backed)),
            auto_compact_guard,
            had_deferred_catalog: Mutex::new(had_deferred_catalog),
            initial_model,
            model_resolver: config.model_resolver,
            initial_thinking_level,
            initial_fast,
            api_key: Arc::new(Mutex::new(config.api_key)),
            get_api_key: config.get_api_key,
            cache_retention: config.cache_retention,
            headers: config.headers,
            metadata: config.metadata,
            lifecycle_hooks: config.lifecycle_hooks,
            post_compact_restorers: config.post_compact_restorers,
        })
    }

    // ---- Observable State ----

    pub fn session_id(&self) -> String {
        self.session
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .session_id()
            .to_string()
    }

    pub fn session_name(&self) -> Option<String> {
        self.session
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .session_name()
            .map(ToString::to_string)
    }

    pub fn set_session_name(&self, name: impl AsRef<str>) -> Result<String, KitError> {
        let entry = self
            .session
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .set_session_name(name)?;
        let normalized = match entry.payload {
            jimu_session::SessionEntryPayload::SessionInfo { name } => name,
            _ => String::new(),
        };
        Ok(normalized)
    }

    pub fn leaf_id(&self) -> Option<String> {
        self.session
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .leaf_id()
            .map(ToString::to_string)
    }

    pub fn entries(&self) -> Vec<SessionEntry> {
        self.session
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entries()
    }

    /// Return entries appended strictly after `since_id` (hydrating only the returned suffix).
    pub fn entries_since(&self, since_id: Option<&str>) -> Vec<SessionEntry> {
        self.session
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entries_since(since_id)
    }

    /// Walk backwards from the active leaf until `stop_at_id` (exclusive), hydrating only that suffix.
    pub fn active_branch_since(&self, stop_at_id: Option<&str>) -> Vec<SessionEntry> {
        self.session
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .active_branch_since(stop_at_id)
    }

    pub fn entry_count(&self) -> usize {
        self.session
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry_count()
    }

    /// Whether the session contains any persisted `Message` entry (zero clones, zero disk I/O).
    pub fn has_messages(&self) -> bool {
        self.session
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .has_messages()
    }

    /// Aggregate token and cost usage across all entries in the session (including pre-compaction
    /// turns), grouped by model, alongside active-branch latest-turn usage and active model.
    pub fn usage_summary(&self) -> SessionUsageSummary {
        self.session
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .usage_summary()
    }

    pub fn active_branch(&self) -> Vec<SessionEntry> {
        self.session
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .active_branch()
    }

    pub fn tree(&self) -> Vec<SessionTreeNode> {
        self.session
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .tree()
    }

    pub fn messages(&self) -> Vec<AgentMessage> {
        if self.agent_dehydrated.load(Ordering::Acquire) {
            return self
                .session
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .reconstruct_context()
                .messages;
        }
        self.agent.messages()
    }

    pub fn visible_messages(&self) -> Vec<AgentMessage> {
        if self.agent_dehydrated.load(Ordering::Acquire) {
            return self
                .session
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .reconstruct_context()
                .messages
                .into_iter()
                .filter(|m| !m.is_meta())
                .collect();
        }
        self.agent.visible_messages()
    }

    /// Return the active LLM-visible message count in O(1)/O(branch) without hydrating or cloning
    /// heavyweight message payloads.
    pub fn message_count(&self) -> usize {
        if self.agent_dehydrated.load(Ordering::Acquire) {
            return self
                .session
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .active_window_message_count();
        }
        self.agent.message_count()
    }

    /// Stream the full display transcript of the active branch (including pre-compaction messages
    /// and compaction checkpoints) one item at a time without buffering heavyweight payloads in RAM.
    pub fn visit_branch_transcript(&self, mut on_item: impl FnMut(BranchTranscriptItem)) {
        let session = self.session.lock().unwrap_or_else(|e| e.into_inner());
        session.visit_branch_transcript(|item| match item {
            BranchTranscriptItem::Message(msg) if msg.is_meta() => {}
            other => on_item(other),
        });
    }

    /// Stream visible active messages one at a time without buffering all heavyweight payloads
    /// (such as multi-MB base64 images) in RAM simultaneously.
    pub fn visit_visible_messages(&self, mut on_message: impl FnMut(AgentMessage)) {
        if self.agent_dehydrated.load(Ordering::Acquire) {
            let session = self.session.lock().unwrap_or_else(|e| e.into_inner());
            session.visit_active_messages(|msg| {
                if !msg.is_meta() {
                    on_message(msg);
                }
            });
            return;
        }
        for msg in self.agent.visible_messages() {
            on_message(msg);
        }
    }

    pub fn model(&self) -> Model {
        self.agent.model()
    }

    pub fn thinking_level(&self) -> ThinkingLevel {
        self.agent.thinking_level()
    }

    pub fn fast(&self) -> bool {
        self.agent.fast()
    }

    pub fn system_prompt(&self) -> String {
        self.agent.system_prompt()
    }

    pub fn steering_mode(&self) -> QueueMode {
        self.agent.steering_mode()
    }

    pub fn set_steering_mode(&self, mode: QueueMode) {
        self.agent.set_steering_mode(mode);
    }

    pub fn follow_up_mode(&self) -> QueueMode {
        self.agent.follow_up_mode()
    }

    pub fn set_follow_up_mode(&self, mode: QueueMode) {
        self.agent.set_follow_up_mode(mode);
    }

    pub fn compaction_config(&self) -> CompactionConfig {
        self.session
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .compaction_config()
            .clone()
    }

    pub fn set_compaction_config(&self, config: CompactionConfig) {
        self.session
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .set_compaction_config(config);
        self.auto_compact_guard.reset();
    }

    pub fn set_auto_compaction(&self, enabled: bool) {
        let mut session = self.session.lock().unwrap_or_else(|e| e.into_inner());
        let mut cfg = session.compaction_config().clone();
        cfg.enabled = enabled;
        session.set_compaction_config(cfg);
        self.auto_compact_guard.reset();
    }

    pub fn is_running(&self) -> bool {
        self.inbox.is_active() || self.agent.is_running()
    }

    pub fn is_compacting(&self) -> bool {
        self.compacting.load(Ordering::Acquire) || self.inbox.is_compacting()
    }

    /// Snapshot current context-window utilization against the active model.
    pub fn context_usage(&self) -> Option<ContextUsage> {
        let model = self.agent.model();
        self.session
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .context_usage(&model)
    }

    /// Snapshot pending steering and follow-up inputs in FIFO order.
    pub fn pending_inputs(&self) -> Vec<QueuedInputSummary> {
        self.agent.pending_inputs()
    }

    /// Returns `true` if any steering or follow-up input is currently queued.
    pub fn has_queued_inputs(&self) -> bool {
        self.agent.has_queued_messages()
    }

    /// Remove a pending steering or follow-up item by id.
    pub fn remove_queued_input(&self, id: &str) -> bool {
        self.agent.remove_queued_input(id)
    }

    /// Remove and return the full pending steering or follow-up item by id.
    pub fn take_queued_input(&self, id: &str) -> Option<jimu_agent::QueuedInput> {
        self.agent.take_queued_input(id)
    }

    /// Return a snapshot of the session's root header (shared across all branches).
    pub fn header(&self) -> SessionHeader {
        self.session
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .header()
            .clone()
    }

    /// Reconstruct the effective non-secret model routing metadata on the active branch
    /// (seeded from `SessionHeader.initial_model` and updated by branch `ModelChange` entries)
    /// without hydrating any disk-backed message payloads.
    pub fn reconstructed_model_metadata(&self) -> Option<SessionModelMetadata> {
        self.session
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .reconstruct_metadata()
            .model_metadata
    }

    /// Return all `ModelChange` metadata entries along the active branch without hydrating any
    /// disk-backed message payloads.
    pub fn active_branch_model_changes(&self) -> Vec<SessionModelMetadata> {
        self.session
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .active_branch_model_changes()
    }

    fn with_idle_mutation<R>(
        &self,
        f: impl FnOnce() -> Result<R, KitError>,
    ) -> Result<R, KitError> {
        self.inbox
            .with_idle(|| {
                if self.agent.is_running() {
                    return Err(KitError::Busy);
                }
                f()
            })
            .ok_or(KitError::Busy)?
    }

    fn sync_agent_leading_system_message(
        &self,
        system_prompt: &str,
        tools: &[ToolDefinition],
    ) -> Result<(), KitError> {
        if self.agent_dehydrated.load(Ordering::Acquire) {
            return Ok(());
        }
        let mut messages = self.agent.messages();
        if let Some(AgentMessage::Llm(Message::System(sys))) = messages.first_mut() {
            sys.content = system_prompt.to_string();
            sys.tools_added = tools.to_vec();
        } else {
            messages.insert(
                0,
                baseline_to_system_message(system_prompt, tools, now_ms()),
            );
        }
        self.agent.replace_messages(messages)?;
        Ok(())
    }

    pub fn resident_tool_definitions(&self) -> Vec<ToolDefinition> {
        self.agent.tool_definitions()
    }

    pub fn deferred_tools(&self) -> Vec<ToolDefinition> {
        self.deferred_registry
            .list_tools()
            .into_iter()
            .map(|t| t.definition())
            .collect()
    }

    pub fn skills(&self) -> SkillCatalog {
        self.skills
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Re-scan configured skill roots. The next prompt delivers the net additions and removals.
    /// Returns whether model-visible skills (including symlink target changes) changed.
    pub fn reload_skills(&self) -> bool {
        let mut skills = self.skills.lock().unwrap_or_else(|e| e.into_inner());
        let discovered = SkillCatalog::discover_with_config(&self.skill_discovery);
        let changed = !skills.has_same_visible_skills(&discovered);
        *skills = discovered;
        changed
    }

    /// Start watching configured skill roots and invoke `on_change` whenever the discovered
    /// skill catalog metadata changes (additions, removals, moves, symlink retargets, or
    /// description/visibility updates).
    ///
    /// Drop the returned [`crate::SkillWatcher`] to stop watching.
    #[cfg(all(feature = "watch", not(any(target_arch = "wasm32", target_os = "ios"))))]
    pub fn watch_skills(
        &self,
        on_change: impl Fn(SkillCatalog) + Send + Sync + 'static,
    ) -> Result<crate::SkillWatcher, KitError> {
        let skills = Arc::clone(&self.skills);
        let discovery = self.skill_discovery.clone();
        crate::SkillWatcher::start(discovery.clone(), move || {
            let discovered = SkillCatalog::discover_with_config(&discovery);
            let metadata_changed = {
                let mut current = skills.lock().unwrap_or_else(|e| e.into_inner());
                let changed = !current.has_same_catalog_metadata(&discovered);
                *current = discovered.clone();
                changed
            };
            if metadata_changed {
                on_change(discovered);
            }
        })
    }

    pub fn instructions(&self) -> InstructionCatalog {
        self.instructions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .catalog()
            .clone()
    }

    /// Refresh the instruction catalog and queue any change for the next prompt.
    pub fn reload_instructions(&self) -> bool {
        let mut session = self.session.lock().unwrap_or_else(|e| e.into_inner());
        self.instructions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .reload(&mut session)
    }

    // ---- Idle Configuration Updates (Zero Spurious Busy) ----

    /// Persist ONE atomic `ModelChange` entry carrying full non-secret model routing metadata,
    /// then update the active model only after persistence succeeds.
    pub fn set_model(&self, model: Model) -> Result<(), KitError> {
        self.with_idle_mutation(|| {
            let metadata = SessionModelMetadata::from_model(&model);
            self.session
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .append_model_metadata(metadata)?;
            self.agent.set_model(model)?;
            Ok(())
        })
    }

    /// Update the active model in memory without appending a new `ModelChange` entry
    /// (used when restoring a persisted model on session open).
    pub fn restore_model(&self, model: Model) -> Result<(), KitError> {
        self.with_idle_mutation(|| {
            self.agent.set_model(model)?;
            Ok(())
        })
    }

    /// Append a host-specific custom entry to the active branch.
    pub fn append_custom(
        &self,
        custom_type: impl Into<String>,
        data: Value,
    ) -> Result<String, KitError> {
        self.with_idle_mutation(|| {
            let entry = self
                .session
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .append_custom(custom_type, data)?;
            Ok(entry.id)
        })
    }

    pub fn set_thinking_level(&self, level: ThinkingLevel) -> Result<(), KitError> {
        self.with_idle_mutation(|| {
            let fast = self.agent.fast();
            self.session
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .append_thinking_change(level, fast)?;
            self.agent.set_thinking_level(level)?;
            Ok(())
        })
    }

    pub fn set_fast(&self, fast: bool) -> Result<(), KitError> {
        self.with_idle_mutation(|| {
            let level = self.agent.thinking_level();
            self.session
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .append_thinking_change(level, fast)?;
            self.agent.set_fast(fast)?;
            Ok(())
        })
    }

    /// Update the static API key used for subsequent turns and compactions while idle.
    pub fn set_api_key(&self, api_key: Option<String>) -> Result<(), KitError> {
        self.with_idle_mutation(|| {
            self.agent.set_api_key(api_key.clone())?;
            *self.api_key.lock().unwrap_or_else(|e| e.into_inner()) = api_key;
            Ok(())
        })
    }

    pub fn set_system_prompt(&self, prompt: impl Into<String>) -> Result<(), KitError> {
        let prompt = prompt.into();
        self.with_idle_mutation(|| {
            if self.agent.system_prompt() == prompt {
                return Ok(());
            }
            let tool_defs = self.agent.tool_definitions();
            self.session
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .append_system_baseline(&prompt, tool_defs.clone())?;
            self.agent.set_system_prompt(&prompt)?;
            self.sync_agent_leading_system_message(&prompt, &tool_defs)?;
            Ok(())
        })
    }

    /// Set or update a named `<system-reminder>` context block (deduplicated; NO-OP if unchanged).
    pub fn set_context(&self, name: impl Into<String>, text: impl Into<String>) -> bool {
        self.session
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .set_context(name, text)
    }

    /// Queue a one-off `<system-reminder>` context block for the next turn.
    pub fn append_context(&self, text: impl Into<String>) {
        self.session
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .append_context(text);
    }

    pub fn append_named_context(&self, name: impl Into<String>, text: impl Into<String>) {
        self.session
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .append_named_context(name, text);
    }

    pub fn append_meta(&self, text: impl Into<String>) {
        self.session
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .append_meta(text);
    }

    pub fn append_meta_parts(&self, content: Vec<ContentPart>) {
        self.session
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .append_meta_parts(content);
    }

    /// Dynamically add or update deferred tools while idle.
    ///
    /// NEVER mutates the top-level resident `tools` array; updates the `"deferred_tools"`
    /// `<system-reminder>` catalog only when changed.
    pub fn upsert_tools(&self, tools: Vec<Arc<dyn AgentTool>>) -> Result<(), KitError> {
        self.with_idle_mutation(|| {
            self.deferred_registry.upsert(tools);
            self.sync_deferred_tools_context();
            Ok(())
        })
    }

    /// Dynamically remove deferred tools by name while idle.
    ///
    /// NEVER mutates the top-level resident `tools` array; updates the `"deferred_tools"`
    /// `<system-reminder>` catalog only when changed.
    pub fn remove_tools(&self, names: &[&str]) -> Result<usize, KitError> {
        self.with_idle_mutation(|| {
            let removed = self.deferred_registry.remove(names);
            if removed > 0 {
                self.sync_deferred_tools_context();
            }
            Ok(removed)
        })
    }

    fn sync_deferred_tools_context(&self) {
        let has_gateway = self
            .agent
            .tool_definitions()
            .into_iter()
            .any(|def| def.name == CALL_TOOL_NAME || def.name == CODEMODE_EXEC_TOOL_NAME);
        if !has_gateway {
            return;
        }
        let mut had_catalog = self
            .had_deferred_catalog
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        match self.deferred_registry.format_catalog() {
            Some(catalog) => {
                *had_catalog = true;
                self.session
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .set_context(DEFERRED_TOOLS_CONTEXT_NAME, catalog);
            }
            None if *had_catalog => {
                self.session
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .set_context(
                        DEFERRED_TOOLS_CONTEXT_NAME,
                        "No deferred tools are currently registered.",
                    );
            }
            None => {}
        }
    }

    /// Discover tools from an initialized [`McpClient`] and attach them to this session as
    /// either resident or deferred tools. Returns the exposed tool names.
    pub async fn attach_mcp_client(
        &self,
        client: Arc<McpClient>,
        mode: McpToolRegistrationMode,
        name_prefix: Option<&str>,
        cancel: CancelToken,
    ) -> Result<Vec<String>, KitError> {
        if self.is_running() {
            return Err(KitError::Busy);
        }
        let discovered = client.list_tools(cancel).await?;
        let agent_tools = client.to_agent_tools(&discovered, name_prefix);
        let mut results = self.attach_mcp_tool_batches(vec![(agent_tools, mode)])?;
        Ok(results.pop().unwrap_or_default())
    }

    /// Return names of currently active (non-placeholder) resident tools.
    pub fn active_resident_tool_names(&self) -> HashSet<String> {
        let unavailable = self
            .unavailable_baseline_tools
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        self.agent
            .tool_definitions()
            .into_iter()
            .map(|def| def.name)
            .filter(|name| !unavailable.contains(name))
            .collect()
    }

    /// Atomically attach pre-discovered MCP tool batches from one or more servers in a single
    /// idle transaction so reopening a session with multiple MCP servers preserves the exact
    /// persisted prompt-cache baseline byte-for-byte.
    ///
    /// - For sessions that already contain messages (`has_started`), persisted baseline slots stay
    ///   frozen in their exact serialized order: incoming tools whose name and serialized schema
    ///   bytes match an unbound baseline placeholder bind into that slot in-place without writing
    ///   a new `SystemBaseline`, absent slots stay unavailable placeholders, and new or changed
    ///   tools route through the deferred gateway.
    /// - Cross-source collisions (with active resident tools, already-registered deferred tools,
    ///   or duplicates across batches) are rejected atomically before mutating session state.
    pub fn attach_mcp_tool_batches(
        &self,
        batches: Vec<(Vec<Arc<dyn AgentTool>>, McpToolRegistrationMode)>,
    ) -> Result<Vec<Vec<String>>, KitError> {
        self.with_idle_mutation(|| {
            let definitions = self.agent.tool_definitions();
            let mut unavailable = self
                .unavailable_baseline_tools
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let mut active_resident: HashSet<String> = definitions
                .iter()
                .map(|def| def.name.clone())
                .filter(|name| !unavailable.contains(name))
                .collect();
            let existing_deferred: HashSet<String> = self
                .deferred_registry
                .list_tools()
                .into_iter()
                .map(|tool| tool.definition().name)
                .collect();
            let (has_started, baseline_defs) = {
                let session = self.session.lock().unwrap_or_else(|e| e.into_inner());
                let started = session.has_messages();
                let baseline: HashMap<String, ToolDefinition> = session
                    .latest_baseline_tools()
                    .into_iter()
                    .map(|def| (def.name.clone(), def))
                    .collect();
                (started, baseline)
            };
            let mut budget = ToolSchemaBudget::new(self.auto_defer_threshold_bytes, &definitions);
            let mut all_resident: Vec<Arc<dyn AgentTool>> = Vec::new();
            let mut bound_placeholder_names: Vec<String> = Vec::new();
            let mut all_deferred: Vec<Arc<dyn AgentTool>> = Vec::new();
            let mut seen_in_batches: HashSet<String> = HashSet::new();
            let mut per_batch_names = Vec::with_capacity(batches.len());

            for (agent_tools, mode) in batches {
                let mut registered_names = Vec::new();
                for tool in agent_tools {
                    let definition = tool.definition();
                    if !seen_in_batches.insert(definition.name.clone()) {
                        return Err(KitError::Tool(format!(
                            "duplicate MCP tool `{}` across attached servers",
                            definition.name
                        )));
                    }
                    if active_resident.contains(&definition.name) {
                        return Err(KitError::Tool(format!(
                            "MCP tool `{}` collides with an existing resident tool",
                            definition.name
                        )));
                    }
                    if existing_deferred.contains(&definition.name) {
                        return Err(KitError::Tool(format!(
                            "MCP tool `{}` collides with an existing deferred tool",
                            definition.name
                        )));
                    }

                    let matches_baseline_slot = unavailable.contains(&definition.name)
                        && baseline_defs
                            .get(&definition.name)
                            .is_some_and(|saved| tool_definition_bytes_eq(saved, &definition));

                    if has_started {
                        registered_names.push(definition.name.clone());
                        if matches_baseline_slot && mode != McpToolRegistrationMode::Deferred {
                            active_resident.insert(definition.name.clone());
                            bound_placeholder_names.push(definition.name);
                            all_resident.push(tool);
                        } else {
                            all_deferred.push(tool);
                        }
                        continue;
                    }

                    match mode {
                        McpToolRegistrationMode::Resident => {
                            registered_names.push(definition.name.clone());
                            active_resident.insert(definition.name);
                            all_resident.push(tool);
                        }
                        McpToolRegistrationMode::Deferred => {
                            registered_names.push(definition.name.clone());
                            all_deferred.push(tool);
                        }
                        McpToolRegistrationMode::Auto => {
                            registered_names.push(definition.name.clone());
                            if matches_baseline_slot || budget.admit(&definition) {
                                active_resident.insert(definition.name);
                                all_resident.push(tool);
                            } else {
                                all_deferred.push(tool);
                            }
                        }
                    }
                }
                per_batch_names.push(registered_names);
            }

            if !all_resident.is_empty() {
                self.attach_resident_tools(all_resident, has_started)?;
                for name in bound_placeholder_names {
                    unavailable.remove(&name);
                }
            }
            if !all_deferred.is_empty() {
                self.deferred_registry.upsert(all_deferred);
                self.sync_deferred_tools_context();
            }
            Ok(per_batch_names)
        })
    }

    fn attach_resident_tools(
        &self,
        tools: Vec<Arc<dyn AgentTool>>,
        preserve_baseline: bool,
    ) -> Result<(), KitError> {
        let mut resident = self
            .resident_tools
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut next_resident = resident.clone();
        let mut exec = self.codemode_exec_tool.clone();
        for tool in tools {
            let name = tool.definition().name;
            if name == CODEMODE_EXEC_TOOL_NAME {
                exec = Some(tool);
            } else if let Some(existing) = next_resident
                .iter_mut()
                .find(|existing| existing.definition().name == name)
            {
                *existing = tool;
            } else {
                next_resident.push(tool);
            }
        }
        let mut full_tools = next_resident.clone();
        full_tools.extend(exec);

        let prompt = self.agent.system_prompt();
        {
            let mut session = self.session.lock().unwrap_or_else(|e| e.into_inner());
            let baseline_tools = session.reconstruct_metadata().tools;
            // Align tool order to persisted SystemBaseline when reopening so prompt-cache prefix stays byte-identical.
            if !baseline_tools.is_empty() {
                let order: HashMap<&str, usize> = baseline_tools
                    .iter()
                    .enumerate()
                    .map(|(idx, def)| (def.name.as_str(), idx))
                    .collect();
                full_tools.sort_by_key(|t| {
                    order
                        .get(t.definition().name.as_str())
                        .copied()
                        .unwrap_or(usize::MAX)
                });
            }
            let definitions: Vec<_> = full_tools.iter().map(|tool| tool.definition()).collect();
            let baseline_bytes_match = baseline_tools.len() == definitions.len()
                && baseline_tools
                    .iter()
                    .zip(definitions.iter())
                    .all(|(lhs, rhs)| tool_definition_bytes_eq(lhs, rhs));
            if !preserve_baseline && !baseline_bytes_match {
                session.append_system_baseline(&prompt, definitions.clone())?;
            }
            drop(session);
            self.agent.set_tools(full_tools)?;
            self.sync_agent_leading_system_message(&prompt, &definitions)?;
        }
        *resident = next_resident;
        Ok(())
    }

    /// Branch the session to `entry_id` without deleting sibling entries and atomically re-sync
    /// `Agent` transcript, system prompt, thinking/fast settings, and (via `resolve_model`) the
    /// target branch's active model/endpoint in a single idle transaction.
    pub fn fork_with_model_resolver(
        &self,
        entry_id: &str,
        resolve_model: impl FnOnce(Option<&SessionModelMetadata>) -> Option<Model>,
    ) -> Result<(), KitError> {
        self.with_idle_mutation(|| {
            let (reconstructed, disk_backed) = {
                let mut session = self.session.lock().unwrap_or_else(|e| e.into_inner());
                session.fork(entry_id)?;
                let disk_backed = session.is_disk_backed();
                let reconstructed = if disk_backed {
                    session.reconstruct_metadata()
                } else {
                    session.reconstruct_context()
                };
                self.instructions
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .sync_branch(&mut session, &reconstructed);
                let mut known = self.known_skills.lock().unwrap_or_else(|e| e.into_inner());
                known.restore_fork(
                    &mut session,
                    reconstructed
                        .all_branch_context_blocks
                        .get(SKILLS_CONTEXT_NAME)
                        .map(String::as_str),
                );
                session.evict_disk_backed_messages();
                (reconstructed, disk_backed)
            };
            self.deferred_registry.clear_seen_schemas();
            self.agent.set_system_prompt(&reconstructed.system_prompt)?;
            if disk_backed {
                self.agent.replace_messages(Vec::new())?;
                self.agent_dehydrated.store(true, Ordering::Release);
            } else {
                self.agent.replace_messages(reconstructed.messages)?;
                self.agent_dehydrated.store(false, Ordering::Release);
            }
            let (target_thinking, target_fast) = reconstructed
                .thinking
                .unwrap_or((self.initial_thinking_level, self.initial_fast));
            self.agent.set_thinking_level(target_thinking)?;
            self.agent.set_fast(target_fast)?;
            let target_model = resolve_model(reconstructed.model_metadata.as_ref())
                .unwrap_or_else(|| self.initial_model.clone());
            self.agent.set_model(target_model)?;
            self.auto_compact_guard.reset();
            if disk_backed {
                crate::reclaim_allocator_memory();
            }
            Ok(())
        })
    }

    /// Branch the session to `entry_id` without deleting sibling entries and re-sync `Agent`,
    /// restoring the target branch's recorded model/endpoint (from branch `ModelChange` or root
    /// `SessionHeader.initial_model`) along with its thinking/fast settings.
    pub fn fork(&self, entry_id: &str) -> Result<(), KitError> {
        self.fork_with_model_resolver(entry_id, |meta| {
            meta.map(|meta| {
                resolve_session_model(meta, &self.initial_model, self.model_resolver.as_ref())
            })
        })
    }

    /// Run manual compaction immediately while idle, publishing a shared cancellable driver so
    /// concurrent `abort().await` never deadlocks even if this future is parked on `Pending`.
    pub async fn compact(&self) -> Result<Option<CompactionResult>, KitError> {
        self.start_compact_with_instructions(None, |_| {})?.await
    }

    /// Run manual compaction with optional custom instructions and session lifecycle callbacks.
    pub async fn compact_with_instructions(
        &self,
        custom_instructions: Option<String>,
        on_event: impl Fn(SessionEvent) + Send + Sync + 'static,
    ) -> Result<Option<CompactionResult>, KitError> {
        self.start_compact_with_instructions(custom_instructions, on_event)?
            .await
    }

    /// Synchronously claim `Activity::Compacting` and publish a cancellable driver so callers
    /// spawning compaction (or holding an unpolled future while `abort().await` runs) never race
    /// or deadlock.
    pub fn start_compact_with_instructions(
        &self,
        custom_instructions: Option<String>,
        on_event: impl Fn(SessionEvent) + Send + Sync + 'static,
    ) -> Result<BoxFuture<'static, Result<Option<CompactionResult>, KitError>>, KitError> {
        let (tx, rx) = oneshot::channel();
        let runtime = self.runtime();
        let driver = self
            .inbox
            .begin_stream(Activity::Compacting, false, None, move |activity| {
                SharedKitDriver::new(Box::pin(async move {
                    let result = if activity.aborted() {
                        Err(KitError::Aborted)
                    } else {
                        let cancel = activity.cancel_token();
                        runtime
                            .run_compaction_internal(CompactionRunRequest {
                                trigger: CompactionTrigger::Manual,
                                auto_only: false,
                                extra_tokens: 0,
                                flush_restored_context: false,
                                custom_instructions,
                                stream_tx: None,
                                on_event: Some(&on_event),
                                error_on_cancel: true,
                                cancel,
                            })
                            .await
                    };
                    runtime.dehydrate_idle_memory();
                    drop(activity);
                    let _ = tx.send(result);
                }))
            })?
            .ok_or(KitError::Busy)?;
        Ok(Box::pin(async move {
            driver.drive().await;
            rx.await.unwrap_or(Err(KitError::Aborted))
        }))
    }

    // ---- Steering, Follow-Up, Abort ----

    pub fn steer(&self, id: impl Into<String>, text: impl Into<String>) {
        self.agent.steer(id, text);
    }

    pub async fn steer_parts(
        &self,
        id: impl Into<String>,
        parts: Vec<ContentPart>,
        is_meta: bool,
    ) -> bool {
        if is_meta {
            self.agent.steer_meta_parts(id, parts);
        } else {
            self.agent.steer_with_parts(id, parts);
        }
        true
    }

    /// Enqueue a steering message only if a prompt turn is currently active and not yet aborted
    /// or settling. Returns `true` if accepted, or `false` if idle, compacting, or settling.
    pub fn try_steer(&self, id: impl Into<String>, text: impl Into<String>, is_meta: bool) -> bool {
        self.inbox
            .try_while_prompt_accepting_steer(|| {
                if is_meta {
                    self.agent.steer_meta(id, text);
                } else {
                    self.agent.steer(id, text);
                }
            })
            .is_some()
    }

    /// Enqueue a multimodal steering message only if a prompt turn is currently active and not yet
    /// aborted or settling. Returns `false` if `parts` is empty or the session is not accepting
    /// steering.
    pub fn try_steer_parts(
        &self,
        id: impl Into<String>,
        parts: Vec<ContentPart>,
        is_meta: bool,
    ) -> bool {
        if parts.is_empty() {
            return false;
        }
        self.inbox
            .try_while_prompt_accepting_steer(|| {
                if is_meta {
                    self.agent.steer_meta_parts(id, parts);
                } else {
                    self.agent.steer_with_parts(id, parts);
                }
            })
            .is_some()
    }

    pub fn steer_meta(&self, id: impl Into<String>, text: impl Into<String>) {
        self.agent.steer_meta(id, text);
    }

    pub fn steer_meta_parts(&self, id: impl Into<String>, content: Vec<ContentPart>) {
        self.agent.steer_meta_parts(id, content);
    }

    pub fn drain_steering(&self) -> Vec<(String, Vec<ContentPart>)> {
        self.agent.drain_steering()
    }

    pub fn follow_up(&self, id: impl Into<String>, text: impl Into<String>) {
        self.agent.follow_up(id, text);
    }

    pub fn follow_up_parts(&self, id: impl Into<String>, parts: Vec<ContentPart>, is_meta: bool) {
        if is_meta {
            self.agent.follow_up_meta_parts(id, parts);
        } else {
            self.agent.follow_up_with_parts(id, parts);
        }
    }

    pub fn follow_up_meta(&self, id: impl Into<String>, text: impl Into<String>) {
        self.agent.follow_up_meta(id, text);
    }

    pub fn follow_up_meta_parts(&self, id: impl Into<String>, content: Vec<ContentPart>) {
        self.agent.follow_up_meta_parts(id, content);
    }

    pub fn clear_steering_queue(&self) -> Vec<QueuedInputSummary> {
        self.agent.clear_steering_queue()
    }

    pub fn clear_follow_up_queue(&self) -> Vec<QueuedInputSummary> {
        self.agent.clear_follow_up_queue()
    }

    pub fn clear_all_queues(&self) -> Vec<QueuedInputSummary> {
        self.agent.clear_all_queues()
    }

    pub fn abort_now(&self) {
        self.inbox.abort_prompt();
        self.agent.abort_now();
    }

    /// Cancel any active run and await complete teardown so immediate subsequent calls never
    /// spuriously fail with `Busy`.
    pub async fn abort(&self) {
        let (rx, driver) = self.inbox.begin_abort();
        self.agent.abort_now();
        if let Some(driver) = driver {
            driver.drive().await;
        }
        self.agent.abort().await;
        if let Some(rx) = rx {
            let _ = rx.await;
        }
    }

    pub async fn wait_for_idle(&self) {
        let (rx, driver) = self.inbox.begin_wait_for_idle();
        if let Some(driver) = driver {
            driver.drive().await;
        }
        self.agent.wait_for_idle().await;
        if let Some(rx) = rx {
            let _ = rx.await;
        }
    }

    // ---- Prompt Execution ----

    /// Run a text prompt to completion, persisting entries and triggering auto-compaction if needed.
    pub async fn prompt(&self, text: impl Into<String>) -> Result<Vec<AgentMessage>, KitError> {
        let user_msg = AgentMessage::Llm(Message::User(UserMessage::text(text, now_ms())));
        self.prompt_agent_message(user_msg).await
    }

    /// Run a multimodal prompt to completion.
    pub async fn prompt_parts(
        &self,
        content: Vec<ContentPart>,
    ) -> Result<Vec<AgentMessage>, KitError> {
        let user = Message::User(UserMessage::parts(content, now_ms()));
        self.prompt_agent_message(user.into()).await
    }

    pub async fn prompt_meta(
        &self,
        text: impl Into<String>,
    ) -> Result<Vec<AgentMessage>, KitError> {
        let user = Message::User(UserMessage::meta_text(text, now_ms()));
        self.prompt_agent_message(user.into()).await
    }

    pub async fn prompt_meta_parts(
        &self,
        content: Vec<ContentPart>,
    ) -> Result<Vec<AgentMessage>, KitError> {
        let user = Message::User(UserMessage::meta_parts(content, now_ms()));
        self.prompt_agent_message(user.into()).await
    }

    async fn prompt_agent_message(
        &self,
        user_msg: AgentMessage,
    ) -> Result<Vec<AgentMessage>, KitError> {
        if self.agent.is_running() {
            return Err(KitError::Busy);
        }
        let (tx, rx) = oneshot::channel();
        let runtime = self.runtime();
        let cancel_agent = Arc::clone(&self.agent);
        let on_cancel: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            let _ = cancel_agent.drain_steering();
        });
        let driver = self
            .inbox
            .begin_stream(
                Activity::Prompt(KitTurnOrigin::Foreground),
                self.pause_background_on_error,
                Some(on_cancel),
                move |activity| {
                    SharedKitDriver::new(Box::pin(async move {
                        let result = runtime
                            .drive_prompt(Some(vec![user_msg]), activity, None)
                            .await;
                        let _ = tx.send(result);
                    }))
                },
            )?
            .ok_or(KitError::Busy)?;
        driver.drive().await;
        rx.await.unwrap_or_else(|_| Ok(Vec::new()))
    }

    pub fn background_sender(&self) -> BackgroundEventSender {
        self.inbox.sender()
    }

    pub fn drain_background_prompt(&self) -> Option<String> {
        self.inbox.drain_prompt()
    }

    pub fn subscribe_background_wakeups(&self) -> mpsc::UnboundedReceiver<()> {
        self.inbox.subscribe()
    }

    pub fn resume_background(&self) {
        self.inbox.resume();
    }

    pub fn is_background_paused(&self) -> bool {
        self.inbox.is_paused()
    }

    /// Reserve one background turn. The returned stream takes the batch when first polled.
    /// Hosts can give user input priority by starting it before acting on a background wakeup.
    pub fn run_background_turn(&self) -> Result<Option<KitEventStream<'_>>, KitError> {
        if self.agent.is_running() {
            return Err(KitError::Busy);
        }
        let origin = KitTurnOrigin::Background;
        self.begin_prompt_stream(None, origin)
    }

    /// Detached (`'static`) variant of [`Self::run_background_turn`] for spawned driver tasks.
    pub fn run_background_turn_owned(&self) -> Result<Option<KitEventStream<'static>>, KitError> {
        if self.agent.is_running() {
            return Err(KitError::Busy);
        }
        let origin = KitTurnOrigin::Background;
        self.begin_prompt_stream(None, origin)
    }

    /// Start a foreground turn from the next queued steering (priority) or follow-up batch while
    /// idle. Returns `Ok(None)` when no inputs are queued, or `Err(KitError::Busy)` when running.
    pub fn run_queued_turn_stream(&self) -> Result<Option<KitEventStream<'_>>, KitError> {
        self.begin_queued_turn_stream()
    }

    /// Detached (`'static`) variant of [`Self::run_queued_turn_stream`] for spawned driver tasks.
    pub fn run_queued_turn_stream_owned(
        &self,
    ) -> Result<Option<KitEventStream<'static>>, KitError> {
        self.begin_queued_turn_stream()
    }

    /// Run a text prompt as a stream of agent and session events.
    pub fn prompt_stream(&self, text: impl Into<String>) -> Result<KitEventStream<'_>, KitError> {
        self.prompt_user_stream(UserMessage::text(text, now_ms()))
    }

    pub fn prompt_parts_stream(
        &self,
        content: Vec<ContentPart>,
    ) -> Result<KitEventStream<'_>, KitError> {
        self.prompt_user_stream(UserMessage::parts(content, now_ms()))
    }

    pub fn prompt_meta_stream(
        &self,
        text: impl Into<String>,
    ) -> Result<KitEventStream<'_>, KitError> {
        self.prompt_user_stream(UserMessage::meta_text(text, now_ms()))
    }

    pub fn prompt_meta_parts_stream(
        &self,
        content: Vec<ContentPart>,
    ) -> Result<KitEventStream<'_>, KitError> {
        self.prompt_user_stream(UserMessage::meta_parts(content, now_ms()))
    }

    /// Start a prompt stream detached from the `&self` borrow (for spawned driver tasks).
    pub fn prompt_parts_stream_owned(
        &self,
        content: Vec<ContentPart>,
        is_meta: bool,
    ) -> Result<KitEventStream<'static>, KitError> {
        let user = UserMessage::parts(content, now_ms()).with_meta(is_meta);
        let origin = KitTurnOrigin::Foreground;
        self.begin_prompt_stream(Some(vec![Message::User(user).into()]), origin)?
            .ok_or(KitError::Busy)
    }

    fn prompt_user_stream(&self, user: UserMessage) -> Result<KitEventStream<'_>, KitError> {
        let origin = KitTurnOrigin::Foreground;
        self.begin_prompt_stream(Some(vec![Message::User(user).into()]), origin)?
            .ok_or(KitError::Busy)
    }

    fn runtime(&self) -> KitRuntime {
        KitRuntime {
            provider: Arc::clone(&self.provider),
            agent: Arc::clone(&self.agent),
            session: Arc::clone(&self.session),
            deferred_registry: Arc::clone(&self.deferred_registry),
            skills: Arc::clone(&self.skills),
            skill_discovery: self.skill_discovery.clone(),
            auto_reload_skills: self.auto_reload_skills,
            known_skills: Arc::clone(&self.known_skills),
            compacting: Arc::clone(&self.compacting),
            agent_dehydrated: Arc::clone(&self.agent_dehydrated),
            auto_compact_guard: Arc::clone(&self.auto_compact_guard),
            api_key: Arc::clone(&self.api_key),
            get_api_key: self.get_api_key.clone(),
            cache_retention: self.cache_retention,
            headers: self.headers.clone(),
            metadata: self.metadata.clone(),
            lifecycle_hooks: self.lifecycle_hooks.clone(),
            post_compact_restorers: self.post_compact_restorers.clone(),
        }
    }

    fn begin_prompt_stream<'a>(
        &self,
        initial_batch: Option<Vec<AgentMessage>>,
        origin: KitTurnOrigin,
    ) -> Result<Option<KitEventStream<'a>>, KitError> {
        if self.agent.is_running() {
            return Err(KitError::Busy);
        }
        let (tx, rx) = mpsc::unbounded();
        let runtime = self.runtime();
        let cancel_agent = Arc::clone(&self.agent);
        let on_cancel: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            let _ = cancel_agent.drain_steering();
        });
        let driver = self.inbox.begin_stream(
            Activity::Prompt(origin),
            self.pause_background_on_error,
            Some(on_cancel),
            move |activity| {
                SharedKitDriver::new(Box::pin(async move {
                    if let Err(err) = runtime
                        .drive_prompt(initial_batch, activity, Some(&tx))
                        .await
                    {
                        let _ = tx.unbounded_send(KitEvent::Error(err.to_string()));
                    }
                }))
            },
        )?;
        Ok(driver.map(|driver| KitEventStream {
            rx,
            driver,
            origin,
            _session: PhantomData,
        }))
    }

    fn begin_queued_turn_stream<'a>(&self) -> Result<Option<KitEventStream<'a>>, KitError> {
        if self.agent.is_running() {
            return Err(KitError::Busy);
        }
        let (tx, rx) = mpsc::unbounded();
        let runtime = self.runtime();
        let cancel_agent = Arc::clone(&self.agent);
        let on_cancel: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            let _ = cancel_agent.drain_steering();
        });
        let origin = KitTurnOrigin::Foreground;
        let driver = self.inbox.begin_stream_with(
            Activity::Prompt(origin),
            self.pause_background_on_error,
            Some(on_cancel),
            || {
                let batch = drain_next_queued_batch(&self.agent);
                (!batch.is_empty()).then_some(batch)
            },
            move |batch, activity| {
                SharedKitDriver::new(Box::pin(async move {
                    if let Err(err) = runtime.drive_prompt(Some(batch), activity, Some(&tx)).await {
                        let _ = tx.unbounded_send(KitEvent::Error(err.to_string()));
                    }
                }))
            },
        )?;
        Ok(driver.map(|driver| KitEventStream {
            rx,
            driver,
            origin,
            _session: PhantomData,
        }))
    }
}

impl KitRuntime {
    fn session_id(&self) -> String {
        self.session
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .session_id()
            .to_string()
    }

    fn reload_skills(&self) {
        let mut skills = self.skills.lock().unwrap_or_else(|e| e.into_inner());
        let discovered = SkillCatalog::discover_with_config(&self.skill_discovery);
        *skills = discovered;
    }

    async fn drive_prompt(
        &self,
        initial_batch: Option<Vec<AgentMessage>>,
        mut activity: ActivityGuard,
        tx: Option<&mpsc::UnboundedSender<KitEvent>>,
    ) -> Result<Vec<AgentMessage>, KitError> {
        let res = self
            .drive_prompt_inner(initial_batch, &mut activity, tx)
            .await;
        let aborted = activity.aborted();
        let succeeded = res.as_ref().is_ok_and(|(_, failed)| !*failed) && !aborted;
        if !succeeded {
            // Unified teardown: drain any steering queued before/during context preparation,
            // turn execution, persistence error, auto-compaction failure, or abort BEFORE
            // dropping `activity` and releasing idle so stale steering never leaks into the
            // next independent prompt.
            let _ = self.agent.drain_steering();
        }
        self.dehydrate_idle_memory();
        activity.complete(succeeded);
        res.map(|(messages, _)| messages)
    }

    fn ensure_agent_hydrated(&self) -> Result<(), KitError> {
        if !self.agent_dehydrated.load(Ordering::Acquire) {
            return Ok(());
        }
        let messages = self
            .session
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .reconstruct_context()
            .messages;
        self.agent.replace_messages(messages)?;
        self.agent_dehydrated.store(false, Ordering::Release);
        Ok(())
    }

    fn dehydrate_idle_memory(&self) {
        let disk_backed = {
            let mut session = self.session.lock().unwrap_or_else(|e| e.into_inner());
            session.evict_disk_backed_messages();
            session.is_disk_backed()
        };
        if disk_backed && self.agent.replace_messages(Vec::new()).is_ok() {
            self.agent_dehydrated.store(true, Ordering::Release);
        }
        crate::reclaim_allocator_memory();
    }

    async fn drive_prompt_inner(
        &self,
        initial_batch: Option<Vec<AgentMessage>>,
        activity: &mut ActivityGuard,
        tx: Option<&mpsc::UnboundedSender<KitEvent>>,
    ) -> Result<(Vec<AgentMessage>, bool), KitError> {
        if activity.aborted() {
            return Ok((Vec::new(), true));
        }

        let cancel = activity.cancel_token();
        let origin = if initial_batch.is_some() {
            KitTurnOrigin::Foreground
        } else {
            KitTurnOrigin::Background
        };
        let background = activity.start(origin);
        let initial_batch = initial_batch.unwrap_or_else(|| {
            vec![
                Message::User(UserMessage::meta_text(
                    background.expect("background turn has a reserved batch"),
                    now_ms(),
                ))
                .into(),
            ]
        });

        let Some((prompt_messages, flushed_count)) = self
            .prepare_turn_with_compaction(initial_batch, origin, activity, tx)
            .await?
        else {
            return Ok((Vec::new(), true));
        };

        let mut failed = false;
        let mut new_messages = Vec::new();
        let mut last_user_message_kept = true;
        let mut persistence_error: Option<String> = None;
        let mut is_first_segment = true;
        let mut reactive_retry_used_for_step = false;
        let initial_bg_end_idx = (origin == KitTurnOrigin::Background).then_some(flushed_count);
        let mut next_stream = Some((
            self.agent.prompt_messages_stream(prompt_messages)?,
            flushed_count,
            initial_bg_end_idx,
        ));

        while let Some((mut agent_stream, skip_ends, bg_delivery_end_idx)) = next_stream.take() {
            if activity.aborted() {
                self.agent.abort_now();
            }
            let mut seen_ends = 0usize;
            let mut segment_failed = false;
            let mut segment_new_messages = Vec::new();
            let mut pending_overflow: Option<(AgentMessage, Vec<AgentEvent>)> = None;

            while let Some(mut event) = agent_stream.next().await {
                if !is_first_segment && matches!(event, AgentEvent::AgentStart) {
                    continue;
                }
                if let AgentEvent::AgentEnd {
                    messages,
                    user_message_kept,
                } = event
                {
                    if pending_overflow.is_none() {
                        segment_new_messages = messages;
                        last_user_message_kept = user_message_kept;
                    }
                    continue;
                }
                if let Some((_, held)) = pending_overflow.as_mut() {
                    held.push(event);
                    continue;
                }

                match &mut event {
                    AgentEvent::MessageEnd { message } => {
                        let is_recoverable_overflow = matches!(
                            message,
                            AgentMessage::Llm(Message::Assistant(a))
                                if a.stop_reason == StopReason::Error
                                    && a.error_message
                                        .as_deref()
                                        .is_some_and(is_context_overflow_error)
                        ) && !reactive_retry_used_for_step
                            && !activity.aborted()
                            && persistence_error.is_none()
                            && self.can_attempt_reactive_compaction();

                        if is_recoverable_overflow {
                            let held_msg = message.clone();
                            pending_overflow = Some((held_msg, vec![event]));
                            seen_ends += 1;
                            continue;
                        }

                        if seen_ends >= skip_ends && persistence_error.is_none() {
                            let persist_res = self
                                .session
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .append_message(message.clone());
                            match persist_res {
                                Ok(_) => {
                                    if bg_delivery_end_idx == Some(seen_ends)
                                        && matches!(message, AgentMessage::Llm(Message::User(_)))
                                    {
                                        activity.delivered();
                                    }
                                }
                                Err(err) => {
                                    persistence_error =
                                        Some(format!("failed to persist session message: {err}"));
                                    segment_failed = true;
                                    self.agent.abort_now();
                                }
                            }
                        }
                        if let Some(err_msg) = persistence_error.clone()
                            && let AgentMessage::Llm(Message::Assistant(a)) = message
                        {
                            a.stop_reason = StopReason::Error;
                            a.error_message = Some(err_msg);
                        } else if let AgentMessage::Llm(Message::Assistant(a)) = message
                            && !matches!(a.stop_reason, StopReason::Error | StopReason::Aborted)
                        {
                            // A step completed successfully; re-arm reactive recovery for later steps.
                            reactive_retry_used_for_step = false;
                        }
                        seen_ends += 1;
                    }
                    AgentEvent::TurnEnd { message, .. } => {
                        if let Some(err_msg) = persistence_error.clone() {
                            message.stop_reason = StopReason::Error;
                            message.error_message = Some(err_msg);
                        }
                        segment_failed |=
                            matches!(message.stop_reason, StopReason::Aborted | StopReason::Error);
                    }
                    _ => {}
                }
                if let Some(tx) = tx {
                    let _ = tx.unbounded_send(KitEvent::Agent(event));
                }
            }
            drop(agent_stream);
            if let Some(err_msg) = persistence_error {
                // Re-align the in-memory Agent transcript with the last committed disk branch so
                // failed-to-persist messages never diverge from durable session history.
                let committed_messages = self
                    .session
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .reconstruct_context()
                    .messages;
                let _ = self.agent.replace_messages(committed_messages);
                return Err(KitError::Tool(err_msg));
            }

            // 1. Reactive overflow recovery: if the provider rejected the request for exceeding
            //    its context limit, compact the committed branch and retry this step once.
            if let Some((overflow_msg, held_events)) = pending_overflow {
                reactive_retry_used_for_step = true;
                let committed_messages = self
                    .session
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .reconstruct_context()
                    .messages;
                let _ = self.agent.replace_messages(committed_messages);

                let recovered = match self
                    .run_compaction_internal(CompactionRunRequest {
                        trigger: CompactionTrigger::Auto,
                        auto_only: false,
                        extra_tokens: 0,
                        flush_restored_context: true,
                        custom_instructions: None,
                        stream_tx: tx,
                        on_event: None,
                        error_on_cancel: false,
                        cancel: cancel.clone(),
                    })
                    .await
                {
                    Ok(Some(_)) if !activity.aborted() => match self.agent.continue_stream() {
                        Ok(s) => {
                            next_stream = Some((s, 0, None));
                            is_first_segment = false;
                            true
                        }
                        Err(_) => false,
                    },
                    Ok(_) => false,
                    Err(_) => {
                        self.auto_compact_guard.record_failure();
                        false
                    }
                };

                if recovered {
                    continue;
                }

                // Recovery did not succeed: persist and surface the original overflow error.
                let _ = self
                    .session
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .append_message(overflow_msg.clone());
                let committed_messages = self
                    .session
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .reconstruct_context()
                    .messages;
                let _ = self.agent.replace_messages(committed_messages);
                new_messages.push(overflow_msg);
                if let Some(tx) = tx {
                    for ev in held_events {
                        let _ = tx.unbounded_send(KitEvent::Agent(ev));
                    }
                }
                failed = true;
                break;
            }

            new_messages.extend(segment_new_messages);
            failed |= segment_failed;

            if failed || activity.aborted() {
                break;
            }

            // 2. Dispatch clean pause reasons: Mid-Turn compaction/background, Steering, or FollowUp.
            match self.agent.last_pause_reason() {
                Some(PauseReason::Middleware) => {
                    let needs_compaction = {
                        let model = self.agent.model();
                        self.session
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .needs_compaction(&model)
                    };
                    let has_bg = activity.has_deliverable_pending();
                    if !self.auto_compact_guard.circuit_open() && (needs_compaction || !has_bg) {
                        match self
                            .run_compaction_internal(CompactionRunRequest {
                                trigger: CompactionTrigger::Auto,
                                auto_only: true,
                                extra_tokens: 0,
                                flush_restored_context: true,
                                custom_instructions: None,
                                stream_tx: tx,
                                on_event: None,
                                error_on_cancel: false,
                                cancel: cancel.clone(),
                            })
                            .await
                        {
                            Ok(Some(_)) => {
                                let model = self.agent.model();
                                let still_above = self
                                    .session
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner())
                                    .needs_compaction(&model);
                                if still_above {
                                    self.auto_compact_guard.skip_next_pause();
                                }
                            }
                            Ok(None) => {
                                self.auto_compact_guard.skip_next_pause();
                            }
                            Err(_) if activity.aborted() || cancel.is_cancelled() => {}
                            Err(_) => {
                                self.auto_compact_guard.record_failure();
                            }
                        }
                    }
                    if activity.aborted() {
                        failed = true;
                        break;
                    }
                    // If steering arrived while mid-turn compaction ran, admit it through the
                    // unified turn pipeline (and absorb any pending background events alongside).
                    let mut steering: Vec<AgentMessage> = self
                        .agent
                        .drain_next_steering()
                        .into_iter()
                        .map(QueuedInput::into_steered_agent_message)
                        .collect();
                    if !steering.is_empty() {
                        let bg_offset = append_mid_turn_background(&mut steering, activity);
                        if let Some((prompt_messages, flushed_count)) = self
                            .prepare_turn_with_compaction(
                                steering,
                                KitTurnOrigin::Foreground,
                                activity,
                                tx,
                            )
                            .await?
                        {
                            next_stream = Some((
                                self.agent.prompt_messages_stream(prompt_messages)?,
                                flushed_count,
                                bg_offset.map(|offset| flushed_count + offset),
                            ));
                            is_first_segment = false;
                            continue;
                        }
                        failed = true;
                        break;
                    }
                    // Absorb pending background notifications mid-turn before the next model step
                    // so events arriving during tool execution do not wait for a separate turn.
                    if let Some(bg_prompt) = activity.take_mid_turn_background() {
                        let bg_msg =
                            Message::User(UserMessage::meta_text(bg_prompt, now_ms())).into();
                        if let Some((prompt_messages, flushed_count)) = self
                            .prepare_turn_with_compaction(
                                vec![bg_msg],
                                KitTurnOrigin::Background,
                                activity,
                                tx,
                            )
                            .await?
                        {
                            next_stream = Some((
                                self.agent.prompt_messages_stream(prompt_messages)?,
                                flushed_count,
                                Some(flushed_count),
                            ));
                            is_first_segment = false;
                            continue;
                        }
                        failed = true;
                        break;
                    }
                    if let Ok(s) = self.agent.continue_stream() {
                        next_stream = Some((s, 0, None));
                        is_first_segment = false;
                        continue;
                    }
                }
                Some(PauseReason::Steering) => {
                    let mut batch = drain_next_queued_batch(&self.agent);
                    if !batch.is_empty() {
                        let bg_offset = append_mid_turn_background(&mut batch, activity);
                        if let Some((prompt_messages, flushed_count)) = self
                            .prepare_turn_with_compaction(
                                batch,
                                KitTurnOrigin::Foreground,
                                activity,
                                tx,
                            )
                            .await?
                        {
                            next_stream = Some((
                                self.agent.prompt_messages_stream(prompt_messages)?,
                                flushed_count,
                                bg_offset.map(|offset| flushed_count + offset),
                            ));
                            is_first_segment = false;
                            continue;
                        }
                        failed = true;
                        break;
                    }
                    // Steering was cancelled/removed before draining: if we paused mid-turn after
                    // tool results, resume the model loop so pending tool results are answered.
                    if !matches!(
                        self.agent.last_message(),
                        Some(AgentMessage::Llm(Message::Assistant(_))) | None
                    ) && let Ok(s) = self.agent.continue_stream()
                    {
                        next_stream = Some((s, 0, None));
                        is_first_segment = false;
                        continue;
                    }
                }
                Some(PauseReason::FollowUp) => {
                    let mut batch = drain_next_queued_batch(&self.agent);
                    if !batch.is_empty() {
                        let bg_offset = append_mid_turn_background(&mut batch, activity);
                        if let Some((prompt_messages, flushed_count)) = self
                            .prepare_turn_with_compaction(
                                batch,
                                KitTurnOrigin::Foreground,
                                activity,
                                tx,
                            )
                            .await?
                        {
                            next_stream = Some((
                                self.agent.prompt_messages_stream(prompt_messages)?,
                                flushed_count,
                                bg_offset.map(|offset| flushed_count + offset),
                            ));
                            is_first_segment = false;
                            continue;
                        }
                        failed = true;
                        break;
                    }
                }
                None => {}
            }

            // 3. Fallback for steering/follow-up queued in the exit window: atomically transition
            //    to settling when queues are empty so `try_steer*` never races with loop exit.
            if !activity.try_enter_settling(|| self.agent.has_queued_messages()) {
                let mut batch = drain_next_queued_batch(&self.agent);
                if !batch.is_empty() {
                    let bg_offset = append_mid_turn_background(&mut batch, activity);
                    if let Some((prompt_messages, flushed_count)) = self
                        .prepare_turn_with_compaction(
                            batch,
                            KitTurnOrigin::Foreground,
                            activity,
                            tx,
                        )
                        .await?
                    {
                        next_stream = Some((
                            self.agent.prompt_messages_stream(prompt_messages)?,
                            flushed_count,
                            bg_offset.map(|offset| flushed_count + offset),
                        ));
                        is_first_segment = false;
                        continue;
                    }
                    failed = true;
                    break;
                }
            }
        }

        // Evict freshly persisted disk-backed message payloads once the turn settles so
        // `SessionManager` does not retain a duplicate copy alongside `Agent`.
        self.session
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .evict_disk_backed_messages();

        if let Some(tx) = tx {
            let _ = tx.unbounded_send(KitEvent::Agent(AgentEvent::AgentEnd {
                messages: new_messages,
                user_message_kept: last_user_message_kept,
            }));
            // Stream consumers discard `drive_prompt`'s return value; moving `new_messages`
            // avoids cloning multi-MB multimodal payloads and ensures `drive_prompt` holds no
            // duplicate messages alive while `dehydrate_idle_memory()` reclaims pages.
            Ok((Vec::new(), failed))
        } else {
            Ok((new_messages, failed))
        }
    }

    fn can_attempt_reactive_compaction(&self) -> bool {
        let session = self.session.lock().unwrap_or_else(|e| e.into_inner());
        if !session.compaction_config().enabled {
            return false;
        }
        session.active_window_message_count() > 1
    }

    /// Unified turn-admission pipeline shared by initial foreground/background prompts, queued
    /// steering batches, follow-up batches, and idle queued turn resumption:
    /// 1. Reload skills (if `auto_reload_skills` is enabled) and expand explicit skill mentions
    ///    from all non-meta foreground user messages in `batch`.
    /// 2. Account for both incoming batch tokens and pending skill context/expansion tokens when
    ///    checking Pre-Turn auto-compaction.
    /// 3. Flush pending context + expanded `<skill>` blocks into the session log and prepend them
    ///    to `batch`.
    async fn prepare_turn_with_compaction(
        &self,
        batch: Vec<AgentMessage>,
        origin: KitTurnOrigin,
        activity: &ActivityGuard,
        tx: Option<&mpsc::UnboundedSender<KitEvent>>,
    ) -> Result<Option<(Vec<AgentMessage>, usize)>, KitError> {
        if self.auto_reload_skills {
            self.reload_skills();
        }
        let incoming_texts = extract_user_texts(&batch, origin);
        let cancel = activity.cancel_token();
        let mut prompt_hook_contexts: Vec<String> = Vec::new();
        if origin == KitTurnOrigin::Foreground
            && !incoming_texts.is_empty()
            && !self.lifecycle_hooks.is_empty()
        {
            let prompt_text = incoming_texts.join("\n\n");
            let session_id = self.session_id();
            for hook in &self.lifecycle_hooks {
                if let Some(res) = hook
                    .before_prompt(
                        BeforePromptCtx {
                            session_id: &session_id,
                            prompt: &prompt_text,
                        },
                        cancel.clone(),
                    )
                    .await
                {
                    if res.block {
                        return Err(KitError::PromptBlocked(
                            res.reason
                                .unwrap_or_else(|| "Prompt blocked by hook".to_owned()),
                        ));
                    }
                    if let Some(ctx) = res.additional_context
                        && !ctx.trim().is_empty()
                    {
                        prompt_hook_contexts.push(ctx);
                    }
                }
            }
            if activity.aborted() || cancel.is_cancelled() {
                return Ok(None);
            }
        }

        let text_refs: Vec<&str> = incoming_texts.iter().map(String::as_str).collect();
        let (skill_expansion, invoked_skill_names) = if text_refs.is_empty() {
            (None, Vec::new())
        } else {
            let skills = self.skills.lock().unwrap_or_else(|e| e.into_inner());
            SkillContextState::render_explicit_skills_with_names(&skills, &text_refs)
        };

        let batch_tokens = batch
            .iter()
            .map(estimate_agent_message_tokens)
            .fold(0u64, u64::saturating_add);
        let skill_context_tokens = {
            let skills = self.skills.lock().unwrap_or_else(|e| e.into_inner());
            let known = self.known_skills.lock().unwrap_or_else(|e| e.into_inner());
            known.estimate_pending_context_tokens(&skills, skill_expansion.as_deref())
        };
        let extra_tokens = batch_tokens.saturating_add(skill_context_tokens);

        if !activity.aborted() && !self.auto_compact_guard.circuit_open() {
            match self
                .run_compaction_internal(CompactionRunRequest {
                    trigger: CompactionTrigger::Auto,
                    auto_only: true,
                    extra_tokens,
                    flush_restored_context: false,
                    custom_instructions: None,
                    stream_tx: tx,
                    on_event: None,
                    error_on_cancel: false,
                    cancel: cancel.clone(),
                })
                .await
            {
                Ok(_) => {}
                Err(_) if activity.aborted() || cancel.is_cancelled() => {
                    return Ok(None);
                }
                Err(_) => {
                    // Proactive pre-turn compaction failed; trip the failure counter and let the
                    // turn attempt to proceed instead of failing preemptively.
                    self.auto_compact_guard.record_failure();
                }
            }
        }
        if activity.aborted() {
            return Ok(None);
        }

        self.ensure_agent_hydrated()?;

        if !invoked_skill_names.is_empty() {
            self.known_skills
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .record_invoked_skills(&invoked_skill_names);
        }

        let (mut prompt_messages, flushed_events) =
            self.flush_context_with_events(skill_expansion.as_deref())?;
        if let Some(tx) = tx {
            for event in flushed_events {
                let _ = tx.unbounded_send(KitEvent::Session(event));
            }
        }
        let flushed_count = prompt_messages.len();
        prompt_messages.extend(batch);
        if !prompt_hook_contexts.is_empty() {
            prompt_messages.push(
                Message::User(UserMessage::meta_text(
                    format!(
                        "<system-reminder>\n{}\n</system-reminder>",
                        prompt_hook_contexts.join("\n\n")
                    ),
                    now_ms(),
                ))
                .into(),
            );
        }
        Ok(Some((prompt_messages, flushed_count)))
    }

    /// Flush skill catalog/diff updates, optional pre-rendered skill expansion XML, and any queued
    /// session context blocks, propagating persistence errors and re-aligning `Agent` on failure.
    fn flush_context_with_events(
        &self,
        skill_expansion_xml: Option<&str>,
    ) -> Result<(Vec<AgentMessage>, Vec<SessionEvent>), KitError> {
        let mut session = self.session.lock().unwrap_or_else(|e| e.into_inner());
        let skills = self.skills.lock().unwrap_or_else(|e| e.into_inner());
        let mut known = self.known_skills.lock().unwrap_or_else(|e| e.into_inner());
        let flushed =
            match known.flush_for_prompt_with_expansion(&mut session, &skills, skill_expansion_xml)
            {
                Ok(flushed) => flushed,
                Err(err) => {
                    self.agent
                        .replace_messages(session.reconstruct_context().messages)?;
                    return Err(KitError::Tool(format!(
                        "failed to persist session message: {err}"
                    )));
                }
            };

        let mut messages = Vec::with_capacity(flushed.len());
        let mut events = Vec::new();
        for entry in flushed {
            match entry.payload {
                SessionEntryPayload::ContextBlock { name, text, .. } => {
                    messages.push(context_block_to_agent_message(
                        &name,
                        &text,
                        entry.timestamp,
                    ));
                    events.push(SessionEvent::ContextAppended { name, text });
                }
                SessionEntryPayload::Message { message } => messages.push(message),
                _ => {}
            }
        }
        Ok((messages, events))
    }

    async fn resolve_compaction_options(
        &self,
        model: &Model,
        cancel: CancelToken,
    ) -> SimpleStreamOptions {
        let fallback_api_key = self
            .api_key
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let api_key = match &self.get_api_key {
            Some(resolver) => {
                let key_fut = resolver(&model.provider);
                let cancel_fut = cancel.cancelled();
                futures_util::pin_mut!(key_fut, cancel_fut);
                match futures_util::future::select(key_fut, cancel_fut).await {
                    futures_util::future::Either::Left((resolved, _)) => {
                        resolved.or(fallback_api_key)
                    }
                    futures_util::future::Either::Right(((), _)) => None,
                }
            }
            None => fallback_api_key,
        };
        let level = self.agent.thinking_level();
        SimpleStreamOptions {
            api_key,
            reasoning: (level != ThinkingLevel::Off).then_some(level),
            fast: Some(self.agent.fast()),
            temperature: None,
            max_tokens: None,
            cache_retention: self.cache_retention,
            session_id: Some(self.session_id()),
            headers: self.headers.clone(),
            metadata: self.metadata.clone(),
            sampling_params: Map::new(),
            cancel,
        }
    }

    async fn run_compaction_internal(
        &self,
        req: CompactionRunRequest<'_>,
    ) -> Result<Option<CompactionResult>, KitError> {
        let CompactionRunRequest {
            trigger,
            auto_only,
            extra_tokens,
            flush_restored_context,
            mut custom_instructions,
            stream_tx,
            on_event,
            error_on_cancel,
            cancel,
        } = req;
        if cancel.is_cancelled() {
            return if error_on_cancel {
                Err(KitError::Aborted)
            } else {
                Ok(None)
            };
        }
        let model = self.agent.model();
        if auto_only {
            let needs = self
                .session
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .needs_compaction_with_extra(&model, extra_tokens);
            if !needs {
                return Ok(None);
            }
        }
        let options = self
            .resolve_compaction_options(&model, cancel.clone())
            .await;
        if cancel.is_cancelled() {
            return if error_on_cancel {
                Err(KitError::Aborted)
            } else {
                Ok(None)
            };
        }

        let mut prepared = {
            let session = self.session.lock().unwrap_or_else(|e| e.into_inner());
            if auto_only && !session.needs_compaction_with_extra(&model, extra_tokens) {
                return Ok(None);
            }
            let Some(prep) = session.prepare_compaction(&model, options) else {
                return Ok(None);
            };
            prep
        };

        let tokens_before = prepared.input.tokens_before;
        if !self.lifecycle_hooks.is_empty() {
            let session_id = self.session_id();
            let mut hook_instructions: Vec<String> = Vec::new();
            for hook in &self.lifecycle_hooks {
                if let Some(res) = hook
                    .before_compaction(
                        BeforeCompactionCtx {
                            session_id: &session_id,
                            trigger,
                            tokens_before,
                            custom_instructions: custom_instructions.as_deref(),
                        },
                        cancel.clone(),
                    )
                    .await
                {
                    if res.block {
                        if trigger == CompactionTrigger::Manual {
                            return Err(KitError::CompactionBlocked(
                                res.reason
                                    .unwrap_or_else(|| "Compaction blocked by hook".to_owned()),
                            ));
                        }
                        return Ok(None);
                    }
                    if let Some(extra) = res.custom_instructions
                        && !extra.trim().is_empty()
                    {
                        hook_instructions.push(extra);
                    }
                }
            }
            if cancel.is_cancelled() {
                return if error_on_cancel {
                    Err(KitError::Aborted)
                } else {
                    Ok(None)
                };
            }
            if !hook_instructions.is_empty() {
                let extra_joined = hook_instructions.join("\n\n");
                custom_instructions = Some(match custom_instructions {
                    Some(existing) if !existing.trim().is_empty() => {
                        format!("{existing}\n\n{extra_joined}")
                    }
                    _ => extra_joined,
                });
            }
        }

        self.session
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .notify_compaction_start(tokens_before);

        if let Some(extra) = custom_instructions {
            prepared.input.config.custom_instructions = Some(extra);
        }
        let expected_leaf = prepared.expected_leaf_id.clone();
        let _compacting_guard = CompactingFlagGuard::enter(&self.compacting);
        let start_event = SessionEvent::CompactionStart { tokens_before };
        if let Some(tx) = stream_tx {
            let _ = tx.unbounded_send(KitEvent::Session(start_event.clone()));
        }
        if let Some(cb) = on_event {
            cb(start_event);
        }

        let output =
            match SessionManager::execute_prepared_compaction(&*self.provider, prepared).await {
                Ok(out) => {
                    if cancel.is_cancelled() {
                        return if error_on_cancel {
                            Err(KitError::Aborted)
                        } else {
                            Ok(None)
                        };
                    }
                    out
                }
                Err(_) if cancel.is_cancelled() => {
                    return if error_on_cancel {
                        Err(KitError::Aborted)
                    } else {
                        Ok(None)
                    };
                }
                Err(err) => return Err(err.into()),
            };

        if cancel.is_cancelled() {
            return if error_on_cancel {
                Err(KitError::Aborted)
            } else {
                Ok(None)
            };
        }

        let (maybe_result, mut reconstructed) = {
            let mut session = self.session.lock().unwrap_or_else(|e| e.into_inner());
            if cancel.is_cancelled() {
                return if error_on_cancel {
                    Err(KitError::Aborted)
                } else {
                    Ok(None)
                };
            }
            let res = session.commit_compaction_if_leaf_matches(
                output,
                tokens_before,
                expected_leaf.as_deref(),
            )?;
            let recon = session.reconstruct_context();
            (res, recon)
        };

        let Some(result) = maybe_result else {
            return Ok(None);
        };

        self.deferred_registry.clear_seen_schemas();
        if self.auto_reload_skills {
            self.reload_skills();
        }
        let restored_skills_block = {
            let skills = self.skills.lock().unwrap_or_else(|e| e.into_inner());
            let mut known = self.known_skills.lock().unwrap_or_else(|e| e.into_inner());
            known.reset_after_compaction();
            known.render_post_compact_invoked_skills(&skills, model.context_window)
        };

        // Queue deterministic post-compaction restorations BEFORE flushing and replacing `Agent`
        // messages so mid-turn continuation sees them on the very next model step.
        if let Some(skills_text) = restored_skills_block {
            self.session
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .append_named_context(POST_COMPACT_SKILLS_CONTEXT_NAME, skills_text);
        }

        let session_id = self.session_id();
        if !self.post_compact_restorers.is_empty() {
            let mut restored_blocks: Vec<RestoredContextBlock> = Vec::new();
            for restorer in &self.post_compact_restorers {
                if let Some(block) = restorer
                    .restore(
                        PostCompactRestoreCtx {
                            session_id: &session_id,
                            trigger,
                            model: &model,
                            summary: &result.summary,
                            first_kept_entry_id: &result.first_kept_entry_id,
                            details: &result.details,
                        },
                        cancel.clone(),
                    )
                    .await
                    && !block.text.trim().is_empty()
                {
                    restored_blocks.push(block);
                }
            }
            if !restored_blocks.is_empty() {
                let mut session = self.session.lock().unwrap_or_else(|e| e.into_inner());
                for block in restored_blocks {
                    session.append_named_context(block.name, block.text);
                }
            }
        }

        if !self.lifecycle_hooks.is_empty() {
            let mut post_contexts: Vec<String> = Vec::new();
            for hook in &self.lifecycle_hooks {
                if let Some(res) = hook
                    .after_compaction(
                        AfterCompactionCtx {
                            session_id: &session_id,
                            trigger,
                            tokens_before: result.tokens_before,
                            summary: &result.summary,
                            first_kept_entry_id: &result.first_kept_entry_id,
                        },
                        cancel.clone(),
                    )
                    .await
                    && let Some(ctx) = res.additional_context
                    && !ctx.trim().is_empty()
                {
                    post_contexts.push(ctx);
                }
            }
            if !post_contexts.is_empty() {
                self.session
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .append_named_context("post_compact_hook", post_contexts.join("\n\n"));
            }
        }

        if flush_restored_context {
            let (_, flushed_events) = self.flush_context_with_events(None)?;
            reconstructed = self
                .session
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .reconstruct_context();
            for ev in flushed_events {
                if let Some(tx) = stream_tx {
                    let _ = tx.unbounded_send(KitEvent::Session(ev.clone()));
                }
                if let Some(cb) = on_event {
                    cb(ev);
                }
            }
        }

        self.agent.replace_messages(reconstructed.messages)?;
        self.agent_dehydrated.store(false, Ordering::Release);
        self.auto_compact_guard.record_success();

        let end_event = SessionEvent::CompactionEnd {
            summary: result.summary.clone(),
            tokens_before: result.tokens_before,
            first_kept_entry_id: result.first_kept_entry_id.clone(),
            usage: result.usage.clone(),
        };
        if let Some(tx) = stream_tx {
            let _ = tx.unbounded_send(KitEvent::Session(end_event.clone()));
        }
        if let Some(cb) = on_event {
            cb(end_event);
        }

        Ok(Some(result))
    }
}

struct CompactionRunRequest<'a> {
    trigger: CompactionTrigger,
    auto_only: bool,
    extra_tokens: u64,
    flush_restored_context: bool,
    custom_instructions: Option<String>,
    stream_tx: Option<&'a mpsc::UnboundedSender<KitEvent>>,
    on_event: Option<&'a (dyn Fn(SessionEvent) + Send + Sync)>,
    error_on_cancel: bool,
    cancel: CancelToken,
}

/// Pauses multi-step agent loops after tool execution whenever unpaused background notifications
/// are queued, allowing [`KitSession`] to absorb them into the active turn before the next model
/// request instead of spawning a trailing background turn after idle.
struct MidTurnBackgroundMiddleware {
    inbox: BackgroundInbox,
}

impl AgentMiddleware for MidTurnBackgroundMiddleware {
    fn finish_turn<'a>(
        &'a self,
        ctx: jimu_agent::FinishTurnCtx<'a>,
        _cancel: CancelToken,
    ) -> jimu_ai::BoxFuture<'a, Option<jimu_agent::TurnDecision>> {
        Box::pin(async move {
            if matches!(
                ctx.assistant_message.stop_reason,
                StopReason::Error | StopReason::Aborted
            ) {
                return None;
            }
            if self.inbox.has_deliverable_pending() {
                Some(jimu_agent::TurnDecision::Pause)
            } else {
                None
            }
        })
    }
}

/// Append any pending unpaused background notifications onto `batch` as a trailing meta user
/// message, returning its index within `batch` when appended.
fn append_mid_turn_background(
    batch: &mut Vec<AgentMessage>,
    activity: &mut ActivityGuard,
) -> Option<usize> {
    let bg_prompt = activity.take_mid_turn_background()?;
    let offset = batch.len();
    batch.push(Message::User(UserMessage::meta_text(bg_prompt, now_ms())).into());
    Some(offset)
}
