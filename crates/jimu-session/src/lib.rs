//! Append-only session entry tree, branching, deduplicated context blocks, and compaction.

mod compaction;
mod error;
mod manager;
mod store;
mod types;

pub use compaction::{
    AutoCompactionGuard, CompactionConfig, CompactionInput, CompactionOutput, CompactionResult,
    CompactionStrategy, ContextTokenEstimate, ContextUsage, DEFAULT_AUTOCOMPACT_BUFFER_TOKENS,
    DEFAULT_KEEP_RECENT_TOKENS, DEFAULT_LARGE_WINDOW_SOFT_THRESHOLD_TOKENS,
    DEFAULT_LARGE_WINDOW_TRIGGER_TOKENS, DEFAULT_MAX_SUMMARY_CHARS, DefaultCompactionStrategy,
    IMAGE_INPUT_TOKEN_ESTIMATE, MAX_AUTO_RESERVE_TOKENS, MAX_CONSECUTIVE_AUTOCOMPACT_FAILURES,
    MAX_RETAINED_USER_MESSAGES_TOKENS, MAX_SINGLE_RETAINED_USER_MESSAGE_TOKENS,
    MidTurnCompactionMiddleware, SERIALIZED_TOOL_RESULT_MAX_CHARS, cap_summary_length,
    compaction_threshold, effective_compaction_threshold, effective_reserve_tokens,
    estimate_agent_message_tokens, estimate_agent_message_tokens_without_thinking,
    estimate_content_parts_tokens, estimate_context_tokens, estimate_context_tokens_for_model,
    estimate_message_tokens, estimate_server_tools_tokens, estimate_tools_tokens,
    extract_summary_body, should_compact,
};
pub use error::SessionError;
pub use manager::{PreparedCompaction, SessionConfig, SessionManager, SessionSubscriptionId};
pub use store::{
    EntryLocation, IndexedSessionLoad, JsonlSessionStore, MemorySessionStore, SessionStore,
};
pub use types::{
    BranchTranscriptItem, CURRENT_SESSION_VERSION, CompactionCheckpoint, CompactionDetails,
    ModelUsageSummary, ReconstructedContext, SessionEntry, SessionEntryPayload, SessionEvent,
    SessionHeader, SessionModelMetadata, SessionTreeNode, SessionUsageSummary,
    baseline_to_system_message, compaction_summary_to_agent_message,
    context_block_to_agent_message, format_context_block, normalize_session_name,
    prepare_flushed_prompt, strip_thinking_from_message,
};
