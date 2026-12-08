//! Provides lazily-initialized `Syntect` instances for code highlighting.
//! Dark themes (Dark, TokyoNight) share `grok-night.tmTheme`; Light uses `grok-day.tmTheme` with deepened colors for light backgrounds.
//!
//! ## Terminal-native palette (minimal lock + `terminal` theme)
//!
//! While [`crate::engine::theme::cache::terminal_native_active`] holds (minimal mode's lock, or the `Terminal` kind), syntect still loads a night `.tmTheme`.
//! Its pastel RGB tokens collapse to **White** after naive ANSI-16 quantization, which is invisible on light terminal profiles.
//!
//! On that palette we do **not** detect light/dark. Instead:
//! 1. Near-gray tokens become `Color::Reset` (terminal default fg; always readable).
//! 2. Chromatic tokens map to base ANSI-16 accents (Red/Green/Yellow/Blue/Magenta/Cyan), never White/Black/bright variants.

use std::collections::HashSet;
use std::io::Cursor;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

pub use crate::engine::markdown::Syntect;

use ratatui::style::{Color, Modifier, Style};
use ratatui::text::Span;
use syntect::highlighting::{
    HighlightIterator, HighlightState, Highlighter as SyntectHighlighter, Theme as SyntectTheme,
    ThemeSet,
};
use syntect::parsing::{ParseState, ScopeStack, SyntaxReference, SyntaxSet};

use crate::engine::theme::ThemeKind;

/// Maximum distinct compiled grammars retained in the shared `SyntaxSet` before rotating to a
/// fresh uncompiled dump. Each `fancy-regex` grammar (e.g. TypeScript = ~41 MB, Markdown = ~14 MB,
/// Bash = ~11 MB) compiles hundreds of regex automata permanently into `SyntaxSet`'s `OnceCell`s;
/// capping the hot set prevents active multi-language sessions from accumulating 125–200+ MB.
const MAX_COMPILED_GRAMMARS: usize = 4;

static THEME_GROKNIGHT: OnceLock<SyntectTheme> = OnceLock::new();
static THEME_TOKYONIGHT: OnceLock<SyntectTheme> = OnceLock::new();
static THEME_GROKDAY: OnceLock<SyntectTheme> = OnceLock::new();
static SYNTECT_LOADED: AtomicBool = AtomicBool::new(false);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PaletteSlot {
    GrokNight,
    TokyoNight,
    GrokDay,
}

struct SyntectCache {
    syntax_set: Option<Arc<SyntaxSet>>,
    touched_grammars: Option<Arc<Mutex<HashSet<String>>>>,
    grok_night: Option<Arc<Syntect>>,
    tokyo_night: Option<Arc<Syntect>>,
    grok_day: Option<Arc<Syntect>>,
    last_used: Instant,
}

impl SyntectCache {
    fn new() -> Self {
        Self {
            syntax_set: None,
            touched_grammars: None,
            grok_night: None,
            tokyo_night: None,
            grok_day: None,
            last_used: Instant::now(),
        }
    }

    fn clear_slots(&mut self) -> bool {
        let had = self.syntax_set.is_some()
            || self.grok_night.is_some()
            || self.tokyo_night.is_some()
            || self.grok_day.is_some();
        self.grok_night = None;
        self.tokyo_night = None;
        self.grok_day = None;
        self.syntax_set = None;
        self.touched_grammars = None;
        SYNTECT_LOADED.store(false, Ordering::Relaxed);
        had
    }

    fn cached_slot_refs(&self) -> usize {
        usize::from(self.grok_night.is_some())
            + usize::from(self.tokyo_night.is_some())
            + usize::from(self.grok_day.is_some())
    }
}

fn syntax_cache() -> &'static Mutex<SyntectCache> {
    static CACHE: OnceLock<Mutex<SyntectCache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(SyntectCache::new()))
}

fn load_theme(cell: &'static OnceLock<SyntectTheme>, bytes: &[u8]) -> SyntectTheme {
    cell.get_or_init(|| {
        let mut cursor = Cursor::new(bytes);
        ThemeSet::load_from_reader(&mut cursor).expect("Failed to load theme")
    })
    .clone()
}

fn current_palette_slot() -> PaletteSlot {
    match crate::engine::theme::Theme::current_kind() {
        ThemeKind::Dark
        | ThemeKind::RosePineMoon
        | ThemeKind::OscuraMidnight
        // Terminal remaps every token in `syntect_rgb_to_fg`, so the
        // source palette only has to be a full one — polarity is irrelevant.
        | ThemeKind::Terminal
        | ThemeKind::Auto => PaletteSlot::GrokNight,
        ThemeKind::TokyoNight => PaletteSlot::TokyoNight,
        ThemeKind::Light => PaletteSlot::GrokDay,
    }
}

/// Owned, `'static` line highlighter backed by a shared `Arc<Syntect>`.
///
/// Unlike `HighlightLines<'static>`, dropping an `OwnedHighlighter` releases its reference to the
/// shared `SyntaxSet` so idle eviction can reclaim all compiled `fancy-regex` automata.
pub struct OwnedHighlighter {
    syntect: Arc<Syntect>,
    parse_state: ParseState,
    highlight_state: HighlightState,
}

impl OwnedHighlighter {
    fn from_syntax(syntect: Arc<Syntect>, syntax: &SyntaxReference) -> Self {
        let highlighter = SyntectHighlighter::new(&syntect.theme);
        let parse_state = ParseState::new(syntax);
        let highlight_state = HighlightState::new(&highlighter, ScopeStack::new());
        Self {
            syntect,
            parse_state,
            highlight_state,
        }
    }

    pub fn by_file_path(path: &Path) -> Option<Self> {
        let syntect = get_syntect();
        let syntax = syntect.find_syntax_by_file_path(path)?;
        Some(Self::from_syntax(Arc::clone(&syntect), syntax))
    }

    pub fn by_token(token: &str) -> Option<Self> {
        let syntect = get_syntect();
        let syntax = syntect.find_syntax_by_token(token)?;
        Some(Self::from_syntax(Arc::clone(&syntect), syntax))
    }

    pub fn highlight_line(&mut self, text: &str, fallback: Style) -> Vec<Span<'static>> {
        let owned = format!("{text}\n");
        let highlighter = SyntectHighlighter::new(&self.syntect.theme);
        if let Ok(ops) = self
            .parse_state
            .parse_line(&owned, &self.syntect.syntax_set)
        {
            let mut spans = Vec::new();
            for (style, segment) in
                HighlightIterator::new(&mut self.highlight_state, &ops, &owned, &highlighter)
            {
                let trimmed = segment.trim_end_matches(['\n', '\r']);
                if trimmed.is_empty() {
                    continue;
                }
                spans.push(Span::styled(
                    trimmed.to_owned(),
                    syntect_to_ratatui_fg(style),
                ));
            }
            if !spans.is_empty() {
                return spans;
            }
        }
        vec![Span::styled(text.to_string(), fallback)]
    }
}

/// Convert syntect style to ratatui foreground-only style, quantized for terminal color support (or polarity-safe under the terminal-native lock).
pub fn syntect_to_ratatui_fg(style: syntect::highlighting::Style) -> Style {
    let fg = syntect_rgb_to_fg(style.foreground.r, style.foreground.g, style.foreground.b);
    let mut out = Style::default().fg(fg);
    use syntect::highlighting::FontStyle;
    if style.font_style.contains(FontStyle::BOLD) {
        out = out.add_modifier(Modifier::BOLD);
    }
    if style.font_style.contains(FontStyle::ITALIC) {
        out = out.add_modifier(Modifier::ITALIC);
    }
    if style.font_style.contains(FontStyle::UNDERLINE) {
        out = out.add_modifier(Modifier::UNDERLINED);
    }
    out
}

/// Map a syntect RGB triplet to a ratatui foreground color.
///
/// On the terminal-native palette, uses [`polarity_safe_syntax_fg`]; otherwise quantizes via the normal theme color pipeline.
pub fn syntect_rgb_to_fg(r: u8, g: u8, b: u8) -> Color {
    if crate::engine::theme::cache::terminal_native_active() {
        polarity_safe_syntax_fg(r, g, b)
    } else {
        crate::engine::theme::quantize(Color::Rgb(r, g, b))
    }
}

/// Low-chroma tokens use [`Color::Reset`] so host fg keeps contrast on both polarities.
/// Saturated hues map to base ANSI only — never White, Black, or Light*, which vanish on the opposite polarity.
pub fn polarity_safe_syntax_fg(r: u8, g: u8, b: u8) -> Color {
    let max = r.max(g).max(b) as i32;
    let min = r.min(g).min(b) as i32;
    let chroma = max - min;
    // Night default body (~#c8c8c8) and dim comments are near-gray.
    if chroma < 40 {
        return Color::Reset;
    }
    // Integer HSV hue in degrees [0, 360).
    let (ri, gi, bi) = (r as i32, g as i32, b as i32);
    let h = if max == ri {
        let mut h = (gi - bi) * 60 / chroma;
        if h < 0 {
            h += 360;
        }
        h
    } else if max == gi {
        (bi - ri) * 60 / chroma + 120
    } else {
        (ri - gi) * 60 / chroma + 240
    };
    // Magenta starts at 255° so Tokyo Night purple (#bb9af7, ~261°) lands Magenta rather than Blue; pure blues (~221°) stay Blue
    match h {
        0..30 | 330..=360 => Color::Red,
        30..90 => Color::Yellow,
        90..150 => Color::Green,
        150..210 => Color::Cyan,
        210..255 => Color::Blue,
        _ => Color::Magenta,
    }
}

/// Under the terminal-native lock, syntect tokens are remapped via [`polarity_safe_syntax_fg`].
/// Highlight failure uses `fallback` (typically Reset) so contrast is not lost.
pub fn highlight_line(
    text: &str,
    highlighter: &mut Option<syntect::easy::HighlightLines<'_>>,
    syntect: &Syntect,
    fallback: Style,
) -> Vec<Span<'static>> {
    if let Some(hl) = highlighter.as_mut()
        && let Ok(ranges) = hl.highlight_line(&format!("{text}\n"), &syntect.syntax_set)
    {
        let mut spans = Vec::new();
        for (style, segment) in ranges {
            let mut s = segment.to_owned();
            while s.ends_with('\n') || s.ends_with('\r') {
                s.pop();
            }
            if s.is_empty() {
                continue;
            }
            spans.push(Span::styled(s, syntect_to_ratatui_fg(style)));
        }
        if !spans.is_empty() {
            return spans;
        }
    }
    vec![Span::styled(text.to_string(), fallback)]
}

/// Terminal-native lock reports nominal `Dark`, so this returns the dark theme.
/// Colors are remapped later; do not load a light theme from OS/terminal polarity.
///
/// Shares a single evictable `Arc<SyntaxSet>` across all themes (zero per-theme duplication) and
/// rotates the set when more than `MAX_COMPILED_GRAMMARS` grammars have been compiled and no
/// external highlighters hold references.
pub fn get_syntect() -> Arc<Syntect> {
    let slot = current_palette_slot();
    let mut cache = syntax_cache().lock().unwrap_or_else(|e| e.into_inner());
    cache.last_used = Instant::now();

    let over_budget = cache
        .touched_grammars
        .as_ref()
        .and_then(|t| t.lock().ok().map(|g| g.len() >= MAX_COMPILED_GRAMMARS))
        .unwrap_or(false);
    let mut dropped_old: Option<Arc<SyntaxSet>> = None;
    if over_budget
        && let Some(set) = cache.syntax_set.as_ref()
        && Arc::strong_count(set) <= 1 + cache.cached_slot_refs()
    {
        dropped_old = cache.syntax_set.take();
        cache.clear_slots();
    }

    let syntax_set = cache
        .syntax_set
        .get_or_insert_with(|| {
            SYNTECT_LOADED.store(true, Ordering::Relaxed);
            Arc::new(crate::engine::markdown::syntax::load_syntax_set())
        })
        .clone();
    let tracker = cache
        .touched_grammars
        .get_or_insert_with(|| Arc::new(Mutex::new(HashSet::new())))
        .clone();

    let result = match slot {
        PaletteSlot::GrokNight => cache
            .grok_night
            .get_or_insert_with(|| {
                let theme = load_theme(
                    &THEME_GROKNIGHT,
                    include_bytes!("assets/grok-night.tmTheme"),
                );
                Arc::new(Syntect::with_shared_syntax_set(
                    theme,
                    syntax_set,
                    Some(tracker),
                ))
            })
            .clone(),
        PaletteSlot::TokyoNight => cache
            .tokyo_night
            .get_or_insert_with(|| {
                let theme = load_theme(
                    &THEME_TOKYONIGHT,
                    include_bytes!("assets/tokyo-night.tmTheme"),
                );
                Arc::new(Syntect::with_shared_syntax_set(
                    theme,
                    syntax_set,
                    Some(tracker),
                ))
            })
            .clone(),
        PaletteSlot::GrokDay => cache
            .grok_day
            .get_or_insert_with(|| {
                let theme = load_theme(&THEME_GROKDAY, include_bytes!("assets/grok-day.tmTheme"));
                Arc::new(Syntect::with_shared_syntax_set(
                    theme,
                    syntax_set,
                    Some(tracker),
                ))
            })
            .clone(),
    };
    drop(cache);
    if dropped_old.is_some() {
        drop(dropped_old);
        crate::engine::util::reclaim_allocator_memory();
    }
    result
}

/// Release the cached `SyntaxSet` if it has been idle for at least `max_idle`, freeing all
/// lazily-compiled `fancy-regex` automata and prompting the allocator to return freed pages.
pub fn release_idle_syntect(max_idle: Duration) -> bool {
    if !SYNTECT_LOADED.load(Ordering::Relaxed) {
        return false;
    }
    let mut cache = syntax_cache().lock().unwrap_or_else(|e| e.into_inner());
    if cache.syntax_set.is_none() || cache.last_used.elapsed() < max_idle {
        return false;
    }
    let cleared = cache.clear_slots();
    drop(cache);
    if cleared {
        crate::engine::util::reclaim_allocator_memory();
    }
    cleared
}

/// Immediately drop the cached `SyntaxSet` and reclaim freed allocator pages.
pub fn release_syntect_cache() -> bool {
    let mut cache = syntax_cache().lock().unwrap_or_else(|e| e.into_inner());
    let cleared = cache.clear_slots();
    drop(cache);
    if cleared {
        crate::engine::util::reclaim_allocator_memory();
    }
    cleared
}
