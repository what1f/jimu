use ratatui::{buffer::Buffer, layout::Rect, style::Style};

use super::{appearance::AppearanceConfig, block::RenderBlock, entry::ScrollbackEntry};
use crate::engine::{render::SafeBuf, theme::Theme};

const GUTTER_WIDTH: u16 = 10;
const MIN_GUTTER_CONTENT_WIDTH: u16 = 56;

/// Compute against the content rectangle before reserving any timestamp columns.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Timestamp {
    Hidden,
    Gutter,
    Footer,
}

impl Timestamp {
    pub(super) fn for_entry(
        entry: &ScrollbackEntry,
        appearance: &AppearanceConfig,
        content_width: u16,
    ) -> Self {
        if !appearance.show_timestamps
            || entry.created_at.is_none()
            || !matches!(
                entry.block,
                RenderBlock::UserPrompt(_) | RenderBlock::AgentMessage(_) | RenderBlock::Btw(_)
            )
        {
            Self::Hidden
        } else if content_width < MIN_GUTTER_CONTENT_WIDTH {
            if entry.block.is_user_prompt() {
                Self::Hidden
            } else {
                Self::Footer
            }
        } else {
            Self::Gutter
        }
    }

    pub(super) fn gutter(self) -> u16 {
        if self == Self::Gutter {
            GUTTER_WIDTH
        } else {
            0
        }
    }

    pub(super) fn paint(
        self,
        entry: &ScrollbackEntry,
        row: Rect,
        buf: &mut Buffer,
        theme: &Theme,
        mouse: Option<(u16, u16)>,
    ) {
        if self == Self::Hidden || row.height == 0 || !buf.area.contains((row.x, row.y).into()) {
            return;
        }
        let Some(time) = entry.created_at else { return };
        let expanded = mouse.is_some_and(|(x, y)| {
            y == row.y
                && x >= row.right().saturating_sub(GUTTER_WIDTH).max(row.x)
                && x < row.right()
        });
        let mut text = time
            .format(if expanded {
                "%H:%M:%S | %b %d"
            } else {
                "%-I:%M %p"
            })
            .to_string();
        if text.len() >= usize::from(row.width) && expanded {
            text = time.format("%-I:%M %p").to_string();
        }
        if text.len() < usize::from(row.width) {
            buf.set_string_safe(
                row.right() - text.len() as u16,
                row.y,
                &text,
                Style::default().fg(theme.gray),
            );
        }
    }
}
