//! Optional, brand-neutral standard host layer for Jimu.
//!
//! Provides reusable host components shared across TUI, ACP, RPC, Print, and third-party
//! embeddings without hardcoding any product directory or HTTP client library:
//!
//! - [`approval`]: single [`UnifiedApprovalMiddleware`] + thin [`ApprovalBroker`] trait
//! - [`env`]: [`ResolvedEnv`] with ordered overrides and transport-agnostic [`ProxySettings`]
//! - [`providers`]: [`ProviderStore`], [`AuthStreamProvider`], and Codex catalog cache
//! - [`mcp`]: [`McpHub`] lifecycle and server resolution
//! - [`hooks`]: [`HookRuntime`] covering all 12 single-session lifecycle events
//! - [`command_tools`]: declarative one-shot shell tools
//! - [`session`]: [`HostSession`], workspace tool assembly, hot-reload, sidecar metadata & scanning
//! - [`subprocess`] (non-iOS): isolated process-group shell runner
//! - [`tools`]: [`ToolSelection`] and unified [`PermissionMode`] re-exports

pub mod approval;
pub mod command_tools;
pub mod compaction;
pub mod env;
pub mod hooks;
pub mod mcp;
pub mod providers;
pub mod session;
#[cfg(not(target_os = "ios"))]
pub mod subprocess;
pub mod tools;

pub use approval::{
    ApprovalBroker, ApprovalDecision, CachedApproval, ToolApprovalRequest, ToolPrepareOutcome,
    UnifiedApprovalMiddleware,
};
pub use command_tools::{CommandToolConfig, build_command_tools, validate_command_tool};
pub use compaction::{
    POST_COMPACT_FILES_CONTEXT_NAME, POST_COMPACT_FILES_MAX_POOL_TOKENS, POST_COMPACT_MAX_FILES,
    POST_COMPACT_SINGLE_FILE_MAX_TOKENS, WorkspaceFileRestorer,
};
pub use env::{ProxySettings, ResolvedEnv};
pub use hooks::{
    HookHandlerConfig, HookMatcherGroup, HookPermissionOverride, HookPermissionOverrides,
    HookRuntime, HooksConfig, PermissionRequestDecision, validate_hooks_config,
};
pub use mcp::{
    McpConfigFile, McpConnectError, McpHub, McpRegistrationPolicy, McpServerConfig, McpServerEntry,
    McpServerSource, resolve_mcp_entries,
};
pub use providers::{
    AuthStreamProvider, CatalogRefresh, ProviderPreset, ProviderRoute, ProviderStore,
    ProviderStoreConfig, ResolvedRoute,
};
pub use session::{
    BuiltWorkspaceTools, HostSession, HostSessionConfig, ReloadExtensionsResult, SessionRecord,
    reload_session_extensions, rename_session, scan_session_records, update_session_title,
};
pub use tools::{
    ALL_BUILTIN_TOOL_NAMES, PLAN_MODE_DENIAL_MESSAGE, PermissionMode, ToolPermissionClass,
    ToolSelection, classify_tool_permission, tool_blocked_in_plan, tool_requires_approval,
};
