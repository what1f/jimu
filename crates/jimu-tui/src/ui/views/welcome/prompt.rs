//! Centered Option B single-card 1px hairline Composer Dock for the welcome screen.

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};

use crate::engine::render::SafeBuf;
use crate::engine::theme::Theme;
use crate::ui::views::prompt_widget::{
    PromptBg, PromptInfo, PromptPostFlush, PromptStyle, PromptWidget,
};

use super::WelcomePromptFocus;

/// Embedded metadata shown inside the bottom row of the centered welcome composer card.
#[derive(Clone, Copy, Default)]
pub struct WelcomeDockMeta<'a> {
    pub model_name: Option<&'a str>,
    pub effort: Option<&'a str>,
    pub fast_mode: bool,
}

fn dock_surface(theme: &Theme) -> Color {
    if theme.is_bandless() {
        theme.bg_base
    } else {
        theme.bg_dark
    }
}

fn dock_prefix_color(theme: &Theme) -> Color {
    if theme.is_bandless() {
        theme.warning
    } else if theme.is_dark() {
        Color::Rgb(208, 145, 80)
    } else {
        Color::Rgb(168, 102, 40)
    }
}

fn inner_prompt_style(
    focus: WelcomePromptFocus,
    compact: bool,
    surface: Color,
    theme: &Theme,
    placeholder: Option<&'static str>,
    prefix_override: Option<(&'static str, Color)>,
    accent_color_override: Option<Color>,
) -> PromptStyle {
    let prefix = prefix_override.unwrap_or(("> ", dock_prefix_color(theme)));
    PromptStyle {
        focused: focus == WelcomePromptFocus::Focused,
        show_prefix: true,
        vpad_top: 0,
        compact,
        chrome: true,
        chrome_pad_left: 1,
        chrome_pad_right: 1,
        bg: PromptBg::Panel(surface),
        show_borders: false,
        show_accent_line: false,
        placeholder_override: placeholder,
        placeholder_when_focused: prefix_override.is_some(),
        prefix_override: Some(prefix),
        accent_color_override,
        border_color_override: accent_color_override,
        ..PromptStyle::default()
    }
}

/// Measure total outer height of the centered single-card dock (including top/bottom borders,
/// prompt text lines, breathing row on 1-line drafts, and embedded bottom meta row).
pub fn desired_dock_height(
    prompt: &PromptWidget,
    dock_width: u16,
    compact: bool,
    max_height: u16,
    theme: &Theme,
) -> u16 {
    let inner_width = dock_width.saturating_sub(2);
    if inner_width < 4 || max_height <= 3 {
        return max_height.max(3);
    }
    let surface = dock_surface(theme);
    let style = inner_prompt_style(
        WelcomePromptFocus::Focused,
        compact,
        surface,
        theme,
        None,
        None,
        None,
    );
    // Reserve: top border (1) + meta row (1) + bottom border (1) = 3 rows.
    let max_text_rows = max_height.saturating_sub(3).max(1);
    let text_rows = prompt
        .desired_height(inner_width, &style, false, max_text_rows)
        .clamp(1, max_text_rows);
    // Single-line drafts get one calm breathing row between the input and bottom meta row.
    let breathing = u16::from(text_rows == 1 && max_height >= 5);
    (text_rows + breathing + 3).min(max_height).max(3)
}

/// Render the Option B single-card 1px hairline composer dock into `area`.
#[allow(clippy::too_many_arguments)]
pub fn render_dock(
    area: Rect,
    buf: &mut Buffer,
    theme: &Theme,
    focus: WelcomePromptFocus,
    prompt: &mut PromptWidget,
    info: &PromptInfo<'_>,
    meta: WelcomeDockMeta<'_>,
    compact: bool,
    placeholder: Option<&'static str>,
    prefix_override: Option<(&'static str, Color)>,
    accent_color_override: Option<Color>,
) -> (Option<(u16, u16)>, Option<PromptPostFlush>) {
    if area.width < 4 || area.height < 3 {
        return (None, None);
    }

    let focused = focus == WelcomePromptFocus::Focused;
    let surface = dock_surface(theme);
    let border_fg = accent_color_override.unwrap_or(if focused {
        theme.prompt_border_active
    } else {
        theme.prompt_border
    });

    // Paint lifted surface fill across the whole card.
    buf.set_style(area, Style::default().bg(surface));

    // Draw crisp 1px rounded hairline border (╭─╮│╰─╯).
    let border_style = Style::default().fg(border_fg).bg(surface);
    let top_y = area.y;
    let bot_y = area.bottom().saturating_sub(1);
    let left_x = area.x;
    let right_x = area.right().saturating_sub(1);

    for x in left_x..=right_x {
        if let Some(cell) = buf.cell_mut((x, top_y)) {
            cell.set_char(if x == left_x {
                '╭'
            } else if x == right_x {
                '╮'
            } else {
                '─'
            });
            cell.set_style(border_style);
        }
        if let Some(cell) = buf.cell_mut((x, bot_y)) {
            cell.set_char(if x == left_x {
                '╰'
            } else if x == right_x {
                '╯'
            } else {
                '─'
            });
            cell.set_style(border_style);
        }
    }
    for y in (top_y + 1)..bot_y {
        if let Some(cell) = buf.cell_mut((left_x, y)) {
            cell.set_char('│');
            cell.set_style(border_style);
        }
        if let Some(cell) = buf.cell_mut((right_x, y)) {
            cell.set_char('│');
            cell.set_style(border_style);
        }
    }

    let inner_x = left_x + 1;
    let inner_w = area.width.saturating_sub(2);
    let inner_h = area.height.saturating_sub(2);

    // Reserve the bottom interior row for the embedded model + Enter hint whenever height allows.
    let show_meta_row = inner_h >= 2;
    let meta_y = bot_y.saturating_sub(1);
    let prompt_h = if show_meta_row {
        inner_h.saturating_sub(1)
    } else {
        inner_h
    };
    let prompt_rect = Rect {
        x: inner_x,
        y: top_y + 1,
        width: inner_w,
        height: prompt_h,
    };

    let style = inner_prompt_style(
        focus,
        compact,
        surface,
        theme,
        placeholder,
        prefix_override,
        accent_color_override,
    );
    let result = prompt.draw(buf, prompt_rect, None, &style, None, None);

    if show_meta_row && inner_w >= 6 {
        render_dock_meta_row(
            Rect {
                x: inner_x + 1,
                y: meta_y,
                width: inner_w.saturating_sub(2),
                height: 1,
            },
            buf,
            theme,
            surface,
            meta,
            info,
        );
    }

    (result.cursor_pos, result.post_flush_escapes.map(Into::into))
}

fn render_dock_meta_row(
    area: Rect,
    buf: &mut Buffer,
    theme: &Theme,
    surface: Color,
    meta: WelcomeDockMeta<'_>,
    info: &PromptInfo<'_>,
) {
    let mut left_spans: Vec<Span<'static>> = Vec::new();
    if let Some(model) = meta.model_name.filter(|m| !m.is_empty()) {
        left_spans.push(Span::styled(
            model.to_owned(),
            Style::default()
                .fg(theme.text_primary)
                .bg(surface)
                .add_modifier(Modifier::BOLD),
        ));
        if let Some(effort) = meta.effort.filter(|e| !e.is_empty()) {
            left_spans.push(Span::styled(
                format!(" {effort}"),
                theme.muted().bg(surface),
            ));
        }
    }
    if meta.fast_mode {
        if !left_spans.is_empty() {
            left_spans.push(Span::styled("  ", Style::default().bg(surface)));
        }
        left_spans.push(Span::styled(
            "fast",
            Style::default().fg(theme.warning).bg(surface),
        ));
    }
    if let Some(ml) = info.multiline_label.filter(|_| info.multiline) {
        if !left_spans.is_empty() {
            left_spans.push(Span::styled("  ", Style::default().bg(surface)));
        }
        left_spans.push(Span::styled(ml.to_owned(), theme.muted().bg(surface)));
    }
    for flag in info.flags {
        if flag.text.is_empty() || flag.text == "fast" {
            continue;
        }
        if !left_spans.is_empty() {
            left_spans.push(Span::styled("  ", Style::default().bg(surface)));
        }
        let mut st = Style::default()
            .fg(flag.color.unwrap_or(theme.gray))
            .bg(surface);
        if flag.bold {
            st = st.add_modifier(Modifier::BOLD);
        }
        left_spans.push(Span::styled(flag.text.to_owned(), st));
    }

    let enter_hint = Span::styled("⏎", theme.muted().bg(surface));
    let right_w: u16 = 1;

    if !left_spans.is_empty() {
        let max_left = area.width.saturating_sub(right_w + 2);
        let left_line = crate::engine::render::line_utils::truncate_line(
            Line::from(left_spans),
            max_left as usize,
        );
        buf.set_line_safe(area.x, area.y, &left_line, max_left);
    }

    if area.width >= 2 {
        buf.set_span(
            area.right().saturating_sub(right_w),
            area.y,
            &enter_hint,
            right_w,
        );
    }
}
