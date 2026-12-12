//! Optional post-compaction workspace file restorer for hosts with a local workspace.

use crate::{PostCompactRestoreCtx, PostCompactRestorer, RestoredContextBlock};
use jimu_ai::{BoxFuture, CancelToken};
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

/// Context block name used for restored post-compaction workspace files.
pub const POST_COMPACT_FILES_CONTEXT_NAME: &str = "post_compact_files";

/// Maximum number of recent files restored after compaction.
pub const POST_COMPACT_MAX_FILES: usize = 5;

/// Maximum tokens restored per individual file after compaction.
pub const POST_COMPACT_SINGLE_FILE_MAX_TOKENS: u64 = 5_000;

/// Maximum cumulative token pool for restored files after compaction.
pub const POST_COMPACT_FILES_MAX_POOL_TOKENS: u64 = 25_000;

/// Skip reading files larger than 2 MiB to keep post-compaction latency and RAM bounded.
const MAX_READABLE_FILE_BYTES: u64 = 2 * 1024 * 1024;

/// Deterministically re-injects recently modified (then recently read) workspace files from the
/// compaction ledger within a bounded token pool (`min(25_000, context_window / 8)` total,
/// `5_000` tokens per file, up to 5 files).
#[derive(Debug, Clone)]
pub struct WorkspaceFileRestorer {
    cwd: PathBuf,
    max_files: usize,
    per_file_max_tokens: u64,
    max_pool_tokens: u64,
}

impl WorkspaceFileRestorer {
    pub fn new(cwd: impl Into<PathBuf>) -> Self {
        Self {
            cwd: cwd.into(),
            max_files: POST_COMPACT_MAX_FILES,
            per_file_max_tokens: POST_COMPACT_SINGLE_FILE_MAX_TOKENS,
            max_pool_tokens: POST_COMPACT_FILES_MAX_POOL_TOKENS,
        }
    }

    pub fn with_limits(
        mut self,
        max_files: usize,
        per_file_max_tokens: u64,
        max_pool_tokens: u64,
    ) -> Self {
        self.max_files = max_files;
        self.per_file_max_tokens = per_file_max_tokens;
        self.max_pool_tokens = max_pool_tokens;
        self
    }

    fn resolve_path(&self, raw: &str) -> PathBuf {
        let path = Path::new(raw);
        if path.is_absolute() {
            path.to_path_buf()
        } else {
            self.cwd.join(path)
        }
    }
}

impl PostCompactRestorer for WorkspaceFileRestorer {
    fn restore<'a>(
        &'a self,
        ctx: PostCompactRestoreCtx<'a>,
        cancel: CancelToken,
    ) -> BoxFuture<'a, Option<RestoredContextBlock>> {
        Box::pin(async move {
            if cancel.is_cancelled() || self.max_files == 0 || self.max_pool_tokens == 0 {
                return None;
            }
            let pool_tokens = if ctx.model.context_window == 0 {
                self.max_pool_tokens
            } else {
                (u64::from(ctx.model.context_window) / 8).min(self.max_pool_tokens)
            };
            if pool_tokens == 0 {
                return None;
            }

            // Priority: modified files (newest first), then read-only files (newest first).
            let candidates = ctx
                .details
                .modified_files
                .iter()
                .rev()
                .map(|p| (p.as_str(), "modified"))
                .chain(
                    ctx.details
                        .read_files
                        .iter()
                        .rev()
                        .map(|p| (p.as_str(), "read")),
                );

            let mut seen: HashSet<PathBuf> = HashSet::new();
            let mut remaining = pool_tokens;
            let mut sections: Vec<String> = Vec::new();

            for (raw_path, status) in candidates {
                if cancel.is_cancelled() || sections.len() >= self.max_files || remaining == 0 {
                    break;
                }
                let resolved = self.resolve_path(raw_path);
                let dedup_key = fs::canonicalize(&resolved).unwrap_or_else(|_| resolved.clone());
                if !seen.insert(dedup_key) {
                    continue;
                }
                let Ok(meta) = fs::metadata(&resolved) else {
                    continue;
                };
                if !meta.is_file() || meta.len() > MAX_READABLE_FILE_BYTES {
                    continue;
                }
                let Ok(bytes) = fs::read(&resolved) else {
                    continue;
                };
                if bytes.contains(&0) {
                    continue;
                }
                let Ok(text) = String::from_utf8(bytes) else {
                    continue;
                };

                let cap_tokens = self.per_file_max_tokens.min(remaining);
                let cap_bytes = (cap_tokens as usize).saturating_mul(4);
                let snippet = truncate_file_70_30(&text, cap_bytes);
                let block = format!(
                    "<restored-file path=\"{raw_path}\" status=\"{status}\">\n{snippet}\n</restored-file>"
                );
                let used = (block.len() as u64).div_ceil(4).max(1);
                remaining = remaining.saturating_sub(used);
                sections.push(block);
            }

            if sections.is_empty() {
                return None;
            }

            let mut text = String::from(
                "Recently active workspace files restored after compaction (use read for full contents if truncated):\n\n",
            );
            text.push_str(&sections.join("\n\n"));

            Some(RestoredContextBlock {
                name: POST_COMPACT_FILES_CONTEXT_NAME.to_owned(),
                text,
            })
        })
    }
}

fn truncate_file_70_30(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_string();
    }
    let total_lines = text.lines().count();
    let marker = format!("\n...[truncated, total {total_lines} lines]...\n");
    if max_bytes <= marker.len() + 16 {
        let mut end = max_bytes.min(text.len());
        while end > 0 && !text.is_char_boundary(end) {
            end -= 1;
        }
        return text[..end].to_string();
    }
    let budget = max_bytes - marker.len();
    let mut head_end = (budget * 7) / 10;
    while head_end > 0 && !text.is_char_boundary(head_end) {
        head_end -= 1;
    }
    let tail_budget = budget - head_end;
    let mut tail_start = text.len().saturating_sub(tail_budget);
    while tail_start < text.len() && !text.is_char_boundary(tail_start) {
        tail_start += 1;
    }
    let mut out = String::with_capacity(head_end + marker.len() + (text.len() - tail_start));
    out.push_str(&text[..head_end]);
    out.push_str(&marker);
    out.push_str(&text[tail_start..]);
    out
}
