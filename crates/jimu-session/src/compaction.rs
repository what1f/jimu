use crate::error::SessionError;
use crate::manager::SessionManager;
use crate::types::{
    CompactionDetails, SessionEntry, SessionEntryPayload, format_context_block, now_ms,
    strip_thinking_from_message,
};
use jimu_agent::{AgentMessage, AgentMiddleware, FinishTurnCtx, TurnDecision};
use jimu_ai::{
    AssistantBlock, BoxFuture, CancelToken, ContentPart, Message, Model, SimpleStreamOptions,
    StopReason, StreamProvider, TextContent, TranscriptContext, Usage, UserMessage, complete,
    is_context_overflow_error,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

pub use jimu_ai::{
    IMAGE_INPUT_TOKEN_ESTIMATE, estimate_content_parts_tokens, estimate_message_tokens,
    estimate_server_tools_tokens, estimate_tools_tokens,
};

/// Default maximum character length for a persisted compaction summary.
pub const DEFAULT_MAX_SUMMARY_CHARS: usize = 24_000;

/// Default ceiling reserved for compaction summary output tokens.
pub const MAX_AUTO_RESERVE_TOKENS: u32 = 20_000;

/// Default safety buffer reserved for per-step tool-output deltas and token estimation drift.
pub const DEFAULT_AUTOCOMPACT_BUFFER_TOKENS: u32 = 13_000;

/// Models with a context window strictly above this size apply the default soft compaction ceiling.
pub const DEFAULT_LARGE_WINDOW_TRIGGER_TOKENS: u32 = 400_000;

/// Default soft auto-compaction trigger ceiling for >400k context windows (`400k - 33k`).
pub const DEFAULT_LARGE_WINDOW_SOFT_THRESHOLD_TOKENS: u64 = 367_000;

/// Maximum consecutive proactive auto-compaction failures before the circuit breaker trips.
pub const MAX_CONSECUTIVE_AUTOCOMPACT_FAILURES: u32 = 3;

/// Default recent token budget kept verbatim across compaction boundaries.
pub const DEFAULT_KEEP_RECENT_TOKENS: u64 = 20_000;

/// Upper bound for deterministically preserved pre-compaction user prompts (capped by `window / 16`).
pub const MAX_RETAINED_USER_MESSAGES_TOKENS: u64 = 10_000;

/// Per-message cap for deterministically preserved pre-compaction user prompts.
pub const MAX_SINGLE_RETAINED_USER_MESSAGE_TOKENS: u64 = 2_000;

/// Per-tool-result character limit when serializing compacted history in no-tools fallback mode.
pub const SERIALIZED_TOOL_RESULT_MAX_CHARS: usize = 2_000;

const INITIAL_SUMMARIZATION_PROMPT: &str = "\
STOP and do NOT call any tools. Respond with plain text only.

Create a concise, structured checkpoint summary of the conversation above so another assistant turn can seamlessly continue the work.

First, briefly organize the timeline, constraints, errors, and open work inside <analysis>...</analysis> tags (this scratchpad will be discarded).
Then output the final checkpoint summary inside <summary>...</summary> tags using this exact structure:
## Goal
[What the user is trying to accomplish]

## Constraints & Safety Rules
- [Preserve safety constraints, prohibitions, and explicit user rules VERBATIM; or \"(none)\"]

## Progress
### Done
- [Completed tasks/changes]
### In Progress
- [Ongoing work and exact current state]

## Key Decisions
- [Important decisions and rationale]

## Errors & Corrections
- [Errors encountered, root causes, and any user corrections]

## Next Steps
1. [Immediate next actions, anchored with exact user wording or the active task state]

## Critical Context
- [Exact identifiers, commands, error messages, or values needed to continue]

Keep each section concise and factual.";

const UPDATE_SUMMARIZATION_PROMPT: &str = "\
STOP and do NOT call any tools. Respond with plain text only.

Update and fold the existing <compaction-summary> from earlier in the conversation together with all new messages since then into ONE single, self-contained checkpoint summary. Do not repeat or stack multiple summaries.

First, briefly reconcile earlier progress, new changes, constraints, and errors inside <analysis>...</analysis> tags (this scratchpad will be discarded).
Then output the single updated checkpoint summary inside <summary>...</summary> tags using this exact structure:
## Goal
[Preserve existing goals and include any new ones]

## Constraints & Safety Rules
- [Preserve safety constraints, prohibitions, and explicit user rules VERBATIM; add newly stated ones]

## Progress
### Done
- [Previously completed and newly completed items]
### In Progress
- [Current work and exact state]

## Key Decisions
- [Consolidated decisions and rationale]

## Errors & Corrections
- [Errors encountered, fixes applied, and user corrections]

## Next Steps
1. [Updated immediate next actions, anchored with exact user wording or the active task state]

## Critical Context
- [Exact identifiers, commands, error messages, or values needed to continue]

Keep each section concise and factual.";

const CONCISE_LENGTH_RETRY_PROMPT: &str = "\
STOP and do NOT call any tools. Respond with plain text only.

Your previous summary hit the output token limit. Output ONLY the <summary>...</summary> block (do NOT write <analysis>), and keep the entire summary concise under 2,000 words while preserving safety constraints verbatim and exact next steps.

Use the exact sections:
## Goal
## Constraints & Safety Rules
## Progress (### Done / ### In Progress)
## Key Decisions
## Errors & Corrections
## Next Steps
## Critical Context";

const SERIALIZED_FALLBACK_SYSTEM_PROMPT: &str = "\
You are a context summarization assistant. Summarize the serialized conversation transcript into a single concise, factual checkpoint handoff so another assistant turn can seamlessly continue. Do not attempt to continue the conversation or invoke any tools.";

/// Compaction policy knobs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompactionConfig {
    /// Whether auto-compaction is enabled.
    pub enabled: bool,
    /// Optional explicit output reserve tokens (e.g. `Some(33_000)`).
    /// When `None`, derived as `min(model.max_output_tokens, 20_000) + 13_000`
    /// (treating `max_output_tokens == 0` as `20_000`, i.e. `33_000` by default).
    pub compaction_reserve_tokens: Option<u32>,
    /// Optional soft auto-compaction trigger ceiling in tokens.
    /// - `None`: automatic (`367_000` when `context_window > 400_000`, unbounded otherwise).
    /// - `Some(0)`: disable the soft ceiling so compaction always waits until `context_window - reserve`.
    /// - `Some(n)`: trigger auto-compaction at `min(context_window - reserve, n)`.
    pub threshold_tokens: Option<u64>,
    /// Target token budget of recent turns to retain verbatim after the compaction checkpoint.
    pub keep_recent_tokens: u64,
    /// Upper bound on stored summary string length (further bounded by `model.context_window`).
    pub max_summary_chars: usize,
    /// Strip stale `AssistantBlock::Thinking` blocks from retained pre-compaction tail turns.
    pub strip_kept_thinking: bool,
    /// Include the on-disk transcript path in the compaction summary when available.
    pub include_transcript_path: bool,
    /// Optional extra instructions appended to the summarization prompt.
    pub custom_instructions: Option<String>,
}

impl Default for CompactionConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            compaction_reserve_tokens: None,
            threshold_tokens: None,
            keep_recent_tokens: DEFAULT_KEEP_RECENT_TOKENS,
            max_summary_chars: DEFAULT_MAX_SUMMARY_CHARS,
            strip_kept_thinking: true,
            include_transcript_path: true,
            custom_instructions: None,
        }
    }
}

/// Token estimation breakdown for a reconstructed message list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContextTokenEstimate {
    /// Best total estimate (`reported_tokens + trailing_tokens`).
    pub total_tokens: u64,
    /// Exact provider-reported input tokens from the latest non-error assistant message (`0` if none).
    pub reported_tokens: u64,
    /// Heuristic token estimate for messages after the last usage-bearing assistant message.
    pub trailing_tokens: u64,
    /// Index of the last non-error assistant message that carried provider usage, if any.
    pub last_usage_index: Option<usize>,
}

/// Estimate tokens for a single [`AgentMessage`] using the conservative `chars / 4` heuristic.
pub fn estimate_agent_message_tokens(msg: &AgentMessage) -> u64 {
    match msg {
        AgentMessage::Llm(m) => estimate_message_tokens(m),
        AgentMessage::Custom { content, .. } => estimate_content_parts_tokens(content),
    }
}

/// Estimate tokens for a single [`AgentMessage`] after stripping stale `Thinking` blocks.
pub fn estimate_agent_message_tokens_without_thinking(msg: &AgentMessage) -> u64 {
    match msg {
        AgentMessage::Llm(Message::Assistant(a))
            if a.content
                .iter()
                .any(|b| matches!(b, AssistantBlock::Thinking(_))) =>
        {
            let stripped = strip_thinking_from_message(msg.clone());
            estimate_agent_message_tokens(&stripped)
        }
        other => estimate_agent_message_tokens(other),
    }
}

/// Estimate total context tokens using the latest provider-reported `Usage` plus trailing estimates.
pub fn estimate_context_tokens(messages: &[AgentMessage]) -> ContextTokenEstimate {
    for (idx, msg) in messages.iter().enumerate().rev() {
        if let AgentMessage::Llm(Message::Assistant(assistant)) = msg
            && assistant.stop_reason != StopReason::Aborted
            && assistant.stop_reason != StopReason::Error
        {
            let prompt_sum = assistant
                .usage
                .input
                .saturating_add(assistant.usage.cache_read)
                .saturating_add(assistant.usage.cache_write);
            let (reported, assistant_output) = if prompt_sum > 0 {
                let out = if assistant.usage.output > 0 {
                    assistant.usage.output
                } else {
                    estimate_agent_message_tokens(msg)
                };
                (prompt_sum, out)
            } else if assistant.usage.total_tokens > 0 {
                (assistant.usage.total_tokens, 0)
            } else {
                (0, 0)
            };
            if reported > 0 {
                let trailing: u64 = messages[idx + 1..]
                    .iter()
                    .map(estimate_agent_message_tokens)
                    .fold(assistant_output, u64::saturating_add);
                return ContextTokenEstimate {
                    total_tokens: reported.saturating_add(trailing),
                    reported_tokens: reported,
                    trailing_tokens: trailing,
                    last_usage_index: Some(idx),
                };
            }
        }
    }

    let estimated: u64 = messages
        .iter()
        .map(estimate_agent_message_tokens)
        .fold(0u64, u64::saturating_add);
    ContextTokenEstimate {
        total_tokens: estimated,
        reported_tokens: 0,
        trailing_tokens: estimated,
        last_usage_index: None,
    }
}

/// Estimate context tokens for a message list under `model`, additionally charging for
/// `model.server_tools` declarations when no provider-reported prompt usage anchors the branch yet.
pub fn estimate_context_tokens_for_model(
    messages: &[AgentMessage],
    model: &Model,
) -> ContextTokenEstimate {
    let mut est = estimate_context_tokens(messages);
    if est.last_usage_index.is_none() && !model.server_tools.is_empty() {
        let server_tools_tokens = estimate_server_tools_tokens(&model.server_tools);
        est.total_tokens = est.total_tokens.saturating_add(server_tools_tokens);
        est.trailing_tokens = est.trailing_tokens.saturating_add(server_tools_tokens);
    }
    est
}

/// Snapshot of current context-window usage for UI meters and diagnostics.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ContextUsage {
    /// Exact provider-reported + trailing estimated tokens, or `None` when no post-compaction usage exists yet.
    pub tokens: Option<u64>,
    /// Local heuristic token estimate over the current reconstructed context.
    pub estimated_tokens: u64,
    /// Active model's context window in tokens.
    pub context_window: u32,
    /// `tokens / context_window * 100.0`, when `tokens` is known and `context_window > 0`.
    pub percent: Option<f64>,
    /// Effective auto-compaction trigger threshold, when auto-compaction is enabled.
    pub compaction_threshold: Option<u64>,
}

/// Compute the effective reserve tokens for a model and compaction config.
pub fn effective_reserve_tokens(model: &Model, config: &CompactionConfig) -> u32 {
    config.compaction_reserve_tokens.unwrap_or_else(|| {
        let summary_output = if model.max_output_tokens == 0 {
            MAX_AUTO_RESERVE_TOKENS
        } else {
            model.max_output_tokens.min(MAX_AUTO_RESERVE_TOKENS)
        };
        summary_output.saturating_add(DEFAULT_AUTOCOMPACT_BUFFER_TOKENS)
    })
}

/// Compute the hard auto-compaction trigger ceiling from context window and reserve:
/// `max(context_window.saturating_sub(reserve), context_window / 2)`.
pub fn compaction_threshold(context_window: u32, reserve_tokens: u32) -> u64 {
    let cw = u64::from(context_window);
    let res = u64::from(reserve_tokens);
    cw.saturating_sub(res).max(cw / 2)
}

/// Compute the effective auto-compaction trigger threshold for `model` and `config`, combining
/// the hard window reserve ceiling with the optional large-window soft threshold.
pub fn effective_compaction_threshold(model: &Model, config: &CompactionConfig) -> u64 {
    if model.context_window == 0 {
        return 0;
    }
    let reserve = effective_reserve_tokens(model, config);
    let hard = compaction_threshold(model.context_window, reserve);
    match config.threshold_tokens {
        Some(0) => hard,
        Some(cap) => hard.min(cap).max(1),
        None if model.context_window > DEFAULT_LARGE_WINDOW_TRIGGER_TOKENS => {
            hard.min(DEFAULT_LARGE_WINDOW_SOFT_THRESHOLD_TOKENS)
        }
        None => hard,
    }
}

/// Return `true` when estimated context tokens meet or exceed the effective compaction threshold.
pub fn should_compact(estimated_tokens: u64, model: &Model, config: &CompactionConfig) -> bool {
    if !config.enabled || model.context_window == 0 {
        return false;
    }
    let threshold = effective_compaction_threshold(model, config);
    estimated_tokens >= threshold
}

/// Cap a summary string to `min(max_summary_chars, context_window as usize)` on a valid UTF-8 boundary.
pub fn cap_summary_length(summary: &str, max_summary_chars: usize, context_window: u32) -> String {
    let limit = max_summary_chars.min(context_window as usize);
    if summary.len() <= limit {
        return summary.to_string();
    }
    if limit == 0 {
        return String::new();
    }
    let suffix = "\n...[summary truncated]";
    if limit <= suffix.len() {
        let mut end = limit;
        while end > 0 && !summary.is_char_boundary(end) {
            end -= 1;
        }
        return summary[..end].to_string();
    }
    let mut end = limit - suffix.len();
    while end > 0 && !summary.is_char_boundary(end) {
        end -= 1;
    }
    let mut out = String::with_capacity(limit);
    out.push_str(&summary[..end]);
    out.push_str(suffix);
    out
}

/// Extract the final `<summary>...</summary>` body, discarding any `<analysis>...</analysis>` scratchpad.
pub fn extract_summary_body(raw: &str) -> String {
    let trimmed = raw.trim();
    if let Some(start_tag) = trimmed.find("<summary>") {
        let after = &trimmed[start_tag + "<summary>".len()..];
        let body = match after.find("</summary>") {
            Some(end) => &after[..end],
            None => after,
        };
        let cleaned = body.trim();
        if !cleaned.is_empty() {
            return cleaned.to_string();
        }
    }

    // Fallback when model omitted `<summary>` tags: strip `<analysis>...</analysis>` blocks.
    let mut out = String::with_capacity(trimmed.len());
    let mut rest = trimmed;
    while let Some(a_start) = rest.find("<analysis>") {
        out.push_str(&rest[..a_start]);
        let after = &rest[a_start + "<analysis>".len()..];
        if let Some(a_end) = after.find("</analysis>") {
            rest = &after[a_end + "</analysis>".len()..];
        } else {
            rest = "";
            break;
        }
    }
    out.push_str(rest);
    out.trim().to_string()
}

/// Select `first_kept_entry_id` from the active branch window (starting at the previous
/// compaction's `first_kept_entry_id`, or root when no prior compaction exists).
///
/// Prefers clean turn-start (`User`) boundaries so complete recent turns stay intact, and falls
/// back to non-error/non-aborted `Assistant` boundaries when a single oversized turn (such as a
/// long mid-turn tool chain) exceeds `keep_recent_tokens`. Never cuts at `ToolResult` so tool
/// calls and their results are never orphaned.
pub(crate) fn select_first_kept_entry_id(
    active_window: &[SessionEntry],
    keep_recent_tokens: u64,
) -> String {
    if active_window.is_empty() || keep_recent_tokens == 0 {
        return String::new();
    }

    let mut seen_foldable = false;
    let mut user_cuts: Vec<usize> = Vec::new();
    let mut assistant_cuts: Vec<usize> = Vec::new();
    for (idx, entry) in active_window.iter().enumerate() {
        if seen_foldable {
            match &entry.payload {
                SessionEntryPayload::Message {
                    message: AgentMessage::Llm(Message::User(_)),
                } => user_cuts.push(idx),
                SessionEntryPayload::Message {
                    message: AgentMessage::Llm(Message::Assistant(a)),
                } if a.stop_reason != StopReason::Error && a.stop_reason != StopReason::Aborted => {
                    assistant_cuts.push(idx);
                }
                _ => {}
            }
        }
        if matches!(
            &entry.payload,
            SessionEntryPayload::Message { .. }
                | SessionEntryPayload::ContextBlock { .. }
                | SessionEntryPayload::Compaction { .. }
        ) {
            seen_foldable = true;
        }
    }

    if user_cuts.is_empty() && assistant_cuts.is_empty() {
        return String::new();
    }

    // Walk backwards accumulating active visible tokens until `keep_recent_tokens` is reached.
    let mut accumulated: u64 = 0;
    let mut chosen_idx: Option<usize> = None;
    let mut exceeded = false;
    for idx in (0..active_window.len()).rev() {
        let entry_tokens = match &active_window[idx].payload {
            SessionEntryPayload::Message { message } => estimate_agent_message_tokens(message),
            SessionEntryPayload::ContextBlock { name, text, .. } => {
                (format_context_block(name, text).len() as u64).div_ceil(4)
            }
            _ => 0,
        };
        accumulated = accumulated.saturating_add(entry_tokens);
        if accumulated > keep_recent_tokens {
            exceeded = true;
            // Prefer the earliest User turn boundary strictly after `idx`; if none fits inside
            // `keep_recent_tokens` (oversized single turn / mid-turn tool chain), split at the
            // earliest valid Assistant boundary strictly after `idx`.
            chosen_idx = user_cuts
                .iter()
                .copied()
                .find(|&cand| cand > idx)
                .or_else(|| assistant_cuts.iter().copied().find(|&cand| cand > idx));
            break;
        }
        if accumulated == keep_recent_tokens {
            exceeded = true;
            chosen_idx = user_cuts
                .iter()
                .copied()
                .find(|&cand| cand >= idx)
                .or_else(|| assistant_cuts.iter().copied().find(|&cand| cand >= idx));
            break;
        }
    }

    if exceeded {
        return match chosen_idx {
            Some(idx) => active_window[idx].id.clone(),
            None => String::new(),
        };
    }

    // If the whole window fits inside `keep_recent_tokens`, prefer the last User turn boundary
    // (keeping the full latest turn), falling back to the last Assistant boundary for single-turn
    // sessions so manual compaction always makes progress.
    let idx = user_cuts
        .last()
        .copied()
        .or_else(|| assistant_cuts.last().copied())
        .unwrap();
    active_window[idx].id.clone()
}

fn push_mru(list: &mut Vec<String>, path: String) {
    if let Some(pos) = list.iter().position(|p| p == &path) {
        list.remove(pos);
    }
    list.push(path);
}

fn extract_tool_path(args: &Map<String, Value>) -> Option<&str> {
    const PATH_KEYS: &[&str] = &["path", "file_path", "file", "target_file"];
    for key in PATH_KEYS {
        if let Some(s) = args.get(*key).and_then(Value::as_str) {
            let trimmed = s.trim();
            if !trimmed.is_empty() {
                return Some(trimmed);
            }
        }
    }
    None
}

fn record_file_op(
    tool_name: &str,
    args: &Map<String, Value>,
    read_files: &mut Vec<String>,
    modified_files: &mut Vec<String>,
) {
    let Some(path) = extract_tool_path(args) else {
        return;
    };
    let lower = tool_name.to_ascii_lowercase();
    match lower.as_str() {
        "read" | "read_file" | "view_file" => {
            push_mru(read_files, path.to_string());
        }
        "write" | "write_file" | "edit" | "edit_file" | "apply_patch" | "multi_edit"
        | "replace_file" => {
            push_mru(modified_files, path.to_string());
        }
        _ => {}
    }
}

fn truncate_head_utf8(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_string();
    }
    const SUFFIX: &str = "\n...[truncated]";
    if max_bytes <= SUFFIX.len() {
        let mut end = max_bytes.min(text.len());
        while end > 0 && !text.is_char_boundary(end) {
            end -= 1;
        }
        return text[..end].to_string();
    }
    let mut end = max_bytes - SUFFIX.len();
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    let mut out = String::with_capacity(end + SUFFIX.len());
    out.push_str(&text[..end]);
    out.push_str(SUFFIX);
    out
}

fn user_message_budget_tokens(context_window: u32) -> u64 {
    if context_window == 0 {
        MAX_RETAINED_USER_MESSAGES_TOKENS
    } else {
        (u64::from(context_window) / 16).clamp(1_000, MAX_RETAINED_USER_MESSAGES_TOKENS)
    }
}

/// Deterministically extract file ledgers and verbatim user prompts from the entries being
/// folded by compaction, accumulating onto any previous [`CompactionDetails`].
pub(crate) fn extract_compaction_details(
    active_window: &[SessionEntry],
    first_kept_entry_id: &str,
    previous_details: Option<&CompactionDetails>,
    context_window: u32,
    transcript_path: Option<String>,
) -> CompactionDetails {
    let cut_end = if first_kept_entry_id.is_empty() {
        active_window.len()
    } else {
        active_window
            .iter()
            .position(|e| e.id == first_kept_entry_id)
            .unwrap_or(active_window.len())
    };
    let compacted_slice = &active_window[..cut_end];

    let mut read_files = previous_details
        .map(|d| d.read_files.clone())
        .unwrap_or_default();
    let mut modified_files = previous_details
        .map(|d| d.modified_files.clone())
        .unwrap_or_default();
    let mut raw_user_messages = previous_details
        .map(|d| d.user_messages.clone())
        .unwrap_or_default();

    let single_msg_max_bytes = (MAX_SINGLE_RETAINED_USER_MESSAGE_TOKENS as usize).saturating_mul(4);

    for entry in compacted_slice {
        match &entry.payload {
            SessionEntryPayload::Message {
                message: AgentMessage::Llm(Message::Assistant(a)),
            } => {
                for block in &a.content {
                    if let AssistantBlock::ToolCall(tc) = block {
                        record_file_op(
                            &tc.name,
                            &tc.arguments,
                            &mut read_files,
                            &mut modified_files,
                        );
                    }
                }
            }
            SessionEntryPayload::Message {
                message: AgentMessage::Llm(Message::User(u)),
            } if !u.is_meta => {
                let text = u
                    .content
                    .iter()
                    .filter_map(|p| match p {
                        ContentPart::Text(t) => Some(t.text.as_str()),
                        ContentPart::Image(_) => None,
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                let trimmed = text.trim();
                if !trimmed.is_empty() {
                    let capped = truncate_head_utf8(trimmed, single_msg_max_bytes);
                    if raw_user_messages.last().map(String::as_str) != Some(capped.as_str()) {
                        raw_user_messages.push(capped);
                    }
                }
            }
            _ => {}
        }
    }

    // Keep `read_files` mutually exclusive with `modified_files` (Pi rule).
    let modified_set: HashSet<&str> = modified_files.iter().map(String::as_str).collect();
    read_files.retain(|p| !modified_set.contains(p.as_str()));

    // Keep newest user messages within `min(10_000, context_window / 16)` tokens, preserving order.
    let budget = user_message_budget_tokens(context_window);
    let mut kept_rev: Vec<String> = Vec::new();
    let mut used: u64 = 0;
    for msg in raw_user_messages.into_iter().rev() {
        let est = (msg.len() as u64).div_ceil(4).max(1);
        if used.saturating_add(est) > budget {
            if kept_rev.is_empty() {
                kept_rev.push(truncate_head_utf8(
                    &msg,
                    (budget as usize).saturating_mul(4),
                ));
            }
            break;
        }
        used = used.saturating_add(est);
        kept_rev.push(msg);
    }
    kept_rev.reverse();

    CompactionDetails {
        read_files,
        modified_files,
        user_messages: kept_rev,
        partial_history_skipped: false,
        transcript_path,
    }
}

/// Input passed to a [`CompactionStrategy`].
#[derive(Debug, Clone)]
pub struct CompactionInput {
    pub model: Model,
    /// Exact current `TranscriptContext` prefix (exact `SystemBaseline` + resident tools + messages).
    pub transcript: TranscriptContext,
    /// Active branch entries (from prior compaction's `first_kept` to leaf) prior to compaction.
    pub branch_entries: Vec<SessionEntry>,
    /// Previous compaction summary on the active branch, if any (for folding).
    pub previous_summary: Option<String>,
    /// Deterministic metadata pre-computed from the folded interval (file ledger, user prompts, path).
    pub details: CompactionDetails,
    /// Suggested `first_kept_entry_id` computed from `keep_recent_tokens`.
    pub first_kept_entry_id: String,
    /// Estimated context tokens before compaction.
    pub tokens_before: u64,
    pub config: CompactionConfig,
    pub options: SimpleStreamOptions,
}

/// Output produced by a [`CompactionStrategy`].
#[derive(Debug, Clone, PartialEq)]
pub struct CompactionOutput {
    pub summary: String,
    pub first_kept_entry_id: String,
    pub usage: Option<Usage>,
    pub details: CompactionDetails,
}

/// Persisted result returned after committing a compaction entry to [`crate::SessionManager`].
#[derive(Debug, Clone, PartialEq)]
pub struct CompactionResult {
    pub entry_id: String,
    pub summary: String,
    pub first_kept_entry_id: String,
    pub tokens_before: u64,
    pub usage: Option<Usage>,
    pub details: CompactionDetails,
}

/// Shared circuit-breaker and loop-prevention state for proactive automatic compaction.
#[derive(Debug, Default)]
pub struct AutoCompactionGuard {
    consecutive_failures: AtomicU32,
    skip_next_pause: AtomicBool,
}

impl AutoCompactionGuard {
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns `true` when proactive auto-compaction has tripped its failure circuit breaker.
    pub fn circuit_open(&self) -> bool {
        self.consecutive_failures.load(Ordering::Acquire) >= MAX_CONSECUTIVE_AUTOCOMPACT_FAILURES
    }

    pub fn record_success(&self) {
        self.consecutive_failures.store(0, Ordering::Release);
    }

    pub fn record_failure(&self) {
        self.consecutive_failures.fetch_add(1, Ordering::AcqRel);
    }

    pub fn reset(&self) {
        self.consecutive_failures.store(0, Ordering::Release);
        self.skip_next_pause.store(false, Ordering::Release);
    }

    pub fn skip_next_pause(&self) {
        self.skip_next_pause.store(true, Ordering::Release);
    }

    pub fn take_skip_next_pause(&self) -> bool {
        self.skip_next_pause.swap(false, Ordering::AcqRel)
    }
}

/// [`AgentMiddleware`] that requests [`TurnDecision::Pause`] before the next model step whenever
/// the live transcript crosses the active session's auto-compaction threshold.
pub struct MidTurnCompactionMiddleware {
    session: Arc<Mutex<SessionManager>>,
    guard: Arc<AutoCompactionGuard>,
}

impl MidTurnCompactionMiddleware {
    pub fn new(session: Arc<Mutex<SessionManager>>, guard: Arc<AutoCompactionGuard>) -> Self {
        Self { session, guard }
    }
}

impl AgentMiddleware for MidTurnCompactionMiddleware {
    fn finish_turn<'a>(
        &'a self,
        ctx: FinishTurnCtx<'a>,
        _cancel: CancelToken,
    ) -> BoxFuture<'a, Option<TurnDecision>> {
        Box::pin(async move {
            if matches!(
                ctx.assistant_message.stop_reason,
                StopReason::Error | StopReason::Aborted
            ) {
                return None;
            }
            if self.guard.take_skip_next_pause() || self.guard.circuit_open() {
                return None;
            }
            let config = {
                let session = self.session.lock().unwrap_or_else(|e| e.into_inner());
                session.compaction_config().clone()
            };
            let est =
                estimate_context_tokens_for_model(&ctx.snapshot.messages, &ctx.snapshot.model);
            if should_compact(est.total_tokens, &ctx.snapshot.model, &config) {
                Some(TurnDecision::Pause)
            } else {
                None
            }
        })
    }
}

/// Pluggable strategy trait allowing hosts/extensions to override compaction behavior completely.
pub trait CompactionStrategy: Send + Sync {
    fn compact<'a>(
        &'a self,
        provider: &'a dyn StreamProvider,
        input: CompactionInput,
    ) -> BoxFuture<'a, Result<CompactionOutput, SessionError>>;
}

/// Default prefix-cache-preserving compaction strategy with 3-tier resilience:
/// 1. Primary: preserves exact leading `SystemMessage` + resident tools + history (100% cache hit),
///    strips `<analysis>` scratchpad, keeps `<summary>`.
/// 2. Fallback A (`StopReason::Length`): retries once on the same cached prefix without `<analysis>`.
/// 3. Fallback B (misbehaved tool call / empty summary): retries once with no tools and a compact
///    plain-text serialization of only the folded interval.
/// 4. Fallback C (reactive context overflow): progressively strips media & trims tool outputs,
///    then falls back to serialized plain-text with `partial_history_skipped = true`.
#[derive(Debug, Default, Clone, Copy)]
pub struct DefaultCompactionStrategy;

fn has_tool_call_block(response: &jimu_ai::AssistantMessage) -> bool {
    response.stop_reason == StopReason::ToolUse
        || response
            .content
            .iter()
            .any(|b| matches!(b, AssistantBlock::ToolCall(_)))
}

fn append_custom_instructions(prompt: &mut String, custom: Option<&str>) {
    if let Some(extra) = custom.filter(|s| !s.trim().is_empty()) {
        prompt.push_str("\n\nAdditional instructions:\n");
        prompt.push_str(extra);
    }
}

fn serialize_entries_to_segments(entries: &[SessionEntry]) -> Vec<String> {
    let mut segments = Vec::new();
    for entry in entries {
        match &entry.payload {
            SessionEntryPayload::Message {
                message: AgentMessage::Llm(Message::User(u)),
            } => {
                if u.is_meta {
                    continue;
                }
                let mut parts = Vec::new();
                for p in &u.content {
                    match p {
                        ContentPart::Text(t) if !t.text.trim().is_empty() => {
                            parts.push(t.text.as_str());
                        }
                        ContentPart::Image(_) => parts.push("[image]"),
                        _ => {}
                    }
                }
                if !parts.is_empty() {
                    segments.push(format!("[User]: {}", parts.join("\n")));
                }
            }
            SessionEntryPayload::Message {
                message: AgentMessage::Llm(Message::Assistant(a)),
            } => {
                let mut texts = Vec::new();
                let mut calls = Vec::new();
                for block in &a.content {
                    match block {
                        AssistantBlock::Text(t) if !t.text.trim().is_empty() => {
                            texts.push(t.text.as_str());
                        }
                        AssistantBlock::ToolCall(tc) => {
                            let args_str = serde_json::to_string(&tc.arguments).unwrap_or_default();
                            let capped_args = truncate_head_utf8(&args_str, 400);
                            calls.push(format!("{}({})", tc.name, capped_args));
                        }
                        AssistantBlock::Thinking(_) | AssistantBlock::Provider(_) => {}
                        AssistantBlock::Text(_) => {}
                    }
                }
                if !texts.is_empty() {
                    segments.push(format!("[Assistant]: {}", texts.join("\n")));
                }
                if !calls.is_empty() {
                    segments.push(format!("[Assistant tool calls]: {}", calls.join("; ")));
                }
            }
            SessionEntryPayload::Message {
                message: AgentMessage::Llm(Message::ToolResult(tr)),
            } => {
                let mut parts = Vec::new();
                for p in &tr.content {
                    match p {
                        ContentPart::Text(t) if !t.text.trim().is_empty() => {
                            parts.push(t.text.as_str());
                        }
                        ContentPart::Image(_) => parts.push("[image]"),
                        _ => {}
                    }
                }
                if !parts.is_empty() {
                    let joined = parts.join("\n");
                    let truncated = truncate_head_utf8(&joined, SERIALIZED_TOOL_RESULT_MAX_CHARS);
                    segments.push(format!("[Tool result ({})]: {}", tr.tool_name, truncated));
                }
            }
            _ => {}
        }
    }
    segments
}

fn build_serialized_fallback_context(
    segments: &[String],
    previous_summary: Option<&str>,
    custom_instructions: Option<&str>,
    drop_prefix_count: usize,
) -> TranscriptContext {
    let mut body = String::new();
    if let Some(prev) = previous_summary.filter(|s| !s.trim().is_empty()) {
        body.push_str("<previous-summary>\n");
        body.push_str(prev);
        body.push_str("\n</previous-summary>\n\n");
    }
    body.push_str("<conversation>\n");
    let slice = if drop_prefix_count < segments.len() {
        &segments[drop_prefix_count..]
    } else {
        &[]
    };
    body.push_str(&slice.join("\n\n"));
    body.push_str("\n</conversation>\n\n");
    body.push_str(CONCISE_LENGTH_RETRY_PROMPT);
    append_custom_instructions(&mut body, custom_instructions);

    TranscriptContext::new(
        SERIALIZED_FALLBACK_SYSTEM_PROMPT,
        Vec::new(),
        vec![Message::User(UserMessage::text(body, now_ms()))],
    )
}

impl CompactionStrategy for DefaultCompactionStrategy {
    fn compact<'a>(
        &'a self,
        provider: &'a dyn StreamProvider,
        input: CompactionInput,
    ) -> BoxFuture<'a, Result<CompactionOutput, SessionError>> {
        let CompactionInput {
            model,
            transcript,
            branch_entries,
            previous_summary,
            mut details,
            first_kept_entry_id,
            tokens_before: _,
            config,
            options,
        } = input;

        // Pre-serialize only the folded slice for Fallback B/C and immediately drop `branch_entries`
        // so full pre-compaction payloads are not pinned in RAM across the LLM call.
        let cut_end = if first_kept_entry_id.is_empty() {
            branch_entries.len()
        } else {
            branch_entries
                .iter()
                .position(|e| e.id == first_kept_entry_id)
                .unwrap_or(branch_entries.len())
        };
        let fallback_segments = serialize_entries_to_segments(&branch_entries[..cut_end]);
        drop(branch_entries);

        Box::pin(async move {
            let mut prompt = if previous_summary.is_some() {
                UPDATE_SUMMARIZATION_PROMPT.to_string()
            } else {
                INITIAL_SUMMARIZATION_PROMPT.to_string()
            };
            append_custom_instructions(&mut prompt, config.custom_instructions.as_deref());

            // Preserve exact leading SystemMessage, resident tools, and all prior messages byte-for-byte.
            let mut primary_ctx = transcript;
            primary_ctx
                .messages
                .push(Message::User(UserMessage::text(prompt, now_ms())));

            let mut response = complete(provider, &model, &primary_ctx, options.clone()).await;

            // Fallback C (Reactive Overflow): progressively strip media, trim bulky payloads,
            // and drop earliest turns while keeping SystemMessage and trailing summarization prompt.
            if response.stop_reason == StopReason::Error
                && response
                    .error_message
                    .as_deref()
                    .is_some_and(is_context_overflow_error)
                && !options.cancel.is_cancelled()
            {
                let mut trimmed = primary_ctx.clone();
                for pass in 0..3u8 {
                    let (changed, dropped) =
                        trim_transcript_for_overflow_compaction(&mut trimmed, pass);
                    if dropped {
                        details.partial_history_skipped = true;
                    }
                    if !changed {
                        break;
                    }
                    response = complete(provider, &model, &trimmed, options.clone()).await;
                    if response.stop_reason != StopReason::Error
                        || !response
                            .error_message
                            .as_deref()
                            .is_some_and(is_context_overflow_error)
                        || options.cancel.is_cancelled()
                    {
                        break;
                    }
                }
            }

            // Fallback A (`StopReason::Length`): retry once on the same cached prefix without `<analysis>`.
            if response.stop_reason == StopReason::Length && !options.cancel.is_cancelled() {
                let mut concise_prompt = CONCISE_LENGTH_RETRY_PROMPT.to_string();
                append_custom_instructions(
                    &mut concise_prompt,
                    config.custom_instructions.as_deref(),
                );
                let mut retry_ctx = primary_ctx;
                if let Some(last) = retry_ctx.messages.last_mut() {
                    *last = Message::User(UserMessage::text(concise_prompt, now_ms()));
                }
                response = complete(provider, &model, &retry_ctx, options.clone()).await;
            } else {
                drop(primary_ctx);
            }

            // Fallback B (misbehaved tool call, empty summary, or persistent overflow): retry
            // with zero tools and a serialized plain-text view of only the folded interval.
            let needs_serialized_fallback = !options.cancel.is_cancelled()
                && ((response.stop_reason == StopReason::Error
                    && response
                        .error_message
                        .as_deref()
                        .is_some_and(is_context_overflow_error))
                    || has_tool_call_block(&response)
                    || (response.stop_reason != StopReason::Error
                        && response.stop_reason != StopReason::Aborted
                        && extract_summary_body(&response.text_output()).is_empty()));

            if needs_serialized_fallback
                && (!fallback_segments.is_empty() || previous_summary.is_some())
            {
                let mut drop_count = 0usize;
                for attempt in 0..3u8 {
                    if attempt > 0 {
                        let remaining = fallback_segments.len().saturating_sub(drop_count);
                        if remaining <= 1 {
                            break;
                        }
                        let step = (remaining / 2).max(1);
                        drop_count = (drop_count + step).min(fallback_segments.len() - 1);
                        details.partial_history_skipped = true;
                    }
                    let fallback_ctx = build_serialized_fallback_context(
                        &fallback_segments,
                        previous_summary.as_deref(),
                        config.custom_instructions.as_deref(),
                        drop_count,
                    );
                    response = complete(provider, &model, &fallback_ctx, options.clone()).await;
                    if response.stop_reason != StopReason::Error
                        || !response
                            .error_message
                            .as_deref()
                            .is_some_and(is_context_overflow_error)
                        || options.cancel.is_cancelled()
                    {
                        break;
                    }
                }
            }

            match response.stop_reason {
                StopReason::Error => {
                    return Err(SessionError::CompactionFailed(
                        response
                            .error_message
                            .unwrap_or_else(|| "provider returned error".into()),
                    ));
                }
                StopReason::Aborted => {
                    return Err(SessionError::CompactionFailed("compaction aborted".into()));
                }
                StopReason::Length => {
                    return Err(SessionError::CompactionFailed(
                        "compaction summary truncated by token limit".into(),
                    ));
                }
                _ => {}
            }

            if has_tool_call_block(&response) {
                return Err(SessionError::CompactionFailed(
                    "compaction model emitted tool calls instead of plain summary".into(),
                ));
            }

            let raw_summary = extract_summary_body(&response.text_output());
            if raw_summary.is_empty() {
                return Err(SessionError::CompactionFailed(
                    "compaction produced empty summary".into(),
                ));
            }

            let capped =
                cap_summary_length(&raw_summary, config.max_summary_chars, model.context_window);

            Ok(CompactionOutput {
                summary: capped,
                first_kept_entry_id,
                usage: Some(response.usage),
                details,
            })
        })
    }
}

fn truncate_middle_utf8(text: &str, max_bytes: usize) -> Option<String> {
    const MARKER: &str = "\n...[truncated for compaction]...\n";
    if text.len() <= max_bytes {
        return None;
    }
    if max_bytes <= MARKER.len() + 8 {
        let mut end = max_bytes.min(text.len());
        while end > 0 && !text.is_char_boundary(end) {
            end -= 1;
        }
        return Some(text[..end].to_string());
    }
    let budget = max_bytes - MARKER.len();
    let mut head_end = budget / 2;
    while head_end > 0 && !text.is_char_boundary(head_end) {
        head_end -= 1;
    }
    let tail_budget = budget - head_end;
    let mut tail_start = text.len().saturating_sub(tail_budget);
    while tail_start < text.len() && !text.is_char_boundary(tail_start) {
        tail_start += 1;
    }
    let mut out = String::with_capacity(head_end + MARKER.len() + (text.len() - tail_start));
    out.push_str(&text[..head_end]);
    out.push_str(MARKER);
    out.push_str(&text[tail_start..]);
    Some(out)
}

fn trim_transcript_for_overflow_compaction(ctx: &mut TranscriptContext, pass: u8) -> (bool, bool) {
    // Expected shape: [optional System, ...middle..., trailing summarization User].
    if ctx.messages.len() < 2 {
        return (false, false);
    }
    let has_leading_system = matches!(ctx.messages.first(), Some(Message::System(_)));
    let middle_start = usize::from(has_leading_system);
    let middle_end = ctx.messages.len().saturating_sub(1);
    if middle_start >= middle_end {
        return (false, false);
    }

    let (tool_cap, msg_cap, drop_num, drop_den) = match pass {
        0 => (4_000usize, 16_000usize, 1usize, 4usize),
        1 => (1_200, 4_000, 1, 2),
        _ => (400, 1_200, 3, 4),
    };

    let mut changed = false;
    let mut dropped_messages = false;

    for msg in &mut ctx.messages[middle_start..middle_end] {
        match msg {
            Message::ToolResult(tr) => {
                for part in &mut tr.content {
                    match part {
                        ContentPart::Text(t) => {
                            if let Some(shortened) = truncate_middle_utf8(&t.text, tool_cap) {
                                t.text = shortened;
                                changed = true;
                            }
                        }
                        ContentPart::Image(_) => {
                            *part = ContentPart::Text(TextContent::plain(
                                "[image omitted for compaction; prior conclusions remain valid]",
                            ));
                            changed = true;
                        }
                    }
                }
            }
            Message::User(u) => {
                for part in &mut u.content {
                    match part {
                        ContentPart::Text(t) => {
                            if let Some(shortened) = truncate_middle_utf8(&t.text, msg_cap) {
                                t.text = shortened;
                                changed = true;
                            }
                        }
                        ContentPart::Image(_) => {
                            *part = ContentPart::Text(TextContent::plain(
                                "[image omitted for compaction; prior conclusions remain valid]",
                            ));
                            changed = true;
                        }
                    }
                }
            }
            Message::Assistant(a) => {
                for block in &mut a.content {
                    match block {
                        AssistantBlock::Text(t) => {
                            if let Some(shortened) = truncate_middle_utf8(&t.text, msg_cap) {
                                t.text = shortened;
                                changed = true;
                            }
                        }
                        AssistantBlock::Thinking(th) => {
                            if let Some(shortened) = truncate_middle_utf8(&th.thinking, tool_cap) {
                                th.thinking = shortened;
                                changed = true;
                            }
                        }
                        _ => {}
                    }
                }
            }
            Message::System(_) => {}
        }
    }

    let middle_len = middle_end - middle_start;
    if middle_len > 1 {
        let target_drop = ((middle_len * drop_num) / drop_den).max(1);
        let mut drop_end = (middle_start + target_drop).min(middle_end - 1);
        // Never leave orphaned ToolResult messages at the front of the kept middle slice.
        while drop_end < middle_end - 1 && matches!(ctx.messages[drop_end], Message::ToolResult(_))
        {
            drop_end += 1;
        }
        if drop_end > middle_start {
            ctx.messages.drain(middle_start..drop_end);
            changed = true;
            dropped_messages = true;
        }
    }

    (changed, dropped_messages)
}
