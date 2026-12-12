use jimu_agent::{AgentToolResult, QueueMode, ToolExecutionMode};
use jimu_ai::{
    CacheRetention, ContentPart, Model, StopReason, ThinkingLevel, ToolDefinition, Usage,
};
use jimu_codemode::CodemodeSandboxOptions;
use jimu_schema::Schema;
use jimu_session::CompactionConfig;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// C-ABI status codes matching `enum JimuStatus` in `include/jimu.h`.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JimuStatus {
    Ok = 0,
    ErrInvalidArgument = 1,
    ErrBusy = 2,
    ErrClosed = 3,
    ErrNotFound = 4,
    ErrIo = 5,
    ErrInternal = 6,
    ErrCancelled = 7,
    ErrBackpressure = 8,
    ErrCorruptSession = 9,
}

/// C-ABI permission mode matching `enum JimuPermissionMode` in `include/jimu.h`.
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JimuPermissionMode {
    Default = 0,
    AcceptEdits = 1,
    Plan = 2,
    BypassPermissions = 3,
}

impl From<jimu_tools::PermissionMode> for JimuPermissionMode {
    fn from(mode: jimu_tools::PermissionMode) -> Self {
        match mode {
            jimu_tools::PermissionMode::Default => Self::Default,
            jimu_tools::PermissionMode::AcceptEdits => Self::AcceptEdits,
            jimu_tools::PermissionMode::Plan => Self::Plan,
            jimu_tools::PermissionMode::BypassPermissions => Self::BypassPermissions,
        }
    }
}

impl From<JimuPermissionMode> for jimu_tools::PermissionMode {
    fn from(mode: JimuPermissionMode) -> Self {
        match mode {
            JimuPermissionMode::Default => Self::Default,
            JimuPermissionMode::AcceptEdits => Self::AcceptEdits,
            JimuPermissionMode::Plan => Self::Plan,
            JimuPermissionMode::BypassPermissions => Self::BypassPermissions,
        }
    }
}

impl TryFrom<u32> for JimuPermissionMode {
    type Error = String;

    fn try_from(raw: u32) -> Result<Self, Self::Error> {
        match raw {
            0 => Ok(Self::Default),
            1 => Ok(Self::AcceptEdits),
            2 => Ok(Self::Plan),
            3 => Ok(Self::BypassPermissions),
            other => Err(format!("invalid JimuPermissionMode value: {other}")),
        }
    }
}

/// C-ABI tool permission class matching `enum JimuToolPermissionClass` in `include/jimu.h`.
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JimuToolPermissionClass {
    Gateway = 0,
    ReadOnly = 1,
    Edit = 2,
    Execute = 3,
}

impl From<jimu_tools::ToolPermissionClass> for JimuToolPermissionClass {
    fn from(class: jimu_tools::ToolPermissionClass) -> Self {
        match class {
            jimu_tools::ToolPermissionClass::Gateway => Self::Gateway,
            jimu_tools::ToolPermissionClass::ReadOnly => Self::ReadOnly,
            jimu_tools::ToolPermissionClass::Edit => Self::Edit,
            jimu_tools::ToolPermissionClass::Execute => Self::Execute,
        }
    }
}

/// C-ABI permission evaluation result matching `struct JimuToolPermissionEvaluation`.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JimuToolPermissionEvaluation {
    pub permission_class: JimuToolPermissionClass,
    pub requires_approval: bool,
    pub blocked_in_plan: bool,
}

#[derive(Debug, Clone, Deserialize)]
pub struct FfiToolSpec {
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default = "default_object_schema")]
    pub parameters: Schema,
    #[serde(default)]
    pub deferred: bool,
    #[serde(default)]
    pub execution_mode: ToolExecutionMode,
}

fn default_object_schema() -> Schema {
    serde_json::json!({
        "type": "object",
        "properties": {}
    })
}

impl FfiToolSpec {
    pub fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: self.name.clone(),
            description: self.description.clone(),
            parameters: self.parameters.clone(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct FfiCompactionConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub compaction_reserve_tokens: Option<u32>,
    #[serde(default)]
    pub threshold_tokens: Option<u64>,
    #[serde(default = "default_keep_recent_tokens")]
    pub keep_recent_tokens: u64,
    #[serde(default = "default_max_summary_chars")]
    pub max_summary_chars: usize,
    #[serde(default = "default_true")]
    pub strip_kept_thinking: bool,
    #[serde(default = "default_true")]
    pub include_transcript_path: bool,
    #[serde(default = "default_true")]
    pub restore_files: bool,
    #[serde(default)]
    pub custom_instructions: Option<String>,
}

fn default_true() -> bool {
    true
}

fn default_keep_recent_tokens() -> u64 {
    jimu_session::DEFAULT_KEEP_RECENT_TOKENS
}

fn default_max_summary_chars() -> usize {
    jimu_session::DEFAULT_MAX_SUMMARY_CHARS
}

impl From<FfiCompactionConfig> for CompactionConfig {
    fn from(c: FfiCompactionConfig) -> Self {
        Self {
            enabled: c.enabled,
            compaction_reserve_tokens: c.compaction_reserve_tokens,
            threshold_tokens: c.threshold_tokens,
            keep_recent_tokens: c.keep_recent_tokens,
            max_summary_chars: c.max_summary_chars,
            strip_kept_thinking: c.strip_kept_thinking,
            include_transcript_path: c.include_transcript_path,
            custom_instructions: c.custom_instructions,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct FfiCodemodeOptions {
    #[serde(default = "default_codemode_timeout")]
    pub timeout_ms: Option<u64>,
    #[serde(default = "default_codemode_mem")]
    pub memory_limit_bytes: usize,
    #[serde(default = "default_codemode_stack")]
    pub max_stack_size: usize,
}

fn default_codemode_timeout() -> Option<u64> {
    Some(jimu_codemode::DEFAULT_TIMEOUT_MS)
}

fn default_codemode_mem() -> usize {
    jimu_codemode::DEFAULT_MEMORY_LIMIT_BYTES
}

fn default_codemode_stack() -> usize {
    jimu_codemode::DEFAULT_MAX_STACK_SIZE
}

impl From<FfiCodemodeOptions> for CodemodeSandboxOptions {
    fn from(o: FfiCodemodeOptions) -> Self {
        Self {
            timeout_ms: o.timeout_ms,
            memory_limit_bytes: o.memory_limit_bytes,
            max_stack_size: o.max_stack_size,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct FfiSessionConfig {
    pub model: Model,
    #[serde(default)]
    pub system_prompt: String,
    #[serde(default)]
    pub tools: Vec<FfiToolSpec>,
    #[serde(default = "default_thinking_off")]
    pub thinking_level: ThinkingLevel,
    #[serde(default)]
    pub fast: bool,
    #[serde(default)]
    pub api_key: Option<String>,
    #[serde(default)]
    pub temperature: Option<f64>,
    #[serde(default)]
    pub max_tokens: Option<u32>,
    #[serde(default)]
    pub cache_retention: CacheRetention,
    #[serde(default)]
    pub headers: Vec<(String, Option<String>)>,
    #[serde(default)]
    pub sampling_params: Map<String, Value>,
    #[serde(default)]
    pub skill_roots: Vec<String>,
    pub skill_discovery: Option<jimu_kit::SkillDiscoveryConfig>,
    #[serde(default = "default_true")]
    pub auto_reload_skills: bool,
    pub instruction_discovery: Option<jimu_kit::InstructionDiscoveryConfig>,
    pub auto_defer_threshold_bytes: Option<usize>,
    #[serde(default = "default_true")]
    pub enable_deferred_gateway: bool,
    #[serde(default)]
    pub enable_codemode: bool,
    #[serde(default)]
    pub codemode_options: Option<FfiCodemodeOptions>,
    #[serde(default)]
    pub persistence_path: Option<String>,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub compaction: Option<FfiCompactionConfig>,
    #[serde(default)]
    pub tool_execution_mode: ToolExecutionMode,
    #[serde(default)]
    pub steering_mode: QueueMode,
    #[serde(default)]
    pub follow_up_mode: QueueMode,
    #[serde(default)]
    pub rollback_first_turn_on_failure: bool,
}

fn default_thinking_off() -> ThinkingLevel {
    ThinkingLevel::Off
}

#[derive(Debug, Clone, Deserialize)]
pub struct FfiPromptRequest {
    #[serde(default)]
    pub id: Option<String>,
    pub content: Vec<ContentPart>,
    #[serde(default)]
    pub is_meta: bool,
}

#[derive(Debug, Clone, Deserialize)]
pub struct FfiBackgroundNotification {
    pub source_id: String,
    pub kind: String,
    pub summary: String,
    pub xml_payload: String,
    #[serde(default)]
    pub timestamp_ms: Option<u64>,
}

#[derive(Debug, Clone, Serialize)]
pub struct FfiHttpRequestHead {
    pub method: String,
    pub url: String,
    pub headers: Vec<(String, String)>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
}

#[derive(Debug, Clone, Serialize)]
pub struct FfiSessionInfo {
    pub session_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_name: Option<String>,
    pub leaf_id: Option<String>,
    pub model: Model,
    pub thinking_level: ThinkingLevel,
    pub fast: bool,
    pub is_running: bool,
    pub resident_tools: Vec<ToolDefinition>,
    pub deferred_tools: Vec<ToolDefinition>,
}

#[derive(Debug, Clone, Serialize)]
pub struct FfiCompactionResultJson {
    pub entry_id: String,
    pub summary: String,
    pub first_kept_entry_id: String,
    pub tokens_before: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usage: Option<Usage>,
}

/// Real-time structured events emitted over FFI to Swift.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum FfiEvent {
    TurnStarted,
    ProviderOutput {
        content_index: usize,
        data: Value,
    },
    TextDelta {
        content_index: usize,
        delta: String,
    },
    ThinkingDelta {
        content_index: usize,
        delta: String,
    },
    ToolStarted {
        tool_call_id: String,
        tool_name: String,
        args: Value,
    },
    ToolUpdated {
        tool_call_id: String,
        tool_name: String,
        args: Value,
        partial_result: AgentToolResult,
    },
    ToolFinished {
        tool_call_id: String,
        tool_name: String,
        result: AgentToolResult,
        is_error: bool,
    },
    RequestUsage {
        model: String,
        provider: String,
        usage: Usage,
    },
    Steered {
        id: String,
        text: String,
    },
    ContextAppended {
        name: String,
        text: String,
    },
    CompactionStarted {
        tokens_before: u64,
    },
    CompactionEnded {
        summary: String,
        tokens_before: u64,
        first_kept_entry_id: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        usage: Option<Usage>,
    },
    TurnEnded {
        stop_reason: StopReason,
        user_message_kept: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        error_message: Option<String>,
    },
}
