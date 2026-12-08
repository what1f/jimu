//! Plain-URL detection over rendered display ratatui Lines.

use std::ops::Range;

use linkify::{LinkFinder, LinkKind};
use ratatui::text::Line;

use crate::engine::markdown::buffers::unicode_display_width;
use crate::engine::markdown::output::HyperlinkTarget;

/// Scan `lines` for plain URLs and return new `HyperlinkTarget` entries that don't overlap any existing target in `existing`.
///
/// `next_id` is the first id to assign; the returned `u32` is the post-scan counter, suitable for stuffing back into `FrozenState::next_link_id`.
pub(crate) fn detect_plain_urls(
    lines: &[Line<'_>],
    existing: &[HyperlinkTarget],
    next_id: u32,
) -> (Vec<HyperlinkTarget>, u32) {
    detect_plain_urls_with_offset(lines, 0, existing, next_id)
}

/// Like [`detect_plain_urls`] but scans `lines` whose first element represents document line `line_index_offset`.
/// Lines fully inside `0..line_index_offset` are assumed to be in `existing` already and are not re-scanned.
/// The dedup overlap check still works because emitted targets use document-absolute `line_index = line_index_offset + i`.
pub(crate) fn detect_plain_urls_with_offset(
    lines: &[Line<'_>],
    line_index_offset: usize,
    existing: &[HyperlinkTarget],
    next_id: u32,
) -> (Vec<HyperlinkTarget>, u32) {
    let mut result = Vec::new();
    let mut current_id = next_id;
    let mut line_text = String::new();
    let mut finder: Option<LinkFinder> = None;

    for (i, line) in lines.iter().enumerate() {
        // `LinkFinder` with Url + Email only matches schemes containing `:` or emails containing `@`.
        // Skipping lines without either byte avoids joining spans and running linkify on ~99% of lines.
        let might_have_link = line
            .spans
            .iter()
            .any(|s| s.content.as_bytes().iter().any(|&b| b == b':' || b == b'@'));
        if !might_have_link {
            continue;
        }
        let line_index = line_index_offset + i;
        // Scan the joined line so a URL split across style spans
        // (pretty-mode link coloring) is one target, not a truncated prefix.
        line_text.clear();
        for span in &line.spans {
            line_text.push_str(span.content.as_ref());
        }

        let lf = finder.get_or_insert_with(|| {
            let mut f = LinkFinder::new();
            f.kinds(&[LinkKind::Url, LinkKind::Email]);
            f
        });
        for_each_plain_link_with(lf, &line_text, |range, url| {
            let col_start = unicode_display_width(line_text.get(..range.start).unwrap_or(""));
            let col_end =
                col_start + unicode_display_width(line_text.get(range.clone()).unwrap_or(""));

            // Dedup: skip if any existing or already-added target overlaps on the same line
            let overlaps = existing.iter().chain(result.iter()).any(|h| {
                h.line_index == line_index
                    && col_start < h.column_range.end
                    && h.column_range.start < col_end
            });

            if !overlaps {
                result.push(HyperlinkTarget {
                    line_index,
                    column_range: col_start..col_end,
                    url,
                    id: current_id,
                });
                current_id += 1;
            }
        });
    }

    (result, current_id)
}

/// Call `f` with the byte range and destination of every plain URL or email
/// in `text`. Emails become `mailto:`; scp remotes (`git@host:path`) are skipped.
pub(crate) fn for_each_plain_link(text: &str, f: impl FnMut(Range<usize>, String)) {
    if !text.as_bytes().iter().any(|&b| b == b':' || b == b'@') {
        return;
    }
    let mut finder = LinkFinder::new();
    finder.kinds(&[LinkKind::Url, LinkKind::Email]);
    for_each_plain_link_with(&finder, text, f);
}

fn for_each_plain_link_with(
    finder: &LinkFinder,
    text: &str,
    mut f: impl FnMut(Range<usize>, String),
) {
    for link in finder.links(text) {
        let start = link.start();
        let end = link.end();
        if start > end
            || end > text.len()
            || !text.is_char_boundary(start)
            || !text.is_char_boundary(end)
        {
            continue;
        }
        let url = match link.kind() {
            LinkKind::Email => {
                if matches!(text.as_bytes().get(end), Some(b':' | b'/')) {
                    continue;
                }
                format!("mailto:{}", link.as_str())
            }
            _ => link.as_str().to_string(),
        };
        f(start..end, url);
    }
}
