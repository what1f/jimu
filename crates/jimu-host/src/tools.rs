//! Built-in tool selection and re-exported unified permission policy from [`jimu_tools`].

pub use jimu_tools::{
    PLAN_MODE_DENIAL_MESSAGE, PermissionMode, ToolPermissionClass, classify_tool_permission,
    tool_blocked_in_plan, tool_requires_approval,
};

use jimu_tools::{BuiltinToolKind, BuiltinToolSet};
use std::collections::BTreeSet;

/// Canonical names of built-in tools managed by the standard host layer.
pub const ALL_BUILTIN_TOOL_NAMES: &[&str] = &[
    "read",
    "write",
    "edit",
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

    /// Return the set of currently enabled built-in tool names.
    pub fn enabled_names(&self) -> std::collections::HashSet<String> {
        self.enabled.iter().cloned().collect()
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
