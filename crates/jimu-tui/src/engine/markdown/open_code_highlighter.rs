//! Streaming-render syntect caches for fenced code blocks in the unfrozen tail.
//! Two complementary strategies sit behind one entry point ([`OpenCodeHighlighter::highlight_block`]):
//!
//! - **Still-open trailing block** (closing ``` not arrived): persists syntect's *resumable* per-line state across `rerender_tail` calls.
//!   [`ParseState`] and [`HighlightState`] carry over, so each committed line is highlighted exactly once.
//!   Without it, every push re-ran syntect over the whole growing block: O(N²) over the stream (~35 ms/push near the end of a ~1000-line block).
//! - **Closed blocks trapped in the tail** (e.g. inside an open list, which can never checkpoint): memoizes the batch highlight.
//!   The memo is keyed on `(fence_info, body)`, so syntect runs once per distinct fence body instead of once per streamed chunk.
//!   A re-run cost ~50 to 100 ms; one recorded UI freeze hit 4.5 s.
//!
//! Both paths are byte-identical to a one-shot batch render.
//! Invalidation is wholesale: the streaming renderer drops this struct on any theme/style/width reset.
//!
//! # Invariants relied upon (open-block path)
//!
//! - **Append-only:** while a block is open the source only grows by appending.
//!   Because nothing freezes, the block's start offset within the tail is stable.
//!   Both are guarded defensively here; on any mismatch the persisted state is discarded and rebuilt from scratch.
//! - **One `Event::Text` per pass:** `TextMergeWithOffset` coalesces the block body into a single `Event::Text`.
//!   So this is invoked once per block per render pass and only needs to persist *across* passes.

use std::collections::HashMap;
use std::sync::Arc;

use syntect::highlighting::{
    HighlightIterator, HighlightState, Highlighter, Style as SyntectStyle,
};
use syntect::parsing::{ParseState, ScopeStack};
use syntect::util::LinesWithEndings;

use crate::engine::markdown::syntax::{Syntect, syntax_highlight_raw};

/// Per-line highlight output: shared styled `(style, text)` segments for one line.
type HlLine = Arc<[(SyntectStyle, String)]>;

/// Byte budget for memoized closed-fence bodies; cleared wholesale on overflow.
/// Sized in body bytes (not entries) because pulldown can split a list-indented fence into per-line `Event::Text` fragments.
/// If live bodies ever exceed the budget the memo degrades to recomputing each pass, never to unbounded memory or wrong output.
const CLOSED_MEMO_CAP_BYTES: usize = 256 * 1024;

/// Streaming syntect caches for fenced code blocks in the unfrozen tail (see module docs).
/// Holds incremental state for the single still-open trailing block, plus a memo for closed blocks the tail re-parses every pass.
/// Owns all the low-level syntect state so the parser/renderer don't have to.
pub(crate) struct OpenCodeHighlighter {
    /// Language/info token of the block currently cached.
    /// A change means a different syntax (and colors), so the cache must be rebuilt.
    fence_info: String,
    /// Block start offset within the tail.
    /// A change means we are looking at a different block, so the cache must be rebuilt.
    start_in_tail: usize,
    /// Bytes highlighted up to and including the last committed `\n`.
    committed_len: usize,
    /// Highlighted, newline-terminated lines (one entry per committed line).
    committed_lines: Vec<HlLine>,
    /// syntect parse state AFTER the last committed (newline-terminated) line.
    parse_state: ParseState,
    /// syntect highlight state AFTER the last committed line.
    highlight_state: HighlightState,
    /// Memo for **closed** fences still in the unfrozen tail (`fence_info -> body -> highlighted lines`).
    /// Nested maps keep the hot lookup allocation-free.
    /// Invalidation is inherited from `self` (the streaming renderer drops this struct on any theme/style/width reset).
    closed_memo: HashMap<String, HashMap<String, Vec<HlLine>>>,
    /// Total body bytes currently memoized, for the `CLOSED_MEMO_CAP_BYTES` budget check.
    closed_memo_bytes: usize,
}

impl OpenCodeHighlighter {
    /// Create an empty cache.
    /// The `parse_state`/`highlight_state` are seeded with the plain-text syntax as placeholders.
    /// The empty `fence_info` sentinel makes the first [`highlight`](Self::highlight) call take the rebuild branch and install the correct syntax.
    pub(crate) fn new(syn: &Syntect) -> Self {
        let highlighter = Highlighter::new(&syn.theme);
        Self {
            fence_info: String::new(),
            start_in_tail: 0,
            committed_len: 0,
            committed_lines: Vec::new(),
            // Seeded invalid; rebuilt on first highlight (see doc above).
            parse_state: ParseState::new(syn.syntax_set.find_syntax_plain_text()),
            highlight_state: HighlightState::new(&highlighter, ScopeStack::new()),
            closed_memo: HashMap::new(),
            closed_memo_bytes: 0,
        }
    }

    /// Highlight a fenced block body from the streaming tail, routing to the right cache.
    /// A body reaching the EOF of the tail (block still streaming) takes the incremental open-block path; the rest take the closed-fence memo.
    /// This is the single entry point, so the parser carries no cache policy.
    pub(crate) fn highlight_block(
        &mut self,
        syn: &Syntect,
        fence_info: &str,
        start_in_tail: usize,
        body_reaches_eof: bool,
        text: &str,
    ) -> Option<Vec<HlLine>> {
        if body_reaches_eof {
            self.highlight(syn, fence_info, start_in_tail, text)
        } else {
            self.highlight_closed(syn, fence_info, text)
        }
    }

    /// Batch-highlight a **closed** fence body, memoized on `(fence_info, body)`.
    /// The memo makes syntect run once per distinct body.
    /// Theme stability follows [`highlight`](Self::highlight): the streaming renderer drops this struct on any style change.
    fn highlight_closed(
        &mut self,
        syn: &Syntect,
        fence_info: &str,
        text: &str,
    ) -> Option<Vec<HlLine>> {
        if let Some(hit) = self.closed_memo.get(fence_info).and_then(|m| m.get(text)) {
            // The hit clone is the same accepted O(lines)/pass residual as the open-block return below (see TODO on `highlight`)
            return Some(hit.clone());
        }
        // Fast path: when a streaming open code fence just received its closing ``` line
        // (possibly alongside a few final code lines), reuse `committed_lines` and only
        // highlight the tiny uncommitted suffix instead of re-highlighting the entire block.
        let lines = if fence_info == self.fence_info
            && self.committed_len > 0
            && self.committed_len <= text.len()
            && self.committed_prefix_matches(text)
        {
            if self.committed_len == text.len() {
                self.committed_lines.clone()
            } else if let Some(uncommitted) = text.get(self.committed_len..) {
                let mut out = self.committed_lines.clone();
                let highlighter = Highlighter::new(&syn.theme);
                let mut parse_state = self.parse_state.clone();
                let mut highlight_state = self.highlight_state.clone();
                let mut ok = true;
                for line in LinesWithEndings::from(uncommitted) {
                    match parse_state.parse_line(line, &syn.syntax_set) {
                        Ok(ops) => {
                            let highlighted: HlLine = HighlightIterator::new(
                                &mut highlight_state,
                                &ops,
                                line,
                                &highlighter,
                            )
                            .map(|(s, t)| (s, t.to_string()))
                            .collect();
                            out.push(highlighted);
                        }
                        Err(_) => {
                            ok = false;
                            break;
                        }
                    }
                }
                if ok {
                    out
                } else {
                    syntax_highlight_raw(Some(syn), fence_info, text)?
                }
            } else {
                syntax_highlight_raw(Some(syn), fence_info, text)?
            }
        } else {
            syntax_highlight_raw(Some(syn), fence_info, text)?
        };
        if self.closed_memo_bytes.saturating_add(text.len()) > CLOSED_MEMO_CAP_BYTES {
            self.closed_memo.clear();
            self.closed_memo_bytes = 0;
        }
        let prev = self
            .closed_memo
            .entry(fence_info.to_owned())
            .or_default()
            .insert(text.to_owned(), lines.clone());
        debug_assert!(prev.is_none(), "miss-checked key cannot already exist");
        self.closed_memo_bytes += text.len();
        Some(lines)
    }

    /// Highlight the open block body `text` (the full body so far, append-only), reusing persisted syntect state where possible.
    /// The caller MUST therefore pass a [`Syntect`] whose `theme` is stable for the lifetime of a given open block.
    /// A theme swap must go through a cache reset (the streaming renderer does this in `set_style`).
    fn highlight(
        &mut self,
        syn: &Syntect,
        fence_info: &str,
        start_in_tail: usize,
        text: &str,
    ) -> Option<Vec<HlLine>> {
        // Rebuild from scratch when anything that would change the output from the very first line changes
        // That is the language (different syntax/colors), the block position (a different block), or a non-append-only edit to the body
        let needs_rebuild = fence_info != self.fence_info
            || start_in_tail != self.start_in_tail
            || !self.committed_prefix_matches(text);
        if needs_rebuild {
            // `syntax` is only needed to (re)seed the parser, so it is resolved here rather than on the warm path where it would be wasted work
            let syntax = syn.find_syntax_for_fence_info(fence_info)?;
            let highlighter = Highlighter::new(&syn.theme);
            fence_info.clone_into(&mut self.fence_info);
            self.start_in_tail = start_in_tail;
            self.committed_len = 0;
            self.committed_lines.clear();
            self.parse_state = ParseState::new(syntax);
            self.highlight_state = HighlightState::new(&highlighter, ScopeStack::new());
        }

        // Nothing new since the last committed `\n`: return the cached lines without constructing a `Highlighter`
        if self.committed_len == text.len() {
            return Some(self.committed_lines.clone());
        }

        // Walk only the not-yet-committed remainder.
        let highlighter = Highlighter::new(&syn.theme);
        let mut tentative: Option<HlLine> = None;
        let Some(rest) = text.get(self.committed_len..) else {
            return Some(self.committed_lines.clone());
        };
        for line in LinesWithEndings::from(rest) {
            if line.ends_with('\n') {
                // The line is final: highlight it once and permanently advance the persisted state
                // On a (practically unreachable) parse error, invalidate the cache so the next pass rebuilds from scratch
                // That avoids resuming from a now-inconsistent `parse_state` and matches the stateless batch fallback
                let ops = match self.parse_state.parse_line(line, &syn.syntax_set) {
                    Ok(ops) => ops,
                    Err(_) => {
                        self.fence_info.clear();
                        return None;
                    }
                };
                let highlighted: HlLine =
                    HighlightIterator::new(&mut self.highlight_state, &ops, line, &highlighter)
                        .map(|(s, t)| (s, t.to_string()))
                        .collect();
                self.committed_lines.push(highlighted);
                self.committed_len += line.len();
            } else {
                // The trailing line has no `\n` yet: it is still streaming and may be extended by the next push
                // Highlight it on CLONES so the committed state stays anchored at the last `\n`
                let mut parse_state = self.parse_state.clone();
                let mut highlight_state = self.highlight_state.clone();
                let ops = match parse_state.parse_line(line, &syn.syntax_set) {
                    Ok(ops) => ops,
                    Err(_) => {
                        self.fence_info.clear();
                        return None;
                    }
                };
                tentative = Some(
                    HighlightIterator::new(&mut highlight_state, &ops, line, &highlighter)
                        .map(|(s, t)| (s, t.to_string()))
                        .collect::<HlLine>(),
                );
            }
        }

        let mut out = self.committed_lines.clone();
        if let Some(last) = tentative {
            out.push(last);
        }
        Some(out)
    }

    /// Number of committed (`\n`-terminated) lines currently cached for the open block.
    pub(crate) fn committed_lines_len(&self) -> usize {
        self.committed_lines.len()
    }

    pub(crate) fn fence_info(&self) -> &str {
        &self.fence_info
    }

    pub(crate) fn start_in_tail(&self) -> usize {
        self.start_in_tail
    }

    /// Incrementally highlight ONLY the newly appended bytes of the active open code block
    /// (since `committed_len`), returning `(prev_committed_lines_len, newly_committed_lines, tentative_line)`.
    /// Returns `None` if the active block doesn't match or parse fails (caller falls back to full tail render).
    pub(crate) fn highlight_open_delta(
        &mut self,
        syn: &Syntect,
        fence_info: &str,
        start_in_tail: usize,
        text: &str,
    ) -> Option<(usize, Vec<HlLine>, Option<HlLine>)> {
        if fence_info != self.fence_info
            || start_in_tail != self.start_in_tail
            || !self.committed_prefix_matches(text)
        {
            return None;
        }
        let prev_committed = self.committed_lines.len();
        if self.committed_len == text.len() {
            return Some((prev_committed, Vec::new(), None));
        }
        let highlighter = Highlighter::new(&syn.theme);
        let rest = text.get(self.committed_len..)?;
        let mut newly_committed = Vec::new();
        let mut tentative: Option<HlLine> = None;
        for line in LinesWithEndings::from(rest) {
            if line.ends_with('\n') {
                let ops = match self.parse_state.parse_line(line, &syn.syntax_set) {
                    Ok(ops) => ops,
                    Err(_) => {
                        self.fence_info.clear();
                        return None;
                    }
                };
                let highlighted: HlLine =
                    HighlightIterator::new(&mut self.highlight_state, &ops, line, &highlighter)
                        .map(|(s, t)| (s, t.to_string()))
                        .collect();
                self.committed_lines.push(Arc::clone(&highlighted));
                newly_committed.push(highlighted);
                self.committed_len += line.len();
            } else {
                let mut parse_state = self.parse_state.clone();
                let mut highlight_state = self.highlight_state.clone();
                let ops = match parse_state.parse_line(line, &syn.syntax_set) {
                    Ok(ops) => ops,
                    Err(_) => {
                        self.fence_info.clear();
                        return None;
                    }
                };
                tentative = Some(
                    HighlightIterator::new(&mut highlight_state, &ops, line, &highlighter)
                        .map(|(s, t)| (s, t.to_string()))
                        .collect::<HlLine>(),
                );
            }
        }
        Some((prev_committed, newly_committed, tentative))
    }

    /// Whether the committed prefix is still a prefix of `text` (append-only safety check).
    /// Allocation-free: walks the stored styled segments, whose texts concatenate back to the original first `committed_len` bytes.
    fn committed_prefix_matches(&self, text: &str) -> bool {
        if self.committed_len > text.len() {
            return false;
        }
        let bytes = text.as_bytes();
        let mut pos = 0;
        for line in &self.committed_lines {
            for (_, piece) in line.iter() {
                let end = pos + piece.len();
                if bytes.get(pos..end) != Some(piece.as_bytes()) {
                    return false;
                }
                pos = end;
            }
        }
        pos == self.committed_len
    }
}
