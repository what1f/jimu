use std::io::{self, Write};

use crossterm::{cursor::MoveTo, style::Print};
use ratatui::layout::Rect;

use crate::engine::inline::{common::TerminalLike, segment::split_into_line_segments};

// CSI J with the default parameter (0): erase from cursor to end of display. Byte-identical to what the previous termwiz
// constant (`CSI::Edit(Edit::EraseInDisplay(EraseInDisplay::EraseToEndOfDisplay))`) rendered, and to crossterm's
// `Clear(ClearType::FromCursorDown)`.
const ANSI_CLEAR_FROM_CURSOR_DOWN: &str = "\x1b[J";

pub fn emit_to_scrollback<T: TerminalLike>(terminal: &mut T, content: &str) -> io::Result<()> {
    macro_rules! queue {
        ($($command:expr),* $(,)?) => {{
            $(crossterm::queue!(terminal.writer_mut(), $command)?;)*
            Ok::<(), io::Error>(())
        }};
    }

    let size = terminal.size()?;
    let viewport_area = terminal.viewport_area();
    let terminal_width = size.width as usize;
    debug_assert!(viewport_area.bottom() <= size.height);

    // Use zero-copy line segmentation
    let segments = split_into_line_segments(content, terminal_width);

    // Calculate where viewport will end up after content
    let new_viewport_y =
        (viewport_area.y + segments.len() as u16).min(size.height - viewport_area.height);

    // Position from viewport top and clear from this position down
    queue!(
        MoveTo(0, viewport_area.y),
        Print(ANSI_CLEAR_FROM_CURSOR_DOWN),
    )?;

    // Now print the content
    queue!(MoveTo(0, viewport_area.y))?;
    for segment in &segments {
        queue!(Print(segment))?; // this already includes crlfs if there's any
    }

    // Create exact viewport space
    for _ in 0..viewport_area.height {
        queue!(Print("\r\n"))?;
    }

    // Clear the new viewport area for rendering
    queue!(
        MoveTo(0, new_viewport_y),
        Print(ANSI_CLEAR_FROM_CURSOR_DOWN),
    )?;

    // We'll flush by default; the caller is expected to have this in sync block anyway
    terminal.writer_mut().flush()?;

    // Reset the back buffer so next render knows viewport is empty
    terminal.reset_back_buffer();

    // Reposition viewport if needed
    if new_viewport_y != viewport_area.y {
        terminal.set_viewport_area(Rect {
            y: new_viewport_y,
            ..viewport_area
        });
    }

    Ok(())
}

/// Emit a multi-row inline image escape sequence into the terminal's native main-screen scrollback.
///
/// Pre-allocates `rows - 1` vertical lines with `\r\n` and moves the cursor back up with CSI `A`
/// before emitting the graphics escape sequence so tall images near the bottom edge trigger any
/// needed terminal autoscroll *before* pixel placement, avoiding clipped or shifted graphics.
pub fn emit_image_to_scrollback<T: TerminalLike>(
    terminal: &mut T,
    image_escape: &str,
    rows: u16,
) -> io::Result<()> {
    macro_rules! queue {
        ($($command:expr),* $(,)?) => {{
            $(crossterm::queue!(terminal.writer_mut(), $command)?;)*
            Ok::<(), io::Error>(())
        }};
    }

    let size = terminal.size()?;
    let viewport_area = terminal.viewport_area();
    let img_rows = rows.clamp(1, size.height.max(1));
    let new_viewport_y = viewport_area
        .y
        .saturating_add(img_rows)
        .min(size.height.saturating_sub(viewport_area.height));

    // Clear the live inline viewport before committing the image above it.
    queue!(
        MoveTo(0, viewport_area.y),
        Print(ANSI_CLEAR_FROM_CURSOR_DOWN),
        MoveTo(0, viewport_area.y),
    )?;

    // Pre-allocate vertical rows so bottom-edge autoscrolling settles before drawing pixels.
    if img_rows > 1 {
        for _ in 1..img_rows {
            queue!(Print("\r\n"))?;
        }
        queue!(Print(format!("\x1b[{}A\r", img_rows - 1)))?;
    }

    // Save/restore cursor around the image sequence so both Kitty (`C=1`) and iTerm2 (OSC 1337)
    // leave the cursor at the image's top-left anchor before advancing to its final row.
    queue!(Print("\x1b7"), Print(image_escape), Print("\x1b8"))?;

    if img_rows > 1 {
        queue!(Print(format!("\x1b[{}B", img_rows - 1)))?;
    }

    // Reserve exact viewport space below the committed image, matching `emit_to_scrollback`.
    for _ in 0..viewport_area.height {
        queue!(Print("\r\n"))?;
    }

    queue!(
        MoveTo(0, new_viewport_y),
        Print(ANSI_CLEAR_FROM_CURSOR_DOWN),
    )?;

    terminal.writer_mut().flush()?;
    terminal.reset_back_buffer();

    if new_viewport_y != viewport_area.y {
        terminal.set_viewport_area(Rect {
            y: new_viewport_y,
            ..viewport_area
        });
    }

    Ok(())
}
