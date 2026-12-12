//! High-level headless `KitSession`, skill discovery, deferred tool gateway, codemode, and MCP client.

mod bm25;
mod codemode;
#[cfg(not(target_arch = "wasm32"))]
mod compaction_files;
mod deferred;
mod error;
mod instructions;
pub mod mcp;
mod session;
mod skill_context;
#[cfg(not(target_arch = "wasm32"))]
mod skill_watcher;
mod skills;
mod wakeup;

pub use codemode::{CODEMODE_EXEC_TOOL_NAME, CodemodeExecTool};
#[cfg(not(target_arch = "wasm32"))]
pub use compaction_files::{
    POST_COMPACT_FILES_CONTEXT_NAME, POST_COMPACT_FILES_MAX_POOL_TOKENS, POST_COMPACT_MAX_FILES,
    POST_COMPACT_SINGLE_FILE_MAX_TOKENS, WorkspaceFileRestorer,
};
pub use deferred::{
    CALL_TOOL_NAME, CallToolGateway, DeferredToolRegistry, TOOL_SEARCH_NAME, ToolSearchTool,
};
pub use error::KitError;
pub use instructions::{
    DEFAULT_INSTRUCTION_MAX_BYTES, INSTRUCTIONS_CONTEXT_NAME, InstructionCatalog,
    InstructionContextState, InstructionDiscoveryConfig, InstructionEntry, WalkBoundary,
};
pub use jimu_agent::{QueuedInputKind, QueuedInputSummary};
pub use jimu_session::{
    BranchTranscriptItem, CompactionDetails, ContextUsage, ModelUsageSummary, SessionUsageSummary,
};
pub use mcp::{
    JsonRpcErrorObject, JsonRpcId, JsonRpcResponse, MCP_PROTOCOL_VERSION, McpClient, McpError,
    McpInitializeResult, McpServerInfo, McpToolCallResult, McpToolInfo, McpToolRegistrationMode,
    McpTransport, StreamableHttpMcpTransport,
};
#[cfg(all(feature = "stdio", not(target_arch = "wasm32")))]
pub use mcp::{StdioMcpConfig, StdioMcpTransport};
pub use session::{
    AfterCompactionCtx, AfterCompactionResult, BeforeCompactionCtx, BeforeCompactionResult,
    BeforePromptCtx, BeforePromptResult, CompactionTrigger, KitEvent, KitEventStream, KitSession,
    KitSessionConfig, KitToolRegistrationMode, KitToolSpec, ModelResolver, PostCompactRestoreCtx,
    PostCompactRestorer, RestoredContextBlock, SessionLifecycleHook, ToolSchemaBudget,
};
pub use skill_context::{
    POST_COMPACT_SKILL_SINGLE_MAX_TOKENS, POST_COMPACT_SKILLS_CONTEXT_NAME,
    POST_COMPACT_SKILLS_MAX_POOL_TOKENS, SKILLS_CONTEXT_NAME, SkillContextState,
};
#[cfg(all(feature = "watch", not(any(target_arch = "wasm32", target_os = "ios"))))]
pub use skill_watcher::SkillWatcher;
#[cfg(not(target_arch = "wasm32"))]
pub use skill_watcher::collect_skill_watch_dirs;
pub use skills::{
    Skill, SkillCatalog, SkillDiagnostic, SkillDiscoveryConfig, SkillEnableRule, SkillSelector,
};
pub use wakeup::{BackgroundEventSender, BackgroundInbox, BackgroundNotification, KitTurnOrigin};

use std::sync::atomic::{AtomicPtr, Ordering};

static ALLOCATOR_RECLAIM_HOOK: AtomicPtr<()> = AtomicPtr::new(std::ptr::null_mut());

/// Register an optional host-level allocator reclamation callback (for example, `mimalloc`'s
/// `mi_collect(true)` in a standalone CLI binary). Invoked alongside platform reclamation whenever
/// [`reclaim_allocator_memory`] runs after session open, turn dehydration, or compaction.
pub fn register_allocator_reclaim_hook(hook: fn()) {
    ALLOCATOR_RECLAIM_HOOK.store(hook as *mut (), Ordering::Release);
}

/// Hint the active allocator to release unused freed heap pages back to the OS.
pub fn reclaim_allocator_memory() {
    let raw = ALLOCATOR_RECLAIM_HOOK.load(Ordering::Acquire);
    if !raw.is_null() {
        // SAFETY: Pointer was stored exclusively by `register_allocator_reclaim_hook` from a `fn()`.
        let hook: fn() = unsafe { std::mem::transmute(raw) };
        hook();
    }
    #[cfg(target_os = "macos")]
    {
        unsafe extern "C" {
            fn malloc_zone_pressure_relief(zone: *mut std::ffi::c_void, goal: usize) -> usize;
        }
        // SAFETY: Passing NULL requests pressure relief across all malloc zones; goal = 0
        // instructs libmalloc to release as many unused pages as possible.
        unsafe {
            let _ = malloc_zone_pressure_relief(std::ptr::null_mut(), 0);
        }
    }
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        unsafe extern "C" {
            fn malloc_trim(pad: usize) -> std::ffi::c_int;
        }
        // SAFETY: Standard glibc hint to release free top-of-heap memory back to the kernel.
        unsafe {
            let _ = malloc_trim(0);
        }
    }
}
