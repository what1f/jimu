//! Centered-axis Option B welcome screen with brand header, 1px single-card composer dock,
//! quiet horizontal action strip, and optional host notes/hints.

use std::path::Path;

use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
use ratatui::buffer::Buffer;
use ratatui::layout::{Position, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use unicode_width::UnicodeWidthStr;

use crate::engine::render::SafeBuf;
use crate::engine::theme::Theme;
use crate::harness::WelcomeBrandLogo;
use crate::ui::views::prompt_widget::{PromptInfo, PromptPostFlush, PromptWidget};

mod logo;
mod prompt;
mod toast;

pub use prompt::WelcomeDockMeta;
pub use toast::paint_welcome_toast;

/// Maximum width of the centered welcome stage (composer dock and aligned elements).
const AXIS_MAX_WIDTH: u16 = 72;
/// Horizontal gap (spaces) between adjacent items in the quiet shortcut strip.
const ACTION_GAP: u16 = 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum WelcomePromptFocus {
    #[default]
    Unfocused,
    Focused,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WelcomeMenuItem<'a> {
    pub label: &'a str,
    pub shortcut: &'a str,
}

pub struct WelcomeConfig<'a> {
    pub title: &'a str,
    pub version: &'a str,
    pub brand_logo: Option<&'a WelcomeBrandLogo>,
    pub subtitle: Option<&'a str>,
    pub notes_title: &'a str,
    pub notes: &'a [String],
    pub menu: &'a [WelcomeMenuItem<'a>],
    pub footer_hint: Option<&'a str>,
    pub placeholder: Option<&'static str>,
}

impl Default for WelcomeConfig<'_> {
    fn default() -> Self {
        Self {
            title: "Terminal",
            version: "",
            brand_logo: None,
            subtitle: None,
            notes_title: "What's new",
            notes: &[],
            menu: &[],
            footer_hint: None,
            placeholder: None,
        }
    }
}

pub struct WelcomeRenderParams<'a> {
    pub config: &'a WelcomeConfig<'a>,
    pub cwd: &'a Path,
    pub prompt_info: PromptInfo<'a>,
    pub dock_meta: WelcomeDockMeta<'a>,
    pub prompt_focus: WelcomePromptFocus,
    pub prompt_prefix_override: Option<(&'static str, Color)>,
    pub prompt_accent_override: Option<Color>,
    pub compact: bool,
    pub selected: Option<usize>,
    pub mouse_pos: Option<(u16, u16)>,
    pub allow_inline_image: bool,
    pub inline_logo_owner_id: u64,
    pub error: Option<&'a str>,
}

#[derive(Default)]
pub struct WelcomeRenderResult {
    pub cursor_pos: Option<(u16, u16)>,
    pub post_flush_escapes: Option<PromptPostFlush>,
    pub menu_rects: Vec<Rect>,
    pub prompt_rect: Option<Rect>,
    pub notes_rect: Option<Rect>,
    pub inline_logo_painted: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WelcomeTarget {
    Menu(usize),
    Prompt,
    Notes,
}

impl WelcomeRenderResult {
    pub fn hit_test(&self, col: u16, row: u16) -> Option<WelcomeTarget> {
        let pos = Position::new(col, row);
        if self.prompt_rect.is_some_and(|r| r.contains(pos)) {
            return Some(WelcomeTarget::Prompt);
        }
        if self.notes_rect.is_some_and(|r| r.contains(pos)) {
            return Some(WelcomeTarget::Notes);
        }
        self.menu_rects
            .iter()
            .position(|rect| rect.contains(pos))
            .map(WelcomeTarget::Menu)
    }

    pub fn handle_mouse(&self, mouse: &MouseEvent) -> Option<WelcomeTarget> {
        matches!(mouse.kind, MouseEventKind::Down(MouseButton::Left))
            .then(|| self.hit_test(mouse.column, mouse.row))
            .flatten()
    }
}

pub fn render_welcome(
    area: Rect,
    buf: &mut Buffer,
    theme: &Theme,
    p: &WelcomeRenderParams<'_>,
    composer: &mut PromptWidget,
) -> WelcomeRenderResult {
    let mut result = WelcomeRenderResult::default();
    if area.width < 12 || area.height < 5 {
        return result;
    }

    let cfg = p.config;
    let margin = if p.compact { 1 } else { 2 };
    let dock_w = area
        .width
        .saturating_sub(margin * 2)
        .min(AXIS_MAX_WIDTH)
        .max(area.width.min(12));
    let dock_x = area.x + (area.width.saturating_sub(dock_w)) / 2;

    let subtitle_h = u16::from(cfg.subtitle.is_some_and(|s| !s.is_empty()));
    let actions_h = u16::from(!cfg.menu.is_empty());
    let hint_h = u16::from(cfg.footer_hint.is_some_and(|s| !s.is_empty()));
    let error_h = u16::from(p.error.is_some_and(|s| !s.is_empty()));
    let notes_h = if cfg.notes.is_empty() {
        0
    } else {
        (cfg.notes.len().min(4) as u16) + 1
    };

    // Reserve space for the prompt first so tall multiline drafts gracefully shrink header padding
    // without overflowing the viewport.
    let min_other = 1 + subtitle_h + actions_h + hint_h + error_h;
    let max_dock_h = (area.height / 2)
        .max(5)
        .min(area.height.saturating_sub(min_other).max(3));
    let dock_h = prompt::desired_dock_height(composer, dock_w, p.compact, max_dock_h, theme);

    let budget_for_header = area
        .height
        .saturating_sub(dock_h + subtitle_h + actions_h + hint_h + error_h + 2);
    let header_h = logo::header_height(
        cfg.brand_logo,
        budget_for_header.max(1),
        dock_w,
        p.allow_inline_image,
    );

    let header_gap: u16 = if area.height >= header_h + subtitle_h + dock_h + actions_h + 6 {
        2
    } else if area.height >= header_h + subtitle_h + dock_h + actions_h + 3 {
        1
    } else {
        0
    };
    let actions_gap = u16::from(actions_h > 0 && area.height >= header_h + dock_h + 4);
    let hint_gap = u16::from(hint_h > 0 && area.height >= header_h + dock_h + actions_h + 5);
    let error_gap = u16::from(error_h > 0);
    let show_notes = notes_h > 0
        && area.height
            >= header_h
                + subtitle_h
                + header_gap
                + dock_h
                + actions_gap
                + actions_h
                + hint_gap
                + hint_h
                + notes_h
                + 2;
    let notes_gap = u16::from(show_notes);
    let effective_notes_h = if show_notes { notes_h } else { 0 };

    let total_h = error_h
        + error_gap
        + header_h
        + subtitle_h
        + header_gap
        + dock_h
        + actions_gap
        + actions_h
        + hint_gap
        + hint_h
        + notes_gap
        + effective_notes_h;

    // Optically center slightly above mathematical midpoint (~40% top slack).
    let slack = area.height.saturating_sub(total_h);
    let mut y = area.y + (slack * 2) / 5;

    if let Some(err) = p.error.filter(|s| !s.is_empty() && y < area.bottom()) {
        let line = Line::styled(err, Style::default().fg(theme.accent_error));
        let w = (line.width() as u16).min(dock_w);
        let x = dock_x + (dock_w.saturating_sub(w)) / 2;
        buf.set_line_safe(x, y, &line, w);
        y += error_h + error_gap;
    }

    // 1. Brand header (Retina inline PNG or half-block pixel art or typographic title).
    let header_rect = Rect {
        x: dock_x,
        y,
        width: dock_w,
        height: header_h.min(area.bottom().saturating_sub(y)),
    };
    let logo_flush = logo::render_brand_header(
        header_rect,
        buf,
        theme,
        cfg.title,
        cfg.version,
        cfg.brand_logo,
        p.allow_inline_image,
        p.inline_logo_owner_id,
    );
    result.inline_logo_painted = logo_flush.is_some();
    y += header_rect.height;

    if let Some(sub) = cfg.subtitle.filter(|s| !s.is_empty() && y < area.bottom()) {
        let line = Line::styled(sub, theme.muted());
        let w = (line.width() as u16).min(dock_w);
        let x = dock_x + (dock_w.saturating_sub(w)) / 2;
        buf.set_line_safe(x, y, &line, w);
        y += 1;
    }

    y += header_gap;

    // 2. Centered Option B 1px hairline single-card Composer Dock.
    let dock_rect = Rect {
        x: dock_x,
        y,
        width: dock_w,
        height: dock_h.min(area.bottom().saturating_sub(y)),
    };
    let (cursor_pos, prompt_flush) = prompt::render_dock(
        dock_rect,
        buf,
        theme,
        p.prompt_focus,
        composer,
        &p.prompt_info,
        p.dock_meta,
        p.compact,
        cfg.placeholder,
        p.prompt_prefix_override,
        p.prompt_accent_override,
    );
    result.cursor_pos = cursor_pos;
    result.prompt_rect = (!dock_rect.is_empty()).then_some(dock_rect);

    // Combine post-flush escapes (prompt image overlay takes precedence; otherwise keep/paint logo).
    result.post_flush_escapes = match (logo_flush, prompt_flush) {
        (Some(mut a), Some(b)) => {
            a.append(b);
            Some(a)
        }
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    };

    y += dock_rect.height + actions_gap;

    // 3. Quiet centered single-row horizontal action strip.
    if !cfg.menu.is_empty() && y < area.bottom() {
        let strip_rect = Rect {
            x: dock_x,
            y,
            width: dock_w,
            height: 1,
        };
        result.menu_rects =
            render_action_strip(strip_rect, buf, theme, cfg.menu, p.selected, p.mouse_pos);
        y += 1;
    }

    // 4. Optional centered footer hint (shown only when host sets one, e.g. missing API key).
    if let Some(hint) = cfg.footer_hint.filter(|s| !s.is_empty()) {
        y += hint_gap;
        if y < area.bottom() {
            let truncated = crate::engine::render::line_utils::truncate_str(hint, dock_w as usize);
            let w = UnicodeWidthStr::width(truncated.as_str()) as u16;
            let x = dock_x + (dock_w.saturating_sub(w)) / 2;
            buf.set_line_safe(x, y, &Line::styled(truncated, theme.muted()), w);
            y += 1;
        }
    }

    // 5. Optional host release notes (compact centered bullets when provided).
    if show_notes {
        y += notes_gap;
        if y < area.bottom() {
            let notes_rect = Rect {
                x: dock_x,
                y,
                width: dock_w,
                height: effective_notes_h.min(area.bottom().saturating_sub(y)),
            };
            render_notes(notes_rect, buf, theme, cfg.notes_title, cfg.notes);
            result.notes_rect = Some(notes_rect);
        }
    }

    result
}

fn render_action_strip(
    area: Rect,
    buf: &mut Buffer,
    theme: &Theme,
    items: &[WelcomeMenuItem<'_>],
    selected: Option<usize>,
    mouse_pos: Option<(u16, u16)>,
) -> Vec<Rect> {
    if area.is_empty() || items.is_empty() {
        return Vec::new();
    }

    // Display the concise shortcut by default; if the host explicitly localized `label`
    // (or `shortcut` is empty), show `label`.
    let texts: Vec<&str> = items
        .iter()
        .map(|item| {
            if !item.label.is_empty() {
                item.label
            } else {
                item.shortcut
            }
        })
        .collect();

    let widths: Vec<u16> = texts
        .iter()
        .map(|t| UnicodeWidthStr::width(*t) as u16)
        .collect();
    let total_items_w: u16 = widths.iter().copied().sum();
    let gap = if items.len() > 1 {
        let full_gaps = ACTION_GAP * (items.len() as u16 - 1);
        if total_items_w + full_gaps <= area.width {
            ACTION_GAP
        } else {
            2
        }
    } else {
        0
    };
    let total_w = total_items_w + gap * (items.len().saturating_sub(1) as u16);
    let mut x = area.x + area.width.saturating_sub(total_w) / 2;
    let mut rects = Vec::with_capacity(items.len());

    for (idx, (text, w)) in texts.into_iter().zip(widths).enumerate() {
        if x >= area.right() {
            break;
        }
        let avail = area.right().saturating_sub(x);
        let draw_w = w.min(avail);
        let rect = Rect {
            x,
            y: area.y,
            width: draw_w,
            height: 1,
        };
        let is_selected = selected == Some(idx);
        let is_hovered = mouse_pos.is_some_and(|(mx, my)| rect.contains(Position::new(mx, my)));

        let style = if is_selected {
            Style::default()
                .fg(theme.text_primary)
                .bg(theme.bg_highlight)
                .add_modifier(Modifier::BOLD)
        } else if is_hovered {
            Style::default().fg(theme.text_primary)
        } else {
            theme.muted()
        };

        buf.set_span(x, area.y, &Span::styled(text, style), draw_w);
        rects.push(rect);
        x = x.saturating_add(draw_w + gap);
    }

    rects
}

fn render_notes(area: Rect, buf: &mut Buffer, theme: &Theme, title: &str, notes: &[String]) {
    if area.is_empty() {
        return;
    }
    let header_style = Style::default()
        .fg(theme.gray_bright)
        .add_modifier(Modifier::DIM);
    buf.set_span(
        area.x,
        area.y,
        &Span::styled(title, header_style),
        area.width,
    );
    let max_text = area.width.saturating_sub(2) as usize;
    for (i, note) in notes.iter().enumerate() {
        let y = area.y + 1 + i as u16;
        if y >= area.bottom() {
            break;
        }
        let truncated = crate::engine::render::line_utils::truncate_str(note, max_text);
        buf.set_span(
            area.x,
            y,
            &Span::styled(format!("• {truncated}"), theme.muted()),
            area.width,
        );
    }
}
