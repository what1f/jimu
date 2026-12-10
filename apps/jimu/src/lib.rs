//! Unified Jimu CLI: interactive TUI (default), one-shot `-p` CLI, JSONL RPC server, and ACP v1 server.

pub mod core;
pub mod modes;
#[cfg(not(target_os = "ios"))]
pub use core::subprocess;
pub use core::{
    approval, command_tools, config, docs, env, hooks, mcp, prompt, providers, session, tools,
};
pub use modes::acp;
#[cfg(feature = "tui")]
pub use modes::tui;

use std::{
    fs,
    path::{Path, PathBuf},
};

/// Find the most recently active non-empty, non-archived JSONL session recorded for `cwd` under
/// `sessions_dir`.
pub fn find_latest_session_for_cwd(sessions_dir: &Path, cwd: &Path) -> Option<(String, PathBuf)> {
    session::scan_session_records(sessions_dir, Some(cwd), false)
        .into_iter()
        .find(|rec| rec.message_count > 0)
        .map(|rec| (rec.id, rec.path))
}

/// Resolve a `--resume` / `--session` target as either a file path or a full/partial session ID
/// stored under `sessions_dir`.
pub fn resolve_session_target(sessions_dir: &Path, raw: &str) -> Result<PathBuf, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("session identifier cannot be empty".to_string());
    }
    let looks_like_path = trimmed.contains('/')
        || trimmed.contains('\\')
        || trimmed.starts_with('.')
        || trimmed.starts_with("~/")
        || trimmed.ends_with(".jsonl")
        || Path::new(trimmed).exists();
    if looks_like_path {
        if let Some(rest) = trimmed.strip_prefix("~/")
            && let Some(home) = std::env::home_dir()
        {
            return Ok(home.join(rest));
        }
        return Ok(PathBuf::from(trimmed));
    }

    let exact = sessions_dir.join(format!("{trimmed}.jsonl"));
    if exact.is_file() {
        return Ok(exact);
    }

    let needle = trimmed.to_ascii_lowercase();
    let mut matches = Vec::new();
    if let Ok(entries) = fs::read_dir(sessions_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            let Some(id) = name.strip_suffix(".jsonl") else {
                continue;
            };
            if id.to_ascii_lowercase().starts_with(&needle) {
                matches.push((id.to_owned(), path));
            }
        }
    }
    matches.sort_by(|a, b| a.0.cmp(&b.0));
    match matches.len() {
        1 => Ok(matches.remove(0).1),
        0 => Err(format!(
            "no session found matching `{trimmed}` in `{}`",
            sessions_dir.display()
        )),
        _ => {
            let preview: Vec<&str> = matches.iter().take(5).map(|(id, _)| id.as_str()).collect();
            Err(format!(
                "ambiguous session id `{trimmed}` matches multiple sessions: {}",
                preview.join(", ")
            ))
        }
    }
}
