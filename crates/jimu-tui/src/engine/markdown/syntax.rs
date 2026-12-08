//! Syntax highlighting support using syntect.

use std::collections::HashSet;
use std::io::Cursor;
use std::path::Path;
use std::sync::{Arc, Mutex};

pub(crate) use anstyle_syntect::to_anstyle;
pub use syntect::highlighting::Style as SyntectStyle;

use syntect::{
    dumps::from_uncompressed_data,
    easy::HighlightLines,
    highlighting::{Theme as SyntectTheme, ThemeSet},
    parsing::{SyntaxReference, SyntaxSet},
};

/// Syntax highlighting configuration.
///
/// Shares a single [`SyntaxSet`] via [`Arc`] so multiple themes never duplicate compiled regex
/// tables, and optionally tracks distinct compiled grammars so the global cache can bound active
/// memory.
pub struct Syntect {
    /// The color theme for syntax highlighting.
    pub theme: SyntectTheme,
    /// All two-face grammars for the pure-Rust regex backend, plus the patched Swift grammar.
    pub syntax_set: Arc<SyntaxSet>,
    /// Optional tracker of distinct syntax names looked up on `syntax_set` (used by global cache).
    touched_grammars: Option<Arc<Mutex<HashSet<String>>>>,
}

impl Syntect {
    /// Create a new Syntect instance from theme bytes.
    /// The theme bytes should be a TextMate `.tmTheme` file.
    pub fn new(theme_bytes: &[u8]) -> Self {
        let mut cursor = Cursor::new(theme_bytes);
        let theme = ThemeSet::load_from_reader(&mut cursor).expect("Failed to load theme");
        Self {
            theme,
            syntax_set: Arc::new(load_syntax_set()),
            touched_grammars: None,
        }
    }

    /// Create a `Syntect` sharing an existing `Arc<SyntaxSet>` and optional grammar usage tracker.
    pub(crate) fn with_shared_syntax_set(
        theme: SyntectTheme,
        syntax_set: Arc<SyntaxSet>,
        touched_grammars: Option<Arc<Mutex<HashSet<String>>>>,
    ) -> Self {
        Self {
            theme,
            syntax_set,
            touched_grammars,
        }
    }

    fn record_grammar<'a>(
        &self,
        syntax: Option<&'a SyntaxReference>,
    ) -> Option<&'a SyntaxReference> {
        if let (Some(syn), Some(tracker)) = (syntax, &self.touched_grammars)
            && let Ok(mut guard) = tracker.lock()
            && !guard.contains(syn.name.as_str())
        {
            guard.insert(syn.name.clone());
        }
        syntax
    }

    /// Find a syntax definition by file path extension.
    pub fn find_syntax_by_file_path(&self, file_path: &Path) -> Option<&SyntaxReference> {
        let ext = file_path.extension()?.to_str()?;
        let found = if is_swift_token(ext) {
            patched_swift(&self.syntax_set)
        } else {
            self.syntax_set.find_syntax_by_extension(ext)
        };
        self.record_grammar(found)
    }

    /// Find a syntax definition by language token (e.g., "rust", "python").
    pub fn find_syntax_by_token(&self, token: &str) -> Option<&SyntaxReference> {
        let found = if is_swift_token(token) {
            patched_swift(&self.syntax_set)
        } else {
            self.syntax_set.find_syntax_by_token(token)
        };
        self.record_grammar(found)
    }

    /// Create a highlighter for the given file path.
    pub fn highlight_lines_by_file_path(&self, file_path: &Path) -> Option<HighlightLines<'_>> {
        Some(HighlightLines::new(
            self.find_syntax_by_file_path(file_path)?,
            &self.theme,
        ))
    }

    /// Create a highlighter for the given language token.
    pub fn highlight_lines_for_token(&self, token: &str) -> Option<HighlightLines<'_>> {
        Some(HighlightLines::new(
            self.find_syntax_by_token(token)?,
            &self.theme,
        ))
    }

    /// Highlighter for a fenced code block *info* string: a language token (`rust`, `python`) or a `lineStart:lineEnd:path` line-range citation.
    /// A citation's path resolves via [`Syntect::find_syntax_by_file_path`].
    /// When the path has no known syntax, the whole string falls back to [`Syntect::find_syntax_by_token`], so plain ` ```lang` blocks keep working.
    pub fn highlight_lines_for_fence_info(&self, fence_info: &str) -> Option<HighlightLines<'_>> {
        Some(HighlightLines::new(
            self.find_syntax_for_fence_info(fence_info)?,
            &self.theme,
        ))
    }

    /// Resolve the [`SyntaxReference`] for a fenced code block *info* string, with the same rules as [`Syntect::highlight_lines_for_fence_info`].
    /// This is exposed so the incremental open-code highlighter can build its resumable `ParseState`/`HighlightState` from the same syntax.
    /// That keeps its output byte-identical to the batch `HighlightLines` path.
    pub(crate) fn find_syntax_for_fence_info(&self, fence_info: &str) -> Option<&SyntaxReference> {
        if let Some((_, _, path)) = parse_line_citation_fence_info(fence_info)
            && let Some(s) = self.find_syntax_by_file_path(Path::new(path))
        {
            return Some(s);
        }
        self.find_syntax_by_token(fence_info)
    }
}

pub(crate) fn load_syntax_set() -> SyntaxSet {
    from_uncompressed_data(include_bytes!(concat!(env!("OUT_DIR"), "/syntaxes.bin")))
        .expect("syntax dump")
}

fn is_swift_token(token: &str) -> bool {
    token.eq_ignore_ascii_case("swift")
}

fn patched_swift(set: &SyntaxSet) -> Option<&SyntaxReference> {
    // Last `.swift` wins: we append the patched grammar after two-face's Swift.
    set.syntaxes().iter().rev().find(|syntax| {
        syntax
            .file_extensions
            .iter()
            .any(|ext| ext.eq_ignore_ascii_case("swift"))
    })
}

/// The path is the segment after the **second** colon; it is then parsed with [`Path::new`].
/// Paths with extra colons in the first two segments are not supported; use a repo-relative or forward-slash form.
fn parse_line_citation_fence_info(info: &str) -> Option<(&str, &str, &str)> {
    let mut it = info.splitn(3, ':');
    let start = it.next()?;
    let end = it.next()?;
    let path = it.next()?;
    if start.is_empty() || !start.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    if end.is_empty() || !end.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    if path.is_empty() {
        return None;
    }
    Some((start, end, path))
}

/// Shared per-line styled segments emitted by `syntect`.
pub(crate) type HighlightedLine = Arc<[(syntect::highlighting::Style, String)]>;

/// Syntax highlight code, returning raw styled segments per line.
/// `fence_info` is the fenced code block *info* string (language tag or citation); see [`Syntect::highlight_lines_for_fence_info`].
/// This function lives here (not in `parse`) so both the parser and the streaming highlighter caches depend one-way on `syntax`.
pub(crate) fn syntax_highlight_raw(
    syntect: Option<&Syntect>,
    fence_info: &str,
    text: &str,
) -> Option<Vec<HighlightedLine>> {
    use syntect::util::LinesWithEndings;

    let syn = syntect?;
    let mut hl = syn.highlight_lines_for_fence_info(fence_info)?;
    let mut lines = Vec::new();
    for line in LinesWithEndings::from(text) {
        let highlighted = hl.highlight_line(line, &syn.syntax_set).ok()?;
        let spans: Arc<[(syntect::highlighting::Style, String)]> = highlighted
            .into_iter()
            .map(|(s, t)| (s, t.to_string()))
            .collect();
        lines.push(spans);
    }
    Some(lines)
}
