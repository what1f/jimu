use crate::error::SessionError;
use crate::manager::SessionManager;
use crate::types::{SessionEntry, SessionEntryPayload, now_ms};
use jimu_agent::{AgentMessage, AgentMiddleware, FinishTurnCtx, TurnDecision};
use jimu_ai::{
    AssistantBlock, BoxFuture, CancelToken, ContentPart, Message, Model, SimpleStreamOptions,
    StopReason, StreamProvider, TranscriptContext, Usage, UserMessage, complete,
    is_context_overflow_error,
};
use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

/// Fixed token estimate per image content part (excludes raw base64 bytes).
pub const IMAGE_TOKEN_ESTIMATE: u64 = 1_200;

/// Default maximum character length for a persisted compaction summary.
pub const DEFAULT_MAX_SUMMARY_CHARS: usize = 24_000;

/// Default ceiling reserved for compaction summary output tokens.
pub const MAX_AUTO_RESERVE_TOKENS: u32 = 20_000;

/// Default safety buffer reserved for per-step tool-output deltas and token estimation drift.
pub const DEFAULT_AUTOCOMPACT_BUFFER_TOKENS: u32 = 13_000;

/// Maximum consecutive proactive auto-compaction failures before the circuit breaker trips.
pub const MAX_CONSECUTIVE_AUTOCOMPACT_FAILURES: u32 = 3;

/// Default recent token budget kept verbatim across compaction boundaries.
pub const DEFAULT_KEEP_RECENT_TOKENS: u64 = 20_000;

const INITIAL_SUMMARIZATION_PROMPT: &str = "\
STOP and do NOT call any tools. Respond with plain text only.

Create a concise, structured checkpoint summary of the conversation above so another assistant turn can seamlessly continue the work.

Use this exact structure:
## Goal
[What the user is trying to accomplish]

## Constraints & Preferences
- [Requirements or preferences mentioned, or \"(none)\"]

## Progress
### Done
- [Completed tasks/changes]
### In Progress
- [Ongoing work]

## Key Decisions
- [Important decisions and rationale]

## Next Steps
1. [Immediate next actions]

## Critical Context
- [Exact file paths, identifiers, error messages, or values needed to continue]

Keep each section concise and factual.";

const UPDATE_SUMMARIZATION_PROMPT: &str = "\
STOP and do NOT call any tools. Respond with plain text only.

Update and fold the existing <compaction-summary> from earlier in the conversation together with all new messages since then into ONE single, self-contained checkpoint summary. Do not repeat or stack multiple summaries.

Use this exact structure:
## Goal
[Preserve existing goals and include any new ones]

## Constraints & Preferences
- [Preserve relevant constraints and add any newly discovered ones]

## Progress
### Done
- [Previously completed and newly completed items]
### In Progress
- [Current work]

## Key Decisions
- [Consolidated decisions and rationale]

## Next Steps
1. [Updated next actions]

## Critical Context
- [Exact file paths, identifiers, error messages, or values needed to continue]

Keep each section concise and factual.";

/// Compaction policy knobs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompactionConfig {
    /// Whether auto-compaction is enabled.
    pub enabled: bool,
    /// Optional explicit output reserve tokens (e.g. `Some(33_000)`).
    /// When `None`, derived as `min(model.max_output_tokens, 20_000) + 13_000`
    /// (treating `max_output_tokens == 0` as `20_000`, i.e. `33_000` by default).
    pub compaction_reserve_tokens: Option<u32>,
    /// Target token budget of recent turns to retain verbatim after the compaction checkpoint.
    pub keep_recent_tokens: u64,
    /// Upper bound on stored summary string length (further bounded by `model.context_window`).
    pub max_summary_chars: usize,
    /// Optional extra instructions appended to the summarization prompt.
    pub custom_instructions: Option<String>,
}

impl Default for CompactionConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            compaction_reserve_tokens: None,
            keep_recent_tokens: DEFAULT_KEEP_RECENT_TOKENS,
            max_summary_chars: DEFAULT_MAX_SUMMARY_CHARS,
            custom_instructions: None,
        }
    }
}

/// Breakdown of estimated context token usage.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ContextTokenEstimate {
    /// Total estimated tokens for the next turn.
    pub total_tokens: u64,
    /// Prompt tokens reported by the latest valid assistant turn (`input + cache_read + cache_write`).
    pub reported_tokens: u64,
    /// Locally estimated tokens for messages appended after the latest valid assistant turn.
    pub trailing_tokens: u64,
    /// Index of the assistant message whose reported usage anchored this estimate, if any.
    pub last_usage_index: Option<usize>,
}

fn chars_to_tokens(chars: usize) -> u64 {
    (chars as u64).div_ceil(4)
}

/// Estimate tokens for a slice of [`ContentPart`]s, counting each image as a fixed
/// [`IMAGE_TOKEN_ESTIMATE`] (`1_200`) and excluding raw base64 `ImageContent.data`.
pub fn estimate_content_parts_tokens(parts: &[ContentPart]) -> u64 {
    let mut text_chars: usize = 0;
    let mut image_tokens: u64 = 0;
    for part in parts {
        match part {
            ContentPart::Text(t) => text_chars = text_chars.saturating_add(t.text.len()),
            ContentPart::Image(_) => {
                image_tokens = image_tokens.saturating_add(IMAGE_TOKEN_ESTIMATE)
            }
        }
    }
    chars_to_tokens(text_chars).saturating_add(image_tokens)
}

/// Estimate tokens for a single [`Message`] (`chars / 4`, excluding base64 image data).
pub fn estimate_message_tokens(msg: &Message) -> u64 {
    match msg {
        Message::System(sys) => {
            let mut chars = sys.content.len();
            for (_, sec) in &sys.sections {
                if let Some(text) = sec {
                    chars = chars.saturating_add(text.len());
                }
            }
            if !sys.tools_added.is_empty()
                && let Ok(serialized) = serde_json::to_string(&sys.tools_added)
            {
                chars = chars.saturating_add(serialized.len());
            }
            chars_to_tokens(chars)
        }
        Message::User(user) => estimate_content_parts_tokens(&user.content),
        Message::Assistant(assistant) => {
            let mut chars: usize = 0;
            for block in &assistant.content {
                match block {
                    AssistantBlock::Provider(p) => {
                        chars = chars
                            .saturating_add(jimu_ai::transform::provider_bytes(&p.data) as usize)
                    }
                    AssistantBlock::Text(t) => chars = chars.saturating_add(t.text.len()),
                    AssistantBlock::Thinking(th) => chars = chars.saturating_add(th.thinking.len()),
                    AssistantBlock::ToolCall(tc) => {
                        chars = chars.saturating_add(tc.name.len());
                        if let Ok(args_json) = serde_json::to_string(&tc.arguments) {
                            chars = chars.saturating_add(args_json.len());
                        }
                    }
                }
            }
            chars_to_tokens(chars)
        }
        Message::ToolResult(tr) => estimate_content_parts_tokens(&tr.content),
    }
}

/// Estimate tokens for an [`AgentMessage`].
pub fn estimate_agent_message_tokens(msg: &AgentMessage) -> u64 {
    match msg {
        AgentMessage::Llm(m) => estimate_message_tokens(m),
        AgentMessage::Custom {
            content,
            include_in_llm: true,
            ..
        } => estimate_content_parts_tokens(content),
        AgentMessage::Custom {
            include_in_llm: false,
            ..
        } => 0,
    }
}

/// Estimate context tokens for a reconstructed message list.
///
/// Prefers the last valid assistant turn's reported `usage.input + usage.cache_read + usage.cache_write`
/// plus that assistant message's output tokens and locally estimated tokens of messages appended
/// after that assistant turn.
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
                // `total_tokens` already encompasses both prompt and output tokens when prompt
                // fields were not broken out separately.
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

/// Snapshot of current context-window usage for UI meters and diagnostics.
///
/// Follows the post-compaction accuracy rule: after a compaction checkpoint, `tokens` and
/// `percent` remain `None` until a subsequent assistant turn reports fresh provider usage,
/// while `estimated_tokens` always reflects the local heuristic over the active branch.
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
///
/// Defaults to `min(model.max_output_tokens, MAX_AUTO_RESERVE_TOKENS) + DEFAULT_AUTOCOMPACT_BUFFER_TOKENS`
/// (with `max_output_tokens == 0` treated as `MAX_AUTO_RESERVE_TOKENS`), matching the dual-margin
/// budget of summary output ceiling (20k) + per-step safety buffer (13k).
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

/// Compute the auto-compaction trigger threshold:
/// `max(context_window.saturating_sub(reserve), context_window / 2)`.
pub fn compaction_threshold(context_window: u32, reserve_tokens: u32) -> u64 {
    let cw = u64::from(context_window);
    let res = u64::from(reserve_tokens);
    cw.saturating_sub(res).max(cw / 2)
}

/// Return `true` when estimated context tokens meet or exceed the compaction threshold.
pub fn should_compact(estimated_tokens: u64, model: &Model, config: &CompactionConfig) -> bool {
    if !config.enabled || model.context_window == 0 {
        return false;
    }
    let reserve = effective_reserve_tokens(model, config);
    let threshold = compaction_threshold(model.context_window, reserve);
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

/// Select `first_kept_entry_id` from active branch entries after the latest compaction.
///
/// Only cuts at turn-start boundaries (user messages) so tool calls and their tool results are
/// never orphaned. Returns an empty string when no pre-compaction entries should be kept.
pub(crate) fn select_first_kept_entry_id(
    branch_entries: &[SessionEntry],
    keep_recent_tokens: u64,
) -> String {
    let start_idx = branch_entries
        .iter()
        .rposition(|e| matches!(e.payload, SessionEntryPayload::Compaction { .. }))
        .map(|i| i + 1)
        .unwrap_or(0);

    let slice = &branch_entries[start_idx..];
    if slice.is_empty() || keep_recent_tokens == 0 {
        return String::new();
    }

    // Collect indices (relative to `slice`) that are clean turn starts (User message)
    // and that actually drop at least one earlier message entry.
    let mut seen_message = false;
    let mut cut_candidates: Vec<usize> = Vec::new();
    for (rel_idx, entry) in slice.iter().enumerate() {
        let is_user_msg = matches!(
            &entry.payload,
            SessionEntryPayload::Message {
                message: AgentMessage::Llm(Message::User(_))
            }
        );
        if is_user_msg && seen_message {
            cut_candidates.push(rel_idx);
        }
        if matches!(
            &entry.payload,
            SessionEntryPayload::Message { .. } | SessionEntryPayload::ContextBlock { .. }
        ) {
            seen_message = true;
        }
    }

    if cut_candidates.is_empty() {
        return String::new();
    }

    // Walk backwards accumulating tokens until `keep_recent_tokens` is reached.
    let mut accumulated: u64 = 0;
    let mut chosen_rel: Option<usize> = None;
    let mut exceeded = false;
    for rel_idx in (0..slice.len()).rev() {
        let entry_tokens = match &slice[rel_idx].payload {
            SessionEntryPayload::Message { message } => estimate_agent_message_tokens(message),
            SessionEntryPayload::ContextBlock { name, text, .. } => {
                chars_to_tokens(name.len() + text.len() + 40)
            }
            _ => 0,
        };
        accumulated = accumulated.saturating_add(entry_tokens);
        if accumulated > keep_recent_tokens {
            exceeded = true;
            // Including `rel_idx` exceeds `keep_recent_tokens`, so pick the earliest valid
            // turn-start cut candidate strictly after `rel_idx`.
            chosen_rel = cut_candidates.iter().copied().find(|&cand| cand > rel_idx);
            break;
        }
        if accumulated == keep_recent_tokens {
            exceeded = true;
            // Including `rel_idx` fits exactly within `keep_recent_tokens`.
            chosen_rel = cut_candidates.iter().copied().find(|&cand| cand >= rel_idx);
            break;
        }
    }

    if exceeded {
        return match chosen_rel {
            Some(rel) => slice[rel].id.clone(),
            None => String::new(),
        };
    }

    // If the whole slice fit inside `keep_recent_tokens`, still compact at least up to the last
    // turn boundary if available, otherwise keep nothing so compaction always makes progress.
    let rel = *cut_candidates.last().unwrap();
    slice[rel].id.clone()
}

/// Input passed to a [`CompactionStrategy`].
#[derive(Debug, Clone)]
pub struct CompactionInput {
    pub model: Model,
    /// Exact current `TranscriptContext` prefix (exact `SystemBaseline` + resident tools + messages).
    pub transcript: TranscriptContext,
    /// Active branch entries (root -> leaf) prior to compaction.
    pub branch_entries: Vec<SessionEntry>,
    /// Previous compaction summary on the active branch, if any (for folding).
    pub previous_summary: Option<String>,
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
}

/// Persisted result returned after committing a compaction entry to [`crate::SessionManager`].
#[derive(Debug, Clone, PartialEq)]
pub struct CompactionResult {
    pub entry_id: String,
    pub summary: String,
    pub first_kept_entry_id: String,
    pub tokens_before: u64,
    pub usage: Option<Usage>,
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
            let est = estimate_context_tokens(&ctx.snapshot.messages);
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

/// Default prefix-cache-preserving compaction strategy.
///
/// Reuses the exact current `TranscriptContext` prefix (system prompt + resident tools + prior
/// messages) and appends one trailing summarization `UserMessage`, enabling 100% prompt cache hits.
#[derive(Debug, Default, Clone, Copy)]
pub struct DefaultCompactionStrategy;

impl CompactionStrategy for DefaultCompactionStrategy {
    fn compact<'a>(
        &'a self,
        provider: &'a dyn StreamProvider,
        input: CompactionInput,
    ) -> BoxFuture<'a, Result<CompactionOutput, SessionError>> {
        Box::pin(async move {
            let mut prompt = if input.previous_summary.is_some() {
                UPDATE_SUMMARIZATION_PROMPT.to_string()
            } else {
                INITIAL_SUMMARIZATION_PROMPT.to_string()
            };
            if let Some(extra) = input
                .config
                .custom_instructions
                .as_deref()
                .filter(|s| !s.trim().is_empty())
            {
                prompt.push_str("\n\nAdditional instructions:\n");
                prompt.push_str(extra);
            }

            // Preserve exact leading SystemMessage, resident tools, and all prior messages byte-for-byte.
            let mut ctx = input.transcript;
            ctx.messages
                .push(Message::User(UserMessage::text(prompt, now_ms())));

            let mut response = complete(provider, &input.model, &ctx, input.options.clone()).await;

            // If the transcript already exceeded the provider's hard context limit (reactive
            // compaction recovery), progressively trim a working copy of the middle conversation
            // while keeping the leading SystemMessage and trailing summarization prompt intact.
            if response.stop_reason == StopReason::Error
                && response
                    .error_message
                    .as_deref()
                    .is_some_and(is_context_overflow_error)
                && !input.options.cancel.is_cancelled()
            {
                let mut trimmed = ctx;
                for pass in 0..3u8 {
                    if !trim_transcript_for_overflow_compaction(&mut trimmed, pass) {
                        break;
                    }
                    response =
                        complete(provider, &input.model, &trimmed, input.options.clone()).await;
                    if response.stop_reason != StopReason::Error
                        || !response
                            .error_message
                            .as_deref()
                            .is_some_and(is_context_overflow_error)
                        || input.options.cancel.is_cancelled()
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

            let raw_summary = response.text_output().trim().to_string();
            if raw_summary.is_empty() {
                return Err(SessionError::CompactionFailed(
                    "compaction produced empty summary".into(),
                ));
            }

            let capped = cap_summary_length(
                &raw_summary,
                input.config.max_summary_chars,
                input.model.context_window,
            );

            Ok(CompactionOutput {
                summary: capped,
                first_kept_entry_id: input.first_kept_entry_id,
                usage: Some(response.usage),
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

fn trim_transcript_for_overflow_compaction(ctx: &mut TranscriptContext, pass: u8) -> bool {
    // Expected shape: [optional System, ...middle..., trailing summarization User].
    if ctx.messages.len() < 2 {
        return false;
    }
    let has_leading_system = matches!(ctx.messages.first(), Some(Message::System(_)));
    let middle_start = usize::from(has_leading_system);
    let middle_end = ctx.messages.len().saturating_sub(1);
    if middle_start >= middle_end {
        return false;
    }

    let (tool_cap, msg_cap, drop_num, drop_den) = match pass {
        0 => (4_000usize, 16_000usize, 1usize, 4usize),
        1 => (1_200, 4_000, 1, 2),
        _ => (400, 1_200, 3, 4),
    };

    let mut changed = false;

    for msg in &mut ctx.messages[middle_start..middle_end] {
        match msg {
            Message::ToolResult(tr) => {
                for part in &mut tr.content {
                    if let ContentPart::Text(t) = part
                        && let Some(shortened) = truncate_middle_utf8(&t.text, tool_cap)
                    {
                        t.text = shortened;
                        changed = true;
                    }
                }
            }
            Message::User(u) => {
                for part in &mut u.content {
                    if let ContentPart::Text(t) = part
                        && let Some(shortened) = truncate_middle_utf8(&t.text, msg_cap)
                    {
                        t.text = shortened;
                        changed = true;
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
        }
    }

    changed
}
