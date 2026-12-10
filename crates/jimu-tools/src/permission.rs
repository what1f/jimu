//! Single source of truth for tool permission modes and tool risk classification.

use serde::{Deserialize, Serialize};

/// Model-facing refusal returned when a mutating or execution tool is invoked in `Plan` mode.
pub const PLAN_MODE_DENIAL_MESSAGE: &str =
    "Plan mode allows inspection only. Present a plan without changing files or running commands.";

/// Unified four-tier permission mode governing tool approval across CLI, TUI, ACP, RPC, and SDKs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum PermissionMode {
    /// Ask before file edits, shell execution, and external tools.
    #[default]
    Default,
    /// Auto-approve workspace file edits; ask before execution and external tools.
    AcceptEdits,
    /// Read-only planning: allow read-only and gateway tools, deny mutating/execution tools.
    Plan,
    /// Auto-approve all local, external, and remote tools.
    #[serde(rename = "bypassPermissions")]
    BypassPermissions,
}

impl PermissionMode {
    /// Canonical ordering of all permission modes for UI cycling and pickers.
    pub const ALL: [Self; 4] = [
        Self::Default,
        Self::AcceptEdits,
        Self::Plan,
        Self::BypassPermissions,
    ];

    /// Parse a permission mode identifier (accepting standard names and legacy aliases).
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim() {
            "default" | "ask" => Ok(Self::Default),
            "acceptEdits" | "auto_edit" => Ok(Self::AcceptEdits),
            "plan" | "read_only" => Ok(Self::Plan),
            "bypassPermissions" | "yolo" => Ok(Self::BypassPermissions),
            other => Err(format!(
                "unsupported permission mode `{other}` (expected default, acceptEdits, plan, or bypassPermissions)"
            )),
        }
    }

    /// Canonical wire/config identifier.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::AcceptEdits => "acceptEdits",
            Self::Plan => "plan",
            Self::BypassPermissions => "bypassPermissions",
        }
    }

    /// Short display label for interactive mode selectors (e.g. ACP session modes).
    pub const fn display_name(self) -> &'static str {
        match self {
            Self::Default => "Ask before changes",
            Self::AcceptEdits => "Accept workspace edits",
            Self::Plan => "Plan",
            Self::BypassPermissions => "Allow all tools",
        }
    }

    /// Concise description for CLI/TUI pickers.
    pub const fn description(self) -> &'static str {
        match self {
            Self::Default => "Ask before edits and commands",
            Self::AcceptEdits => "Auto-approve file edits",
            Self::Plan => "Read-only planning without changes",
            Self::BypassPermissions => "Auto-approve all tools",
        }
    }
}

/// Single source of truth for classifying built-in and external tools for permission policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ToolPermissionClass {
    /// Delegating/discovery gateway tools (`tool_search`, `call_tool`, `exec`); their inner tools
    /// pass through approval middleware individually.
    Gateway,
    /// Non-mutating built-in tools (`read`, `find`, `grep`, `sleep`, `web_fetch`).
    ReadOnly,
    /// Workspace file-editing built-in tools (`write`, `edit`).
    Edit,
    /// Shell/process execution, monitors, and external/MCP/command tools.
    Execute,
}

/// Classify a tool by its canonical name.
pub fn classify_tool_permission(name: &str) -> ToolPermissionClass {
    match name {
        "tool_search" | "call_tool" | "exec" => ToolPermissionClass::Gateway,
        "read" | "find" | "grep" | "sleep" | "web_fetch" => ToolPermissionClass::ReadOnly,
        "write" | "edit" => ToolPermissionClass::Edit,
        _ => ToolPermissionClass::Execute,
    }
}

/// Whether calling `name` is disallowed under [`PermissionMode::Plan`].
pub fn tool_blocked_in_plan(name: &str) -> bool {
    matches!(
        classify_tool_permission(name),
        ToolPermissionClass::Edit | ToolPermissionClass::Execute
    )
}

/// Whether calling `name` requires interactive approval under `mode`.
///
/// Note: in [`PermissionMode::Plan`], mutating/executing tools are blocked by policy rather than
/// prompted; this helper still returns `true` for them so callers checking "is this auto-approved?"
/// never treat them as auto-allowed.
pub fn tool_requires_approval(name: &str, mode: PermissionMode) -> bool {
    match classify_tool_permission(name) {
        ToolPermissionClass::Gateway | ToolPermissionClass::ReadOnly => false,
        ToolPermissionClass::Edit => matches!(mode, PermissionMode::Default | PermissionMode::Plan),
        ToolPermissionClass::Execute => !matches!(mode, PermissionMode::BypassPermissions),
    }
}
