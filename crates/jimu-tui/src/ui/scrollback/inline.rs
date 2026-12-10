//! Render finalized entries for the terminal's native scrollback.

use std::path::Path;

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};
use unicode_width::UnicodeWidthStr;

use crate::engine::render::Renderable;
use crate::engine::theme::Theme;

use super::appearance::AppearanceConfig;
use super::wrappers::EntryRenderer;
use super::{
    BlockBackground, DisplayMode, EntryId, RenderBlock, ScrollbackEntry, ScrollbackState,
    ToolCallBlock,
};

/// Native main-screen scrollback inline image anchored on an [`InlineRow`].
#[derive(Debug, Clone)]
pub struct InlineMediaRow {
    pub info: super::media::InlineMediaInfo,
    pub cols: u16,
    /// Image height in terminal cells.
    pub rows: u16,
    /// Number of blank placeholder rows reserved in the parent `Vec<InlineRow>` (to skip on emit).
    pub placeholder_rows: u16,
}

/// A styled terminal row and whether its source continues onto the next row.
#[derive(Debug, Clone)]
pub struct InlineRow {
    pub line: Line<'static>,
    pub soft_wrap: bool,
    /// Present on the top anchor row of a `rows`-tall inline image committed to native scrollback.
    /// The subsequent `rows - 1` placeholder rows belong to the same image.
    pub media: Option<InlineMediaRow>,
}

/// Display mode for a block crossing the native scrollback commit frontier.
pub fn inline_display_mode(block: &RenderBlock, collapse_thinking: bool) -> DisplayMode {
    match block {
        RenderBlock::ToolCall(ToolCallBlock::Edit(_)) => DisplayMode::Expanded,
        RenderBlock::ToolCall(
            tc @ (ToolCallBlock::Search(_)
            | ToolCallBlock::Read(_)
            | ToolCallBlock::ListDir(_)
            | ToolCallBlock::MemorySearch(_)
            | ToolCallBlock::IntegrationSearch(_)),
        ) if tc.is_success() => DisplayMode::Collapsed,
        RenderBlock::ToolCall(_) => DisplayMode::Truncated,
        RenderBlock::Thinking(_) if collapse_thinking => DisplayMode::Collapsed,
        _ => DisplayMode::Expanded,
    }
}

/// Appearance shared by the live inline tail (disables inline Mermaid PNG placeholders so
/// streaming blocks in the Ratatui bottom viewport keep readable text until finalized).
pub fn inline_appearance(base: &AppearanceConfig) -> AppearanceConfig {
    let mut a = inline_commit_appearance(base);
    a.render_mermaid = super::appearance::RenderMermaid::Off;
    a
}

/// Appearance for finalized entries committed into the terminal's native main-screen scrollback.
/// Preserves `render_mermaid` so diagrams emit as inline images on Kitty / iTerm2 terminals.
pub fn inline_commit_appearance(base: &AppearanceConfig) -> AppearanceConfig {
    let mut a = base.clone();
    a.show_timestamps = false;
    a.scrollback.layout.block_pad_left = 0;
    a.scrollback.layout.block_pad_right = 0;
    a.scrollback.blocks.thinking.body_dim_italic = true;
    a.scrollback.blocks.thinking.collapsed_expand_hint = true;
    a.scrollback.blocks.thinking.rail_under_bullet = true;
    a.scrollback.blocks.prompt.bg = BlockBackground::None;
    a
}

/// Render a block already in its inline display mode. The host supplies the localized truncation footer.
/// A zero row limit preserves the full output.
pub fn render_inline(
    entry: &ScrollbackEntry,
    appearance: &AppearanceConfig,
    cwd: Option<&Path>,
    width: u16,
    max_rows: u16,
    truncation_footer: impl FnOnce(u16) -> Line<'static>,
) -> Vec<InlineRow> {
    render_inline_internal(
        entry,
        appearance,
        cwd,
        width,
        max_rows,
        false,
        truncation_footer,
    )
}

/// Render a finalized block for one-shot emission into native main-screen scrollback,
/// attaching [`InlineMediaRow`] anchors when native inline media is active.
pub fn render_inline_for_commit(
    entry: &ScrollbackEntry,
    appearance: &AppearanceConfig,
    cwd: Option<&Path>,
    width: u16,
    max_rows: u16,
    truncation_footer: impl FnOnce(u16) -> Line<'static>,
) -> Vec<InlineRow> {
    render_inline_internal(
        entry,
        appearance,
        cwd,
        width,
        max_rows,
        true,
        truncation_footer,
    )
}

fn render_inline_internal(
    entry: &ScrollbackEntry,
    appearance: &AppearanceConfig,
    cwd: Option<&Path>,
    width: u16,
    max_rows: u16,
    native_scrollback_media: bool,
    truncation_footer: impl FnOnce(u16) -> Line<'static>,
) -> Vec<InlineRow> {
    if width == 0 {
        return Vec::new();
    }
    let theme = Theme::current();
    let renderer = EntryRenderer::new(entry, &theme)
        .with_appearance_ref(appearance)
        .with_cwd(cwd)
        .with_tick(0)
        .with_flat_background(true)
        .with_hide_accent(true)
        .with_dim_accent(true)
        .with_native_scrollback_media(native_scrollback_media);
    let full_height = renderer.desired_height(width);
    let height = if max_rows == 0 {
        full_height
    } else {
        max_rows.min(full_height)
    };
    if height == 0 {
        return Vec::new();
    }

    let mut buf = Buffer::empty(Rect::new(0, 0, width, height));
    renderer.render(Rect::new(0, 0, width, full_height), &mut buf);
    let mut wraps = renderer.row_soft_wraps(height);
    if height < full_height {
        let footer_row = height - 1;
        for x in 0..width {
            if let Some(cell) = buf.cell_mut((x, footer_row)) {
                cell.reset();
            }
        }
        let hidden = full_height - footer_row;
        let footer = truncation_footer(hidden).style(theme.dim().bg(Color::Reset));
        buf.set_line(0, footer_row, &footer, width);
        for flag in wraps
            .iter_mut()
            .skip(usize::from(footer_row.saturating_sub(1)))
        {
            *flag = false;
        }
    }

    let mut rows: Vec<InlineRow> = (0..height)
        .map(|y| InlineRow {
            line: line_from_buffer(&buf, y),
            soft_wrap: wraps.get(usize::from(y)).copied().unwrap_or(false),
            media: None,
        })
        .collect();

    if native_scrollback_media && super::media::native_scrollback_media_active() {
        use super::block::BlockContent;
        let ctx = entry.context_for_native_scrollback(width, appearance, cwd);
        let vpad_top = u16::from(entry.block.has_vpad(&ctx));
        for placement in entry.block.inline_media_placements(&ctx) {
            if placement.rows == 0
                || placement.info.is_video
                || placement.info.width == 0
                || placement.info.height == 0
            {
                continue;
            }
            let anchor = usize::from(vpad_top.saturating_add(placement.row_offset));
            let needed = usize::from(placement.rows);
            if anchor.saturating_add(needed) > rows.len() {
                continue;
            }
            let col_budget = placement
                .info
                .max_cols
                .map_or(width, |c| c.min(width))
                .max(1);
            let (fit_cols, fit_rows) = crate::engine::terminal::image::fit_image_to_cells(
                placement.info.width,
                placement.info.height,
                col_budget,
                placement.rows,
            );
            rows[anchor].media = Some(InlineMediaRow {
                info: placement.info,
                cols: fit_cols,
                rows: fit_rows.max(1).min(placement.rows),
                placeholder_rows: placement.rows,
            });
        }
    }

    rows
}

fn line_from_buffer(buf: &Buffer, y: u16) -> Line<'static> {
    let last_visible = (0..buf.area.width).rev().find(|&x| {
        buf.cell((x, y))
            .is_some_and(|c| !c.skip && c.symbol() != "" && c.symbol() != " ")
    });
    let Some(last_visible) = last_visible else {
        return Line::default();
    };
    let mut spans: Vec<Span<'static>> = Vec::new();
    let mut skip = 0;
    for x in 0..=last_visible {
        let Some(cell) = buf.cell((x, y)) else {
            continue;
        };
        if skip > 0 {
            skip -= 1;
            continue;
        }
        let text = cell.symbol();
        if text.is_empty() {
            continue;
        }
        skip = text.width().saturating_sub(1);
        let style = Style::default()
            .fg(cell.fg)
            .bg(cell.bg)
            .add_modifier(cell.modifier);
        if let Some(previous) = spans.last_mut().filter(|span| span.style == style) {
            previous.content.to_mut().push_str(text);
        } else {
            spans.push(Span::styled(text.to_owned(), style));
        }
    }
    Line::from(spans)
}

impl ScrollbackState {
    /// Emit newly finalized blocks in order. A failed emit leaves that entry at the frontier for retry.
    pub fn commit_inline<E>(
        &mut self,
        width: u16,
        max_rows: u16,
        turn_running: bool,
        collapse_thinking: bool,
        truncation_footer: impl Fn(u16) -> Line<'static>,
        mut emit: impl FnMut(EntryId, &[InlineRow]) -> Result<(), E>,
    ) -> Result<usize, E> {
        if width == 0 {
            return Ok(0);
        }
        let appearance = inline_commit_appearance(self.appearance());
        let mut index = self.commit_scan_cursor();
        let mut count = 0;
        while let Some(entry) = self.get(index) {
            let id = entry.id;
            if self.is_committed(id) {
                index += 1;
                continue;
            }
            if entry.is_pending_user_input
                || (turn_running
                    && entry.is_running
                    && !self.inline_running_entry_is_final(index, entry))
            {
                break;
            }
            if entry.is_running {
                self.finish_running(id);
            }
            let entry = self
                .get_mut(index)
                .expect("entry remains at the commit frontier");
            let mode = inline_display_mode(&entry.block, collapse_thinking);
            entry.set_display_mode(mode);
            let entry = self
                .get(index)
                .expect("entry remains at the commit frontier");
            let rows = render_inline_for_commit(
                entry,
                &appearance,
                self.cwd(),
                width,
                max_rows,
                &truncation_footer,
            );
            self.set_commit_scan_cursor(index);
            emit(id, &rows)?;
            self.mark_committed(index);
            // Entry is now painted into native terminal scrollback; release heavyweight render
            // caches (cached_output, wrap cache, markdown output/buffers/open_code) immediately.
            // If the user switches to fullscreen or copies later, caches rebuild transparently.
            if let Some(entry) = self.get(index) {
                entry.evict_render_cache();
            }
            if matches!(mode, DisplayMode::Collapsed | DisplayMode::Truncated) {
                self.record_committed_for_expand(id);
            }
            index += 1;
            count += 1;
        }
        self.set_commit_scan_cursor(index);
        Ok(count)
    }

    fn inline_running_entry_is_final(&self, index: usize, entry: &ScrollbackEntry) -> bool {
        matches!(entry.block, RenderBlock::BgTask(_))
            || (matches!(entry.block, RenderBlock::AgentMessage(_))
                && ((index + 1)..self.len()).any(|j| {
                    self.get(j)
                        .is_some_and(|e| !matches!(e.block, RenderBlock::Thinking(_)))
                }))
    }
}
