use jimu_tools::{BuiltinToolKind, BuiltinToolSet};
use std::collections::BTreeSet;

/// Permission mode governing automatic tool approval across CLI, RPC, and TUI.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PermissionMode {
    Default,
    AcceptEdits,
    BypassPermissions,
}

impl PermissionMode {
    pub const ALL: [Self; 3] = [Self::Default, Self::AcceptEdits, Self::BypassPermissions];

    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim() {
            "default" => Ok(Self::Default),
            "acceptEdits" => Ok(Self::AcceptEdits),
            "bypassPermissions" => Ok(Self::BypassPermissions),
            other => Err(format!(
                "unsupported permission mode `{other}` (expected default, acceptEdits, or bypassPermissions)"
            )),
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::AcceptEdits => "acceptEdits",
            Self::BypassPermissions => "bypassPermissions",
        }
    }

    pub const fn description(self) -> &'static str {
        match self {
            Self::Default => "Ask before edits and commands",
            Self::AcceptEdits => "Auto-approve file edits",
            Self::BypassPermissions => "Auto-approve all tools",
        }
    }
}

/// Single source of truth for classifying built-in and external tools for permission policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolPermissionClass {
    /// Delegating/discovery gateway tools (`tool_search`, `call_tool`, `exec`); their inner tools
    /// pass through approval middleware individually.
    Gateway,
    /// Non-mutating built-in tools (`read`, `find`, `grep`, `sleep`, `web_fetch`).
    ReadOnly,
    /// Workspace file-editing built-in tools (`write`, `edit`, `apply_patch`).
    Edit,
    /// Shell/process execution, monitors, and external/MCP/command tools.
    Execute,
}

/// Classify a tool by its canonical name.
pub fn classify_tool_permission(name: &str) -> ToolPermissionClass {
    match name {
        "tool_search" | "call_tool" | "exec" => ToolPermissionClass::Gateway,
        "read" | "find" | "grep" | "sleep" | "web_fetch" => ToolPermissionClass::ReadOnly,
        "write" | "edit" | "apply_patch" => ToolPermissionClass::Edit,
        _ => ToolPermissionClass::Execute,
    }
}

/// Whether calling `name` requires interactive approval under `mode`.
pub fn tool_requires_approval(name: &str, mode: PermissionMode) -> bool {
    match classify_tool_permission(name) {
        ToolPermissionClass::Gateway | ToolPermissionClass::ReadOnly => false,
        ToolPermissionClass::Edit => matches!(mode, PermissionMode::Default),
        ToolPermissionClass::Execute => !matches!(mode, PermissionMode::BypassPermissions),
    }
}

/// Canonical names of built-in tools managed by the headless `jimu` CLI/host.
pub const ALL_BUILTIN_TOOL_NAMES: &[&str] = &[
    "read",
    "write",
    "edit",
    "apply_patch",
    "find",
    "grep",
    "exec_command",
    "write_stdin",
    "monitor",
    "sleep",
    "web_fetch",
    "exec",
];

/// Fine-grained selection of built-in tools enabled for a session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolSelection {
    enabled: BTreeSet<String>,
}

impl Default for ToolSelection {
    fn default() -> Self {
        Self {
            enabled: ALL_BUILTIN_TOOL_NAMES
                .iter()
                .copied()
                .filter(|name| *name != "apply_patch")
                .map(str::to_owned)
                .collect(),
        }
    }
}

impl ToolSelection {
    pub fn none() -> Self {
        Self {
            enabled: BTreeSet::new(),
        }
    }

    pub fn validate(name: &str) -> Result<(), String> {
        let bare = name.strip_prefix(['+', '-']).unwrap_or(name);
        if ALL_BUILTIN_TOOL_NAMES.contains(&bare) {
            Ok(())
        } else {
            Err(format!("unknown built-in tool `{bare}`"))
        }
    }

    pub fn apply(&mut self, names: &[&str]) -> Result<(), String> {
        for name in names {
            Self::validate(name)?;
        }
        if names.is_empty() || names.iter().any(|s| !s.starts_with(['+', '-'])) {
            self.enabled = names
                .iter()
                .filter(|s| !s.starts_with(['+', '-']))
                .map(|s| (*s).to_owned())
                .collect();
        }
        for name in names {
            if let Some(add) = name.strip_prefix('+') {
                self.enabled.insert(add.to_owned());
            }
            if let Some(remove) = name.strip_prefix('-') {
                self.enabled.remove(remove);
            }
        }
        Ok(())
    }

    pub fn is_empty(&self) -> bool {
        self.enabled.is_empty()
    }

    pub fn is_enabled(&self, name: &str) -> bool {
        self.enabled.contains(name)
    }

    /// Workspace tools built via `WorkspaceTools::build`.
    /// On non-iOS platforms, `exec_command` is registered via `ProcessSessionManager` instead.
    pub fn workspace_tool_set(&self) -> BuiltinToolSet {
        let mut set = BuiltinToolSet::empty();
        for kind in BuiltinToolKind::ALL {
            if !cfg!(target_os = "ios") && kind == BuiltinToolKind::ExecCommand {
                continue;
            }
            if self.is_enabled(kind.name()) {
                set = set.with(kind);
            }
        }
        set
    }

    pub fn uses_process_manager(&self) -> bool {
        self.is_enabled("exec_command") || self.is_enabled("write_stdin")
    }

    pub fn uses_monitor_manager(&self) -> bool {
        self.is_enabled("monitor")
    }
}
