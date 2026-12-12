use jimu_agent::AgentMessage;
use jimu_ai::{
    ApiKind, AssistantBlock, Message, Model, ModelCompat, ModelCost, SystemMessage, ThinkingLevel,
    ToolDefinition, TranscriptContext, Usage, UserMessage,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::time::{SystemTime, UNIX_EPOCH};

/// Current JSONL session format version.
pub const CURRENT_SESSION_VERSION: u32 = 1;

pub(crate) fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn is_safe_persisted_base_url(raw: &str) -> bool {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed
            .chars()
            .any(|c| matches!(c, '?' | '#') || c.is_whitespace() || c.is_control())
    {
        return false;
    }
    let Some((scheme, rest)) = trimmed.split_once("://") else {
        return false;
    };
    if !(scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https")) {
        return false;
    }
    let (authority, _) = rest.split_once('/').unwrap_or((rest, ""));
    !authority.is_empty()
        && !authority.starts_with(':')
        && !authority.contains('@')
        && !authority.contains('\\')
}

fn parse_http_origin(raw: &str) -> Option<(String, String, u16)> {
    let trimmed = raw.trim();
    let (scheme, rest) = trimmed.split_once("://")?;
    let scheme_lower = scheme.to_ascii_lowercase();
    let default_port = match scheme_lower.as_str() {
        "http" => 80u16,
        "https" => 443u16,
        _ => return None,
    };
    let (authority, _) = rest.split_once('/').unwrap_or((rest, ""));
    let authority = authority.split_once('?').map_or(authority, |(a, _)| a);
    let authority = authority.split_once('#').map_or(authority, |(a, _)| a);
    if authority.is_empty() || authority.contains('@') {
        return None;
    }
    let (host, port) = if let Some(after_bracket) = authority.strip_prefix('[') {
        let (ipv6, tail) = after_bracket.split_once(']')?;
        let port = if tail.is_empty() {
            default_port
        } else {
            let p = tail.strip_prefix(':')?;
            p.parse::<u16>().ok()?
        };
        (format!("[{}]", ipv6.to_ascii_lowercase()), port)
    } else if let Some((h, p)) = authority.rsplit_once(':') {
        if h.contains(':') {
            return None;
        }
        (h.to_ascii_lowercase(), p.parse::<u16>().ok()?)
    } else {
        (authority.to_ascii_lowercase(), default_port)
    };
    if host.is_empty() {
        return None;
    }
    Some((scheme_lower, host, port))
}

fn same_http_origin(a: &str, b: &str) -> bool {
    parse_http_origin(a)
        .zip(parse_http_origin(b))
        .is_some_and(|(a, b)| a == b)
}

/// Non-secret model routing metadata persisted in [`SessionHeader`] and
/// [`SessionEntryPayload::ModelChange`] so cross-mode restores and branch forks always recover the
/// exact model endpoint and configuration without ever storing API keys, auth headers, or URL
/// credentials.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionModelMetadata {
    pub provider: String,
    pub model_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api: Option<ApiKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supports_images: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supports_reasoning: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost: Option<ModelCost>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub server_tools: Vec<Map<String, Value>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compat: Option<ModelCompat>,
}

impl SessionModelMetadata {
    /// Construct non-secret metadata from a [`Model`]. Unsafe URLs (credentials, query strings,
    /// fragments, or non-HTTP schemes) are omitted so secrets are never persisted.
    pub fn from_model(model: &Model) -> Self {
        let base_url = (!model.base_url.is_empty() && is_safe_persisted_base_url(&model.base_url))
            .then(|| model.base_url.clone());
        let name = (!model.name.is_empty() && model.name != model.id).then(|| model.name.clone());
        let cost = (model.cost != ModelCost::default()).then(|| model.cost.clone());
        Self {
            provider: model.provider.clone(),
            model_id: model.id.clone(),
            name,
            api: Some(model.api.clone()),
            base_url,
            context_window: Some(model.context_window),
            max_output_tokens: Some(model.max_output_tokens),
            supports_images: Some(model.supports_images),
            supports_reasoning: Some(model.supports_reasoning),
            cost,
            server_tools: model.server_tools.clone(),
            compat: model.compat.clone(),
        }
    }

    /// Reconstruct a full [`Model`] when complete non-secret routing (`api` and `base_url`) is
    /// present; returns `None` for legacy bare `(provider, model_id)` records.
    pub fn to_full_model(&self) -> Option<Model> {
        let base_url = self
            .base_url
            .clone()
            .filter(|url| is_safe_persisted_base_url(url))?;
        self.to_model_with_base_url(base_url)
    }

    /// Reconstruct a [`Model`] when `api` is recorded, using `fallback_base_url` only if no
    /// `base_url` was stored (never bypassing validation when an unsafe `base_url` is present).
    pub fn to_model_with_fallback_base_url(&self, fallback_base_url: String) -> Option<Model> {
        let base_url = match self.base_url.as_deref() {
            Some(url) if is_safe_persisted_base_url(url) => url.to_owned(),
            Some(_) => return None,
            None => fallback_base_url,
        };
        self.to_model_with_base_url(base_url)
    }

    /// Merge persisted session metadata with a host-configured [`Model`] (e.g. from `ProviderStore`)
    /// so resume matches fresh session creation:
    /// - When `configured` shares `(provider, id)`, `api`, and `base_url` origin, starts from
    ///   `configured` (preserving host headers and defaults) and overlays session-recorded
    ///   `base_url`, capabilities, `name`, `cost`, `compat`, and `server_tools`.
    /// - Otherwise, starts from `to_full_model()` (never leaking host `headers` across origins or
    ///   APIs), preserving `configured.name` if `(provider, id)` matches and no custom name was
    ///   persisted.
    /// - For bare legacy records without full routing, returns `configured` with any persisted
    ///   overrides applied.
    pub fn merge_with_configured(&self, configured: &Model) -> Model {
        let Some(mut recorded) = self.to_full_model() else {
            let mut merged = configured.clone();
            self.apply_non_routing_overrides(&mut merged);
            return merged;
        };

        let same_identity =
            configured.provider == recorded.provider && configured.id == recorded.id;
        let same_endpoint = same_identity
            && configured.api == recorded.api
            && same_http_origin(&recorded.base_url, &configured.base_url);

        if same_endpoint {
            let mut merged = configured.clone();
            merged.base_url = recorded.base_url;
            self.apply_non_routing_overrides(&mut merged);
            merged
        } else {
            if same_identity
                && self.name.as_deref().filter(|n| !n.is_empty()).is_none()
                && !configured.name.is_empty()
            {
                recorded.name = configured.name.clone();
            }
            recorded
        }
    }

    /// Resolve persisted metadata into a runnable [`Model`] using an optional host-configured model.
    pub fn resolve_model(&self, configured: Option<&Model>) -> Option<Model> {
        match configured {
            Some(cfg) => Some(self.merge_with_configured(cfg)),
            None => self.to_full_model(),
        }
    }

    fn apply_non_routing_overrides(&self, target: &mut Model) {
        if let Some(name) = self.name.as_deref().filter(|n| !n.is_empty()) {
            target.name = name.to_owned();
        }
        if let Some(cw) = self.context_window {
            target.context_window = cw;
        }
        if let Some(mot) = self.max_output_tokens {
            target.max_output_tokens = mot;
        }
        if let Some(img) = self.supports_images {
            target.supports_images = img;
        }
        if let Some(reas) = self.supports_reasoning {
            target.supports_reasoning = reas;
        }
        if let Some(cost) = &self.cost {
            target.cost = cost.clone();
        }
        if let Some(compat) = &self.compat {
            target.compat = Some(compat.clone());
        }
        if !self.server_tools.is_empty() {
            target.server_tools = self.server_tools.clone();
        }
    }

    fn to_model_with_base_url(&self, base_url: String) -> Option<Model> {
        let api = self.api.clone()?;
        Some(Model {
            id: self.model_id.clone(),
            name: self
                .name
                .clone()
                .filter(|n| !n.is_empty())
                .unwrap_or_else(|| self.model_id.clone()),
            api,
            provider: self.provider.clone(),
            base_url,
            supports_reasoning: self.supports_reasoning.unwrap_or(false),
            supports_images: self.supports_images.unwrap_or(false),
            context_window: self.context_window.unwrap_or(128_000),
            max_output_tokens: self.max_output_tokens.unwrap_or(8_192),
            cost: self.cost.clone().unwrap_or_default(),
            headers: Vec::new(),
            server_tools: self.server_tools.clone(),
            compat: self.compat.clone(),
        })
    }
}

/// First line in a JSONL session file describing session metadata shared across all branches.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionHeader {
    pub version: u32,
    pub id: String,
    pub created_at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_session: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub initial_model: Option<SessionModelMetadata>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub initial_thinking: Option<ThinkingLevel>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub initial_fast: Option<bool>,
}

/// Append-only node in the session entry tree.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionEntry {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<String>,
    pub timestamp: u64,
    #[serde(flatten)]
    pub payload: SessionEntryPayload,
}

/// Typed payload stored inside each [`SessionEntry`].
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SessionEntryPayload {
    /// Locks initial base system instructions and resident tool definition order at index 0.
    SystemBaseline {
        system_prompt: String,
        #[serde(default)]
        tools: Vec<ToolDefinition>,
    },
    /// Conversation message (`User`, `Assistant`, `ToolResult`, or `AgentMessage::Custom`).
    Message { message: AgentMessage },
    /// Named context block rendered into the LLM transcript as `<system-reminder name="...">`.
    ContextBlock {
        name: String,
        text: String,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        ephemeral: bool,
    },
    /// Model switch recorded on the active branch (optionally carrying complete non-secret routing).
    ModelChange {
        provider: String,
        model_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        api: Option<ApiKind>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        base_url: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        context_window: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_output_tokens: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        supports_images: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        supports_reasoning: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cost: Option<ModelCost>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        server_tools: Vec<Map<String, Value>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        compat: Option<ModelCompat>,
    },
    /// Reasoning / fast-mode change recorded on the active branch.
    ThinkingChange { level: ThinkingLevel, fast: bool },
    /// Context compaction checkpoint replacing earlier turns with a bounded summary.
    Compaction {
        summary: String,
        first_kept_entry_id: String,
        tokens_before: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        usage: Option<Usage>,
        #[serde(default, skip_serializing_if = "CompactionDetails::is_empty")]
        details: CompactionDetails,
    },
    /// Display name assigned to the session (not sent to the LLM).
    SessionInfo { name: String },
    /// Arbitrary host/extension metadata (not sent directly to the LLM).
    Custom { custom_type: String, data: Value },
}

impl SessionEntryPayload {
    /// Construct a [`SessionEntryPayload::ModelChange`] from complete [`SessionModelMetadata`].
    pub fn model_change(metadata: SessionModelMetadata) -> Self {
        Self::ModelChange {
            provider: metadata.provider,
            model_id: metadata.model_id,
            name: metadata.name,
            api: metadata.api,
            base_url: metadata.base_url,
            context_window: metadata.context_window,
            max_output_tokens: metadata.max_output_tokens,
            supports_images: metadata.supports_images,
            supports_reasoning: metadata.supports_reasoning,
            cost: metadata.cost,
            server_tools: metadata.server_tools,
            compat: metadata.compat,
        }
    }

    /// Extract [`SessionModelMetadata`] when this payload is a `ModelChange`.
    pub fn model_change_metadata(&self) -> Option<SessionModelMetadata> {
        match self {
            Self::ModelChange {
                provider,
                model_id,
                name,
                api,
                base_url,
                context_window,
                max_output_tokens,
                supports_images,
                supports_reasoning,
                cost,
                server_tools,
                compat,
            } => Some(SessionModelMetadata {
                provider: provider.clone(),
                model_id: model_id.clone(),
                name: name.clone(),
                api: api.clone(),
                base_url: base_url.clone(),
                context_window: *context_window,
                max_output_tokens: *max_output_tokens,
                supports_images: *supports_images,
                supports_reasoning: *supports_reasoning,
                cost: cost.clone(),
                server_tools: server_tools.clone(),
                compat: compat.clone(),
            }),
            _ => None,
        }
    }
}

/// Cumulative token and cost usage attributed to a single model within a session tree.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct ModelUsageSummary {
    pub model_id: String,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_input_tokens: u64,
    pub cache_creation_input_tokens: u64,
    pub cost_usd: f64,
}

/// Aggregated session usage: tree-wide cumulative totals + per-model breakdown, alongside
/// active-branch latest-turn usage and active model.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct SessionUsageSummary {
    pub total_input_tokens: u64,
    pub total_output_tokens: u64,
    pub total_cache_read_input_tokens: u64,
    pub total_cache_creation_input_tokens: u64,
    pub total_cost_usd: f64,
    pub last_input_tokens: u64,
    pub last_output_tokens: u64,
    pub last_cache_read_input_tokens: u64,
    pub last_cache_creation_input_tokens: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_model: Option<String>,
    pub by_model: Vec<ModelUsageSummary>,
}

/// Tree representation of all branches in a session (returned by [`crate::SessionManager::tree`]).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionTreeNode {
    pub entry: SessionEntry,
    pub children: Vec<SessionTreeNode>,
}

/// Deterministic metadata accumulated across compaction checkpoints.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompactionDetails {
    /// Unique file paths read (and not modified) across compacted turns, ordered oldest -> newest.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub read_files: Vec<String>,
    /// Unique file paths written or edited across compacted turns, ordered oldest -> newest.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub modified_files: Vec<String>,
    /// Verbatim non-meta user prompts from compacted turns, accumulated within budget.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub user_messages: Vec<String>,
    /// Set when reactive overflow recovery had to drop early turns before summarizing.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub partial_history_skipped: bool,
    /// Optional on-disk transcript log path for on-demand lookup via file-reading tools.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transcript_path: Option<String>,
}

impl CompactionDetails {
    pub fn is_empty(&self) -> bool {
        self.read_files.is_empty()
            && self.modified_files.is_empty()
            && self.user_messages.is_empty()
            && !self.partial_history_skipped
            && self.transcript_path.is_none()
    }
}

/// Metadata for the latest compaction checkpoint active on a reconstructed branch.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CompactionCheckpoint {
    pub entry_id: String,
    pub summary: String,
    pub first_kept_entry_id: String,
    pub tokens_before: u64,
    pub usage: Option<Usage>,
    #[serde(default, skip_serializing_if = "CompactionDetails::is_empty")]
    pub details: CompactionDetails,
}

/// Result of walking root -> active leaf and replaying compaction + baseline invariants.
#[derive(Debug, Clone, PartialEq)]
pub struct ReconstructedContext {
    pub system_prompt: String,
    pub tools: Vec<ToolDefinition>,
    pub messages: Vec<AgentMessage>,
    pub model: Option<(String, String)>,
    pub model_metadata: Option<SessionModelMetadata>,
    pub thinking: Option<(ThinkingLevel, bool)>,
    pub latest_compaction: Option<CompactionCheckpoint>,
    /// Named context blocks currently visible in the reconstructed transcript (after latest compaction).
    pub visible_context_blocks: BTreeMap<String, String>,
    /// All named context blocks ever set along the branch (including those predating compaction).
    pub all_branch_context_blocks: BTreeMap<String, String>,
}

impl ReconstructedContext {
    /// Convert this reconstructed session state into a wire-ready [`TranscriptContext`].
    pub fn to_transcript_context(&self) -> TranscriptContext {
        jimu_agent::default_convert_to_llm(&self.system_prompt, &self.tools, &self.messages)
    }
}

/// One item yielded while streaming the full display transcript of the active branch
/// (including pre-compaction messages and compaction checkpoints).
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone)]
pub enum BranchTranscriptItem {
    Message(AgentMessage),
    Compaction {
        summary: String,
        tokens_before: u64,
        timestamp: u64,
    },
}

/// Events emitted by [`crate::SessionManager`].
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SessionEvent {
    EntryAppended {
        entry: SessionEntry,
    },
    ContextAppended {
        name: String,
        text: String,
    },
    CompactionStart {
        tokens_before: u64,
    },
    CompactionEnd {
        summary: String,
        tokens_before: u64,
        first_kept_entry_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        usage: Option<Usage>,
    },
    Forked {
        from_leaf_id: Option<String>,
        to_leaf_id: String,
    },
}

/// Format a named context block into the canonical `<system-reminder>` tag.
/// Normalize a user-supplied session display name by collapsing runs of whitespace.
/// Returns `None` when the resulting name is empty.
pub fn normalize_session_name(raw: &str) -> Option<String> {
    let normalized = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    (!normalized.is_empty()).then_some(normalized)
}

pub fn format_context_block(name: &str, text: &str) -> String {
    format!("<system-reminder name=\"{name}\">\n{text}\n</system-reminder>")
}

/// Render a `ContextBlock` entry as a user message for the LLM transcript.
pub fn context_block_to_agent_message(name: &str, text: &str, timestamp: u64) -> AgentMessage {
    AgentMessage::Llm(Message::User(UserMessage::meta_text(
        format_context_block(name, text),
        timestamp,
    )))
}

/// Render a `Compaction` summary checkpoint as a user message for the LLM transcript.
pub fn compaction_summary_to_agent_message(
    summary: &str,
    details: &CompactionDetails,
    has_kept_tail: bool,
    timestamp: u64,
) -> AgentMessage {
    let mut body = String::with_capacity(summary.len() + 512);
    body.push_str("<compaction-summary>\nThe following is a checkpoint summary of earlier turns in this conversation:\n\n");
    body.push_str(summary);

    if details.partial_history_skipped {
        body.push_str(
            "\n\nNote: Some earlier turns were skipped due to context overflow. Do not guess omitted details; read the relevant files or ask the user if needed.",
        );
    }

    if !details.user_messages.is_empty() {
        body.push_str("\n\n<user-messages>\n");
        for (idx, msg) in details.user_messages.iter().enumerate() {
            if idx > 0 {
                body.push('\n');
            }
            body.push_str(&format!("{}. {msg}", idx + 1));
        }
        body.push_str("\n</user-messages>");
    }

    if !details.modified_files.is_empty() {
        body.push_str("\n\n<modified-files>\n");
        body.push_str(&details.modified_files.join("\n"));
        body.push_str("\n</modified-files>");
    }

    if !details.read_files.is_empty() {
        body.push_str("\n\n<read-files>\n");
        body.push_str(&details.read_files.join("\n"));
        body.push_str("\n</read-files>");
    }

    if let Some(path) = details.transcript_path.as_deref().filter(|p| !p.is_empty()) {
        body.push_str("\n\nFull pre-compaction transcript log (read on demand if exact earlier details are needed): ");
        body.push_str(path);
    }

    if has_kept_tail {
        body.push_str(
            "\n\nThe messages immediately following this summary are the most recent verbatim turns retained from before compaction. Continue directly from that live state without repeating already completed actions.",
        );
    }

    body.push_str("\n</compaction-summary>");
    AgentMessage::Llm(Message::User(UserMessage::meta_text(body, timestamp)))
}

/// Strip stale `AssistantBlock::Thinking` blocks from a retained pre-compaction message when
/// other assistant blocks are present.
pub fn strip_thinking_from_message(msg: AgentMessage) -> AgentMessage {
    match msg {
        AgentMessage::Llm(Message::Assistant(mut a)) => {
            let has_non_thinking = a
                .content
                .iter()
                .any(|b| !matches!(b, AssistantBlock::Thinking(_)));
            if has_non_thinking {
                a.content
                    .retain(|b| !matches!(b, AssistantBlock::Thinking(_)));
            }
            AgentMessage::Llm(Message::Assistant(a))
        }
        other => other,
    }
}

/// Build the leading `Message::System` from a `SystemBaseline`.
pub fn baseline_to_system_message(
    system_prompt: &str,
    tools: &[ToolDefinition],
    timestamp: u64,
) -> AgentMessage {
    AgentMessage::Llm(Message::System(SystemMessage {
        content: system_prompt.to_string(),
        sections: Vec::new(),
        tools_added: tools.to_vec(),
        tools_removed: Vec::new(),
        timestamp,
    }))
}

/// Convert entries returned by `SessionManager::flush_pending_context` to prompt messages and events.
pub fn prepare_flushed_prompt(
    flushed: Vec<SessionEntry>,
    user: AgentMessage,
) -> (Vec<AgentMessage>, usize, Vec<SessionEvent>) {
    let mut messages = Vec::with_capacity(flushed.len() + 1);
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
    let count = messages.len();
    messages.push(user);
    (messages, count, events)
}
