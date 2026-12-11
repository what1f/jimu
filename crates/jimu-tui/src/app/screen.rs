use std::{
    io::{self, Stdout, Write},
    path::Path,
    sync::Arc,
};

use ratatui::{
    Viewport,
    backend::{Backend, CrosstermBackend},
    buffer::Buffer,
    layout::{Rect, Size},
    text::Line,
};

use crate::{
    engine::{
        inline::{
            LinkSpan, Terminal, emit_to_scrollback, resize_viewport_height,
            with_synchronized_output,
        },
        render::{SafeBuf, osc8::LinkTarget},
        terminal::{SetDefaultCursor, SetPointerCursor},
    },
    harness::{
        ChromeSlots, ChromeState, render_default_status_line,
        render_default_status_line_with_spinner,
    },
    ui::{
        scrollback::{
            ScratchBuffer, ScrollbackFrame, ScrollbackPane,
            inline::{InlineRow, inline_appearance, render_inline},
        },
        views::{
            completion_dropdown::{DropdownChrome, render_floating_dropdown},
            context_bar::context_bar_line_for_snapshot,
            header::{HeaderButton, HeaderConfig, HeaderHits, render_header},
            location::location_parts,
            prompt_widget::{PromptFlag, PromptInfo, PromptPostFlush, PromptStyle},
            queue_pane::QueueLayout,
            welcome::{
                WelcomeConfig, WelcomeDockMeta, WelcomeMenuItem, WelcomePromptFocus,
                WelcomeRenderParams, WelcomeRenderResult, paint_welcome_toast, render_welcome,
            },
        },
    },
};

use super::{Focus, TuiApp, dialogs::Modal, runner::TerminalGuard};

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub enum ScreenMode {
    Inline,
    #[default]
    Fullscreen,
}

#[derive(Default)]
pub(super) struct FrameHits {
    pub area: Rect,
    pub prompt: Rect,
    pub queue: Rect,
    pub bg_tasks: Option<Rect>,
    pub header: HeaderHits,
    pub view_button: Option<(crate::ui::scrollback::EntryId, Rect)>,
    pub welcome: Option<WelcomeRenderResult>,
    pub transcript: Option<Arc<ScrollbackFrame>>,
    pub transcript_area: Rect,
    pub dropdown: Option<DropdownChrome>,
}

#[derive(Default)]
struct Drawing {
    cursor: Option<(u16, u16)>,
    post_flush: Option<PromptPostFlush>,
    links: Vec<LinkSpan>,
    #[cfg(feature = "inline-image")]
    allow_scrollback_media: bool,
}

/// Manages Kitty graphics placements for visible scrollback inline media (`frame.inline_media`),
/// keeping image IDs scoped above `KITTY_PLACEMENT_ID` (`>= 100`).
///
/// Decouples image transmission (`a=t`, once per unique image key, LRU-cached in terminal RAM)
/// from placement (`a=p`, ~60 bytes per visible move/crop) so scrolling and resizing never re-upload PNG bytes.
#[cfg(feature = "inline-image")]
pub struct ScrollbackMediaState {
    next_id: u32,
    transmitted: std::collections::HashMap<ScrollbackMediaKey, TransmittedKittyImage>,
    transmitted_order: std::collections::VecDeque<ScrollbackMediaKey>,
    active: Vec<ActiveScrollbackPlacement>,
    file_png_cache: std::collections::HashMap<std::path::PathBuf, Option<Arc<[u8]>>>,
    file_cache_order: std::collections::VecDeque<std::path::PathBuf>,
    file_cache_bytes: usize,
}

#[cfg(feature = "inline-image")]
const SCROLLBACK_KITTY_ID_BASE: u32 = 100;
/// Maximum number of off-screen Kitty images kept uploaded in terminal RAM.
#[cfg(feature = "inline-image")]
pub const MAX_CACHED_OFFSCREEN_KITTY_IMAGES: usize = 16;
/// Maximum total transmitted payload bytes of off-screen Kitty images kept in terminal RAM (32 MiB).
#[cfg(feature = "inline-image")]
pub const MAX_CACHED_OFFSCREEN_KITTY_TRANSMISSION_BYTES: usize = 32 * 1024 * 1024;
/// Maximum estimated decoded RGBA bytes (`w * h * 4`) of off-screen Kitty images kept in terminal GPU/RAM (64 MiB).
#[cfg(feature = "inline-image")]
pub const MAX_CACHED_OFFSCREEN_KITTY_DECODED_BYTES: usize = 64 * 1024 * 1024;
#[cfg(feature = "inline-image")]
const MAX_CACHED_FILE_PNGS: usize = 16;
/// Maximum total PNG bytes held in process RAM for file-backed inline media (8 MiB).
#[cfg(feature = "inline-image")]
const MAX_CACHED_FILE_PNG_BYTES: usize = 8 * 1024 * 1024;
/// Single file PNGs larger than this are uploaded on demand without retaining a process-RAM copy.
#[cfg(feature = "inline-image")]
const MAX_CACHED_FILE_PNG_ENTRY_BYTES: usize = 4 * 1024 * 1024;

#[cfg(feature = "inline-image")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct TransmittedKittyImage {
    image_id: u32,
    transmission_bytes: usize,
    estimated_decoded_bytes: usize,
}

#[cfg(feature = "inline-image")]
fn rect_intersects_dirty_rows(rect: Rect, dirty_rows: &[u16]) -> bool {
    if rect.height == 0 || dirty_rows.is_empty() {
        return false;
    }
    let start = rect.top();
    let end = rect.bottom();
    let idx = dirty_rows.partition_point(|&row| row < start);
    dirty_rows.get(idx).is_some_and(|&row| row < end)
}

#[cfg(feature = "inline-image")]
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum ScrollbackMediaKey {
    Memory(u64),
    File(std::path::PathBuf),
}

#[cfg(feature = "inline-image")]
#[derive(Debug, Clone, PartialEq, Eq)]
struct ActiveScrollbackPlacement {
    key: ScrollbackMediaKey,
    occurrence: usize,
    image_id: u32,
    placement_id: u32,
    screen_rect: Rect,
    full_rows: u16,
    top_crop_rows: u16,
    img_w: u32,
    img_h: u32,
    max_cols: Option<u16>,
}

#[cfg(feature = "inline-image")]
impl Default for ScrollbackMediaState {
    fn default() -> Self {
        Self {
            next_id: SCROLLBACK_KITTY_ID_BASE,
            transmitted: std::collections::HashMap::new(),
            transmitted_order: std::collections::VecDeque::new(),
            active: Vec::new(),
            file_png_cache: std::collections::HashMap::new(),
            file_cache_order: std::collections::VecDeque::new(),
            file_cache_bytes: 0,
        }
    }
}

#[cfg(feature = "inline-image")]
impl ScrollbackMediaState {
    fn alloc_id(&mut self) -> u32 {
        let id = self.next_id;
        self.next_id = if id == u32::MAX {
            SCROLLBACK_KITTY_ID_BASE
        } else {
            id + 1
        };
        id
    }

    fn touch_transmitted(&mut self, key: &ScrollbackMediaKey) {
        if let Some(pos) = self.transmitted_order.iter().position(|k| k == key) {
            self.transmitted_order.remove(pos);
        }
        self.transmitted_order.push_back(key.clone());
    }

    fn resolve_png_bytes(
        &mut self,
        info: &crate::ui::scrollback::media::InlineMediaInfo,
    ) -> Option<Arc<[u8]>> {
        if let Some(bytes) = &info.inline_png {
            return Some(Arc::clone(bytes));
        }
        if info.path.as_os_str().is_empty() {
            return None;
        }
        if let Some(cached) = self.file_png_cache.get(&info.path) {
            return cached.clone();
        }
        let prepared = std::fs::read(&info.path)
            .ok()
            .and_then(|raw| crate::engine::terminal::image::prepare_kitty_overlay_image_bytes(&raw))
            .map(Arc::<[u8]>::from);
        let entry_bytes = prepared.as_ref().map_or(0, |b| b.len());
        if entry_bytes <= MAX_CACHED_FILE_PNG_ENTRY_BYTES {
            while self.file_cache_order.len() >= MAX_CACHED_FILE_PNGS
                || (entry_bytes > 0
                    && self.file_cache_bytes.saturating_add(entry_bytes)
                        > MAX_CACHED_FILE_PNG_BYTES)
            {
                let Some(evicted) = self.file_cache_order.pop_front() else {
                    break;
                };
                if let Some(Some(old)) = self.file_png_cache.remove(&evicted) {
                    self.file_cache_bytes = self.file_cache_bytes.saturating_sub(old.len());
                }
            }
            self.file_cache_order.push_back(info.path.clone());
            self.file_cache_bytes = self.file_cache_bytes.saturating_add(entry_bytes);
            self.file_png_cache
                .insert(info.path.clone(), prepared.clone());
        }
        prepared
    }

    fn remove_cached_file_png(&mut self, path: &std::path::Path) {
        if let Some(removed) = self.file_png_cache.remove(path) {
            if let Some(bytes) = removed {
                self.file_cache_bytes = self.file_cache_bytes.saturating_sub(bytes.len());
            }
            if let Some(pos) = self.file_cache_order.iter().position(|p| p == path) {
                self.file_cache_order.remove(pos);
            }
        }
    }

    /// Drop cached file-backed PNG bytes from process RAM (already uploaded to Kitty or on disk).
    pub fn clear_file_png_cache(&mut self) -> bool {
        let had_bytes = self.file_cache_bytes > 0;
        self.file_png_cache.clear();
        self.file_cache_order.clear();
        self.file_cache_bytes = 0;
        had_bytes
    }

    pub fn reconcile(
        &mut self,
        placements: &[crate::ui::scrollback::render::InlineMediaPlacement],
        dirty_rows: &[u16],
    ) -> Option<String> {
        use crate::engine::terminal::image::{
            KittyImageFormat, clear_kitty_placement, free_kitty_image, place_inline_image,
            transmit_kitty_image,
        };

        let mut seen_counts: std::collections::HashMap<ScrollbackMediaKey, usize> =
            std::collections::HashMap::new();
        let mut desired: Vec<(
            ScrollbackMediaKey,
            usize,
            &crate::ui::scrollback::render::InlineMediaPlacement,
        )> = Vec::new();
        for p in placements {
            if p.full_rows == 0
                || p.screen_rect.width < 4
                || p.screen_rect.height == 0
                || p.info.is_video
                || p.info.width == 0
                || p.info.height == 0
            {
                continue;
            }
            let key = if let Some(cache_id) = p.info.cache_key {
                ScrollbackMediaKey::Memory(cache_id)
            } else if !p.info.path.as_os_str().is_empty() {
                ScrollbackMediaKey::File(p.info.path.clone())
            } else {
                continue;
            };
            let occ = {
                let entry = seen_counts.entry(key.clone()).or_insert(0);
                let cur = *entry;
                *entry += 1;
                cur
            };
            desired.push((key, occ, p));
        }

        let prev = std::mem::take(&mut self.active);
        let mut kept: Vec<ActiveScrollbackPlacement> = Vec::with_capacity(desired.len());
        let mut esc = String::new();

        for old in prev {
            if let Some((_, _, p)) = desired
                .iter()
                .find(|(key, occ, _)| *key == old.key && *occ == old.occurrence)
            {
                // Some terminals (WezTerm, xterm.js/Orca) store Kitty images inside covered cells,
                // so writing/clearing any row intersecting the image erases that strip. Re-emit the
                // ~60-byte `a=p` placement after text flush whenever a covered row was dirtied.
                let unchanged = p.screen_rect == old.screen_rect
                    && p.full_rows == old.full_rows
                    && p.top_crop_rows == old.top_crop_rows
                    && p.info.width == old.img_w
                    && p.info.height == old.img_h
                    && p.info.max_cols == old.max_cols
                    && !rect_intersects_dirty_rows(old.screen_rect, dirty_rows);
                if unchanged {
                    kept.push(old);
                }
                // If it moved/cropped or a covered row was dirtied, do NOT delete it — the `a=p`
                // with the same (image_id, placement_id) below replaces/repaints atomically in-place.
            } else {
                // Scrolled off-screen or covered by modal/dropdown: remove placement only (`d=i`)
                // so the uploaded image stays warm in terminal RAM for instant scroll-back.
                esc.push_str(&clear_kitty_placement(old.image_id, old.placement_id));
            }
        }

        let mut paint_buf = String::new();
        for (key, occ, p) in &desired {
            if kept
                .iter()
                .any(|existing| existing.key == *key && existing.occurrence == *occ)
            {
                self.touch_transmitted(key);
                continue;
            }

            let image_id = if let Some(existing) = self.transmitted.get(key).copied() {
                self.touch_transmitted(key);
                existing.image_id
            } else {
                let Some(png) = self.resolve_png_bytes(&p.info) else {
                    continue;
                };
                let new_id = self.alloc_id();
                let tx_esc = transmit_kitty_image(&png, KittyImageFormat::Png, new_id);
                let tx_bytes = tx_esc.len();
                let decoded_bytes = (p.info.width as usize)
                    .saturating_mul(p.info.height as usize)
                    .saturating_mul(4);
                paint_buf.push_str(&tx_esc);
                self.transmitted.insert(
                    key.clone(),
                    TransmittedKittyImage {
                        image_id: new_id,
                        transmission_bytes: tx_bytes,
                        estimated_decoded_bytes: decoded_bytes,
                    },
                );
                self.touch_transmitted(key);
                new_id
            };

            let placement_id = (*occ as u32).saturating_add(1);
            let Some(place_esc) = place_inline_image(
                &[],
                p.info.width,
                p.info.height,
                p.screen_rect,
                p.full_rows,
                p.top_crop_rows,
                image_id,
                placement_id,
                p.info.max_cols,
                false,
            ) else {
                continue;
            };
            paint_buf.push_str(&place_esc);
            kept.push(ActiveScrollbackPlacement {
                key: key.clone(),
                occurrence: *occ,
                image_id,
                placement_id,
                screen_rect: p.screen_rect,
                full_rows: p.full_rows,
                top_crop_rows: p.top_crop_rows,
                img_w: p.info.width,
                img_h: p.info.height,
                max_cols: p.info.max_cols,
            });
        }

        // Enforce three-dimensional off-screen VRAM/RAM budget (count + transmitted bytes + decoded RGBA bytes).
        let mut offscreen_count = 0usize;
        let mut offscreen_tx_bytes = 0usize;
        let mut offscreen_decoded_bytes = 0usize;
        for (key, meta) in &self.transmitted {
            if kept.iter().any(|a| a.key == *key) {
                continue;
            }
            offscreen_count += 1;
            offscreen_tx_bytes = offscreen_tx_bytes.saturating_add(meta.transmission_bytes);
            offscreen_decoded_bytes =
                offscreen_decoded_bytes.saturating_add(meta.estimated_decoded_bytes);
        }

        while offscreen_count > MAX_CACHED_OFFSCREEN_KITTY_IMAGES
            || offscreen_tx_bytes > MAX_CACHED_OFFSCREEN_KITTY_TRANSMISSION_BYTES
            || offscreen_decoded_bytes > MAX_CACHED_OFFSCREEN_KITTY_DECODED_BYTES
        {
            let Some(evict_pos) = self
                .transmitted_order
                .iter()
                .position(|k| !kept.iter().any(|a| a.key == *k))
            else {
                break;
            };
            if let Some(evicted_key) = self.transmitted_order.remove(evict_pos)
                && let Some(evicted) = self.transmitted.remove(&evicted_key)
            {
                if let ScrollbackMediaKey::File(path) = &evicted_key {
                    self.remove_cached_file_png(path);
                }
                esc.push_str(&free_kitty_image(evicted.image_id));
                offscreen_count = offscreen_count.saturating_sub(1);
                offscreen_tx_bytes = offscreen_tx_bytes.saturating_sub(evicted.transmission_bytes);
                offscreen_decoded_bytes =
                    offscreen_decoded_bytes.saturating_sub(evicted.estimated_decoded_bytes);
            }
        }

        if !paint_buf.is_empty() {
            esc.push_str("\x1b7");
            esc.push_str(&paint_buf);
            esc.push_str("\x1b8");
        }

        self.active = kept;
        (!esc.is_empty()).then_some(esc)
    }

    /// Clear visible placements (`a=d,d=a`) for an in-screen resize while keeping uploaded
    /// image payloads in terminal RAM so resized frames only re-emit ~60-byte `a=p` placements.
    pub fn clear_placements_for_resize(&mut self) -> Option<String> {
        if self.active.is_empty() {
            return None;
        }
        self.active.clear();
        Some(crate::engine::terminal::image::delete_all_kitty_placements().to_string())
    }

    /// Reset transmitted and active tracking without emitting deletes, for use after a full
    /// `\x1b[2J` screen clear or alternate-screen suspend/resume where Kitty may have freed
    /// unplaced images silently.
    pub fn invalidate_transmitted(&mut self) {
        self.transmitted.clear();
        self.transmitted_order.clear();
        self.active.clear();
    }

    /// Number of currently tracked uploaded images (for telemetry/testing).
    pub fn transmitted_count(&self) -> usize {
        self.transmitted.len()
    }

    pub fn clear_all(&mut self) -> Option<String> {
        self.clear_file_png_cache();
        if self.active.is_empty() && self.transmitted.is_empty() {
            return None;
        }
        let mut esc = String::new();
        let mut freed = std::collections::HashSet::new();
        for (_, meta) in self.transmitted.drain() {
            if freed.insert(meta.image_id) {
                esc.push_str(&crate::engine::terminal::image::free_kitty_image(
                    meta.image_id,
                ));
            }
        }
        self.transmitted_order.clear();
        for old in self.active.drain(..) {
            if freed.insert(old.image_id) {
                esc.push_str(&crate::engine::terminal::image::free_kitty_image(
                    old.image_id,
                ));
            }
        }
        Some(esc)
    }
}

impl TuiApp {
    pub(super) fn welcome_actions(&self) -> Vec<(&'static str, &'static str, &'static str)> {
        let caps = self.harness.capabilities();
        let mut actions = Vec::new();
        if caps.session_picker.is_some() {
            actions.push(("resume", "Resume session", "/resume"));
        }
        if caps.model_picker.is_some() {
            actions.push(("model", "Switch model", "Alt+P"));
        }
        actions.extend([
            ("theme", "Switch theme", "/theme"),
            ("help", "Shortcuts", "?"),
        ]);
        actions
    }

    fn draw(
        &mut self,
        buf: &mut Buffer,
        area: Rect,
        scratch: &mut ScratchBuffer,
        tail: &[InlineRow],
    ) -> Drawing {
        let previous_view_button = self.hits.view_button;
        self.hits = FrameHits {
            area,
            ..Default::default()
        };
        let mut drawing = Drawing::default();
        if area.is_empty() {
            return drawing;
        }
        let theme = &self.theme;
        buf.set_style(area, theme.primary().bg(theme.bg_base));
        let chrome = &self.config.chrome;
        let cwd = self
            .config
            .directory
            .as_deref()
            .unwrap_or_else(|| Path::new("."));
        let title = chrome
            .app_name
            .as_deref()
            .unwrap_or_else(|| self.config.labels.get("Terminal"));
        let caps = self.harness.capabilities();
        let bg_tasks = caps.tasks.map(|cap| cap.list_tasks()).unwrap_or_default();
        let snap = ChromeSnapshot::capture(self, cwd);
        let state = snap.as_state(self, cwd, area.width);
        let dynamic_flags = chrome.slots.status_flags(&state);
        let mut flags = Vec::new();
        flags.extend(chrome.status_flags.iter().map(|text| PromptFlag {
            text,
            color: None,
            bold: false,
        }));
        flags.extend(dynamic_flags.iter().map(|text| PromptFlag {
            text,
            color: None,
            bold: false,
        }));
        if self.prompt_stash.is_some() {
            flags.push(PromptFlag {
                text: self.config.labels.get("stashed"),
                color: Some(theme.accent_plan),
                bold: false,
            });
        }
        let prompt_info = PromptInfo {
            model_name: "",
            flags: &flags,
            multiline: self.multiline_mode && !self.bash_mode,
            multiline_label: (self.multiline_mode && !self.bash_mode)
                .then_some(self.config.labels.get("multiline")),
            ..Default::default()
        };
        let mouse = self.modals.is_empty().then_some(self.mouse.pos).flatten();
        let mut body = area;
        let on_welcome = self.mode == ScreenMode::Fullscreen
            && self.history.state.is_empty()
            && self.queue.is_empty()
            && !self.queue_open;
        let header = chrome.slots.header(&state);
        let above_prompt = chrome.slots.above_prompt(&state);
        let status_lines = chrome
            .slots
            .status_line(&state)
            .unwrap_or_else(|| default_status_line(&state, chrome.slots.as_ref(), on_welcome));
        let mut footer = status_lines;
        footer.extend(chrome.slots.footer(&state));
        let welcome = if on_welcome {
            chrome.slots.welcome(&state)
        } else {
            Vec::new()
        };
        paint(buf, take_top(&mut body, row_count(header.len())), &header);
        paint(
            buf,
            take_bottom(&mut body, row_count(footer.len())),
            &footer,
        );
        if on_welcome && !footer.is_empty() && body.height > 4 {
            let rule = take_bottom(&mut body, 1);
            let rule_fg = if theme.is_bandless() {
                theme.gray_dim
            } else {
                theme.prompt_border
            };
            let rule_style = ratatui::style::Style::default()
                .fg(rule_fg)
                .bg(theme.bg_base);
            for x in rule.x..rule.right() {
                if let Some(cell) = buf.cell_mut((x, rule.y)) {
                    cell.set_char('─');
                    cell.set_style(rule_style);
                }
            }
        }
        if on_welcome {
            paint(buf, take_top(&mut body, row_count(welcome.len())), &welcome);
            let actions = self.welcome_actions();
            let menu = actions
                .iter()
                .map(|(_, label, shortcut)| {
                    let custom = self.config.labels.get(label);
                    let display = if custom != *label { custom } else { shortcut };
                    WelcomeMenuItem {
                        label: display,
                        shortcut,
                    }
                })
                .collect::<Vec<_>>();
            let config = WelcomeConfig {
                title,
                version: chrome.app_version.as_deref().unwrap_or_default(),
                brand_logo: chrome.welcome_logo.as_ref(),
                subtitle: chrome.welcome_subtitle.as_deref(),
                notes_title: chrome
                    .welcome_notes_title
                    .as_deref()
                    .unwrap_or_else(|| self.config.labels.get("What's new")),
                notes: &chrome.welcome_notes,
                menu: &menu,
                footer_hint: chrome.footer_hint.as_deref(),
                placeholder: None,
            };
            let allow_inline_image =
                self.native && self.modals.is_empty() && !self.composer.any_dropdown_open();
            let params = WelcomeRenderParams {
                config: &config,
                cwd,
                prompt_info,
                dock_meta: WelcomeDockMeta {
                    model_name: snap.model.as_deref(),
                    effort: snap.effort.as_deref(),
                    fast_mode: snap.fast_mode,
                },
                prompt_focus: if self.focus == Focus::Prompt {
                    WelcomePromptFocus::Focused
                } else {
                    WelcomePromptFocus::Unfocused
                },
                prompt_prefix_override: self.bash_mode.then_some(("! ", self.theme.accent_running)),
                prompt_accent_override: self.bash_mode.then_some(self.theme.accent_running),
                compact: area.width < 67,
                selected: if let Focus::Welcome(i) = self.focus {
                    Some(i)
                } else {
                    None
                },
                mouse_pos: mouse,
                allow_inline_image,
                inline_logo_owner_id: self.welcome_logo_owner,
                error: None,
            };
            let mut result = render_welcome(body, buf, theme, &params, &mut self.composer);
            self.hits.prompt = result.prompt_rect.unwrap_or_default();
            drawing.cursor = result.cursor_pos;
            drawing.post_flush = result.post_flush_escapes.take();
            self.hits.welcome = Some(result);
        } else {
            if chrome.show_header && header.is_empty() {
                let header = take_top(&mut body, 1);
                let context_line = self
                    .context
                    .as_ref()
                    .and_then(|c| context_bar_line_for_snapshot(c, false, theme));
                let context_label = context_line.as_ref().map(ToString::to_string);
                let mut buttons = Vec::new();
                if let Some(label) = &context_label {
                    buttons.push(HeaderButton {
                        id: "context",
                        label,
                    });
                }
                buttons.extend([
                    HeaderButton {
                        id: "theme",
                        label: self.config.labels.get("Theme"),
                    },
                    HeaderButton {
                        id: "help",
                        label: "?",
                    },
                ]);
                self.hits.header = render_header(
                    buf,
                    header,
                    theme,
                    &HeaderConfig {
                        title: Some(title),
                        cwd,
                        buttons: &buttons,
                        pointer: mouse,
                        suppress_hits: false,
                    },
                );
                if let Some(snapshot) = self.context.as_ref()
                    && let Some(&rect) = self.hits.header.buttons.get("context")
                    && let Some(line) = context_bar_line_for_snapshot(
                        snapshot,
                        mouse.is_some_and(|pos| rect.contains(pos.into())),
                        theme,
                    )
                {
                    buf.set_line_safe(rect.x, rect.y, &line, rect.width);
                }
            }
            if !bg_tasks.is_empty() && body.height > 1 {
                let strip = take_bottom(&mut body, 1);
                let hovered = mouse.is_some_and(|pos| strip.contains(pos.into()));
                let summary = bg_tasks
                    .iter()
                    .map(|t| {
                        let cmd = t
                            .command
                            .split_whitespace()
                            .take(3)
                            .collect::<Vec<_>>()
                            .join(" ");
                        if cmd.is_empty() {
                            t.title.clone()
                        } else {
                            format!("{} ({cmd})", t.title)
                        }
                    })
                    .collect::<Vec<_>>()
                    .join("   ");
                let text_style = if hovered {
                    theme.primary()
                } else {
                    theme.muted()
                };
                let has_fg_shell = bg_tasks.iter().any(|t| t.kind == "shell");
                let mut spans = vec![
                    ratatui::text::Span::styled(
                        "  ● ",
                        ratatui::style::Style::default().fg(theme.accent_success),
                    ),
                    ratatui::text::Span::styled(summary, text_style),
                ];
                if has_fg_shell {
                    spans.push(ratatui::text::Span::styled(
                        "   ctrl+b background",
                        theme.dim(),
                    ));
                }
                let line = Line::from(spans);
                buf.set_line_safe(strip.x, strip.y, &line, strip.width);
                self.hits.bg_tasks = Some(strip);
            }
            let style = self.prompt_style(area);
            let height = self.composer.desired_height(
                body.width,
                &style,
                true,
                (body.height / 3).max(4).min(body.height),
            );
            let prompt = take_bottom(&mut body, height);
            self.hits.prompt = prompt;
            let queue_height = self
                .queue_pane
                .desired_height()
                .max(u16::from(self.queue_open));
            let queue = take_bottom(&mut body, queue_height);
            self.hits.queue = queue;
            if !queue.is_empty() {
                if self.queue.is_empty() {
                    buf.set_line_safe(
                        queue.x,
                        queue.y,
                        &Line::styled(self.config.labels.get("Queue is empty"), theme.dim()),
                        queue.width,
                    );
                } else {
                    self.queue_pane.render(
                        queue,
                        buf,
                        self.focus == Focus::Queue,
                        &QueueLayout { block_pad_left: 2 },
                        None,
                        false,
                    );
                }
            }
            if !above_prompt.is_empty() {
                paint(
                    buf,
                    take_bottom(&mut body, row_count(above_prompt.len())),
                    &above_prompt,
                );
            }
            if let Some(search) = &self.search {
                let row = take_top(&mut body, 1);
                if !row.is_empty() {
                    let label = self.config.labels.get("Find");
                    let offset =
                        unicode_width::UnicodeWidthStr::width(label).saturating_add(2) as u16;
                    let viewport = search.viewport(usize::from(row.width.saturating_sub(offset)));
                    let query = &search.text()[viewport.visible_byte_range];
                    buf.set_line_safe(
                        row.x,
                        row.y,
                        &Line::styled(format!("{label}  {query}"), theme.primary()),
                        row.width,
                    );
                    drawing.cursor = Some((
                        row.x
                            .saturating_add(offset)
                            .saturating_add(viewport.cursor_display_column as u16)
                            .min(row.right() - 1),
                        row.y,
                    ));
                }
            }
            if self.mode == ScreenMode::Fullscreen && !body.is_empty() {
                self.hits.transcript_area = body;
                let mut pane = ScrollbackPane::new().active(self.focus == Focus::Transcript);
                if let Some(pos) = mouse {
                    pane = pane.with_mouse_pos(pos);
                }
                let frame = pane.render(body, buf, &mut self.history.state, scratch);
                let hovered = mouse.and_then(|(x, y)| frame.block_at(x, y));
                let hovered_button = previous_view_button
                    .filter(|(_, rect)| mouse.is_some_and(|pos| rect.contains(pos.into())))
                    .and_then(|(id, _)| {
                        frame
                            .block_hit_rects
                            .iter()
                            .find(|hit| hit.entry_id == id)
                            .copied()
                    });
                let selected = self.history.state.selected().and_then(|index| {
                    frame
                        .block_hit_rects
                        .iter()
                        .find(|hit| hit.entry_index == index)
                        .copied()
                });
                let target = hovered
                    .or(hovered_button)
                    .or(selected)
                    .filter(|hit| hit.foldable && !hit.group_header);
                self.hits.view_button = target.and_then(|hit| {
                    let header = hit.header?;
                    let x = header.right();
                    let rect = Rect::new(x, header.y, 1, 1);
                    let usable = x < body.right() && frame.scrollbar_at(x, header.y).is_none();
                    usable.then_some((hit.entry_id, rect))
                });
                if let Some((_, rect)) = self.hits.view_button {
                    let style = if mouse.is_some_and(|pos| rect.contains(pos.into())) {
                        theme.primary()
                    } else {
                        theme.dim()
                    };
                    buf.set_string(rect.x, rect.y, "↗", style);
                }
                self.hits.transcript = Some(frame);
            } else {
                let from = tail.len().saturating_sub(usize::from(body.height));
                for (i, row) in tail[from..].iter().enumerate() {
                    let y = body
                        .bottom()
                        .saturating_sub(row_count(tail.len() - from))
                        .saturating_add(i as u16);
                    buf.set_line_safe(body.x, y, &row.line, body.width);
                }
            }
            let prompt = self
                .composer
                .draw(buf, prompt, None, &style, Some(&prompt_info), None);
            drawing.cursor = drawing.cursor.or(prompt.cursor_pos);
            drawing.post_flush = prompt.post_flush_escapes.map(Into::into);
        }
        if self.modals.is_empty() {
            let prompt = self.hits.prompt;
            self.hits.dropdown = render_floating_dropdown(
                buf,
                area,
                prompt,
                self.composer.completion_dropdown(),
                theme,
            );
            #[cfg(feature = "history-search")]
            if self.composer.history_search.is_active() {
                use crate::ui::views::history_search::{HistoryLabels, render_history};
                self.hits.dropdown = render_history(
                    buf,
                    area,
                    prompt,
                    &self.composer.history_search,
                    theme,
                    false,
                    HistoryLabels {
                        title: self.config.labels.get(" history "),
                        loading: self.config.labels.get("  Loading…"),
                        empty: self.config.labels.get("  No matching history"),
                    },
                );
            }
            if let Some(frame) = &self.hits.transcript {
                let hovered_file_link = self
                    .mouse
                    .link_modifier_held()
                    .then_some(self.mouse.pos)
                    .flatten()
                    .filter(|&(col, row)| {
                        self.hits.dropdown.as_ref().is_none_or(|dropdown| {
                            !dropdown
                                .panel
                                .contains(ratatui::layout::Position::new(col, row))
                        })
                    });
                for link in frame.link_map.links() {
                    if !matches!(link.target, LinkTarget::File(_)) {
                        continue;
                    }
                    let active =
                        hovered_file_link.is_some_and(|(col, row)| link.contains(col, row));
                    for rect in &link.rects {
                        for row in rect.y..rect.bottom() {
                            for col in rect.x..rect.right() {
                                if self.hits.dropdown.as_ref().is_some_and(|dropdown| {
                                    dropdown
                                        .panel
                                        .contains(ratatui::layout::Position::new(col, row))
                                }) {
                                    continue;
                                }
                                if let Some(cell) = buf.cell_mut((col, row)) {
                                    let style = if active {
                                        cell.style()
                                            .add_modifier(ratatui::style::Modifier::UNDERLINED)
                                    } else {
                                        cell.style()
                                            .remove_modifier(ratatui::style::Modifier::UNDERLINED)
                                    };
                                    cell.set_style(style);
                                }
                            }
                        }
                    }
                }
                drawing.links = frame
                    .link_map
                    .links()
                    .iter()
                    .filter_map(|link| {
                        let url = match &link.target {
                            LinkTarget::Url(url) => url.clone(),
                            LinkTarget::File(path) => {
                                Arc::from(url::Url::from_file_path(path).ok()?.as_str())
                            }
                        };
                        Some(link.rects.iter().flat_map(move |rect| {
                            let url = url.clone();
                            (rect.y..rect.bottom()).map(move |row| LinkSpan {
                                row,
                                col_start: rect.x,
                                col_end: rect.right(),
                                url: url.clone(),
                                id: link.id,
                            })
                        }))
                    })
                    .flatten()
                    .filter(|link| {
                        self.hits.dropdown.as_ref().is_none_or(|dropdown| {
                            link.row < dropdown.panel.y
                                || link.row >= dropdown.panel.bottom()
                                || link.col_start >= dropdown.panel.right()
                                || link.col_end <= dropdown.panel.x
                        })
                    })
                    .collect();
            }
        } else if let Some(modal) = self.modals.front_mut() {
            if let Modal::Viewer(viewer) = modal {
                viewer.refresh(&mut self.history.state, area.width, theme);
            }
            drawing.cursor = modal.draw(
                area,
                buf,
                theme,
                &self.config.text,
                &self.config.labels,
                self.mouse.pos,
            );
            drawing.post_flush = None;
        }
        #[cfg(feature = "inline-image")]
        {
            let static_overlay_active = drawing
                .post_flush
                .as_ref()
                .is_some_and(PromptPostFlush::is_static);
            if !static_overlay_active && crate::engine::terminal::overlay::has_committed_owner() {
                drawing.post_flush = crate::engine::terminal::overlay::clear().map(Into::into);
            }
            drawing.allow_scrollback_media =
                crate::engine::terminal::image::graphics_capabilities().scrollback_inline
                    && self.mode == ScreenMode::Fullscreen
                    && !on_welcome
                    && self.modals.is_empty()
                    && self.hits.dropdown.is_none()
                    && !static_overlay_active;
        }
        if let Some((text, _)) = &self.toast {
            paint_welcome_toast(
                buf,
                area,
                text,
                self.modals.is_empty().then_some(self.hits.prompt),
            );
        }
        drawing
    }

    #[cfg(feature = "inline-image")]
    pub(super) fn flush_scrollback_media(
        &mut self,
        writer: &mut impl Write,
        allow_scrollback: bool,
        dirty_rows: &[u16],
    ) -> io::Result<()> {
        let placements = if allow_scrollback {
            self.hits
                .transcript
                .as_deref()
                .map(|frame| frame.output.inline_media.as_slice())
                .unwrap_or(&[])
        } else {
            &[]
        };
        if let Some(scrollback_esc) = self.scrollback_media.reconcile(placements, dirty_rows) {
            writer.write_all(scrollback_esc.as_bytes())?;
        }
        Ok(())
    }

    pub(super) fn clear_placements_for_resize(
        &mut self,
        writer: &mut impl Write,
    ) -> io::Result<()> {
        #[cfg(feature = "inline-image")]
        {
            if let Some(esc) = self.scrollback_media.clear_placements_for_resize() {
                writer.write_all(esc.as_bytes())?;
            }
            if crate::engine::terminal::overlay::has_committed_owner()
                && let Some(clear) = crate::engine::terminal::overlay::clear()
            {
                let post: PromptPostFlush = clear.into();
                post.write_to(writer)?;
            }
        }
        #[cfg(not(feature = "inline-image"))]
        let _ = writer;
        Ok(())
    }

    pub(super) fn invalidate_graphics_state(&mut self) {
        #[cfg(feature = "inline-image")]
        {
            self.scrollback_media.invalidate_transmitted();
            crate::engine::terminal::overlay::invalidate_committed();
        }
    }

    pub(super) fn clear_graphics_on_exit(&mut self, writer: &mut impl Write) -> io::Result<()> {
        #[cfg(feature = "inline-image")]
        {
            if let Some(esc) = self.scrollback_media.clear_all() {
                writer.write_all(esc.as_bytes())?;
            }
            if crate::engine::terminal::overlay::has_committed_owner()
                && let Some(clear) = crate::engine::terminal::overlay::clear()
            {
                let post: PromptPostFlush = clear.into();
                post.write_to(writer)?;
            }
        }
        #[cfg(not(feature = "inline-image"))]
        let _ = writer;
        Ok(())
    }

    fn prompt_style(&self, area: Rect) -> PromptStyle {
        if self.bash_mode {
            PromptStyle {
                focused: self.focus == Focus::Prompt
                    && self.search.is_none()
                    && self.modals.is_empty(),
                compact: area.width < 67,
                accent_color_override: Some(self.theme.accent_running),
                border_color_override: Some(self.theme.accent_running),
                prefix_override: Some(("! ", self.theme.accent_running)),
                placeholder_when_focused: true,
                ..Default::default()
            }
        } else {
            PromptStyle {
                focused: self.focus == Focus::Prompt
                    && self.search.is_none()
                    && self.modals.is_empty(),
                compact: area.width < 67,
                prefix_override: Some(("> ", self.theme.accent_user)),
                ..Default::default()
            }
        }
    }
}

fn row_count(n: usize) -> u16 {
    n.min(usize::from(u16::MAX)) as u16
}

fn take_top(area: &mut Rect, rows: u16) -> Rect {
    let height = rows.min(area.height);
    let out = Rect { height, ..*area };
    area.y = area.y.saturating_add(height);
    area.height -= height;
    out
}

fn take_bottom(area: &mut Rect, rows: u16) -> Rect {
    let height = rows.min(area.height);
    area.height -= height;
    Rect {
        height,
        y: area.bottom(),
        ..*area
    }
}

fn paint(buf: &mut Buffer, area: Rect, rows: &[Line<'static>]) {
    for (i, line) in rows.iter().take(usize::from(area.height)).enumerate() {
        buf.set_line_safe(area.x, area.y + i as u16, line, area.width);
    }
}

pub(super) struct Screen {
    mode: Option<ScreenMode>,
    main_area: Rect,
    committed: usize,
    generation: u64,
    scratch: ScratchBuffer,
    pointer: bool,
}

impl Default for Screen {
    fn default() -> Self {
        Self {
            mode: None,
            main_area: Rect::default(),
            committed: 0,
            generation: 0,
            scratch: ScratchBuffer::new(),
            pointer: false,
        }
    }
}

impl Screen {
    fn reset_commit_frontier(&mut self, app: &TuiApp) {
        if self.generation != app.generation {
            self.generation = app.generation;
            self.committed = 0;
        }
    }

    fn commit_inline(
        &mut self,
        app: &mut TuiApp,
        width: u16,
        mut emit: impl FnMut(&[InlineRow]) -> io::Result<()>,
    ) -> io::Result<()> {
        self.reset_commit_frontier(app);
        let mut count = 0;
        let result = app.history.state.commit_inline(
            width,
            0,
            app.running,
            true,
            |_| Line::default(),
            |_, rows| {
                emit(rows)?;
                count += 1;
                Ok(())
            },
        );
        self.committed += count;
        result.map(|_| ())
    }

    fn live_tail(&self, app: &TuiApp, size: Size) -> Vec<InlineRow> {
        let state = &app.history.state;
        let appearance = inline_appearance(state.appearance());
        state
            .iter_entries()
            .skip(self.committed)
            .flat_map(|(_, entry)| {
                render_inline(
                    entry,
                    &appearance,
                    state.cwd(),
                    size.width,
                    size.height,
                    |_| Line::default(),
                )
            })
            .collect()
    }

    fn inline_height(app: &TuiApp, size: Size, tail: &[InlineRow]) -> u16 {
        if !app.modals.is_empty() {
            return size.height;
        }
        let width = size.width;
        let style = app.prompt_style(Rect::new(0, 0, width, size.height));
        let prompt = app.composer.desired_height(
            width,
            &style,
            true,
            (size.height / 3).max(4).min(size.height),
        );
        let cwd = app
            .config
            .directory
            .as_deref()
            .unwrap_or_else(|| Path::new("."));
        let snap = ChromeSnapshot::capture(app, cwd);
        let chrome_state = snap.as_state(app, cwd, width);
        let slots = &app.config.chrome.slots;
        let status_rows = slots
            .status_line(&chrome_state)
            .map_or(1, |lines| lines.len());
        let custom_header_rows = slots.header(&chrome_state).len();
        let extra = custom_header_rows
            + slots.above_prompt(&chrome_state).len()
            + slots.footer(&chrome_state).len()
            + status_rows;
        let dropdown = if app.composer.any_dropdown_open() {
            9
        } else {
            0
        };
        let header_row = u16::from(app.config.chrome.show_header && custom_header_rows == 0);
        (header_row
            .saturating_add(prompt)
            .saturating_add(
                app.queue_pane
                    .desired_height()
                    .max(u16::from(app.queue_open)),
            )
            .saturating_add(row_count(extra + tail.len()))
            .saturating_add(dropdown))
        .min(size.height)
        .max(1)
    }

    pub fn backend<B: Backend>(
        &mut self,
        term: &mut Terminal<B>,
        app: &mut TuiApp,
    ) -> io::Result<()> {
        let size = term.size()?;
        if size.width == 0 || size.height == 0 {
            return Ok(());
        }
        let switched = self.mode != Some(app.mode);
        if switched {
            term.backend_mut().set_cursor_position((0, 0))?;
            term.set_viewport(if app.mode == ScreenMode::Inline {
                Viewport::Inline(1)
            } else {
                Viewport::Fullscreen
            })?;
            term.clear()?;
        }
        term.autoresize()?;
        let mut tail = Vec::new();
        if app.mode == ScreenMode::Inline {
            self.commit_inline(app, size.width, |rows| {
                for chunk in rows.chunks(usize::from(size.height)) {
                    term.insert_before(row_count(chunk.len()), |buf| {
                        for (i, row) in chunk.iter().enumerate() {
                            buf.set_line_safe(
                                buf.area.x,
                                buf.area.y + i as u16,
                                &row.line,
                                buf.area.width,
                            );
                        }
                    })?;
                }
                Ok(())
            })?;
            tail = self.live_tail(app, size);
            term.set_viewport_height(Self::inline_height(app, size, &tail))?;
        }
        self.mode = Some(app.mode);
        term.draw(|frame| {
            let area = frame.area();
            let drawing = app.draw(frame.buffer_mut(), area, &mut self.scratch, &tail);
            if let Some(cursor) = drawing.cursor {
                frame.set_cursor_position(cursor);
            }
        })?;
        if app.mode == ScreenMode::Fullscreen
            && app.history.state.evict_offscreen_render_caches() > 0
        {
            crate::engine::util::reclaim_allocator_memory();
        }
        Ok(())
    }

    pub fn native(
        &mut self,
        term: &mut Terminal<CrosstermBackend<Stdout>>,
        app: &mut TuiApp,
        guard: &mut TerminalGuard,
    ) -> io::Result<()> {
        let size = term.size()?;
        if size.width == 0 || size.height == 0 {
            return Ok(());
        }
        let full = app.mode == ScreenMode::Fullscreen;
        let switched = self.mode != Some(app.mode);
        if self.mode.is_none() {
            self.main_area = term.viewport_area();
        }
        if full && !guard.alternate() && self.mode.is_some() {
            app.invalidate_graphics_state();
            term.clear()?;
        }
        guard.set_alternate(term.backend_mut(), full)?;
        if !full {
            self.pointer = false;
        }
        with_synchronized_output(term, |term| {
            let mut tail = Vec::new();
            if full {
                let area = Rect::new(0, 0, size.width, size.height);
                if switched {
                    app.clear_graphics_on_exit(term.backend_mut())?;
                    term.set_viewport(Viewport::Fixed(area))?;
                    term.clear()?;
                } else if term.viewport_area() != area {
                    // Same alt-screen resize: drop placements only (`a=d,d=a`) and clear per-row
                    // with `\x1b[2K` so Kitty preserves uploaded images in RAM for instant `a=p`.
                    app.clear_placements_for_resize(term.backend_mut())?;
                    term.set_viewport(Viewport::Fixed(area))?;
                    term.clear()?;
                }
            } else {
                if switched {
                    app.clear_graphics_on_exit(term.backend_mut())?;
                }
                let mut area = self.main_area;
                area.width = size.width;
                area.height = area.height.clamp(1, size.height);
                area.y = area.y.min(size.height - area.height);
                if switched || term.viewport_area() != area {
                    term.set_viewport(Viewport::Fixed(area))?;
                }
                self.commit_inline(app, size.width, |rows| {
                    let mut idx = 0usize;
                    while idx < rows.len() {
                        #[cfg(feature = "inline-image")]
                        if let Some(media) = rows[idx].media.as_ref()
                            && let Some((img_esc, img_rows)) =
                                encode_native_scrollback_image(media, size.width, size.height)
                        {
                            crate::engine::inline::emit_image_to_scrollback(
                                term, &img_esc, img_rows,
                            )?;
                            idx = idx.saturating_add(usize::from(media.placeholder_rows.max(1)));
                            continue;
                        }
                        emit_to_scrollback(term, &ansi_row(&rows[idx].line, size.width))?;
                        idx += 1;
                    }
                    Ok(())
                })?;
                tail = self.live_tail(app, size);
                let height = Self::inline_height(app, size, &tail);
                if height < size.height {
                    resize_viewport_height(term, height)?;
                } else if term.viewport_area().height != size.height {
                    let origin = term.viewport_area().y;
                    if origin > 0 {
                        term.backend_mut()
                            .set_cursor_position((0, size.height - 1))?;
                        term.backend_mut().append_lines(origin)?;
                    }
                    term.set_viewport_area(Rect::new(0, 0, size.width, size.height));
                    app.invalidate_graphics_state();
                    term.clear()?;
                }
                self.main_area = term.viewport_area();
            }
            self.mode = Some(app.mode);
            let area = term.viewport_area();
            let drawing = app.draw(term.current_buffer_mut(), area, &mut self.scratch, &tail);
            if full && app.history.state.evict_offscreen_render_caches() > 0 {
                crate::engine::util::reclaim_allocator_memory();
            }
            term.set_frame_links(&drawing.links);
            term.flush_with_links()?;
            #[cfg(feature = "inline-image")]
            {
                let dirty_rows = term.last_dirty_rows().to_vec();
                app.flush_scrollback_media(
                    term.backend_mut(),
                    drawing.allow_scrollback_media,
                    &dirty_rows,
                )?;
            }
            if let Some(post_flush) = drawing.post_flush {
                post_flush.write_to(term.backend_mut())?;
            }
            if let Some((x, y)) = drawing.cursor {
                term.show_cursor()?;
                term.set_cursor_position((x, y))?;
            } else {
                term.hide_cursor()?;
            }
            term.swap_buffers();
            let pointer = full && app.pointer_at_mouse();
            if pointer != self.pointer {
                if pointer {
                    crossterm::queue!(term.backend_mut(), SetPointerCursor)?;
                } else {
                    crossterm::queue!(
                        term.backend_mut(),
                        SetDefaultCursor,
                        crossterm::cursor::SetCursorStyle::DefaultUserShape
                    )?;
                }
                self.pointer = pointer;
            }
            Write::flush(term.backend_mut())
        })
    }
}

struct ChromeSnapshot {
    model: Option<String>,
    effort: Option<String>,
    permission_mode: Option<String>,
    fast_mode: bool,
    git_branch: Option<String>,
    session_id: Option<String>,
}

impl ChromeSnapshot {
    fn capture(app: &TuiApp, cwd: &Path) -> Self {
        let caps = app.harness.capabilities();
        let meta = app.harness.session_metadata();
        let model = meta.model_name.or(meta.model_id);
        let effort = meta.effort.filter(|lvl| !lvl.is_empty() && lvl != "off");
        let fast_mode = meta.fast_mode;
        let permission_mode = caps.permission_mode.map(|cap| cap.current_mode());
        let session_id = meta.session_id;
        // Pure in-memory cached lookup; never spawns `git` on the draw hot path.
        let git_branch = location_parts(cwd).branch;
        Self {
            model,
            effort,
            permission_mode,
            fast_mode,
            git_branch,
            session_id,
        }
    }

    fn as_state<'a>(&'a self, app: &'a TuiApp, cwd: &'a Path, width: u16) -> ChromeState<'a> {
        ChromeState {
            running: app.running,
            usage: &app.usage,
            performance: &app.performance.stats,
            context: app.context.as_ref(),
            model_name: self.model.as_deref(),
            queued_count: app.queue.len(),
            theme: &app.theme,
            width,
            cwd,
            git_branch: self.git_branch.as_deref(),
            effort: self.effort.as_deref(),
            permission_mode: self.permission_mode.as_deref(),
            fast_mode: self.fast_mode,
            session_id: self.session_id.as_deref(),
        }
    }
}

/// Re-export of [`crate::harness::render_default_status_line`] for hosts importing from `app::screen`.
pub fn default_status_line_row(state: &ChromeState<'_>) -> Line<'static> {
    render_default_status_line(state)
}

fn default_status_line(
    state: &ChromeState<'_>,
    slots: &dyn ChromeSlots,
    on_welcome: bool,
) -> Vec<Line<'static>> {
    if state.width == 0 {
        return Vec::new();
    }
    let spinner = slots.spinner_override(state);
    if on_welcome {
        // Model and effort live inside the centered welcome composer dock to avoid duplication.
        let compact = ChromeState {
            model_name: None,
            effort: None,
            fast_mode: false,
            ..*state
        };
        return vec![render_default_status_line_with_spinner(&compact, spinner)];
    }
    vec![render_default_status_line_with_spinner(state, spinner)]
}

#[cfg(feature = "inline-image")]
fn encode_native_scrollback_image(
    media: &crate::ui::scrollback::inline::InlineMediaRow,
    term_width: u16,
    term_height: u16,
) -> Option<(String, u16)> {
    use crate::engine::terminal::image::{
        GraphicsProtocol, fit_image_to_cells, graphics_capabilities,
        prepare_kitty_overlay_image_bytes, prepare_overlay_image_bytes,
        render_native_scrollback_image,
    };

    let protocol = graphics_capabilities().native_scrollback_protocol();
    if protocol == GraphicsProtocol::None {
        return None;
    }

    let bytes: std::borrow::Cow<'_, [u8]> = if let Some(png) = media.info.inline_png.as_deref() {
        std::borrow::Cow::Borrowed(png)
    } else if !media.info.path.as_os_str().is_empty() {
        let raw = std::fs::read(&media.info.path).ok()?;
        let prepared = match protocol {
            GraphicsProtocol::Kitty => prepare_kitty_overlay_image_bytes(&raw)?,
            GraphicsProtocol::ITerm2 => prepare_overlay_image_bytes(&raw)?,
            GraphicsProtocol::None => return None,
        };
        std::borrow::Cow::Owned(prepared)
    } else {
        return None;
    };

    let max_cols = media.cols.min(term_width).max(1);
    let max_rows = term_height.max(1);
    let (cols, rows) = if media.rows <= max_rows {
        (max_cols, media.rows.max(1))
    } else {
        fit_image_to_cells(media.info.width, media.info.height, max_cols, max_rows)
    };
    let esc = render_native_scrollback_image(protocol, &bytes, cols, rows)?;
    Some((esc, rows))
}

fn ansi_row(row: &Line<'_>, width: u16) -> String {
    use crate::engine::render::line_utils::fit_line_to_width;
    use crossterm::style::{Attribute, ContentStyle};
    use ratatui::style::Modifier;
    use std::fmt::Write;
    let mut result = String::new();
    let row = if row.style.bg.is_some() {
        fit_line_to_width(row.clone(), usize::from(width))
    } else {
        row.clone()
    };
    for span in &row.spans {
        let s = row.style.patch(span.style);
        let mut style = ContentStyle {
            foreground_color: s.fg.map(Into::into),
            background_color: s.bg.map(Into::into),
            ..Default::default()
        };
        for (modifier, attr) in [
            (Modifier::BOLD, Attribute::Bold),
            (Modifier::DIM, Attribute::Dim),
            (Modifier::ITALIC, Attribute::Italic),
            (Modifier::UNDERLINED, Attribute::Underlined),
            (Modifier::REVERSED, Attribute::Reverse),
            (Modifier::CROSSED_OUT, Attribute::CrossedOut),
        ] {
            if s.add_modifier.contains(modifier) {
                style.attributes.set(attr);
            }
        }
        let _ = write!(result, "{}", style.apply(&span.content));
    }
    if result.is_empty() {
        result.push(' ');
    }
    result
}
