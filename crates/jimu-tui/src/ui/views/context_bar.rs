// Adapted from the Grok Build pager (Apache-2.0). Copyright 2023-2026 SpaceXAI.

//! Context usage bar: shows token usage in the status bar.
//!
//! Default builds a `Line<'static>` of styled spans: `8.5K / 1.0M` (actual tokens, colored by usage percentage).
//! On hover, replaces the tokens with a progress bar and percentage, e.g. `█████ 42.0%`.
//! The bar width is derived from the default string length so the hover line is the same total width; no layout shift on hover.
//! The default is right-padded to a minimum of 6 columns so the width invariant holds even for degenerate inputs like `0 / 9`.

use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};

use super::progress_bar::progress_bar_spans;
use crate::engine::theme::Theme;

/// Format a percentage as a fixed-width 5-char string. `< 10`: `"X.XX%"` (e.g. `"0.00%"`,
/// `"5.12%"`). `10–99`: `"XX.X%"` (e.g. `"20.1%"`, `"99.9%"`).
pub fn fmt_pct5(pct: f64) -> String {
    if pct >= 100.0 {
        "MAX %".to_string()
    } else if pct < 10.0 {
        format!("{pct:.2}%")
    } else {
        format!("{pct:.1}%")
    }
}

/// Format a token count as a compact string (≤4 chars). `0–999`: `"0"`, `"12"`, `"999"`. `1K–9.9K`:
/// `"1.2K"` (4 chars). `10K–999K`: `"12K"`, `"999K"` (≤4 chars). `1M–9.9M`: `"1.2M"` (4 chars).
/// `10M+`: `"12M"`, `"123M"` (≤4 chars).
pub fn fmt_tokens(n: u64) -> String {
    if n < 1_000 {
        n.to_string()
    } else if n < 10_000 {
        format!("{:.1}K", n as f64 / 1_000.0)
    } else if n < 1_000_000 {
        format!("{}K", n / 1_000)
    } else if n < 10_000_000 {
        format!("{:.1}M", n as f64 / 1_000_000.0)
    } else {
        format!("{}M", n / 1_000_000)
    }
}

/// A breakpoint for color blending: at `pct` percent, the bar color is `color`.
#[derive(Debug, Clone, Copy)]
pub struct ColorBreakpoint {
    pub pct: f64,
    pub color: Color,
}

/// Default breakpoints: text_primary, then accent_user, then warning, then accent_error. Breakpoint
/// colors are raw RGB. The final color from [`blend_color`] is quantized by the caller (see
/// [`context_bar_line`]) so the output matches the terminal's capability level.
pub fn default_breakpoints(theme: &Theme) -> Vec<ColorBreakpoint> {
    vec![
        ColorBreakpoint {
            pct: 0.0,
            color: theme.text_primary,
        },
        ColorBreakpoint {
            pct: 50.0,
            color: theme.accent_user,
        },
        ColorBreakpoint {
            pct: 65.0,
            color: theme.accent_user,
        },
        ColorBreakpoint {
            pct: 75.0,
            color: theme.warning,
        },
        ColorBreakpoint {
            pct: 85.0,
            color: theme.warning,
        },
        ColorBreakpoint {
            pct: 95.0,
            color: theme.accent_error,
        },
    ]
}

/// Blend between breakpoints for a given percentage.
pub fn blend_color(pct: f64, breakpoints: &[ColorBreakpoint]) -> Color {
    let Some(first) = breakpoints.first() else {
        return Color::Reset;
    };
    if pct <= first.pct {
        return first.color;
    }
    for w in breakpoints.windows(2) {
        let [prev, next] = w else {
            continue;
        };
        if pct <= next.pct {
            let t = (pct - prev.pct) / (next.pct - prev.pct);
            return lerp_color(prev.color, next.color, t as f32);
        }
    }
    breakpoints.last().map(|b| b.color).unwrap_or(Color::Reset)
}

/// Linear interpolation between two colors.
fn lerp_color(a: Color, b: Color, t: f32) -> Color {
    let interpolable = |c: Color| matches!(c, Color::Rgb(..) | Color::Indexed(_));
    if !interpolable(a) || !interpolable(b) {
        return if t < 0.5 { a } else { b };
    }
    let (ar, ag, ab) = color_to_rgb(a);
    let (br, bg, bb) = color_to_rgb(b);
    let t = t.clamp(0.0, 1.0);
    let r = (ar as f32 + (br as f32 - ar as f32) * t).round() as u8;
    let g = (ag as f32 + (bg as f32 - ag as f32) * t).round() as u8;
    let b_ch = (ab as f32 + (bb as f32 - ab as f32) * t).round() as u8;
    match (a, b) {
        (Color::Indexed(_), _) | (_, Color::Indexed(_)) => {
            Color::Indexed(crate::engine::render::color::nearest_indexed(r, g, b_ch))
        }
        _ => Color::Rgb(r, g, b_ch),
    }
}

/// RGB for any color variant, using a neutral fallback for `Reset`. Needed for gradients that lerp
/// across named breakpoints after the theme quantized to ANSI on lower-color terminals. Those still
/// produce meaningful intermediate colors instead of collapsing all inputs onto one fallback.
fn color_to_rgb(c: Color) -> (u8, u8, u8) {
    // (198, 198, 198) matches the FG-equivalent used elsewhere when the terminal owns the actual default fg color
    crate::engine::render::color::resolve_to_rgb(c).unwrap_or((198, 198, 198))
}

/// The separator character between status bar items.
pub const SEPARATOR: &str = "│";

/// Width of the percentage field on hover (`fmt_pct5` always returns 5 chars).
const PCT_WIDTH: u16 = 5;
/// Width of the gap between the progress bar and the percentage on hover.
const BAR_PCT_GAP: u16 = 1;

/// The default is right-padded to a minimum of 6 columns (`BAR_PCT_GAP + PCT_WIDTH`) so the
/// invariant holds for every input. Without the pad, degenerate cases like `0 / 9` (5 chars) would
/// mismatch the hovered line, which rounds up to 6 (zero-width bar, gap, percentage).
pub fn context_bar_line(
    used_tokens: Option<u64>,
    total_tokens: Option<u64>,
    hovered: bool,
    theme: &Theme,
) -> Option<Line<'static>> {
    context_bar_line_for_session(used_tokens, total_tokens, hovered, theme, false)
}

/// Like [`context_bar_line`], but takes a [`crate::harness::ContextMeterSnapshot`] directly so
/// the header bar and status bar share [`crate::harness::ContextMeterSnapshot::used_percent`].
pub fn context_bar_line_for_snapshot(
    snapshot: &crate::harness::ContextMeterSnapshot,
    hovered: bool,
    theme: &Theme,
) -> Option<Line<'static>> {
    let total = u64::from(snapshot.context_window);
    if total == 0 {
        return None;
    }
    let used = snapshot.effective_tokens();
    let pct = snapshot.used_percent().clamp(0.0, 100.0);
    Some(render_context_bar_line(used, total, pct, hovered, theme))
}

/// Like [`context_bar_line`], but omits the bar for gateway/chat-kind sessions.
pub fn context_bar_line_for_session(
    used_tokens: Option<u64>,
    total_tokens: Option<u64>,
    hovered: bool,
    theme: &Theme,
    gateway_chat: bool,
) -> Option<Line<'static>> {
    if gateway_chat {
        return None;
    }
    let used = used_tokens?;
    let total = total_tokens.filter(|&t| t > 0)?;
    let pct = (used as f64 / total as f64 * 100.0).min(100.0);
    Some(render_context_bar_line(used, total, pct, hovered, theme))
}

fn render_context_bar_line(
    used: u64,
    total: u64,
    pct: f64,
    hovered: bool,
    theme: &Theme,
) -> Line<'static> {
    // Default form drives the line width: `used / total`, right-padded to the minimum hover width so both states render at the same width
    let mut token_str = format!("{} / {}", fmt_tokens(used), fmt_tokens(total));
    let natural_width = token_str.chars().count() as u16;
    let min_width = BAR_PCT_GAP + PCT_WIDTH;
    if natural_width < min_width {
        token_str.push_str(&" ".repeat((min_width - natural_width) as usize));
    }
    let total_width = natural_width.max(min_width);

    // Urgency color shared by both branches so the default still shows high-usage warnings without requiring the user to hover
    let breakpoints = default_breakpoints(theme);
    let color = crate::engine::theme::quantize(blend_color(pct, &breakpoints));

    if hovered {
        // Bar fills the space the default tokens would occupy, minus the gap and the percentage
        // `total_width >= min_width` by construction, so this subtraction is safe
        let bar_width = total_width - min_width;
        let mut spans =
            progress_bar_spans(bar_width, pct as f32 / 100.0, color, theme.bg_highlight);
        spans.push(Span::styled(" ", Style::default().bg(theme.bg_base)));
        spans.push(Span::styled(
            fmt_pct5(pct),
            Style::default().fg(theme.text_secondary).bg(theme.bg_base),
        ));
        Line::from(spans)
    } else {
        Line::from(Span::styled(
            token_str,
            Style::default().fg(color).bg(theme.bg_base),
        ))
    }
}
