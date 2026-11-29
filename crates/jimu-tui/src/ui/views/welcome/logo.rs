//! Welcome brand header: optional Retina inline PNG, crisp Unicode half-block pixel art,
//! and clean typographic fallback.

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use unicode_width::UnicodeWidthStr;

use crate::engine::render::SafeBuf;
use crate::engine::theme::Theme;
use crate::harness::{PixelArtLogo, WelcomeBrandLogo};
use crate::ui::views::prompt_widget::PromptPostFlush;

#[cfg(feature = "inline-image")]
use crate::engine::render::image_overlay::{image as inline_image, overlay as inline_overlay};

fn legacy_console() -> bool {
    crate::engine::render::glyphs::is_legacy_windows_console()
}

/// Visual `(cols, rows)` of a [`PixelArtLogo`] when rendered with Unicode half-blocks (`▀`/`▄`/`█`).
pub fn pixel_art_size(art: &PixelArtLogo) -> (u16, u16) {
    let cols = art
        .rows
        .iter()
        .map(|row| row.chars().count())
        .max()
        .unwrap_or(0) as u16;
    let rows = art.rows.len().div_ceil(2) as u16;
    (cols, rows)
}

#[cfg(feature = "inline-image")]
fn inline_logo_cells(
    brand: &WelcomeBrandLogo,
    avail_height: u16,
    max_width: u16,
) -> Option<(u16, u16)> {
    let _png = brand.inline_png.as_deref()?;
    if inline_image::detect_graphics_protocol() == inline_image::GraphicsProtocol::None {
        return None;
    }
    if avail_height < 5 || max_width < 12 {
        return None;
    }
    let rows: u16 = if avail_height >= 24 { 6 } else { 5 };
    let (pw, ph) = brand.inline_size.unwrap_or((140, 100));
    let aspect = (pw.max(1) as f64) / (ph.max(1) as f64);
    // Terminal cells are ~1:2 (width:height), so multiply aspect by 2 for cell columns.
    let cols = ((rows as f64) * 2.0 * aspect)
        .round()
        .clamp(4.0, (max_width / 2) as f64) as u16;
    Some((cols, rows))
}

/// Height (in terminal rows) needed for the brand header block.
pub fn header_height(
    brand: Option<&WelcomeBrandLogo>,
    avail_height: u16,
    max_width: u16,
    allow_inline_image: bool,
) -> u16 {
    if let Some(brand) = brand {
        #[cfg(feature = "inline-image")]
        if allow_inline_image
            && let Some((_, rows)) = inline_logo_cells(brand, avail_height, max_width)
        {
            return rows;
        }
        #[cfg(not(feature = "inline-image"))]
        let _ = (allow_inline_image, max_width);

        if !legacy_console()
            && let Some(art) = brand.pixel_art.as_ref()
        {
            let (cols, rows) = pixel_art_size(art);
            if cols > 0 && rows > 0 && cols <= max_width && rows <= avail_height {
                return rows;
            }
        }
    }
    1
}

/// Render the centered brand header into `area`, returning optional post-flush inline-image escapes.
#[allow(clippy::too_many_arguments)]
pub fn render_brand_header(
    area: Rect,
    buf: &mut Buffer,
    theme: &Theme,
    title: &str,
    version: &str,
    brand: Option<&WelcomeBrandLogo>,
    allow_inline_image: bool,
    inline_owner_id: u64,
) -> Option<PromptPostFlush> {
    if area.is_empty() {
        return None;
    }

    #[cfg(feature = "inline-image")]
    if allow_inline_image
        && let Some(brand) = brand
        && let Some(png) = brand.inline_png.as_deref()
        && let Some((logo_cols, logo_rows)) = inline_logo_cells(brand, area.height, area.width)
    {
        let label_line = title_version_line(title, version, theme);
        let label_w = label_line.width() as u16;
        let gap = if label_w > 0 { 3 } else { 0 };
        let total_w = logo_cols + gap + label_w;
        if total_w <= area.width {
            let start_x = area.x + (area.width - total_w) / 2;
            let start_y = area.y + area.height.saturating_sub(logo_rows) / 2;
            if label_w > 0 {
                let text_y = start_y + logo_rows / 2;
                buf.set_line_safe(start_x + logo_cols + gap, text_y, &label_line, label_w);
            }
            return inline_overlay::static_image(
                png,
                logo_cols,
                logo_rows,
                start_x,
                start_y,
                inline_owner_id,
            )
            .map(Into::into);
        }
    }
    #[cfg(not(feature = "inline-image"))]
    let _ = (allow_inline_image, inline_owner_id);

    if !legacy_console()
        && let Some(art) = brand.and_then(|b| b.pixel_art.as_ref())
    {
        let (cols, rows) = pixel_art_size(art);
        if cols > 0 && rows > 0 && rows <= area.height && cols <= area.width {
            let label_line = if art.replaces_title {
                if version.is_empty() {
                    Line::default()
                } else {
                    Line::from(Span::styled(version.to_owned(), theme.muted()))
                }
            } else {
                title_version_line(title, version, theme)
            };
            let label_w = label_line.width() as u16;
            let gap = if label_w > 0 { 2 } else { 0 };
            let total_w = (cols + gap + label_w).min(area.width);
            let start_x = area.x + (area.width.saturating_sub(total_w)) / 2;
            let start_y = area.y + (area.height.saturating_sub(rows)) / 2;
            let art_rect = Rect {
                x: start_x,
                y: start_y,
                width: cols.min(area.width),
                height: rows,
            };
            render_pixel_art(art_rect, buf, theme, art);
            if label_w > 0 && start_x + cols + gap < area.right() {
                let text_y = if art.replaces_title {
                    start_y + rows.saturating_sub(1)
                } else {
                    start_y + rows / 2
                };
                let avail = area.right().saturating_sub(start_x + cols + gap);
                buf.set_line_safe(start_x + cols + gap, text_y, &label_line, avail);
            }
            return None;
        }
    }

    // Clean typographic fallback: bold title + muted version centered on one row.
    let line = title_version_line(title, version, theme);
    let w = (line.width() as u16).min(area.width);
    let x = area.x + (area.width.saturating_sub(w)) / 2;
    let y = area.y + area.height / 2;
    buf.set_line_safe(x, y, &line, w);
    None
}

fn title_version_line(title: &str, version: &str, theme: &Theme) -> Line<'static> {
    let mut spans = Vec::new();
    if !title.is_empty() {
        spans.push(Span::styled(
            title.to_owned(),
            Style::default()
                .fg(theme.text_primary)
                .add_modifier(Modifier::BOLD),
        ));
    }
    if !version.is_empty() {
        if !spans.is_empty() {
            spans.push(Span::raw(" "));
        }
        spans.push(Span::styled(version.to_owned(), theme.muted()));
    }
    Line::from(spans)
}

fn resolve_pixel_color(ch: char, art: &PixelArtLogo, theme: &Theme) -> Option<Color> {
    if ch == '.' || ch == ' ' {
        return None;
    }
    let &(_, dark, light) = art.palette.iter().find(|(k, _, _)| *k == ch)?;
    if theme.is_bandless() {
        // Distinguish warm accent tones from neutral monochrome on 16-color terminals.
        let is_accent = matches!(dark, Color::Rgb(r, _, b) if r > b.saturating_add(40));
        Some(if is_accent {
            theme.warning
        } else {
            theme.text_primary
        })
    } else if theme.is_dark() {
        Some(dark)
    } else {
        Some(light)
    }
}

fn render_pixel_art(area: Rect, buf: &mut Buffer, theme: &Theme, art: &PixelArtLogo) {
    let bg = theme.bg_base;
    let term_rows = area.height as usize;
    for r in 0..term_rows {
        let top_row = art.rows.get(r * 2).map(String::as_str).unwrap_or("");
        let bot_row = art.rows.get(r * 2 + 1).map(String::as_str).unwrap_or("");
        let mut top_chars = top_row.chars();
        let mut bot_chars = bot_row.chars();
        let y = area.y + r as u16;
        for c in 0..area.width {
            let top = top_chars
                .next()
                .and_then(|ch| resolve_pixel_color(ch, art, theme));
            let bot = bot_chars
                .next()
                .and_then(|ch| resolve_pixel_color(ch, art, theme));
            let x = area.x + c;
            let Some(cell) = buf.cell_mut((x, y)) else {
                continue;
            };
            match (top, bot) {
                (Some(t), Some(b)) if t == b => {
                    cell.set_char('█');
                    cell.set_style(Style::default().fg(t).bg(bg));
                }
                (Some(t), Some(b)) => {
                    cell.set_char('▀');
                    cell.set_style(Style::default().fg(t).bg(b));
                }
                (Some(t), None) => {
                    cell.set_char('▀');
                    cell.set_style(Style::default().fg(t).bg(bg));
                }
                (None, Some(b)) => {
                    cell.set_char('▄');
                    cell.set_style(Style::default().fg(b).bg(bg));
                }
                (None, None) => {}
            }
        }
    }
}

/// Compact display width helper used when checking title width.
#[allow(dead_code)]
pub(super) fn text_width(s: &str) -> u16 {
    UnicodeWidthStr::width(s) as u16
}
