use super::{
    command_tools::{CommandToolConfig, validate_command_tool},
    env::ResolvedEnv,
    hooks::{HooksConfig, validate_hooks_config},
    mcp::McpServerConfig,
    providers::lock_file,
    tools::{PermissionMode, ToolSelection},
    trust,
};
use jimu_ai::ThinkingLevel;
use jimu_kit::{InstructionDiscoveryConfig, WalkBoundary};
use jimu_session::CompactionConfig;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::{
    collections::BTreeMap,
    fs, io,
    path::{Path, PathBuf},
};

/// Configuration for an external shell command rendering the TUI bottom status line.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct StatusLineConfig {
    /// Shell command executed via `sh -c <command>` (receiving JSON state on stdin).
    pub command: String,
    /// Optional periodic refresh interval in milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refresh_ms: Option<u64>,
    /// Optional per-run execution timeout in milliseconds (defaults to 1500ms).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
}

fn parse_env_bool(raw: &str) -> Option<bool> {
    if raw.eq_ignore_ascii_case("true")
        || raw == "1"
        || raw.eq_ignore_ascii_case("yes")
        || raw.eq_ignore_ascii_case("on")
    {
        Some(true)
    } else if raw.eq_ignore_ascii_case("false")
        || raw == "0"
        || raw.eq_ignore_ascii_case("no")
        || raw.eq_ignore_ascii_case("off")
    {
        Some(false)
    } else {
        None
    }
}

fn parse_compact_threshold_value(v: &Value) -> Result<Option<u64>, String> {
    if v.is_null() {
        return Ok(None);
    }
    if let Some(s) = v.as_str() {
        let trimmed = s.trim();
        if trimmed.eq_ignore_ascii_case("off") || trimmed.eq_ignore_ascii_case("none") {
            return Ok(Some(0));
        }
        return Err("expected a nonnegative integer, 'off', or null".to_owned());
    }
    decode::<u64>(v).map(Some)
}

pub fn parse_walk_boundary(value: &str) -> Result<WalkBoundary, String> {
    match value {
        "project-root" => Ok(WalkBoundary::ProjectRoot),
        "filesystem-root" => Ok(WalkBoundary::FilesystemRoot),
        "cwd-only" => Ok(WalkBoundary::CurrentDirOnly),
        _ => Err("Use project-root, filesystem-root, or cwd-only for --walk-boundary.".into()),
    }
}

pub fn parse_instruction_max_bytes(value: &str) -> Result<Option<usize>, String> {
    match value {
        "none" | "unlimited" => Ok(None),
        _ => value.parse().map(Some).map_err(|_| {
            "Use a nonnegative byte count or none for --instruction-max-bytes.".into()
        }),
    }
}

#[derive(Default, Clone)]
pub struct TuiSettings {
    pub theme: Option<String>,
    pub status_line: Option<StatusLineConfig>,
    pub show_header: bool,
    pub tree_show_all: bool,
}

#[derive(Clone)]
pub struct ResolvedConfig {
    pub model: Option<String>,
    pub thinking: ThinkingLevel,
    pub fast: bool,
    pub initial_mode: String,
    pub system_prompt: Option<String>,
    pub compact_tokens: Option<u32>,
    pub compact_threshold_tokens: Option<u64>,
    pub compact_keep_recent_tokens: Option<u64>,
    pub compact_restore_files: bool,
    pub instructions: InstructionDiscoveryConfig,
    pub instructions_disabled: bool,
    pub skill_dirs: Vec<PathBuf>,
    pub skill_walk_boundary: WalkBoundary,
    pub command_tools: BTreeMap<String, CommandToolConfig>,
    pub hooks: HooksConfig,
    pub mcp_servers: BTreeMap<String, McpServerConfig>,
    pub tools: ToolSelection,
    pub env: ResolvedEnv,
    pub tui: TuiSettings,
    pub sources: Vec<String>,
    pub warnings: Vec<String>,
    pub project_root: PathBuf,
    pub project_trusted: bool,
    pub pending_trust: Vec<String>,
}

impl Default for ResolvedConfig {
    fn default() -> Self {
        Self {
            model: None,
            thinking: ThinkingLevel::High,
            fast: false,
            initial_mode: "default".into(),
            system_prompt: None,
            compact_tokens: None,
            compact_threshold_tokens: None,
            compact_keep_recent_tokens: None,
            compact_restore_files: true,
            instructions: Default::default(),
            instructions_disabled: false,
            skill_dirs: Vec::new(),
            skill_walk_boundary: Default::default(),
            command_tools: BTreeMap::new(),
            hooks: HooksConfig::default(),
            mcp_servers: BTreeMap::new(),
            tools: Default::default(),
            env: Default::default(),
            tui: Default::default(),
            sources: Vec::new(),
            warnings: Vec::new(),
            project_root: PathBuf::new(),
            project_trusted: false,
            pending_trust: Vec::new(),
        }
    }
}

#[derive(Clone, Debug)]
pub enum SettingsSource {
    File(PathBuf),
    Inline(Result<Map<String, Value>, String>),
}

#[derive(Clone, Debug, Default)]
pub struct ConfigLoader {
    pub settings: Vec<SettingsSource>,
    pub setting_sources: Option<Vec<String>>,
    pub trust_project: bool,
    pub flags: Map<String, Value>,
    pub tool_specs: Vec<Vec<String>>,
    pub base_dir: PathBuf,
}

impl ConfigLoader {
    pub fn resolve(&self, home: &Path, cwd: &Path) -> ResolvedConfig {
        let root = trust::project_root(cwd);
        let dir = root.join(".jimu");
        let mut cfg = ResolvedConfig {
            project_root: root.clone(),
            ..Default::default()
        };
        let selected = |name: &str| {
            self.setting_sources
                .as_ref()
                .is_none_or(|s| s.iter().any(|v| v == name))
        };
        let user = home.join("settings.json");
        let project = dir.join("settings.json");
        let load_project = selected("project")
            && !(selected("user") && super::session::paths_same_dir(&user, &project));
        let sources = trust::project_sources(&root, home, load_project, selected("local"));
        cfg.project_trusted = self.trust_project
            || (!sources.is_empty()
                && trust::is_trusted(home, &root).unwrap_or_else(|e| {
                    cfg.warnings
                        .push(format!("Could not read trusted projects: {e}"));
                    false
                }));
        if !sources.is_empty() && !cfg.project_trusted {
            cfg.pending_trust = sources.into_iter().map(str::to_owned).collect();
            cfg.warnings.push(super::trust::skipped_message(&root));
        }
        if selected("user") {
            cfg.read_file(&user, false, false);
        }
        if cfg.project_trusted && load_project {
            cfg.read_file(&project, true, false);
        }
        if cfg.project_trusted && selected("local") {
            cfg.read_file(&dir.join("settings.local.json"), false, false);
        }
        let base = if self.base_dir.as_os_str().is_empty() {
            cwd
        } else {
            &self.base_dir
        };
        for (i, source) in self.settings.iter().enumerate() {
            match source {
                SettingsSource::File(path) => cfg.read_file(&base.join(path), false, true),
                SettingsSource::Inline(raw) => {
                    let label = format!("--settings #{}", i + 1);
                    match raw {
                        Ok(obj) => {
                            cfg.sources.push(label.clone());
                            cfg.apply(obj, base, false, &label);
                        }
                        Err(e) => cfg.warnings.push(format!("{label}: {e}")),
                    }
                }
            }
        }
        cfg.apply(&self.flags, base, false, "CLI");
        for names in &self.tool_specs {
            let names: Vec<_> = names.iter().map(String::as_str).collect();
            if let Err(e) = cfg.tools.apply(&names) {
                cfg.warnings.push(e);
            }
        }
        cfg.apply_compaction_env_overrides();
        cfg
    }
}

impl ResolvedConfig {
    /// Build the effective [`CompactionConfig`] resolved from defaults, `settings.json`,
    /// CLI flags, and `JIMU_COMPACT_*` environment overrides.
    pub fn compaction_config(&self) -> CompactionConfig {
        let mut config = CompactionConfig {
            compaction_reserve_tokens: self.compact_tokens,
            threshold_tokens: self.compact_threshold_tokens,
            ..CompactionConfig::default()
        };
        if let Some(keep) = self.compact_keep_recent_tokens {
            config.keep_recent_tokens = keep;
        }
        config
    }

    fn apply_compaction_env_overrides(&mut self) {
        if let Some(raw) = self.env.get("JIMU_COMPACT_RESERVE_TOKENS") {
            let trimmed = raw.trim();
            if !trimmed.is_empty() {
                match trimmed.parse::<u32>() {
                    Ok(n) => self.compact_tokens = Some(n),
                    Err(_) => self.warnings.push(format!(
                        "JIMU_COMPACT_RESERVE_TOKENS: invalid integer '{trimmed}'"
                    )),
                }
            }
        }
        if let Some(raw) = self.env.get("JIMU_COMPACT_THRESHOLD_TOKENS") {
            let trimmed = raw.trim();
            if !trimmed.is_empty() {
                if trimmed.eq_ignore_ascii_case("off") || trimmed.eq_ignore_ascii_case("none") {
                    self.compact_threshold_tokens = Some(0);
                } else {
                    match trimmed.parse::<u64>() {
                        Ok(n) => self.compact_threshold_tokens = Some(n),
                        Err(_) => self.warnings.push(format!(
                            "JIMU_COMPACT_THRESHOLD_TOKENS: use an integer or 'off' (got '{trimmed}')"
                        )),
                    }
                }
            }
        }
        if let Some(raw) = self.env.get("JIMU_COMPACT_KEEP_RECENT_TOKENS") {
            let trimmed = raw.trim();
            if !trimmed.is_empty() {
                match trimmed.parse::<u64>() {
                    Ok(n) => self.compact_keep_recent_tokens = Some(n),
                    Err(_) => self.warnings.push(format!(
                        "JIMU_COMPACT_KEEP_RECENT_TOKENS: invalid integer '{trimmed}'"
                    )),
                }
            }
        }
        if let Some(raw) = self.env.get("JIMU_COMPACT_RESTORE_FILES") {
            let trimmed = raw.trim();
            if !trimmed.is_empty() {
                match parse_env_bool(trimmed) {
                    Some(flag) => self.compact_restore_files = flag,
                    None => self.warnings.push(format!(
                        "JIMU_COMPACT_RESTORE_FILES: use true/false or 1/0 (got '{trimmed}')"
                    )),
                }
            }
        }
    }
    fn read_file(&mut self, path: &Path, project: bool, required: bool) {
        match fs::read_to_string(path) {
            Ok(raw) => self.read_json(
                &raw,
                &path.display().to_string(),
                path.parent().unwrap_or(path),
                project,
            ),
            Err(e) if !required && e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => self.warnings.push(format!("{}: {e}", path.display())),
        }
    }

    fn read_json(&mut self, raw: &str, label: &str, base: &Path, project: bool) {
        match serde_json::from_str::<Map<String, Value>>(raw) {
            Ok(obj) => {
                self.sources.push(label.into());
                self.apply(&obj, base, project, label);
            }
            Err(e) => self.warnings.push(format!("{label}: {e}")),
        }
    }

    fn apply(&mut self, obj: &Map<String, Value>, base: &Path, project: bool, label: &str) {
        for (key, v) in obj {
            if key.contains('.') {
                self.warnings
                    .push(format!("{label}: unknown setting {key}"));
                continue;
            }
            if matches!(
                key.as_str(),
                "instructions" | "skills" | "compaction" | "tui"
            ) {
                if project && key == "tui" {
                    self.warnings
                        .push(format!("{label}: project settings cannot set tui"));
                    continue;
                }
                if let Some(fields) = v.as_object() {
                    for (sub, val) in fields {
                        let path = format!("{key}.{sub}");
                        if key == "tui"
                            && sub == "status_line"
                            && let Some(fields) = val.as_object()
                        {
                            self.merge_status_line(fields, label);
                            continue;
                        }
                        if let Err(e) = self.field(&path, val, base) {
                            self.warnings.push(format!("{label}: {path}: {e}"));
                        }
                    }
                    continue;
                }
            }
            if matches!(key.as_str(), "mcp_servers" | "env" | "command_tools")
                && let Some(map) = v.as_object()
            {
                for (name, entry) in map {
                    let result = if key == "env" {
                        decode(entry).and_then(|value| self.env.set(name, value))
                    } else if key == "command_tools" {
                        if entry.is_null() {
                            self.command_tools.remove(name);
                            Ok(())
                        } else {
                            decode::<CommandToolConfig>(entry).and_then(|mut tool| {
                                tool.base_dir = Some(base.to_path_buf());
                                if !tool.disabled {
                                    validate_command_tool(name, &tool)?;
                                }
                                self.command_tools.insert(name.clone(), tool);
                                Ok(())
                            })
                        }
                    } else if entry.is_null() {
                        self.mcp_servers.remove(name);
                        Ok(())
                    } else {
                        decode::<McpServerConfig>(entry).and_then(|server| {
                            if !server.disabled {
                                super::mcp::validate_server(name, &server)
                                    .map_err(|e| e.to_string())?;
                            }
                            self.mcp_servers.insert(name.clone(), server);
                            Ok(())
                        })
                    };
                    if let Err(e) = result {
                        self.warnings.push(format!("{label}: {key}.{name}: {e}"));
                    }
                }
                continue;
            }
            if key == "hooks" {
                if v.is_null() {
                    self.hooks = HooksConfig::default();
                } else {
                    match decode::<HooksConfig>(v).and_then(|parsed| {
                        validate_hooks_config(&parsed)?;
                        Ok(parsed)
                    }) {
                        Ok(parsed) => self.hooks.extend(parsed),
                        Err(e) => self.warnings.push(format!("{label}: hooks: {e}")),
                    }
                }
                continue;
            }
            if let Err(e) = self.field(key, v, base) {
                self.warnings.push(format!("{label}: {key}: {e}"));
            }
        }
    }

    fn merge_status_line(&mut self, fields: &Map<String, Value>, label: &str) {
        let mut line = self.tui.status_line.clone().unwrap_or(StatusLineConfig {
            command: String::new(),
            refresh_ms: None,
            timeout_ms: None,
        });
        for (key, v) in fields {
            let ok = match key.as_str() {
                "command" => v
                    .as_str()
                    .filter(|s| !s.trim().is_empty())
                    .map(|s| line.command = s.into())
                    .is_some(),
                "refresh_ms" => decode(v).map(|n| line.refresh_ms = n).is_ok(),
                "timeout_ms" => decode(v).map(|n| line.timeout_ms = n).is_ok(),
                _ => false,
            };
            if !ok {
                self.warnings
                    .push(format!("{label}: tui.status_line.{key}: invalid setting"));
            }
        }
        if line.command.is_empty() {
            self.warnings
                .push(format!("{label}: tui.status_line requires a command"));
        } else {
            self.tui.status_line = Some(line);
        }
    }

    fn field(&mut self, key: &str, v: &Value, base: &Path) -> Result<(), String> {
        match key {
            "model" => self.model = decode(v)?,
            "thinking" => self.thinking = decode(v)?,
            "fast" => self.fast = decode(v)?,
            "system_prompt" => self.system_prompt = decode(v)?,
            "permission_mode" => {
                let mode: String = decode(v)?;
                let parsed = PermissionMode::parse(&mode)
                    .map_err(|_| "unknown permission mode".to_owned())?;
                self.initial_mode = parsed.as_str().to_owned();
            }
            "compaction.reserve_tokens" => self.compact_tokens = decode(v)?,
            "compaction.threshold_tokens" => {
                self.compact_threshold_tokens = parse_compact_threshold_value(v)?;
            }
            "compaction.keep_recent_tokens" => self.compact_keep_recent_tokens = decode(v)?,
            "compaction.restore_files" => self.compact_restore_files = decode(v)?,
            "instructions.enabled" => self.instructions_disabled = !decode::<bool>(v)?,
            "instructions.max_bytes" => self.instructions.max_bytes = decode(v)?,
            "instructions.include_user" => self.instructions.include_user_instructions = decode(v)?,
            "instructions.walk_boundary" => {
                self.instructions.walk_boundary = parse_walk_boundary(decode(v)?)?
            }
            "skills.walk_boundary" => self.skill_walk_boundary = parse_walk_boundary(decode(v)?)?,
            "instructions.files" => merge_paths(&mut self.instructions.extra_files, v, base)?,
            "skills.dirs" => merge_paths(&mut self.skill_dirs, v, base)?,
            "tools" => {
                let names = decode::<Vec<&str>>(v)?;
                let mut valid = Vec::new();
                let mut errors = Vec::new();
                for name in &names {
                    match ToolSelection::validate(name) {
                        Ok(()) => valid.push(*name),
                        Err(e) => errors.push(e),
                    }
                }
                if names.is_empty() || !valid.is_empty() {
                    self.tools.apply(&valid)?;
                }
                if !errors.is_empty() {
                    return Err(errors.join(", "));
                }
            }
            "tui.theme" => self.tui.theme = decode(v)?,
            "tui.show_header" => self.tui.show_header = decode(v)?,
            "tui.tree_show_all" => self.tui.tree_show_all = decode(v)?,
            "tui.status_line" if v.is_null() => self.tui.status_line = None,
            _ => return Err("unknown or invalid setting".into()),
        }
        Ok(())
    }
}

fn decode<'a, T: Deserialize<'a>>(v: &'a Value) -> Result<T, String> {
    T::deserialize(v).map_err(|_| "invalid value".into())
}

fn merge_paths(list: &mut Vec<PathBuf>, v: &Value, base: &Path) -> Result<(), String> {
    let paths: Vec<&str> = decode(v)?;
    if paths
        .iter()
        .any(|raw| raw.strip_prefix('-').unwrap_or(raw).is_empty())
    {
        return Err("expected a path".into());
    }
    for raw in paths {
        let path = raw.strip_prefix('-').unwrap_or(raw);
        let resolved = super::session::expand_user_path(Path::new(path), base);
        let path = resolved.canonicalize().unwrap_or(resolved);
        if raw.starts_with('-') {
            list.retain(|p| p != &path);
        } else if !list.contains(&path) {
            list.push(path);
        }
    }
    Ok(())
}

/// Write only the preference the user changed, including when other layers override it.
pub fn save_preference(
    home: &Path,
    group: Option<&str>,
    key: &str,
    value: impl Serialize,
) -> io::Result<()> {
    let _lock = lock_file(home, "settings.json.lock")?;
    let path = home.join("settings.json");
    let mut obj: Map<String, Value> = match fs::read(&path) {
        Ok(bytes) => serde_json::from_slice(&bytes)?,
        Err(e) if e.kind() == io::ErrorKind::NotFound => Map::new(),
        Err(e) => return Err(e),
    };
    let fields = match group {
        Some(group) => obj
            .entry(group)
            .or_insert_with(|| Value::Object(Map::new()))
            .as_object_mut()
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidData, "expected a settings object")
            })?,
        None => &mut obj,
    };
    fields.insert(key.into(), serde_json::to_value(value)?);
    crate::providers::save(&path, &obj)
}
