use super::config::lock_file;
use crate::providers::save;
use std::{
    collections::BTreeSet,
    fs, io,
    path::{Path, PathBuf},
};

pub fn project_root(cwd: &Path) -> PathBuf {
    let cwd = fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_owned());
    cwd.ancestors()
        .find(|p| p.join(".git").exists())
        .unwrap_or(&cwd)
        .to_owned()
}

fn trusted_projects(home: &Path) -> io::Result<BTreeSet<PathBuf>> {
    match fs::read(home.join("trusted_projects.json")) {
        Ok(bytes) => Ok(serde_json::from_slice(&bytes)?),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(BTreeSet::new()),
        Err(e) => Err(e),
    }
}

pub fn is_trusted(home: &Path, root: &Path) -> io::Result<bool> {
    let root = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    Ok(trusted_projects(home)?.contains(&root))
}

pub fn remember(home: &Path, root: &Path) -> io::Result<()> {
    let root = root.canonicalize()?;
    let _lock = lock_file(home, "trusted_projects.json.lock")?;
    let mut roots = trusted_projects(home)?;
    roots.insert(root);
    save(&home.join("trusted_projects.json"), &roots)
}

/// Sources that could execute project-defined code or change the host's settings.
pub(super) fn project_sources(
    root: &Path,
    home: &Path,
    project: bool,
    local: bool,
) -> Vec<&'static str> {
    let dir = root.join(".jimu");
    let shared = super::session::paths_same_dir(&dir, home);
    let mut sources = Vec::new();
    if project && dir.join("settings.json").is_file() {
        sources.push(".jimu/settings.json");
    }
    if local && dir.join("settings.local.json").is_file() {
        sources.push(".jimu/settings.local.json");
    }
    if !shared
        && fs::read_dir(dir.join("extensions")).is_ok_and(|entries| {
            entries
                .flatten()
                .any(|e| super::session::is_js_extension_file(&e.path()) && e.path().is_file())
        })
    {
        sources.push(".jimu/extensions/");
    }
    sources
}

/// Show sensitive section names to the operator without displaying their values.
pub fn describe(root: &Path, source: &str) -> String {
    if !source.ends_with(".json") {
        return source.into();
    }
    let keys = fs::read(root.join(source))
        .ok()
        .and_then(|b| serde_json::from_slice::<serde_json::Map<String, serde_json::Value>>(&b).ok())
        .map(|map| {
            map.keys()
                .filter(|k| {
                    matches!(
                        k.as_str(),
                        "env" | "mcp_servers" | "extensions" | "tui" | "tools"
                    )
                })
                .cloned()
                .collect::<Vec<_>>()
                .join(", ")
        })
        .unwrap_or_default();
    if keys.is_empty() {
        source.into()
    } else {
        format!("{source} ({keys})")
    }
}

pub(super) fn skipped_message(root: &Path) -> String {
    let template = super::localized(
        include_str!("../../locales/en/trust-skipped.txt"),
        include_str!("../../locales/zh/trust-skipped.txt"),
    );
    template
        .trim_end()
        .replace("{project}", &format!("{root:?}"))
}

#[cfg(feature = "tui")]
pub(crate) fn prompt(root: &Path, sources: &[String]) -> String {
    let template = super::localized(
        include_str!("../../locales/en/trust-prompt.txt"),
        include_str!("../../locales/zh/trust-prompt.txt"),
    );
    let lines = sources
        .iter()
        .map(|s| format!("  {}", describe(root, s)))
        .collect::<Vec<_>>()
        .join("\n");
    template
        .trim_end()
        .replace("{sources}", &lines)
        .replace("{project}", &format!("{root:?}"))
}
