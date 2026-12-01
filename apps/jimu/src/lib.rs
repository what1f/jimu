//! Unified Jimu CLI: interactive TUI (default), one-shot `-p` CLI, JSONL RPC server, and ACP v1 server.

pub mod core;
pub mod modes;
pub use core::{command_tools, config, docs, hooks, mcp, prompt, providers, session, tools};
pub use modes::acp;
#[cfg(feature = "tui")]
pub use modes::tui;

use jimu_session::{JsonlSessionStore, SessionEntryPayload, SessionStore};
use std::{
    fs,
    path::{Path, PathBuf},
    time::UNIX_EPOCH,
};

/// Find the most recently active non-empty JSONL session recorded for `cwd` under `sessions_dir`.
pub fn find_latest_session_for_cwd(sessions_dir: &Path, cwd: &Path) -> Option<(String, PathBuf)> {
    let entries = fs::read_dir(sessions_dir).ok()?;
    let target_cwd = fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    let mut best: Option<(u64, String, PathBuf)> = None;
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let Some(id) = name.strip_suffix(".jsonl") else {
            continue;
        };
        let store = JsonlSessionStore::new(&path);
        let Ok((header, items)) = store.load() else {
            continue;
        };
        let Some(header_cwd) = header.and_then(|h| h.cwd) else {
            continue;
        };
        let candidate_cwd =
            fs::canonicalize(&header_cwd).unwrap_or_else(|_| PathBuf::from(&header_cwd));
        if candidate_cwd != target_cwd {
            continue;
        }
        let has_messages = items
            .iter()
            .any(|item| matches!(item.payload, SessionEntryPayload::Message { .. }));
        if !has_messages {
            continue;
        }
        let last_ts = items.iter().map(|item| item.timestamp).max().unwrap_or(0);
        let sort_ms = if last_ts > 0 {
            last_ts
        } else {
            fs::metadata(&path)
                .ok()
                .and_then(|m| m.modified().ok())
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0)
        };
        if best.as_ref().is_none_or(|(prev, _, _)| sort_ms > *prev) {
            best = Some((sort_ms, id.to_owned(), path));
        }
    }
    best.map(|(_, id, path)| (id, path))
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
