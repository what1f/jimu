use crate::compaction::{
    CompactionConfig, CompactionInput, CompactionOutput, CompactionResult, CompactionStrategy,
    ContextTokenEstimate, ContextUsage, DefaultCompactionStrategy, cap_summary_length,
    effective_compaction_threshold, estimate_agent_message_tokens,
    estimate_agent_message_tokens_without_thinking, estimate_context_tokens_for_model,
    estimate_server_tools_tokens, extract_compaction_details, select_first_kept_entry_id,
    should_compact,
};
use crate::error::SessionError;
use crate::store::{EntryLocation, MemorySessionStore, SessionStore};
use crate::types::{
    BranchTranscriptItem, CURRENT_SESSION_VERSION, CompactionCheckpoint, ModelUsageSummary,
    ReconstructedContext, SessionEntry, SessionEntryPayload, SessionEvent, SessionHeader,
    SessionModelMetadata, SessionTreeNode, SessionUsageSummary, baseline_to_system_message,
    compaction_summary_to_agent_message, context_block_to_agent_message, now_ms,
    strip_thinking_from_message,
};
use jimu_agent::AgentMessage;
use jimu_ai::{
    ContentPart, Message, Model, SimpleStreamOptions, StopReason, StreamProvider, TextContent,
    ThinkingLevel, ToolDefinition, Usage, UserMessage,
};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use uuid::Uuid;

/// Identifier returned by [`SessionManager::subscribe`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SessionSubscriptionId(u64);

type SessionListener = Arc<dyn Fn(&SessionEvent) + Send + Sync>;

/// Prepared snapshot for executing compaction asynchronously without holding a mutex on
/// [`SessionManager`].
#[derive(Clone)]
pub struct PreparedCompaction {
    pub input: CompactionInput,
    pub strategy: Arc<dyn CompactionStrategy>,
    pub expected_leaf_id: Option<String>,
}

fn sha256_bytes(text: &str) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(text.as_bytes());
    let digest = hasher.finalize();
    let mut out = [0u8; 32];
    out.copy_from_slice(&digest);
    out
}

/// Configuration for creating or opening a [`SessionManager`].
#[derive(Clone)]
pub struct SessionConfig {
    pub system_prompt: String,
    pub tools: Vec<ToolDefinition>,
    pub cwd: Option<String>,
    pub parent_session: Option<String>,
    pub initial_model: Option<SessionModelMetadata>,
    pub initial_thinking: Option<ThinkingLevel>,
    pub initial_fast: Option<bool>,
    pub compaction: CompactionConfig,
    pub compaction_strategy: Option<Arc<dyn CompactionStrategy>>,
}

impl SessionConfig {
    pub fn new(system_prompt: impl Into<String>, tools: Vec<ToolDefinition>) -> Self {
        Self {
            system_prompt: system_prompt.into(),
            tools,
            cwd: None,
            parent_session: None,
            initial_model: None,
            initial_thinking: None,
            initial_fast: None,
            compaction: CompactionConfig::default(),
            compaction_strategy: None,
        }
    }

    pub fn with_cwd(mut self, cwd: impl Into<String>) -> Self {
        self.cwd = Some(cwd.into());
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
}

/// Append-only session tree manager with branching (`fork`), deduplicated `<system-reminder>`
/// context blocks, and prefix-cache-preserving compaction.
#[derive(Clone)]
enum PendingEphemeral {
    NamedContext { name: String, text: String },
    Meta(Vec<ContentPart>),
}

/// Lightweight per-entry index metadata kept permanently in RAM (~120 B/entry) so usage summaries,
/// token estimates, context utilization, and compaction checks run in O(branch) with zero cloning
/// and zero disk reads even after heavyweight pre-compaction or idle message payloads are evicted.
#[derive(Debug, Clone)]
struct EntryMeta {
    is_message: bool,
    is_compaction: bool,
    is_system_baseline: bool,
    is_evictable: bool,
    /// True if this entry emits a message into `reconstruct_context().messages`
    /// (`Message` or `ContextBlock`).
    emits_message: bool,
    /// Local token estimate of this entry's LLM-visible message (or baseline/compaction message).
    estimated_tokens: u64,
    /// Local token estimate after stripping `AssistantBlock::Thinking` (used for kept compaction tails).
    estimated_tokens_without_thinking: u64,
    /// For non-aborted, non-error assistant messages with reported usage: `(reported, output_tokens)`.
    assistant_anchor: Option<(u64, u64)>,
    /// Usage record on Assistant message or Compaction entry (for `usage_summary`).
    usage: Option<Usage>,
    /// Model ID on Assistant message or `ModelChange` entry.
    model_id: Option<String>,
    is_model_change: bool,
    is_assistant: bool,
    compaction_first_kept: Option<String>,
}

impl EntryMeta {
    fn from_payload(payload: &SessionEntryPayload, timestamp: u64) -> Self {
        match payload {
            SessionEntryPayload::SystemBaseline {
                system_prompt,
                tools,
            } => {
                let msg = baseline_to_system_message(system_prompt, tools, timestamp);
                let est = estimate_agent_message_tokens(&msg);
                Self {
                    is_message: false,
                    is_compaction: false,
                    is_system_baseline: true,
                    is_evictable: false,
                    emits_message: false,
                    estimated_tokens: est,
                    estimated_tokens_without_thinking: est,
                    assistant_anchor: None,
                    usage: None,
                    model_id: None,
                    is_model_change: false,
                    is_assistant: false,
                    compaction_first_kept: None,
                }
            }
            SessionEntryPayload::Message { message } => {
                let est = estimate_agent_message_tokens(message);
                let est_no_thinking = estimate_agent_message_tokens_without_thinking(message);
                let mut assistant_anchor = None;
                let mut usage = None;
                let mut model_id = None;
                let mut is_assistant = false;
                if let AgentMessage::Llm(Message::Assistant(a)) = message {
                    is_assistant = true;
                    usage = Some(a.usage.clone());
                    if !a.model.is_empty() {
                        model_id = Some(a.model.clone());
                    }
                    if a.stop_reason != StopReason::Aborted && a.stop_reason != StopReason::Error {
                        let prompt_sum = a
                            .usage
                            .input
                            .saturating_add(a.usage.cache_read)
                            .saturating_add(a.usage.cache_write);
                        let (reported, assistant_output) = if prompt_sum > 0 {
                            let out = if a.usage.output > 0 {
                                a.usage.output
                            } else {
                                est
                            };
                            (prompt_sum, out)
                        } else if a.usage.total_tokens > 0 {
                            (a.usage.total_tokens, 0)
                        } else {
                            (0, 0)
                        };
                        if reported > 0 {
                            assistant_anchor = Some((reported, assistant_output));
                        }
                    }
                }
                Self {
                    is_message: true,
                    is_compaction: false,
                    is_system_baseline: false,
                    is_evictable: true,
                    emits_message: true,
                    estimated_tokens: est,
                    estimated_tokens_without_thinking: est_no_thinking,
                    assistant_anchor,
                    usage,
                    model_id,
                    is_model_change: false,
                    is_assistant,
                    compaction_first_kept: None,
                }
            }
            SessionEntryPayload::ContextBlock {
                name,
                text,
                ephemeral,
            } => {
                let msg = context_block_to_agent_message(name, text, timestamp);
                let est = estimate_agent_message_tokens(&msg);
                Self {
                    is_message: false,
                    is_compaction: false,
                    is_system_baseline: false,
                    // Keep persistent named context blocks hot (tiny, needed for branch tracking);
                    // allow evicting ephemeral context blocks (e.g. expanded skill/tool blobs).
                    is_evictable: *ephemeral,
                    emits_message: true,
                    estimated_tokens: est,
                    estimated_tokens_without_thinking: est,
                    assistant_anchor: None,
                    usage: None,
                    model_id: None,
                    is_model_change: false,
                    is_assistant: false,
                    compaction_first_kept: None,
                }
            }
            SessionEntryPayload::Compaction {
                summary,
                first_kept_entry_id,
                usage,
                details,
                ..
            } => {
                let msg = compaction_summary_to_agent_message(
                    summary,
                    details,
                    !first_kept_entry_id.is_empty(),
                    timestamp,
                );
                let est = estimate_agent_message_tokens(&msg);
                Self {
                    is_message: false,
                    is_compaction: true,
                    is_system_baseline: false,
                    is_evictable: false,
                    emits_message: false,
                    estimated_tokens: est,
                    estimated_tokens_without_thinking: est,
                    assistant_anchor: None,
                    usage: usage.clone(),
                    model_id: None,
                    is_model_change: false,
                    is_assistant: false,
                    compaction_first_kept: Some(first_kept_entry_id.clone()),
                }
            }
            SessionEntryPayload::ModelChange { model_id, .. } => Self {
                is_message: false,
                is_compaction: false,
                is_system_baseline: false,
                is_evictable: false,
                emits_message: false,
                estimated_tokens: 0,
                estimated_tokens_without_thinking: 0,
                assistant_anchor: None,
                usage: None,
                model_id: (!model_id.is_empty()).then(|| model_id.clone()),
                is_model_change: true,
                is_assistant: false,
                compaction_first_kept: None,
            },
            SessionEntryPayload::ThinkingChange { .. }
            | SessionEntryPayload::SessionInfo { .. } => Self {
                is_message: false,
                is_compaction: false,
                is_system_baseline: false,
                is_evictable: false,
                emits_message: false,
                estimated_tokens: 0,
                estimated_tokens_without_thinking: 0,
                assistant_anchor: None,
                usage: None,
                model_id: None,
                is_model_change: false,
                is_assistant: false,
                compaction_first_kept: None,
            },
            SessionEntryPayload::Custom { .. } => Self {
                is_message: false,
                is_compaction: false,
                is_system_baseline: false,
                is_evictable: true,
                emits_message: false,
                estimated_tokens: 0,
                estimated_tokens_without_thinking: 0,
                assistant_anchor: None,
                usage: None,
                model_id: None,
                is_model_change: false,
                is_assistant: false,
                compaction_first_kept: None,
            },
        }
    }
}

#[derive(Debug, Clone)]
struct EntrySlot {
    id: String,
    parent_id: Option<String>,
    timestamp: u64,
    location: Option<EntryLocation>,
    meta: EntryMeta,
    payload: Option<SessionEntryPayload>,
}

impl EntrySlot {
    fn from_entry(entry: SessionEntry, location: Option<EntryLocation>) -> Self {
        let meta = EntryMeta::from_payload(&entry.payload, entry.timestamp);
        Self {
            id: entry.id,
            parent_id: entry.parent_id,
            timestamp: entry.timestamp,
            location,
            meta,
            payload: Some(entry.payload),
        }
    }

    fn materialize(&self, store: &dyn SessionStore) -> SessionEntry {
        if let Some(payload) = &self.payload {
            return SessionEntry {
                id: self.id.clone(),
                parent_id: self.parent_id.clone(),
                timestamp: self.timestamp,
                payload: payload.clone(),
            };
        }
        if let Some(loc) = self.location
            && let Ok(entry) = store.read_entry_at(loc)
        {
            return entry;
        }
        // Unreachable for healthy stores; return an empty custom tombstone if disk disappeared.
        SessionEntry {
            id: self.id.clone(),
            parent_id: self.parent_id.clone(),
            timestamp: self.timestamp,
            payload: SessionEntryPayload::Custom {
                custom_type: "evicted_missing".to_string(),
                data: Value::Null,
            },
        }
    }

    fn evict(&mut self) -> bool {
        if self.location.is_some() && self.meta.is_evictable && self.payload.is_some() {
            self.payload = None;
            true
        } else {
            false
        }
    }
}

pub struct SessionManager {
    store: Arc<dyn SessionStore>,
    header: SessionHeader,
    entries: Vec<EntrySlot>,
    by_id: HashMap<String, usize>,
    leaf_id: Option<String>,

    /// Desired named context blocks in deterministic insertion order.
    desired_context: Vec<(String, String)>,
    /// SHA-256 of the latest value for each named context block currently active on the branch
    /// (since the latest compaction).
    active_context_hashes: HashMap<String, [u8; 32]>,
    /// Named context blocks waiting to be flushed before the next user prompt.
    pending_context: Vec<(String, String)>,
    /// One-off context blocks and raw meta messages queued for the next turn in exact call order.
    pending_ephemeral: Vec<PendingEphemeral>,

    compaction_config: CompactionConfig,
    compaction_strategy: Arc<dyn CompactionStrategy>,

    listeners: Vec<(SessionSubscriptionId, SessionListener)>,
    next_sub_id: AtomicU64,

    /// Memoized `usage_summary()` and base `estimate_tokens_fast(None)` invalidated on `append_payload` / `fork`.
    cached_usage_summary: Mutex<Option<SessionUsageSummary>>,
    cached_base_tokens: Mutex<Option<(ContextTokenEstimate, bool, usize)>>,
}

impl SessionManager {
    /// Create a new in-memory session with an initial `SystemBaseline`.
    pub fn in_memory(config: SessionConfig) -> Result<Self, SessionError> {
        Self::open(Arc::new(MemorySessionStore::new()), config)
    }

    /// Open an existing store (replaying entries and setting `leaf_id` to the latest entry) or
    /// initialize a new session with `SessionHeader` + `SystemBaseline`.
    pub fn open(store: Arc<dyn SessionStore>, config: SessionConfig) -> Result<Self, SessionError> {
        let mut by_id = HashMap::new();
        let mut slots = Vec::new();
        let existing_header = store.stream_indexed(&mut |entry, location| {
            let idx = slots.len();
            by_id.insert(entry.id.clone(), idx);
            let mut slot = EntrySlot::from_entry(entry, location);
            // Evict heavyweight disk-backed payloads immediately per line so opening multi-dozen-MB
            // JSONL sessions keeps peak RAM at O(single line) instead of O(entire file).
            slot.evict();
            slots.push(slot);
        })?;

        let header = match existing_header {
            Some(h) => h,
            None => {
                let h = SessionHeader {
                    version: CURRENT_SESSION_VERSION,
                    id: Uuid::now_v7().to_string(),
                    created_at: now_ms(),
                    cwd: config.cwd.clone(),
                    parent_session: config.parent_session.clone(),
                    initial_model: config.initial_model.clone(),
                    initial_thinking: config.initial_thinking,
                    initial_fast: config.initial_fast,
                };
                store.write_header(&h)?;
                h
            }
        };

        let leaf_id = slots.last().map(|e| e.id.clone());

        let strategy = config
            .compaction_strategy
            .unwrap_or_else(|| Arc::new(DefaultCompactionStrategy));

        let mut manager = Self {
            store,
            header,
            entries: slots,
            by_id,
            leaf_id,
            desired_context: Vec::new(),
            active_context_hashes: HashMap::new(),
            pending_context: Vec::new(),
            pending_ephemeral: Vec::new(),
            compaction_config: config.compaction,
            compaction_strategy: strategy,
            listeners: Vec::new(),
            next_sub_id: AtomicU64::new(1),
            cached_usage_summary: Mutex::new(None),
            cached_base_tokens: Mutex::new(None),
        };

        if manager.entries.is_empty() {
            manager.append_payload(SessionEntryPayload::SystemBaseline {
                system_prompt: config.system_prompt,
                tools: config.tools,
            })?;
        } else {
            manager.rebuild_context_tracking_from_branch();
            manager.evict_cold_entries();
        }

        Ok(manager)
    }

    // ---- Inspection ----

    /// Whether the underlying store supports random-access disk hydration (e.g. JSONL), allowing
    /// idle hosts to dehydrate in-memory message lists and reload them on demand.
    pub fn is_disk_backed(&self) -> bool {
        self.store.supports_random_access()
    }

    pub fn header(&self) -> &SessionHeader {
        &self.header
    }

    pub fn session_id(&self) -> &str {
        &self.header.id
    }

    /// Latest display name recorded via [`SessionEntryPayload::SessionInfo`], if any.
    pub fn session_name(&self) -> Option<&str> {
        self.entries
            .iter()
            .rev()
            .find_map(|slot| match &slot.payload {
                Some(SessionEntryPayload::SessionInfo { name }) => Some(name.as_str()),
                _ => None,
            })
    }

    pub fn leaf_id(&self) -> Option<&str> {
        self.leaf_id.as_deref()
    }

    /// Total number of entries in the session tree (O(1), zero disk I/O).
    pub fn entry_count(&self) -> usize {
        self.entries.len()
    }

    /// Whether any entry in the session tree is a `Message` (O(N), zero clones, zero disk I/O).
    pub fn has_messages(&self) -> bool {
        self.entries.iter().any(|slot| slot.meta.is_message)
    }

    /// Whether any entry in the session tree is a `SystemBaseline` (O(N), zero clones, zero disk I/O).
    pub fn has_system_baseline(&self) -> bool {
        self.entries.iter().any(|slot| slot.meta.is_system_baseline)
    }

    /// Return the latest persistent `ContextBlock` text for `name` along the active branch without
    /// hydrating or cloning any `Message` payloads.
    pub fn latest_named_context_on_branch(&self, name: &str) -> Option<String> {
        for idx in self.active_branch_indices().into_iter().rev() {
            if let Some(SessionEntryPayload::ContextBlock {
                name: block_name,
                text,
                ephemeral: false,
            }) = &self.entries[idx].payload
                && block_name == name
            {
                return Some(text.clone());
            }
        }
        None
    }

    /// Return the latest `Custom` payload matching `custom_type` on the active branch since the
    /// latest `Compaction` (returning `None` if a compaction occurs more recently), without
    /// hydrating or cloning any `Message` payloads.
    pub fn latest_custom_since_compaction(&self, custom_type: &str) -> Option<Value> {
        for idx in self.active_branch_indices().into_iter().rev() {
            let slot = &self.entries[idx];
            if slot.meta.is_compaction {
                return None;
            }
            if slot.meta.is_message || slot.meta.is_system_baseline || slot.meta.is_model_change {
                continue;
            }
            let owned_payload;
            let payload = if let Some(p) = &slot.payload {
                p
            } else {
                owned_payload = slot.materialize(self.store.as_ref()).payload;
                &owned_payload
            };
            if let SessionEntryPayload::Custom {
                custom_type: ct,
                data,
            } = payload
                && ct == custom_type
            {
                return Some(data.clone());
            }
        }
        None
    }

    /// Return the latest `Custom` payload matching `custom_type` anywhere along the active branch
    /// (including entries predating compaction), without hydrating any `Message` payloads.
    pub fn latest_custom_on_branch(&self, custom_type: &str) -> Option<Value> {
        for idx in self.active_branch_indices().into_iter().rev() {
            let slot = &self.entries[idx];
            if slot.meta.is_message
                || slot.meta.is_compaction
                || slot.meta.is_system_baseline
                || slot.meta.is_model_change
            {
                continue;
            }
            let owned_payload;
            let payload = if let Some(p) = &slot.payload {
                p
            } else {
                owned_payload = slot.materialize(self.store.as_ref()).payload;
                &owned_payload
            };
            if let SessionEntryPayload::Custom {
                custom_type: ct,
                data,
            } = payload
                && ct == custom_type
            {
                return Some(data.clone());
            }
        }
        None
    }

    /// Return the latest `SystemBaseline` tool definitions along the active branch without
    /// reconstructing or cloning any `Message` payloads.
    pub fn latest_baseline_tools(&self) -> Vec<ToolDefinition> {
        for idx in self.active_branch_indices().into_iter().rev() {
            if let Some(SessionEntryPayload::SystemBaseline { tools, .. }) =
                &self.entries[idx].payload
            {
                return tools.clone();
            }
        }
        Vec::new()
    }

    /// Number of LLM-visible messages in the active post-compaction window (zero clones, zero disk I/O).
    pub fn active_window_message_count(&self) -> usize {
        let branch = self.active_branch_indices();
        let latest_comp = branch
            .iter()
            .rposition(|&idx| self.entries[idx].meta.is_compaction);
        let mut count = 1usize; // SystemBaseline at index 0
        if let Some(comp_pos) = latest_comp {
            count += 1; // Compaction summary message
            let first_kept = self.entries[branch[comp_pos]]
                .meta
                .compaction_first_kept
                .as_deref()
                .unwrap_or("");
            if !first_kept.is_empty()
                && let Some(kept_start) = branch[..comp_pos]
                    .iter()
                    .position(|&idx| self.entries[idx].id == first_kept)
            {
                count += branch[kept_start..comp_pos]
                    .iter()
                    .filter(|&&idx| self.entries[idx].meta.emits_message)
                    .count();
            }
            count += branch[comp_pos + 1..]
                .iter()
                .filter(|&&idx| self.entries[idx].meta.emits_message)
                .count();
        } else {
            count += branch
                .iter()
                .filter(|&&idx| self.entries[idx].meta.emits_message)
                .count();
        }
        count
    }

    /// Return all session entries in write order, transparently hydrating any cold disk-backed
    /// payloads on demand.
    pub fn entries(&self) -> Vec<SessionEntry> {
        self.entries
            .iter()
            .map(|slot| slot.materialize(self.store.as_ref()))
            .collect()
    }

    /// Return entries appended strictly after `since_id` (or all entries if `since_id` is `None`),
    /// hydrating ONLY the returned slice from disk.
    pub fn entries_since(&self, since_id: Option<&str>) -> Vec<SessionEntry> {
        let slice = match since_id {
            Some(id) => match self.by_id.get(id) {
                Some(&idx) => &self.entries[idx + 1..],
                None => return Vec::new(),
            },
            None => &self.entries[..],
        };
        slice
            .iter()
            .map(|slot| slot.materialize(self.store.as_ref()))
            .collect()
    }

    /// Walk backwards from the active leaf until `stop_at_id` (exclusive), hydrating ONLY the
    /// entries in that suffix and returning them in reverse chronological order (leaf first).
    pub fn active_branch_since(&self, stop_at_id: Option<&str>) -> Vec<SessionEntry> {
        let mut out = Vec::new();
        let mut cursor = self.leaf_id.as_deref();
        while let Some(id) = cursor {
            if stop_at_id == Some(id) {
                break;
            }
            let Some(&idx) = self.by_id.get(id) else {
                break;
            };
            let slot = &self.entries[idx];
            out.push(slot.materialize(self.store.as_ref()));
            cursor = slot.parent_id.as_deref();
        }
        out
    }

    /// Look up a single entry by ID, hydrating from disk on demand if cold.
    pub fn entry(&self, id: &str) -> Option<SessionEntry> {
        self.by_id
            .get(id)
            .map(|&idx| self.entries[idx].materialize(self.store.as_ref()))
    }

    /// Evict heavyweight payloads (`Message`, `Custom`, ephemeral `ContextBlock`) for all
    /// disk-backed entries outside the active post-compaction window (pre-compaction history and
    /// inactive sibling branches). Hydrated transparently from JSONL on demand.
    pub fn evict_cold_entries(&mut self) -> usize {
        let branch = self.active_branch_indices();
        let mut hot: HashSet<usize> = HashSet::new();
        if let Some(comp_pos) = branch
            .iter()
            .rposition(|&idx| self.entries[idx].meta.is_compaction)
        {
            let first_kept = self.entries[branch[comp_pos]]
                .meta
                .compaction_first_kept
                .as_deref()
                .unwrap_or("");
            if !first_kept.is_empty()
                && let Some(kept_start) = branch[..comp_pos]
                    .iter()
                    .position(|&idx| self.entries[idx].id == first_kept)
            {
                for &idx in &branch[kept_start..comp_pos] {
                    hot.insert(idx);
                }
            }
            for &idx in &branch[comp_pos + 1..] {
                hot.insert(idx);
            }
        } else {
            for &idx in &branch {
                hot.insert(idx);
            }
        }
        let mut evicted = 0usize;
        for (idx, slot) in self.entries.iter_mut().enumerate() {
            if !hot.contains(&idx) && slot.evict() {
                evicted += 1;
            }
        }
        evicted
    }

    /// Evict ALL disk-backed heavyweight payloads (including active-window `Message` payloads) so
    /// hosts that already hold the active message list in `Agent` avoid storing a 2nd copy in RAM.
    /// Metadata (`usage_summary`, `context_usage`, `estimate_tokens`, `needs_compaction`) stays hot
    /// and payloads hydrate transparently from JSONL whenever `reconstruct_context`/`fork`/`entries`
    /// is called.
    pub fn evict_disk_backed_messages(&mut self) -> usize {
        let mut evicted = 0usize;
        for slot in &mut self.entries {
            if slot.evict() {
                evicted += 1;
            }
        }
        evicted
    }

    pub fn transcript_path(&self) -> Option<&std::path::Path> {
        self.store.transcript_path()
    }

    pub fn compaction_config(&self) -> &CompactionConfig {
        &self.compaction_config
    }

    pub fn set_compaction_config(&mut self, config: CompactionConfig) {
        self.compaction_config = config;
        *self
            .cached_base_tokens
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = None;
    }

    pub fn set_compaction_strategy(&mut self, strategy: Arc<dyn CompactionStrategy>) {
        self.compaction_strategy = strategy;
    }

    // ---- Event Subscription ----

    pub fn subscribe(
        &mut self,
        listener: impl Fn(&SessionEvent) + Send + Sync + 'static,
    ) -> SessionSubscriptionId {
        let id = SessionSubscriptionId(self.next_sub_id.fetch_add(1, Ordering::Relaxed));
        self.listeners.push((id, Arc::new(listener)));
        id
    }

    pub fn unsubscribe(&mut self, id: SessionSubscriptionId) -> bool {
        let before = self.listeners.len();
        self.listeners.retain(|(sub_id, _)| *sub_id != id);
        self.listeners.len() != before
    }

    fn emit(&self, event: SessionEvent) {
        for (_, listener) in &self.listeners {
            listener(&event);
        }
    }

    // ---- Append Operations ----

    fn append_payload(
        &mut self,
        payload: SessionEntryPayload,
    ) -> Result<SessionEntry, SessionError> {
        let entry = SessionEntry {
            id: Uuid::now_v7().to_string(),
            parent_id: self.leaf_id.clone(),
            timestamp: now_ms(),
            payload,
        };
        let location = self.store.append_entry_located(&entry)?;
        let idx = self.entries.len();
        self.by_id.insert(entry.id.clone(), idx);
        self.leaf_id = Some(entry.id.clone());
        let mut slot = EntrySlot::from_entry(entry.clone(), location);
        // If backed by a random-access store (JSONL), we can keep freshly appended messages hot
        // until compaction/idle eviction, or keep small metadata hot unconditionally.
        let _ = &mut slot;
        self.entries.push(slot);
        *self
            .cached_usage_summary
            .get_mut()
            .unwrap_or_else(|e| e.into_inner()) = None;
        *self
            .cached_base_tokens
            .get_mut()
            .unwrap_or_else(|e| e.into_inner()) = None;
        if !self.listeners.is_empty() {
            self.emit(SessionEvent::EntryAppended {
                entry: entry.clone(),
            });
        }
        Ok(entry)
    }

    pub fn append_message(&mut self, message: AgentMessage) -> Result<SessionEntry, SessionError> {
        self.append_payload(SessionEntryPayload::Message { message })
    }

    pub fn append_system_baseline(
        &mut self,
        system_prompt: impl Into<String>,
        tools: Vec<ToolDefinition>,
    ) -> Result<SessionEntry, SessionError> {
        self.append_payload(SessionEntryPayload::SystemBaseline {
            system_prompt: system_prompt.into(),
            tools,
        })
    }

    pub fn append_model_change(
        &mut self,
        provider: impl Into<String>,
        model_id: impl Into<String>,
    ) -> Result<SessionEntry, SessionError> {
        self.append_model_metadata(SessionModelMetadata {
            provider: provider.into(),
            model_id: model_id.into(),
            name: None,
            api: None,
            base_url: None,
            context_window: None,
            max_output_tokens: None,
            supports_images: None,
            supports_reasoning: None,
            cost: None,
            server_tools: Vec::new(),
            compat: None,
        })
    }

    pub fn append_model_metadata(
        &mut self,
        metadata: SessionModelMetadata,
    ) -> Result<SessionEntry, SessionError> {
        self.append_payload(SessionEntryPayload::model_change(metadata))
    }

    pub fn append_thinking_change(
        &mut self,
        level: ThinkingLevel,
        fast: bool,
    ) -> Result<SessionEntry, SessionError> {
        self.append_payload(SessionEntryPayload::ThinkingChange { level, fast })
    }

    /// Assign a normalized display name to the session by appending a `SessionInfo` entry.
    pub fn set_session_name(
        &mut self,
        name: impl AsRef<str>,
    ) -> Result<SessionEntry, SessionError> {
        let Some(normalized) = crate::normalize_session_name(name.as_ref()) else {
            return Err(SessionError::InvalidInput(
                "session name cannot be empty".into(),
            ));
        };
        self.append_payload(SessionEntryPayload::SessionInfo { name: normalized })
    }

    pub fn append_custom(
        &mut self,
        custom_type: impl Into<String>,
        data: Value,
    ) -> Result<SessionEntry, SessionError> {
        self.append_payload(SessionEntryPayload::Custom {
            custom_type: custom_type.into(),
            data,
        })
    }

    // ---- Named & Ephemeral Context Blocks ----

    /// Register or update a named context block.
    ///
    /// Deduplicates by `(name, value)`: if `name` already has the exact same `text` active on the
    /// current branch since the latest compaction, this is a NO-OP returning `false` (preserving
    /// prompt cache bytes). Otherwise queues it for emission before the next user prompt and
    /// returns `true`.
    pub fn set_context(&mut self, name: impl Into<String>, text: impl Into<String>) -> bool {
        let name = name.into();
        let text = text.into();
        let hash = sha256_bytes(&text);

        if let Some(existing) = self.desired_context.iter_mut().find(|(k, _)| k == &name) {
            existing.1 = text.clone();
        } else {
            self.desired_context.push((name.clone(), text.clone()));
        }

        if self.active_context_hashes.get(&name) == Some(&hash) {
            // Already active on the branch; remove any stale queued update.
            self.pending_context.retain(|(k, _)| k != &name);
            return false;
        }

        if let Some(pending) = self.pending_context.iter_mut().find(|(k, _)| k == &name) {
            pending.1 = text;
        } else {
            self.pending_context.push((name, text));
        }
        true
    }

    /// Queue a one-off context block to be injected before the next user prompt.
    pub fn append_context(&mut self, text: impl Into<String>) {
        self.append_named_context("context", text);
    }

    /// Queue a one-off context block without changing the state set by `set_context`.
    pub fn append_named_context(&mut self, name: impl Into<String>, text: impl Into<String>) {
        self.pending_ephemeral.push(PendingEphemeral::NamedContext {
            name: name.into(),
            text: text.into(),
        });
    }

    /// Queue a raw meta message for the next turn.
    pub fn append_meta(&mut self, text: impl Into<String>) {
        self.append_meta_parts(vec![ContentPart::Text(TextContent::plain(text))]);
    }

    /// Queue a raw multimodal meta message for the next turn.
    pub fn append_meta_parts(&mut self, content: Vec<ContentPart>) {
        self.pending_ephemeral.push(PendingEphemeral::Meta(content));
    }

    /// Returns `true` if there is queued context or meta input waiting for the next turn.
    pub fn has_pending_context(&self) -> bool {
        !self.pending_context.is_empty() || !self.pending_ephemeral.is_empty()
    }

    /// Flush all pending context and meta messages into the append-only session log,
    /// emitting [`SessionEvent::ContextAppended`] for each written block.
    ///
    /// Returns the appended context blocks and messages in transcript order.
    pub fn flush_pending_context(&mut self) -> Result<Vec<SessionEntry>, SessionError> {
        let mut appended =
            Vec::with_capacity(self.pending_context.len() + self.pending_ephemeral.len());

        while let Some((name, text)) = self.pending_context.first().cloned() {
            let hash = sha256_bytes(&text);
            if self.active_context_hashes.get(&name) == Some(&hash) {
                self.pending_context.remove(0);
                continue;
            }
            let entry = self.append_payload(SessionEntryPayload::ContextBlock {
                name: name.clone(),
                text: text.clone(),
                ephemeral: false,
            })?;
            self.pending_context.remove(0);
            self.active_context_hashes.insert(name.clone(), hash);
            self.emit(SessionEvent::ContextAppended { name, text });
            appended.push(entry);
        }

        while let Some(item) = self.pending_ephemeral.first().cloned() {
            match item {
                PendingEphemeral::NamedContext { name, text } => {
                    let entry = self.append_payload(SessionEntryPayload::ContextBlock {
                        name: name.clone(),
                        text: text.clone(),
                        ephemeral: true,
                    })?;
                    self.pending_ephemeral.remove(0);
                    self.emit(SessionEvent::ContextAppended { name, text });
                    appended.push(entry);
                }
                PendingEphemeral::Meta(parts) => {
                    let message = Message::User(UserMessage::meta_parts(parts, now_ms())).into();
                    appended.push(self.append_message(message)?);
                    self.pending_ephemeral.remove(0);
                }
            }
        }

        Ok(appended)
    }

    // ---- Tree & Branching ----

    /// Move the active `leaf_id` to `entry_id` without deleting any sibling entries.
    pub fn fork(&mut self, entry_id: &str) -> Result<(), SessionError> {
        if !self.by_id.contains_key(entry_id) {
            return Err(SessionError::EntryNotFound(entry_id.to_string()));
        }
        let from_leaf_id = self.leaf_id.clone();
        self.leaf_id = Some(entry_id.to_string());
        *self
            .cached_usage_summary
            .get_mut()
            .unwrap_or_else(|e| e.into_inner()) = None;
        *self
            .cached_base_tokens
            .get_mut()
            .unwrap_or_else(|e| e.into_inner()) = None;
        self.rebuild_context_tracking_from_branch();
        self.emit(SessionEvent::Forked {
            from_leaf_id,
            to_leaf_id: entry_id.to_string(),
        });
        Ok(())
    }

    fn branch_indices_to(&self, target_id: Option<&str>) -> Vec<usize> {
        let mut path = Vec::new();
        let mut current = target_id;
        let mut guard_steps = 0;
        while let Some(id) = current {
            let Some(&idx) = self.by_id.get(id) else {
                break;
            };
            path.push(idx);
            current = self.entries[idx].parent_id.as_deref();
            guard_steps += 1;
            if guard_steps > self.entries.len() {
                break;
            }
        }
        path.reverse();
        path
    }

    fn active_branch_indices(&self) -> Vec<usize> {
        self.branch_indices_to(self.leaf_id.as_deref())
    }

    /// Return the linear entry path from root to `leaf_id` (inclusive).
    pub fn active_branch(&self) -> Vec<SessionEntry> {
        self.branch_to(self.leaf_id.as_deref())
    }

    /// Return the linear entry path from root to the given entry ID (inclusive).
    pub fn branch_to(&self, target_id: Option<&str>) -> Vec<SessionEntry> {
        self.branch_indices_to(target_id)
            .into_iter()
            .map(|idx| self.entries[idx].materialize(self.store.as_ref()))
            .collect()
    }

    /// Build a defensive copy of the full session branch tree.
    pub fn tree(&self) -> Vec<SessionTreeNode> {
        let mut children_map: HashMap<Option<&str>, Vec<usize>> = HashMap::new();
        for (idx, entry) in self.entries.iter().enumerate() {
            children_map
                .entry(entry.parent_id.as_deref())
                .or_default()
                .push(idx);
        }

        fn build_node(
            idx: usize,
            entries: &[EntrySlot],
            store: &dyn SessionStore,
            children_map: &HashMap<Option<&str>, Vec<usize>>,
        ) -> SessionTreeNode {
            let entry = entries[idx].materialize(store);
            let children = children_map
                .get(&Some(entry.id.as_str()))
                .map(|child_indices| {
                    child_indices
                        .iter()
                        .map(|&c_idx| build_node(c_idx, entries, store, children_map))
                        .collect()
                })
                .unwrap_or_default();
            SessionTreeNode { entry, children }
        }

        children_map
            .get(&None)
            .map(|roots| {
                roots
                    .iter()
                    .map(|&r_idx| {
                        build_node(r_idx, &self.entries, self.store.as_ref(), &children_map)
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    // ---- Context Reconstruction ----

    /// Return all `ModelChange` metadata entries along the active branch without hydrating any
    /// evicted message payloads from disk.
    pub fn active_branch_model_changes(&self) -> Vec<SessionModelMetadata> {
        let mut out = Vec::new();
        for idx in self.active_branch_indices() {
            let slot = &self.entries[idx];
            if slot.meta.is_model_change
                && let Some(payload) = &slot.payload
                && let Some(meta) = payload.model_change_metadata()
            {
                out.push(meta);
            }
        }
        out
    }

    /// Reconstruct only lightweight active-branch metadata (`system_prompt`, `tools`, `model`,
    /// `thinking`, `latest_compaction`, `all_branch_context_blocks`) without hydrating any
    /// disk-backed message payloads (`messages` is returned empty).
    pub fn reconstruct_metadata(&self) -> ReconstructedContext {
        let branch_indices = self.active_branch_indices();
        let (
            system_prompt,
            tools,
            _baseline_timestamp,
            model,
            model_metadata,
            thinking,
            all_branch_context_blocks,
            latest_compaction_pos,
        ) = self.scan_branch_metadata(&branch_indices);

        let latest_compaction = latest_compaction_pos.and_then(|comp_pos| {
            let comp_slot = &self.entries[branch_indices[comp_pos]];
            match &comp_slot.payload {
                Some(SessionEntryPayload::Compaction {
                    summary,
                    first_kept_entry_id,
                    tokens_before,
                    usage,
                    details,
                }) => Some(CompactionCheckpoint {
                    entry_id: comp_slot.id.clone(),
                    summary: summary.clone(),
                    first_kept_entry_id: first_kept_entry_id.clone(),
                    tokens_before: *tokens_before,
                    usage: usage.clone(),
                    details: details.clone(),
                }),
                _ => None,
            }
        });

        ReconstructedContext {
            system_prompt,
            tools,
            messages: Vec::new(),
            model,
            model_metadata,
            thinking,
            latest_compaction,
            visible_context_blocks: BTreeMap::new(),
            all_branch_context_blocks,
        }
    }

    /// Stream the full display transcript along the active branch from root to leaf, including
    /// messages recorded before compaction checkpoints and each `Compaction` boundary in
    /// chronological order. Disk-backed entries are hydrated and dropped per slot so peak memory
    /// stays O(single message).
    pub fn visit_branch_transcript(&self, mut on_item: impl FnMut(BranchTranscriptItem)) {
        for idx in self.active_branch_indices() {
            let slot = &self.entries[idx];
            if slot.meta.is_message {
                let message = if let Some(SessionEntryPayload::Message { message }) = &slot.payload
                {
                    message.clone()
                } else if let SessionEntryPayload::Message { message } =
                    slot.materialize(self.store.as_ref()).payload
                {
                    message
                } else {
                    continue;
                };
                on_item(BranchTranscriptItem::Message(message));
            } else if slot.meta.is_compaction {
                if let Some(SessionEntryPayload::Compaction {
                    summary,
                    tokens_before,
                    ..
                }) = &slot.payload
                {
                    on_item(BranchTranscriptItem::Compaction {
                        summary: summary.clone(),
                        tokens_before: *tokens_before,
                        timestamp: slot.timestamp,
                    });
                } else if let SessionEntryPayload::Compaction {
                    summary,
                    tokens_before,
                    ..
                } = slot.materialize(self.store.as_ref()).payload
                {
                    on_item(BranchTranscriptItem::Compaction {
                        summary,
                        tokens_before,
                        timestamp: slot.timestamp,
                    });
                }
            }
        }
    }

    /// Stream the active post-compaction LLM-visible message list one message at a time without
    /// buffering the whole active window in RAM. Disk-backed entries are hydrated and dropped per
    /// slot, keeping peak memory at O(single message).
    pub fn visit_active_messages(&self, mut on_message: impl FnMut(AgentMessage)) {
        let branch_indices = self.active_branch_indices();
        let (
            system_prompt,
            tools,
            baseline_timestamp,
            _model,
            _model_metadata,
            _thinking,
            _all_branch_context_blocks,
            latest_compaction_pos,
        ) = self.scan_branch_metadata(&branch_indices);

        on_message(baseline_to_system_message(
            &system_prompt,
            &tools,
            baseline_timestamp,
        ));

        let emit_slot = |slot: &EntrySlot,
                         strip_thinking: bool,
                         on_message: &mut dyn FnMut(AgentMessage)| {
            if !slot.meta.emits_message {
                return;
            }
            if let Some(payload) = &slot.payload {
                match payload {
                    SessionEntryPayload::Message { message } => {
                        let msg = if strip_thinking {
                            strip_thinking_from_message(message.clone())
                        } else {
                            message.clone()
                        };
                        on_message(msg);
                    }
                    SessionEntryPayload::ContextBlock { name, text, .. } => {
                        on_message(context_block_to_agent_message(name, text, slot.timestamp));
                    }
                    _ => {}
                }
            } else {
                match slot.materialize(self.store.as_ref()).payload {
                    SessionEntryPayload::Message { message } => {
                        let msg = if strip_thinking {
                            strip_thinking_from_message(message)
                        } else {
                            message
                        };
                        on_message(msg);
                    }
                    SessionEntryPayload::ContextBlock { name, text, .. } => {
                        on_message(context_block_to_agent_message(&name, &text, slot.timestamp));
                    }
                    _ => {}
                }
            }
        };

        if let Some(comp_pos) = latest_compaction_pos {
            let comp_slot = &self.entries[branch_indices[comp_pos]];
            if let Some(SessionEntryPayload::Compaction {
                summary,
                first_kept_entry_id,
                details,
                ..
            }) = &comp_slot.payload
            {
                let has_kept = !first_kept_entry_id.is_empty();
                on_message(compaction_summary_to_agent_message(
                    summary,
                    details,
                    has_kept,
                    comp_slot.timestamp,
                ));
                if has_kept
                    && let Some(kept_start) = branch_indices[..comp_pos]
                        .iter()
                        .position(|&idx| self.entries[idx].id == *first_kept_entry_id)
                {
                    let strip = self.compaction_config.strip_kept_thinking;
                    for &idx in &branch_indices[kept_start..comp_pos] {
                        emit_slot(&self.entries[idx], strip, &mut on_message);
                    }
                }
            }
            for &idx in &branch_indices[comp_pos + 1..] {
                emit_slot(&self.entries[idx], false, &mut on_message);
            }
        } else {
            for &idx in &branch_indices {
                emit_slot(&self.entries[idx], false, &mut on_message);
            }
        }
    }

    #[allow(clippy::type_complexity)]
    fn scan_branch_metadata(
        &self,
        branch_indices: &[usize],
    ) -> (
        String,
        Vec<ToolDefinition>,
        u64,
        Option<(String, String)>,
        Option<SessionModelMetadata>,
        Option<(ThinkingLevel, bool)>,
        BTreeMap<String, String>,
        Option<usize>,
    ) {
        let mut system_prompt = String::new();
        let mut tools: Vec<ToolDefinition> = Vec::new();
        let mut baseline_timestamp: u64 = 0;

        let mut model_metadata: Option<SessionModelMetadata> = self.header.initial_model.clone();
        let mut model: Option<(String, String)> = model_metadata
            .as_ref()
            .map(|m| (m.provider.clone(), m.model_id.clone()));
        let mut thinking: Option<(ThinkingLevel, bool)> = self
            .header
            .initial_thinking
            .map(|level| (level, self.header.initial_fast.unwrap_or(false)));
        let mut all_branch_context_blocks: BTreeMap<String, String> = BTreeMap::new();
        let mut latest_compaction_pos: Option<usize> = None;

        // Reads ONLY non-evictable metadata entries (SystemBaseline, ModelChange,
        // ThinkingChange, persistent ContextBlock, Compaction) — zero message disk reads.
        for (pos, &slot_idx) in branch_indices.iter().enumerate() {
            let slot = &self.entries[slot_idx];
            if slot.meta.is_compaction {
                latest_compaction_pos = Some(pos);
                continue;
            }
            let Some(payload) = &slot.payload else {
                continue;
            };
            match payload {
                SessionEntryPayload::SystemBaseline {
                    system_prompt: sp,
                    tools: t,
                } => {
                    system_prompt = sp.clone();
                    tools = t.clone();
                    baseline_timestamp = slot.timestamp;
                }
                SessionEntryPayload::ModelChange { .. } => {
                    if let Some(meta) = payload.model_change_metadata() {
                        model = Some((meta.provider.clone(), meta.model_id.clone()));
                        model_metadata = Some(meta);
                    }
                }
                SessionEntryPayload::ThinkingChange { level, fast } => {
                    thinking = Some((*level, *fast));
                }
                SessionEntryPayload::ContextBlock {
                    name,
                    text,
                    ephemeral: false,
                } => {
                    all_branch_context_blocks.insert(name.clone(), text.clone());
                }
                SessionEntryPayload::Message { .. }
                | SessionEntryPayload::SessionInfo { .. }
                | SessionEntryPayload::Custom { .. }
                | SessionEntryPayload::ContextBlock {
                    ephemeral: true, ..
                }
                | SessionEntryPayload::Compaction { .. } => {}
            }
        }

        (
            system_prompt,
            tools,
            baseline_timestamp,
            model,
            model_metadata,
            thinking,
            all_branch_context_blocks,
            latest_compaction_pos,
        )
    }

    /// Walk root -> active leaf and reconstruct the LLM-visible context.
    ///
    /// Invariants:
    /// - The latest `SystemBaseline` on the active branch is ALWAYS placed at index 0.
    /// - If one or more `Compaction` entries exist on the branch, replay starts from ONLY the
    ///   latest `Compaction` summary + its kept tail (`first_kept_entry_id..compaction`) + entries
    ///   appended after the compaction (never stacking old summaries).
    /// - `ContextBlock` entries render as `<system-reminder name="{name}">\n{text}\n</system-reminder>`.
    pub fn reconstruct_context(&self) -> ReconstructedContext {
        let branch_indices = self.active_branch_indices();
        let (
            system_prompt,
            tools,
            baseline_timestamp,
            model,
            model_metadata,
            thinking,
            all_branch_context_blocks,
            latest_compaction_pos,
        ) = self.scan_branch_metadata(&branch_indices);

        let mut messages = Vec::new();
        // Always place the original SystemBaseline at index 0.
        messages.push(baseline_to_system_message(
            &system_prompt,
            &tools,
            baseline_timestamp,
        ));

        let mut visible_context_blocks: BTreeMap<String, String> = BTreeMap::new();
        let mut latest_compaction: Option<CompactionCheckpoint> = None;

        let push_slot_message =
            |slot: &EntrySlot,
             store: &dyn SessionStore,
             strip_thinking: bool,
             messages: &mut Vec<AgentMessage>,
             visible_ctx: &mut BTreeMap<String, String>| {
                if !slot.meta.emits_message {
                    return;
                }
                if let Some(payload) = &slot.payload {
                    match payload {
                        SessionEntryPayload::Message { message } => {
                            let msg = if strip_thinking {
                                strip_thinking_from_message(message.clone())
                            } else {
                                message.clone()
                            };
                            messages.push(msg);
                        }
                        SessionEntryPayload::ContextBlock {
                            name,
                            text,
                            ephemeral,
                        } => {
                            if !ephemeral {
                                visible_ctx.insert(name.clone(), text.clone());
                            }
                            messages.push(context_block_to_agent_message(
                                name,
                                text,
                                slot.timestamp,
                            ));
                        }
                        SessionEntryPayload::SystemBaseline { .. }
                        | SessionEntryPayload::ModelChange { .. }
                        | SessionEntryPayload::ThinkingChange { .. }
                        | SessionEntryPayload::SessionInfo { .. }
                        | SessionEntryPayload::Compaction { .. }
                        | SessionEntryPayload::Custom { .. } => {}
                    }
                } else {
                    match slot.materialize(store).payload {
                        SessionEntryPayload::Message { message } => {
                            let msg = if strip_thinking {
                                strip_thinking_from_message(message)
                            } else {
                                message
                            };
                            messages.push(msg);
                        }
                        SessionEntryPayload::ContextBlock {
                            name,
                            text,
                            ephemeral,
                        } => {
                            if !ephemeral {
                                visible_ctx.insert(name.clone(), text.clone());
                            }
                            messages.push(context_block_to_agent_message(
                                &name,
                                &text,
                                slot.timestamp,
                            ));
                        }
                        SessionEntryPayload::SystemBaseline { .. }
                        | SessionEntryPayload::ModelChange { .. }
                        | SessionEntryPayload::ThinkingChange { .. }
                        | SessionEntryPayload::SessionInfo { .. }
                        | SessionEntryPayload::Compaction { .. }
                        | SessionEntryPayload::Custom { .. } => {}
                    }
                }
            };

        if let Some(comp_pos) = latest_compaction_pos {
            let comp_slot = &self.entries[branch_indices[comp_pos]];
            if let Some(SessionEntryPayload::Compaction {
                summary,
                first_kept_entry_id,
                tokens_before,
                usage,
                details,
            }) = &comp_slot.payload
            {
                let has_kept = !first_kept_entry_id.is_empty();
                latest_compaction = Some(CompactionCheckpoint {
                    entry_id: comp_slot.id.clone(),
                    summary: summary.clone(),
                    first_kept_entry_id: first_kept_entry_id.clone(),
                    tokens_before: *tokens_before,
                    usage: usage.clone(),
                    details: details.clone(),
                });
                messages.push(compaction_summary_to_agent_message(
                    summary,
                    details,
                    has_kept,
                    comp_slot.timestamp,
                ));

                // Replay kept tail prior to compaction (if first_kept_entry_id resolves before comp_pos).
                if has_kept
                    && let Some(kept_start) = branch_indices[..comp_pos]
                        .iter()
                        .position(|&idx| self.entries[idx].id == *first_kept_entry_id)
                {
                    let strip = self.compaction_config.strip_kept_thinking;
                    for &idx in &branch_indices[kept_start..comp_pos] {
                        push_slot_message(
                            &self.entries[idx],
                            self.store.as_ref(),
                            strip,
                            &mut messages,
                            &mut visible_context_blocks,
                        );
                    }
                }
            }

            // Replay all entries appended AFTER the latest compaction.
            for &idx in &branch_indices[comp_pos + 1..] {
                push_slot_message(
                    &self.entries[idx],
                    self.store.as_ref(),
                    false,
                    &mut messages,
                    &mut visible_context_blocks,
                );
            }
        } else {
            for &idx in &branch_indices {
                push_slot_message(
                    &self.entries[idx],
                    self.store.as_ref(),
                    false,
                    &mut messages,
                    &mut visible_context_blocks,
                );
            }
        }

        ReconstructedContext {
            system_prompt,
            tools,
            messages,
            model,
            model_metadata,
            thinking,
            latest_compaction,
            visible_context_blocks,
            all_branch_context_blocks,
        }
    }

    /// Zero-clone token estimation over the active post-compaction branch using precomputed
    /// `EntryMeta` (bit-for-bit identical to `estimate_context_tokens_for_model(&reconstruct_context().messages, model)`).
    fn estimate_tokens_fast(&self, model: Option<&Model>) -> (ContextTokenEstimate, bool, usize) {
        let base = {
            let guard = self
                .cached_base_tokens
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            *guard
        };
        let (mut est, has_compaction, msg_count) = match base {
            Some(cached) => cached,
            None => {
                let computed = self.compute_base_tokens_fast();
                *self
                    .cached_base_tokens
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()) = Some(computed);
                computed
            }
        };
        if est.last_usage_index.is_none()
            && let Some(m) = model
            && !m.server_tools.is_empty()
        {
            let server_tools_tokens = estimate_server_tools_tokens(&m.server_tools);
            est.total_tokens = est.total_tokens.saturating_add(server_tools_tokens);
            est.trailing_tokens = est.trailing_tokens.saturating_add(server_tools_tokens);
        }
        (est, has_compaction, msg_count)
    }

    fn compute_base_tokens_fast(&self) -> (ContextTokenEstimate, bool, usize) {
        let branch = self.active_branch_indices();
        let mut latest_baseline_tokens: u64 = 0;
        let mut latest_compaction_pos: Option<usize> = None;

        for (pos, &idx) in branch.iter().enumerate() {
            let meta = &self.entries[idx].meta;
            if meta.is_system_baseline {
                latest_baseline_tokens = meta.estimated_tokens;
            }
            if meta.is_compaction {
                latest_compaction_pos = Some(pos);
            }
        }

        // Assemble `(estimated_tokens, assistant_anchor)` for the exact LLM-visible message list.
        // Index 0 is always the SystemBaseline message.
        let mut active_items: Vec<(u64, Option<(u64, u64)>)> = Vec::with_capacity(branch.len() + 1);
        active_items.push((latest_baseline_tokens, None));

        if let Some(comp_pos) = latest_compaction_pos {
            let comp_slot = &self.entries[branch[comp_pos]];
            active_items.push((comp_slot.meta.estimated_tokens, None));
            let first_kept = comp_slot
                .meta
                .compaction_first_kept
                .as_deref()
                .unwrap_or("");
            if !first_kept.is_empty()
                && let Some(kept_start) = branch[..comp_pos]
                    .iter()
                    .position(|&idx| self.entries[idx].id == first_kept)
            {
                let strip = self.compaction_config.strip_kept_thinking;
                for &idx in &branch[kept_start..comp_pos] {
                    let meta = &self.entries[idx].meta;
                    if meta.emits_message {
                        let toks = if strip {
                            meta.estimated_tokens_without_thinking
                        } else {
                            meta.estimated_tokens
                        };
                        active_items.push((toks, meta.assistant_anchor));
                    }
                }
            }
            for &idx in &branch[comp_pos + 1..] {
                let meta = &self.entries[idx].meta;
                if meta.emits_message {
                    active_items.push((meta.estimated_tokens, meta.assistant_anchor));
                }
            }
        } else {
            for &idx in &branch {
                let meta = &self.entries[idx].meta;
                if meta.emits_message {
                    active_items.push((meta.estimated_tokens, meta.assistant_anchor));
                }
            }
        }

        let msg_count = active_items.len();
        let has_compaction = latest_compaction_pos.is_some();

        for (idx, &(_, anchor)) in active_items.iter().enumerate().rev() {
            if let Some((reported, assistant_output)) = anchor {
                let trailing: u64 = active_items[idx + 1..]
                    .iter()
                    .map(|&(toks, _)| toks)
                    .fold(assistant_output, u64::saturating_add);
                return (
                    ContextTokenEstimate {
                        total_tokens: reported.saturating_add(trailing),
                        reported_tokens: reported,
                        trailing_tokens: trailing,
                        last_usage_index: Some(idx),
                    },
                    has_compaction,
                    msg_count,
                );
            }
        }

        let estimated: u64 = active_items
            .iter()
            .map(|&(toks, _)| toks)
            .fold(0u64, u64::saturating_add);
        (
            ContextTokenEstimate {
                total_tokens: estimated,
                reported_tokens: 0,
                trailing_tokens: estimated,
                last_usage_index: None,
            },
            has_compaction,
            msg_count,
        )
    }

    /// Estimate current context tokens from the reconstructed branch (zero clones, zero disk I/O).
    pub fn estimate_tokens(&self) -> ContextTokenEstimate {
        self.estimate_tokens_fast(None).0
    }

    /// Estimate current context tokens from the reconstructed branch under `model`, charging for
    /// `model.server_tools` when no provider-reported usage anchors the branch yet.
    pub fn estimate_tokens_for_model(&self, model: &Model) -> ContextTokenEstimate {
        self.estimate_tokens_fast(Some(model)).0
    }

    /// Aggregate session token and cost usage (zero clones of entries/messages, zero disk I/O):
    /// - `total_*_tokens`, `total_cost_usd`, and `by_model` span the entire session tree
    ///   (all branches and pre-compaction turns), attributing each entry to its branch's effective
    ///   model along its ancestor chain.
    /// - `last_*_tokens` and `active_model` strictly reflect the active branch (`root -> leaf_id`)
    ///   so sibling branches never pollute latest-turn stats after a fork.
    pub fn usage_summary(&self) -> SessionUsageSummary {
        if let Some(cached) = self
            .cached_usage_summary
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
        {
            return cached.clone();
        }
        let mut summary = SessionUsageSummary::default();
        let mut by_model: BTreeMap<&str, ModelUsageSummary> = BTreeMap::new();
        let initial_model: &str = self
            .header
            .initial_model
            .as_ref()
            .map(|m| m.model_id.as_str())
            .filter(|m| !m.is_empty())
            .unwrap_or("");

        // Map entry ID slice -> effective model ID slice (zero heap String clones per entry!).
        let mut effective_model_by_id: HashMap<&str, &str> =
            HashMap::with_capacity(self.entries.len());

        fn record_usage<'a>(
            summary: &mut SessionUsageSummary,
            by_model: &mut BTreeMap<&'a str, ModelUsageSummary>,
            u: &Usage,
            model_key: &'a str,
        ) {
            summary.total_input_tokens = summary.total_input_tokens.saturating_add(u.input);
            summary.total_output_tokens = summary.total_output_tokens.saturating_add(u.output);
            summary.total_cache_read_input_tokens = summary
                .total_cache_read_input_tokens
                .saturating_add(u.cache_read);
            summary.total_cache_creation_input_tokens = summary
                .total_cache_creation_input_tokens
                .saturating_add(u.cache_write);
            summary.total_cost_usd += u.cost_total;

            if !model_key.is_empty()
                && (u.input > 0 || u.output > 0 || u.cache_read > 0 || u.cache_write > 0)
            {
                let bucket = by_model
                    .entry(model_key)
                    .or_insert_with(|| ModelUsageSummary {
                        model_id: model_key.to_owned(),
                        ..ModelUsageSummary::default()
                    });
                bucket.input_tokens = bucket.input_tokens.saturating_add(u.input);
                bucket.output_tokens = bucket.output_tokens.saturating_add(u.output);
                bucket.cache_read_input_tokens =
                    bucket.cache_read_input_tokens.saturating_add(u.cache_read);
                bucket.cache_creation_input_tokens = bucket
                    .cache_creation_input_tokens
                    .saturating_add(u.cache_write);
                bucket.cost_usd += u.cost_total;
            }
        }

        for slot in &self.entries {
            let parent_model = slot
                .parent_id
                .as_deref()
                .and_then(|pid| effective_model_by_id.get(pid).copied())
                .unwrap_or(initial_model);

            let current_model = if slot.meta.is_model_change {
                slot.meta.model_id.as_deref().unwrap_or(parent_model)
            } else if slot.meta.is_assistant {
                let model_key = slot.meta.model_id.as_deref().unwrap_or(parent_model);
                if let Some(u) = &slot.meta.usage {
                    record_usage(&mut summary, &mut by_model, u, model_key);
                }
                model_key
            } else if slot.meta.is_compaction {
                if let Some(u) = &slot.meta.usage {
                    record_usage(&mut summary, &mut by_model, u, parent_model);
                }
                parent_model
            } else {
                parent_model
            };

            effective_model_by_id.insert(slot.id.as_str(), current_model);
        }

        let mut active_model: Option<&str> = (!initial_model.is_empty()).then_some(initial_model);
        for idx in self.active_branch_indices() {
            let meta = &self.entries[idx].meta;
            if meta.is_model_change {
                if let Some(m) = meta.model_id.as_deref() {
                    active_model = Some(m);
                }
            } else if meta.is_assistant {
                if let Some(m) = meta.model_id.as_deref() {
                    active_model = Some(m);
                }
                if let Some(u) = &meta.usage
                    && (u.input > 0 || u.output > 0 || u.cache_read > 0 || u.cache_write > 0)
                {
                    summary.last_input_tokens = u.input;
                    summary.last_output_tokens = u.output;
                    summary.last_cache_read_input_tokens = u.cache_read;
                    summary.last_cache_creation_input_tokens = u.cache_write;
                }
            }
        }

        summary.active_model = active_model.map(str::to_owned);
        summary.by_model = by_model.into_values().collect();
        *self
            .cached_usage_summary
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(summary.clone());
        summary
    }

    /// Snapshot current context-window utilization for `model` (zero clones, zero disk I/O).
    ///
    /// Returns `None` when `model.context_window == 0`.
    pub fn context_usage(&self, model: &Model) -> Option<ContextUsage> {
        if model.context_window == 0 {
            return None;
        }
        let (est, has_compaction, msg_count) = self.estimate_tokens_fast(Some(model));
        let tokens = if has_compaction && est.reported_tokens == 0 {
            None
        } else if est.reported_tokens > 0 || msg_count > 0 {
            Some(est.total_tokens)
        } else {
            Some(0)
        };
        let percent = tokens.map(|t| (t as f64 / f64::from(model.context_window)) * 100.0);
        let threshold = self
            .compaction_config
            .enabled
            .then(|| effective_compaction_threshold(model, &self.compaction_config));
        Some(ContextUsage {
            tokens,
            estimated_tokens: est.total_tokens,
            context_window: model.context_window,
            percent,
            compaction_threshold: threshold,
        })
    }

    /// Returns `true` when auto-compaction should run for `model`.
    pub fn needs_compaction(&self, model: &Model) -> bool {
        self.needs_compaction_with_extra(model, 0)
    }

    /// Returns `true` when auto-compaction should run for `model` after accounting for
    /// `extra_tokens` (such as an incoming user prompt not yet appended to the branch).
    pub fn needs_compaction_with_extra(&self, model: &Model, extra_tokens: u64) -> bool {
        let est = self.estimate_tokens_for_model(model);
        should_compact(
            est.total_tokens.saturating_add(extra_tokens),
            model,
            &self.compaction_config,
        )
    }

    // ---- Compaction Lifecycle (Split Prepare/Run/Commit for Lock-Free Async Hosts) ----

    /// Prepare a compaction call snapshot (sync, does not perform network I/O).
    pub fn prepare_compaction(
        &self,
        model: &Model,
        options: SimpleStreamOptions,
    ) -> Option<PreparedCompaction> {
        let branch_indices = self.active_branch_indices();
        // Avoid compacting an empty session or one whose leaf is already a compaction checkpoint.
        if branch_indices.is_empty()
            || branch_indices
                .last()
                .is_some_and(|&idx| self.entries[idx].meta.is_compaction)
        {
            return None;
        }

        if self.active_window_message_count() <= 1 {
            return None;
        }

        let reconstructed = self.reconstruct_context();
        if reconstructed.messages.len() <= 1 {
            return None;
        }

        let tokens_before =
            estimate_context_tokens_for_model(&reconstructed.messages, model).total_tokens;
        // Only materialize entries from the active post-compaction window for `select_first_kept_entry_id`
        // and custom compaction strategies (never hydrating already-compacted history).
        let active_start = branch_indices
            .iter()
            .rposition(|&idx| self.entries[idx].meta.is_compaction)
            .map_or(0, |comp_pos| {
                let first_kept = self.entries[branch_indices[comp_pos]]
                    .meta
                    .compaction_first_kept
                    .as_deref()
                    .unwrap_or("");
                if !first_kept.is_empty() {
                    branch_indices[..comp_pos]
                        .iter()
                        .position(|&idx| self.entries[idx].id == first_kept)
                        .unwrap_or(comp_pos)
                } else {
                    comp_pos
                }
            });
        let branch: Vec<SessionEntry> = branch_indices[active_start..]
            .iter()
            .map(|&idx| self.entries[idx].materialize(self.store.as_ref()))
            .collect();
        let first_kept_entry_id =
            select_first_kept_entry_id(&branch, self.compaction_config.keep_recent_tokens);
        let previous_summary = reconstructed
            .latest_compaction
            .as_ref()
            .map(|c| c.summary.clone());
        let previous_details = reconstructed.latest_compaction.as_ref().map(|c| &c.details);
        let transcript_path = self
            .compaction_config
            .include_transcript_path
            .then(|| {
                self.store
                    .transcript_path()
                    .map(|p| p.display().to_string())
            })
            .flatten();
        let details = extract_compaction_details(
            &branch,
            &first_kept_entry_id,
            previous_details,
            model.context_window,
            transcript_path,
        );

        let transcript = reconstructed.to_transcript_context();

        Some(PreparedCompaction {
            input: CompactionInput {
                model: model.clone(),
                transcript,
                branch_entries: branch,
                previous_summary,
                details,
                first_kept_entry_id,
                tokens_before,
                config: self.compaction_config.clone(),
                options,
            },
            strategy: Arc::clone(&self.compaction_strategy),
            expected_leaf_id: self.leaf_id.clone(),
        })
    }

    /// Emit [`SessionEvent::CompactionStart`] (used by hosts splitting prepare/run/commit).
    pub fn notify_compaction_start(&self, tokens_before: u64) {
        self.emit(SessionEvent::CompactionStart { tokens_before });
    }

    /// Execute the prepared compaction strategy against `provider` without borrowing `SessionManager`.
    pub async fn execute_prepared_compaction(
        provider: &dyn StreamProvider,
        prepared: PreparedCompaction,
    ) -> Result<CompactionOutput, SessionError> {
        let context_window = prepared.input.model.context_window;
        let max_summary_chars = prepared.input.config.max_summary_chars;
        let mut output = prepared.strategy.compact(provider, prepared.input).await?;
        output.summary = cap_summary_length(&output.summary, max_summary_chars, context_window);
        Ok(output)
    }

    /// Commit a completed [`CompactionOutput`] into the append-only session tree, emit
    /// [`SessionEvent::CompactionEnd`], and automatically re-queue active named context blocks
    /// that were compacted away so they are restored before the next turn.
    pub fn commit_compaction(
        &mut self,
        output: CompactionOutput,
        tokens_before: u64,
    ) -> Result<CompactionResult, SessionError> {
        let entry = self.append_payload(SessionEntryPayload::Compaction {
            summary: output.summary.clone(),
            first_kept_entry_id: output.first_kept_entry_id.clone(),
            tokens_before,
            usage: output.usage.clone(),
            details: output.details.clone(),
        })?;

        // Mark compacted-away named context blocks for automatic restoration before next turn.
        self.requeue_missing_context_blocks_after_compaction();
        // Immediately evict pre-compaction disk-backed message payloads from RAM.
        self.evict_cold_entries();

        self.emit(SessionEvent::CompactionEnd {
            summary: output.summary.clone(),
            tokens_before,
            first_kept_entry_id: output.first_kept_entry_id.clone(),
            usage: output.usage.clone(),
        });

        Ok(CompactionResult {
            entry_id: entry.id,
            summary: output.summary,
            first_kept_entry_id: output.first_kept_entry_id,
            tokens_before,
            usage: output.usage,
            details: output.details,
        })
    }

    /// Commit a completed [`CompactionOutput`] only if `self.leaf_id` still matches
    /// `expected_leaf_id` (prevents stale compaction from writing onto a newly forked branch).
    pub fn commit_compaction_if_leaf_matches(
        &mut self,
        output: CompactionOutput,
        tokens_before: u64,
        expected_leaf_id: Option<&str>,
    ) -> Result<Option<CompactionResult>, SessionError> {
        if self.leaf_id.as_deref() != expected_leaf_id {
            return Ok(None);
        }
        self.commit_compaction(output, tokens_before).map(Some)
    }

    /// Perform a full compaction immediately. Returns `Ok(None)` if there is nothing to compact.
    pub async fn compact(
        &mut self,
        provider: &dyn StreamProvider,
        model: &Model,
        options: SimpleStreamOptions,
    ) -> Result<Option<CompactionResult>, SessionError> {
        let Some(prepared) = self.prepare_compaction(model, options) else {
            return Ok(None);
        };
        let tokens_before = prepared.input.tokens_before;
        let expected_leaf = prepared.expected_leaf_id.clone();
        self.notify_compaction_start(tokens_before);
        let output = Self::execute_prepared_compaction(provider, prepared).await?;
        self.commit_compaction_if_leaf_matches(output, tokens_before, expected_leaf.as_deref())
    }

    /// Run compaction only if estimated context tokens exceed the model threshold.
    pub async fn auto_compact_if_needed(
        &mut self,
        provider: &dyn StreamProvider,
        model: &Model,
        options: SimpleStreamOptions,
    ) -> Result<Option<CompactionResult>, SessionError> {
        if !self.needs_compaction(model) {
            return Ok(None);
        }
        self.compact(provider, model, options).await
    }

    // ---- Internal Context Block Tracking ----

    /// Collect `(all_branch_context_blocks, visible_context_blocks)` along the active branch
    /// without reconstructing or cloning any `Message` payloads.
    fn collect_branch_context_blocks(
        &self,
    ) -> (BTreeMap<String, String>, BTreeMap<String, String>) {
        let branch = self.active_branch_indices();
        let mut all_blocks = BTreeMap::new();
        let mut latest_compaction_pos = None;
        for (pos, &idx) in branch.iter().enumerate() {
            let slot = &self.entries[idx];
            if slot.meta.is_compaction {
                latest_compaction_pos = Some(pos);
            } else if let Some(SessionEntryPayload::ContextBlock {
                name,
                text,
                ephemeral: false,
            }) = &slot.payload
            {
                all_blocks.insert(name.clone(), text.clone());
            }
        }

        let mut visible_blocks = BTreeMap::new();
        let record_visible = |idx: usize, visible: &mut BTreeMap<String, String>| {
            if let Some(SessionEntryPayload::ContextBlock {
                name,
                text,
                ephemeral: false,
            }) = &self.entries[idx].payload
            {
                visible.insert(name.clone(), text.clone());
            }
        };

        if let Some(comp_pos) = latest_compaction_pos {
            let first_kept = self.entries[branch[comp_pos]]
                .meta
                .compaction_first_kept
                .as_deref()
                .unwrap_or("");
            if !first_kept.is_empty()
                && let Some(kept_start) = branch[..comp_pos]
                    .iter()
                    .position(|&idx| self.entries[idx].id == first_kept)
            {
                for &idx in &branch[kept_start..comp_pos] {
                    record_visible(idx, &mut visible_blocks);
                }
            }
            for &idx in &branch[comp_pos + 1..] {
                record_visible(idx, &mut visible_blocks);
            }
        } else {
            for &idx in &branch {
                record_visible(idx, &mut visible_blocks);
            }
        }

        (all_blocks, visible_blocks)
    }

    fn rebuild_context_tracking_from_branch(&mut self) {
        let (all_branch_context_blocks, visible_context_blocks) =
            self.collect_branch_context_blocks();

        // Preserve any host-set desired_context, merging in branch-known persistent named context blocks.
        for (name, text) in &all_branch_context_blocks {
            if !self.desired_context.iter().any(|(k, _)| k == name) {
                self.desired_context.push((name.clone(), text.clone()));
            }
        }

        self.active_context_hashes.clear();
        for (name, text) in &visible_context_blocks {
            self.active_context_hashes
                .insert(name.clone(), sha256_bytes(text));
        }

        // Queue any desired named context block not currently active with its desired hash.
        self.pending_context.clear();
        for (name, text) in &self.desired_context {
            let hash = sha256_bytes(text);
            if self.active_context_hashes.get(name) != Some(&hash) {
                self.pending_context.push((name.clone(), text.clone()));
            }
        }
    }

    fn requeue_missing_context_blocks_after_compaction(&mut self) {
        let (_, visible_context_blocks) = self.collect_branch_context_blocks();
        self.active_context_hashes.clear();
        for (name, text) in &visible_context_blocks {
            self.active_context_hashes
                .insert(name.clone(), sha256_bytes(text));
        }

        // Re-queue every desired named context block whose current value is no longer visible.
        let mut restored = Vec::new();
        for (name, text) in &self.desired_context {
            let hash = sha256_bytes(text);
            if self.active_context_hashes.get(name) != Some(&hash) {
                restored.push((name.clone(), text.clone()));
            }
        }
        // Preserve any already-queued updates that override desired_context.
        for (name, text) in std::mem::take(&mut self.pending_context) {
            if let Some(existing) = restored.iter_mut().find(|(k, _)| k == &name) {
                existing.1 = text;
            } else {
                restored.push((name, text));
            }
        }
        self.pending_context = restored;
    }
}
