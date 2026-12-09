//! Byte-stream terminal input framing and parser with ESC disambiguation.
//!
//! Reads raw terminal bytes and frames complete escape sequences (CSI, SGR/RXVT/X10/UTF-8 mouse,
//! Kitty keyboard protocol, modifyOtherKeys, bracketed paste, focus reports, OSC 11 background
//! color replies, DCS/APC/PM/SOS control strings, and UTF-8 text) before emitting structured
//! events.
//!
//! Unlike `crossterm`'s 0ms Unix parser, a lone trailing `ESC` (`0x1b`) is held for a short
//! disambiguation window ([`ESCAPE_TIMEOUT`]) so a split PTY/tmux/SSH read never misclassifies
//! an SGR mouse report (`\x1b[<35;66;46M`) or CSI key sequence as a bare `KeyCode::Esc` followed
//! by raw characters typed into the composer.

use crate::engine::theme::{osc11, system_appearance::SystemAppearance};
use crossterm::event::{
    Event, KeyCode, KeyEvent, KeyEventKind, KeyEventState, KeyModifiers, MediaKeyCode,
    ModifierKeyCode, MouseButton, MouseEvent, MouseEventKind,
};
use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// Hold window for a lone trailing `ESC` (`0x1b`) before emitting `KeyCode::Esc`.
/// Long enough to bridge PTY/tmux/SSH chunk splits, short enough to feel instant to a human.
pub const ESCAPE_TIMEOUT: Duration = Duration::from_millis(15);

/// Hold window for an incomplete multi-byte escape sequence or UTF-8 scalar.
pub const SEQUENCE_TIMEOUT: Duration = Duration::from_millis(50);

/// Hard byte cap for control strings (OSC / DCS / APC / PM / SOS) to prevent unbounded buffering
/// on malformed or unterminated terminal replies.
const MAX_CONTROL_STRING_LEN: usize = 64 * 1024;

/// Hard byte cap for a single CSI sequence (excluding bracketed paste payload).
const MAX_CSI_LEN: usize = 256;

/// Hard byte cap for a single bracketed paste payload (16 MiB).
const MAX_PASTE_LEN: usize = 16 * 1024 * 1024;

const BRACKETED_PASTE_START: &[u8] = b"\x1b[200~";
const BRACKETED_PASTE_END: &[u8] = b"\x1b[201~";

/// A framed item produced by [`TerminalInputParser`].
#[derive(Debug, Clone, PartialEq)]
pub enum TerminalInput {
    Event(Event),
    /// OSC 11 terminal background color reply (`\x1b]11;rgb:RRRR/GGGG/BBBB\x07` or ST).
    BackgroundColor(SystemAppearance),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PendingKind {
    /// Lone `0x1b` awaiting either a follow-up byte or [`ESCAPE_TIMEOUT`].
    Escape,
    /// Multi-byte escape sequence or UTF-8 scalar awaiting completion or [`SEQUENCE_TIMEOUT`].
    Sequence,
    /// Inside `\x1b[200~ ... \x1b[201~`; no short sequence timeout while pasting.
    BracketedPaste,
}

enum StepOutcome {
    /// Consumed `consumed` bytes and optionally emitted a structured input.
    Consumed {
        consumed: usize,
        emitted: Option<TerminalInput>,
    },
    /// Need more bytes before deciding; keep the current prefix buffered.
    Incomplete(PendingKind),
}

/// Stateful byte-stream terminal input parser.
#[derive(Debug)]
pub struct TerminalInputParser {
    buf: Vec<u8>,
    pending_kind: Option<PendingKind>,
    pending_since: Option<Instant>,
    /// Next byte offset within `buf` (relative to the start of the paste payload) to scan for
    /// `\x1b[201~`, keeping large multi-chunk bracketed pastes O(N).
    paste_scan_offset: usize,
    out: VecDeque<TerminalInput>,
}

impl Default for TerminalInputParser {
    fn default() -> Self {
        Self::new()
    }
}

impl TerminalInputParser {
    pub fn new() -> Self {
        Self {
            buf: Vec::with_capacity(256),
            pending_kind: None,
            pending_since: None,
            paste_scan_offset: 0,
            out: VecDeque::with_capacity(32),
        }
    }

    /// Feed a chunk of raw bytes read from the terminal at timestamp `now`.
    pub fn push(&mut self, bytes: &[u8], now: Instant) {
        if bytes.is_empty() {
            return;
        }
        self.buf.extend_from_slice(bytes);
        self.drain_complete(now);
    }

    /// Next deadline at which [`Self::flush_expired`] should be called, or `None` when idle
    /// (or inside an active bracketed paste).
    pub fn next_deadline(&self) -> Option<Instant> {
        let since = self.pending_since?;
        match self.pending_kind? {
            PendingKind::Escape => Some(since + ESCAPE_TIMEOUT),
            PendingKind::Sequence => Some(since + SEQUENCE_TIMEOUT),
            PendingKind::BracketedPaste => None,
        }
    }

    /// Flush any pending incomplete prefix whose timeout has expired by `now`.
    pub fn flush_expired(&mut self, now: Instant) {
        let Some(deadline) = self.next_deadline() else {
            return;
        };
        if now < deadline {
            return;
        }
        self.pending_kind = None;
        self.pending_since = None;
        self.paste_scan_offset = 0;

        if self.buf.is_empty() {
            return;
        }

        if self.buf == [0x1b] {
            self.buf.clear();
            self.out
                .push_back(TerminalInput::Event(Event::Key(KeyCode::Esc.into())));
            return;
        }

        // Two-byte `ESC + introducer` (e.g., user physically pressed `Alt+]`, `Alt+Shift+P`,
        // `Alt+Shift+O`, `Alt+[`) with no follow-up bytes before the sequence timeout.
        if self.buf.len() == 2 && self.buf[0] == 0x1b {
            let b = self.buf[1];
            self.buf.clear();
            if let Some(ev) = alt_single_byte(b) {
                self.out.push_back(TerminalInput::Event(ev));
            }
            return;
        }

        // Any other incomplete escape sequence (truncated CSI/SGR mouse, unterminated OSC/DCS,
        // partial UTF-8) is discarded cleanly rather than leaking raw bytes into the composer.
        self.buf.clear();
    }

    /// Pop the next decoded event, if any.
    pub fn pop(&mut self) -> Option<TerminalInput> {
        self.out.pop_front()
    }

    fn drain_complete(&mut self, now: Instant) {
        loop {
            if self.buf.is_empty() {
                self.pending_kind = None;
                self.pending_since = None;
                self.paste_scan_offset = 0;
                return;
            }
            match step(&self.buf, &mut self.paste_scan_offset) {
                StepOutcome::Consumed { consumed, emitted } => {
                    debug_assert!(consumed > 0 && consumed <= self.buf.len());
                    self.buf.drain(..consumed);
                    if let Some(item) = emitted {
                        self.out.push_back(item);
                    }
                    self.pending_kind = None;
                    self.pending_since = None;
                    self.paste_scan_offset = 0;
                }
                StepOutcome::Incomplete(kind) => {
                    self.pending_kind = Some(kind);
                    self.pending_since = Some(now);
                    return;
                }
            }
        }
    }
}

fn step(buf: &[u8], paste_scan_offset: &mut usize) -> StepOutcome {
    match buf[0] {
        0x1b => step_escape(buf, paste_scan_offset),
        b'\r' => StepOutcome::Consumed {
            consumed: 1,
            emitted: Some(TerminalInput::Event(Event::Key(KeyCode::Enter.into()))),
        },
        b'\n' => StepOutcome::Consumed {
            consumed: 1,
            emitted: Some(TerminalInput::Event(Event::Key(KeyEvent::new(
                KeyCode::Char('j'),
                KeyModifiers::CONTROL,
            )))),
        },
        b'\t' => StepOutcome::Consumed {
            consumed: 1,
            emitted: Some(TerminalInput::Event(Event::Key(KeyCode::Tab.into()))),
        },
        0x7f => StepOutcome::Consumed {
            consumed: 1,
            emitted: Some(TerminalInput::Event(Event::Key(KeyCode::Backspace.into()))),
        },
        0x00 => StepOutcome::Consumed {
            consumed: 1,
            emitted: Some(TerminalInput::Event(Event::Key(KeyEvent::new(
                KeyCode::Char(' '),
                KeyModifiers::CONTROL,
            )))),
        },
        c @ 0x01..=0x1a => StepOutcome::Consumed {
            consumed: 1,
            emitted: Some(TerminalInput::Event(Event::Key(KeyEvent::new(
                KeyCode::Char((c - 0x01 + b'a') as char),
                KeyModifiers::CONTROL,
            )))),
        },
        c @ 0x1c..=0x1f => StepOutcome::Consumed {
            consumed: 1,
            emitted: Some(TerminalInput::Event(Event::Key(KeyEvent::new(
                KeyCode::Char((c - 0x1c + b'4') as char),
                KeyModifiers::CONTROL,
            )))),
        },
        _ => step_utf8(buf),
    }
}

fn step_escape(buf: &[u8], paste_scan_offset: &mut usize) -> StepOutcome {
    if buf.len() == 1 {
        return StepOutcome::Incomplete(PendingKind::Escape);
    }
    match buf[1] {
        b'[' => step_csi(buf, paste_scan_offset),
        b'O' => step_ss3(buf),
        b']' => step_osc(buf),
        b'P' | b'_' | b'X' | b'^' => step_st_terminated(buf),
        // Two consecutive ESCs: emit the first as a bare Esc key and keep the second ESC in the
        // buffer so a following escape sequence (e.g. `\x1b\x1b[<35;66;46M`) is never corrupted.
        0x1b => StepOutcome::Consumed {
            consumed: 1,
            emitted: Some(TerminalInput::Event(Event::Key(KeyCode::Esc.into()))),
        },
        _ => step_alt_key(buf),
    }
}

fn step_alt_key(buf: &[u8]) -> StepOutcome {
    let mut ignored = 0;
    match step(&buf[1..], &mut ignored) {
        StepOutcome::Consumed { consumed, emitted } => {
            let emitted = emitted.map(|item| match item {
                TerminalInput::Event(Event::Key(mut key)) => {
                    key.modifiers |= KeyModifiers::ALT;
                    TerminalInput::Event(Event::Key(key))
                }
                other => other,
            });
            StepOutcome::Consumed {
                consumed: 1 + consumed,
                emitted,
            }
        }
        StepOutcome::Incomplete(kind) => StepOutcome::Incomplete(kind),
    }
}

fn alt_single_byte(b: u8) -> Option<Event> {
    let mut ignored = 0;
    if let StepOutcome::Consumed {
        emitted: Some(TerminalInput::Event(Event::Key(mut key))),
        ..
    } = step(&[b], &mut ignored)
    {
        key.modifiers |= KeyModifiers::ALT;
        Some(Event::Key(key))
    } else {
        None
    }
}

fn step_ss3(buf: &[u8]) -> StepOutcome {
    if buf.len() == 2 {
        return StepOutcome::Incomplete(PendingKind::Sequence);
    }
    if buf[2] == 0x1b {
        // Interrupted by a new escape sequence: drop the broken `\x1bO` prefix, keep the new ESC.
        return StepOutcome::Consumed {
            consumed: 2,
            emitted: None,
        };
    }
    let key = match buf[2] {
        b'A' => Some(KeyCode::Up),
        b'B' => Some(KeyCode::Down),
        b'C' => Some(KeyCode::Right),
        b'D' => Some(KeyCode::Left),
        b'H' => Some(KeyCode::Home),
        b'F' => Some(KeyCode::End),
        val @ b'P'..=b'S' => Some(KeyCode::F(1 + val - b'P')),
        _ => None,
    };
    StepOutcome::Consumed {
        consumed: 3,
        emitted: key.map(|code| TerminalInput::Event(Event::Key(code.into()))),
    }
}

fn step_osc(buf: &[u8]) -> StepOutcome {
    // buf starts with `\x1b]`
    let mut i = 2;
    while i < buf.len() {
        let b = buf[i];
        if b == 0x07 {
            let emitted = parse_osc(&buf[2..i]);
            return StepOutcome::Consumed {
                consumed: i + 1,
                emitted,
            };
        }
        if b == 0x1b {
            if i + 1 >= buf.len() {
                return StepOutcome::Incomplete(PendingKind::Sequence);
            }
            if buf[i + 1] == b'\\' {
                let emitted = parse_osc(&buf[2..i]);
                return StepOutcome::Consumed {
                    consumed: i + 2,
                    emitted,
                };
            }
            // Interrupted by another escape sequence: drop the malformed OSC prefix, keep new ESC.
            return StepOutcome::Consumed {
                consumed: i,
                emitted: None,
            };
        }
        if i >= MAX_CONTROL_STRING_LEN {
            return StepOutcome::Consumed {
                consumed: i + 1,
                emitted: None,
            };
        }
        i += 1;
    }
    StepOutcome::Incomplete(PendingKind::Sequence)
}

fn parse_osc(payload: &[u8]) -> Option<TerminalInput> {
    let text = std::str::from_utf8(payload).ok()?;
    let (r, g, b) = osc11::parse_osc11_rgb(&format!("\x1b]{text}\x07"))?;
    Some(TerminalInput::BackgroundColor(osc11::classify_luminance(
        r, g, b,
    )))
}

fn step_st_terminated(buf: &[u8]) -> StepOutcome {
    // DCS (`\x1bP`), APC (`\x1b_`), SOS (`\x1bX`), PM (`\x1b^`) terminated by ST (`\x1b\\`).
    let mut i = 2;
    while i < buf.len() {
        if buf[i] == 0x1b {
            if i + 1 >= buf.len() {
                return StepOutcome::Incomplete(PendingKind::Sequence);
            }
            if buf[i + 1] == b'\\' {
                return StepOutcome::Consumed {
                    consumed: i + 2,
                    emitted: None,
                };
            }
            // Interrupted by a new escape sequence: drop broken prefix, keep new ESC.
            return StepOutcome::Consumed {
                consumed: i,
                emitted: None,
            };
        }
        if i >= MAX_CONTROL_STRING_LEN {
            return StepOutcome::Consumed {
                consumed: i + 1,
                emitted: None,
            };
        }
        i += 1;
    }
    StepOutcome::Incomplete(PendingKind::Sequence)
}

fn step_csi(buf: &[u8], paste_scan_offset: &mut usize) -> StepOutcome {
    // buf starts with `\x1b[`
    if buf.len() == 2 {
        return StepOutcome::Incomplete(PendingKind::Sequence);
    }

    // Bracketed paste: `\x1b[200~ ... \x1b[201~`.
    if buf.starts_with(BRACKETED_PASTE_START) {
        return step_bracketed_paste(buf, paste_scan_offset);
    }
    if BRACKETED_PASTE_START.starts_with(buf) {
        return StepOutcome::Incomplete(PendingKind::Sequence);
    }

    // X10 / UTF-8 1005 mouse report: `\x1b[M` followed by 3 coordinate units.
    if buf[2] == b'M' {
        return step_normal_mouse(buf);
    }

    // Linux console F1-F5: `\x1b[[A` .. `\x1b[[E`.
    if buf[2] == b'[' {
        if buf.len() < 4 {
            return StepOutcome::Incomplete(PendingKind::Sequence);
        }
        if buf[3] == 0x1b {
            return StepOutcome::Consumed {
                consumed: 3,
                emitted: None,
            };
        }
        let emitted = match buf[3] {
            val @ b'A'..=b'E' => Some(TerminalInput::Event(Event::Key(
                KeyCode::F(1 + val - b'A').into(),
            ))),
            _ => None,
        };
        return StepOutcome::Consumed {
            consumed: 4,
            emitted,
        };
    }

    // Standard ECMA-48 CSI framing:
    //   ESC [ (0x30..=0x3F)* (0x20..=0x2F)* (0x40..=0x7E)
    let mut i = 2;
    let mut in_intermediates = false;
    while i < buf.len() {
        let b = buf[i];
        if (0x40..=0x7e).contains(&b) {
            let seq = &buf[..=i];
            let emitted = parse_complete_csi(seq).map(TerminalInput::Event);
            return StepOutcome::Consumed {
                consumed: i + 1,
                emitted,
            };
        }
        if !in_intermediates && (0x30..=0x3f).contains(&b) {
            // Parameter byte.
        } else if (0x20..=0x2f).contains(&b) {
            in_intermediates = true;
        } else if b == 0x1b {
            // Interrupted by a fresh escape sequence: drop broken CSI prefix, preserve new ESC.
            return StepOutcome::Consumed {
                consumed: i,
                emitted: None,
            };
        } else {
            // Invalid byte inside CSI: drop the malformed sequence cleanly.
            return StepOutcome::Consumed {
                consumed: i + 1,
                emitted: None,
            };
        }
        if i >= MAX_CSI_LEN {
            return StepOutcome::Consumed {
                consumed: i + 1,
                emitted: None,
            };
        }
        i += 1;
    }

    StepOutcome::Incomplete(PendingKind::Sequence)
}

fn step_bracketed_paste(buf: &[u8], paste_scan_offset: &mut usize) -> StepOutcome {
    let body = &buf[BRACKETED_PASTE_START.len()..];
    let scan_from = (*paste_scan_offset).min(body.len());
    if let Some(rel_idx) = find_subslice(&body[scan_from..], BRACKETED_PASTE_END) {
        let end_idx = scan_from + rel_idx;
        let paste = String::from_utf8_lossy(&body[..end_idx]).into_owned();
        return StepOutcome::Consumed {
            consumed: BRACKETED_PASTE_START.len() + end_idx + BRACKETED_PASTE_END.len(),
            emitted: Some(TerminalInput::Event(Event::Paste(paste))),
        };
    }
    if body.len() >= MAX_PASTE_LEN {
        let paste = String::from_utf8_lossy(body).into_owned();
        return StepOutcome::Consumed {
            consumed: buf.len(),
            emitted: Some(TerminalInput::Event(Event::Paste(paste))),
        };
    }
    // Keep overlap of `BRACKETED_PASTE_END.len() - 1` bytes so a split end marker is always found.
    *paste_scan_offset = body
        .len()
        .saturating_sub(BRACKETED_PASTE_END.len().saturating_sub(1));
    StepOutcome::Incomplete(PendingKind::BracketedPaste)
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

/// Parse X10 / UTF-8-1005 normal mouse report: `\x1b[M <cb> <cx> <cy>`.
///
/// In standard X10 mode each field is 1 byte (`32 + value`). In UTF-8 1005 mode, values >= 128
/// arrive as a 2-byte UTF-8 lead (`0xC2`/`0xC3`) + continuation (`0x80..=0xBF`) sequence.
/// Handling both natively eliminates the need for post-hoc X10 reassembly filters.
fn step_normal_mouse(buf: &[u8]) -> StepOutcome {
    let mut idx = 3;
    let mut vals = [0u16; 3];
    for slot in &mut vals {
        if idx >= buf.len() {
            return StepOutcome::Incomplete(PendingKind::Sequence);
        }
        let b = buf[idx];
        if matches!(b, 0xc2 | 0xc3) {
            if idx + 1 >= buf.len() {
                return StepOutcome::Incomplete(PendingKind::Sequence);
            }
            let cont = buf[idx + 1];
            if (cont & 0xc0) == 0x80 {
                *slot = (u16::from(b & 0x03) << 6) | u16::from(cont & 0x3f);
                idx += 2;
                continue;
            }
        }
        *slot = u16::from(b);
        idx += 1;
    }

    let emitted = (|| {
        let cb_u16 = vals[0].checked_sub(32)?;
        let cb = u8::try_from(cb_u16).ok()?;
        let (kind, modifiers) = parse_mouse_cb(cb)?;
        let cx = vals[1].saturating_sub(33);
        let cy = vals[2].saturating_sub(33);
        Some(TerminalInput::Event(Event::Mouse(MouseEvent {
            kind,
            column: cx,
            row: cy,
            modifiers,
        })))
    })();

    StepOutcome::Consumed {
        consumed: idx,
        emitted,
    }
}

fn parse_complete_csi(seq: &[u8]) -> Option<Event> {
    // seq = `\x1b[` + body + final_byte
    let body = &seq[2..seq.len() - 1];
    let final_byte = seq[seq.len() - 1];

    // SGR mouse: `\x1b[<Cb;Cx;CyM` or `m`.
    if body.first() == Some(&b'<') {
        return parse_sgr_mouse(&body[1..], final_byte);
    }

    // Private-prefix terminal replies (e.g. DA1 `\x1b[?...c`, Kitty flags `\x1b[?...u`,
    // DECRPM `\x1b[?...$y`, DA2 `\x1b[>...c`): silently consume so replies never leak.
    if matches!(body.first(), Some(b'?' | b'>' | b'=')) {
        return None;
    }

    if body.is_empty() {
        return match final_byte {
            b'A' => Some(Event::Key(KeyCode::Up.into())),
            b'B' => Some(Event::Key(KeyCode::Down.into())),
            b'C' => Some(Event::Key(KeyCode::Right.into())),
            b'D' => Some(Event::Key(KeyCode::Left.into())),
            b'H' => Some(Event::Key(KeyCode::Home.into())),
            b'F' => Some(Event::Key(KeyCode::End.into())),
            b'Z' => Some(Event::Key(KeyEvent::new_with_kind(
                KeyCode::BackTab,
                KeyModifiers::SHIFT,
                KeyEventKind::Press,
            ))),
            b'I' => Some(Event::FocusGained),
            b'O' => Some(Event::FocusLost),
            b'P' => Some(Event::Key(KeyCode::F(1).into())),
            b'Q' => Some(Event::Key(KeyCode::F(2).into())),
            b'S' => Some(Event::Key(KeyCode::F(4).into())),
            _ => None,
        };
    }

    match final_byte {
        b'M' => parse_rxvt_mouse(body),
        b'~' => parse_csi_tilde(body),
        b'u' => parse_csi_u(body),
        b'A' | b'B' | b'C' | b'D' | b'F' | b'H' | b'P' | b'Q' | b'R' | b'S' => {
            parse_csi_modifier_key(body, final_byte)
        }
        _ => None,
    }
}

fn parse_sgr_mouse(params: &[u8], final_byte: u8) -> Option<Event> {
    if !matches!(final_byte, b'M' | b'm') {
        return None;
    }
    let s = std::str::from_utf8(params).ok()?;
    let mut split = s.split(';');
    let cb = split.next()?.parse::<u8>().ok()?;
    let (kind, modifiers) = parse_mouse_cb(cb)?;
    let cx = split.next()?.parse::<u16>().ok()?.saturating_sub(1);
    let cy = split.next()?.parse::<u16>().ok()?.saturating_sub(1);

    let kind = if final_byte == b'm' {
        match kind {
            MouseEventKind::Down(button) => MouseEventKind::Up(button),
            other => other,
        }
    } else {
        kind
    };

    Some(Event::Mouse(MouseEvent {
        kind,
        column: cx,
        row: cy,
        modifiers,
    }))
}

fn parse_rxvt_mouse(body: &[u8]) -> Option<Event> {
    let s = std::str::from_utf8(body).ok()?;
    let mut split = s.split(';');
    let cb = split.next()?.parse::<u8>().ok()?.checked_sub(32)?;
    let (kind, modifiers) = parse_mouse_cb(cb)?;
    let cx = split.next()?.parse::<u16>().ok()?.saturating_sub(1);
    let cy = split.next()?.parse::<u16>().ok()?.saturating_sub(1);
    Some(Event::Mouse(MouseEvent {
        kind,
        column: cx,
        row: cy,
        modifiers,
    }))
}

fn parse_mouse_cb(cb: u8) -> Option<(MouseEventKind, KeyModifiers)> {
    let button_number = (cb & 0b0000_0011) | ((cb & 0b1100_0000) >> 4);
    let dragging = cb & 0b0010_0000 != 0;

    let kind = match (button_number, dragging) {
        (0, false) => MouseEventKind::Down(MouseButton::Left),
        (1, false) => MouseEventKind::Down(MouseButton::Middle),
        (2, false) => MouseEventKind::Down(MouseButton::Right),
        (0, true) => MouseEventKind::Drag(MouseButton::Left),
        (1, true) => MouseEventKind::Drag(MouseButton::Middle),
        (2, true) => MouseEventKind::Drag(MouseButton::Right),
        (3, false) => MouseEventKind::Up(MouseButton::Left),
        (3, true) | (4, true) | (5, true) => MouseEventKind::Moved,
        (4, false) => MouseEventKind::ScrollUp,
        (5, false) => MouseEventKind::ScrollDown,
        (6, false) => MouseEventKind::ScrollLeft,
        (7, false) => MouseEventKind::ScrollRight,
        _ => return None,
    };

    let mut modifiers = KeyModifiers::empty();
    if cb & 0b0000_0100 != 0 {
        modifiers |= KeyModifiers::SHIFT;
    }
    if cb & 0b0000_1000 != 0 {
        modifiers |= KeyModifiers::ALT;
    }
    if cb & 0b0001_0000 != 0 {
        modifiers |= KeyModifiers::CONTROL;
    }

    Some((kind, modifiers))
}

fn parse_modifier_and_kind(part: Option<&str>) -> Option<(u8, u8)> {
    let mut sub = part?.split(':');
    let mask = sub.next()?.parse::<u8>().ok()?;
    let kind = sub.next().and_then(|s| s.parse::<u8>().ok()).unwrap_or(1);
    Some((mask, kind))
}

fn parse_modifiers(mask: u8) -> KeyModifiers {
    let bits = mask.saturating_sub(1);
    let mut mods = KeyModifiers::empty();
    if bits & 1 != 0 {
        mods |= KeyModifiers::SHIFT;
    }
    if bits & 2 != 0 {
        mods |= KeyModifiers::ALT;
    }
    if bits & 4 != 0 {
        mods |= KeyModifiers::CONTROL;
    }
    if bits & 8 != 0 {
        mods |= KeyModifiers::SUPER;
    }
    if bits & 16 != 0 {
        mods |= KeyModifiers::HYPER;
    }
    if bits & 32 != 0 {
        mods |= KeyModifiers::META;
    }
    mods
}

fn parse_modifiers_to_state(mask: u8) -> KeyEventState {
    let bits = mask.saturating_sub(1);
    let mut state = KeyEventState::empty();
    if bits & 64 != 0 {
        state |= KeyEventState::CAPS_LOCK;
    }
    if bits & 128 != 0 {
        state |= KeyEventState::NUM_LOCK;
    }
    state
}

fn parse_key_event_kind(code: u8) -> KeyEventKind {
    match code {
        1 => KeyEventKind::Press,
        2 => KeyEventKind::Repeat,
        3 => KeyEventKind::Release,
        _ => KeyEventKind::Press,
    }
}

fn parse_csi_modifier_key(body: &[u8], final_byte: u8) -> Option<Event> {
    let s = std::str::from_utf8(body).ok()?;
    let mut split = s.split(';');
    let first = split.next()?;

    // Cursor position reports (`CSI row ; col R` where `row != 1` or plain CPR) should not be
    // mistaken for F3 unless they match the `1;<mod>R` shape.
    if final_byte == b'R' && first != "1" && !first.is_empty() {
        return None;
    }

    let (modifiers, kind, state) =
        if let Some((mask, kind_code)) = parse_modifier_and_kind(split.next()) {
            (
                parse_modifiers(mask),
                parse_key_event_kind(kind_code),
                parse_modifiers_to_state(mask),
            )
        } else if body.len() == 1 {
            let digit = (body[0] as char).to_digit(10)? as u8;
            (
                parse_modifiers(digit),
                KeyEventKind::Press,
                parse_modifiers_to_state(digit),
            )
        } else {
            return None;
        };

    let code = match final_byte {
        b'A' => KeyCode::Up,
        b'B' => KeyCode::Down,
        b'C' => KeyCode::Right,
        b'D' => KeyCode::Left,
        b'F' => KeyCode::End,
        b'H' => KeyCode::Home,
        b'P' => KeyCode::F(1),
        b'Q' => KeyCode::F(2),
        b'R' => KeyCode::F(3),
        b'S' => KeyCode::F(4),
        _ => return None,
    };

    Some(Event::Key(KeyEvent::new_with_kind_and_state(
        code, modifiers, kind, state,
    )))
}

fn parse_csi_tilde(body: &[u8]) -> Option<Event> {
    let s = std::str::from_utf8(body).ok()?;
    let mut split = s.split(';');
    let first = split.next()?.parse::<u8>().ok()?;

    // xterm modifyOtherKeys: `CSI 27 ; modifiers ; codepoint ~`.
    if first == 27 {
        let (mask, kind_code) = parse_modifier_and_kind(split.next())?;
        let codepoint = split.next()?.parse::<u32>().ok()?;
        let modifiers = parse_modifiers(mask);
        let kind = parse_key_event_kind(kind_code);
        let state = parse_modifiers_to_state(mask);
        let code = decode_codepoint_key(codepoint, modifiers)?;
        return Some(Event::Key(KeyEvent::new_with_kind_and_state(
            code, modifiers, kind, state,
        )));
    }

    let (modifiers, kind, state) =
        if let Some((mask, kind_code)) = parse_modifier_and_kind(split.next()) {
            (
                parse_modifiers(mask),
                parse_key_event_kind(kind_code),
                parse_modifiers_to_state(mask),
            )
        } else {
            (KeyModifiers::NONE, KeyEventKind::Press, KeyEventState::NONE)
        };

    let code = match first {
        1 | 7 => KeyCode::Home,
        2 => KeyCode::Insert,
        3 => KeyCode::Delete,
        4 | 8 => KeyCode::End,
        5 => KeyCode::PageUp,
        6 => KeyCode::PageDown,
        v @ 11..=15 => KeyCode::F(v - 10),
        v @ 17..=21 => KeyCode::F(v - 11),
        v @ 23..=26 => KeyCode::F(v - 12),
        v @ 28..=29 => KeyCode::F(v - 15),
        v @ 31..=34 => KeyCode::F(v - 17),
        _ => return None,
    };

    Some(Event::Key(KeyEvent::new_with_kind_and_state(
        code, modifiers, kind, state,
    )))
}

fn decode_codepoint_key(codepoint: u32, modifiers: KeyModifiers) -> Option<KeyCode> {
    let c = char::from_u32(codepoint)?;
    Some(match c {
        '\x1b' => KeyCode::Esc,
        '\r' => KeyCode::Enter,
        '\t' => {
            if modifiers.contains(KeyModifiers::SHIFT) {
                KeyCode::BackTab
            } else {
                KeyCode::Tab
            }
        }
        '\x7f' => KeyCode::Backspace,
        _ => KeyCode::Char(c),
    })
}

fn translate_kitty_functional_key(codepoint: u32) -> Option<(KeyCode, KeyEventState)> {
    if let Some(code) = match codepoint {
        57399 => Some(KeyCode::Char('0')),
        57400 => Some(KeyCode::Char('1')),
        57401 => Some(KeyCode::Char('2')),
        57402 => Some(KeyCode::Char('3')),
        57403 => Some(KeyCode::Char('4')),
        57404 => Some(KeyCode::Char('5')),
        57405 => Some(KeyCode::Char('6')),
        57406 => Some(KeyCode::Char('7')),
        57407 => Some(KeyCode::Char('8')),
        57408 => Some(KeyCode::Char('9')),
        57409 => Some(KeyCode::Char('.')),
        57410 => Some(KeyCode::Char('/')),
        57411 => Some(KeyCode::Char('*')),
        57412 => Some(KeyCode::Char('-')),
        57413 => Some(KeyCode::Char('+')),
        57414 => Some(KeyCode::Enter),
        57415 => Some(KeyCode::Char('=')),
        57416 => Some(KeyCode::Char(',')),
        57417 => Some(KeyCode::Left),
        57418 => Some(KeyCode::Right),
        57419 => Some(KeyCode::Up),
        57420 => Some(KeyCode::Down),
        57421 => Some(KeyCode::PageUp),
        57422 => Some(KeyCode::PageDown),
        57423 => Some(KeyCode::Home),
        57424 => Some(KeyCode::End),
        57425 => Some(KeyCode::Insert),
        57426 => Some(KeyCode::Delete),
        57427 => Some(KeyCode::KeypadBegin),
        _ => None,
    } {
        return Some((code, KeyEventState::KEYPAD));
    }

    let code = match codepoint {
        57358 => KeyCode::CapsLock,
        57359 => KeyCode::ScrollLock,
        57360 => KeyCode::NumLock,
        57361 => KeyCode::PrintScreen,
        57362 => KeyCode::Pause,
        57363 => KeyCode::Menu,
        v @ 57376..=57398 => KeyCode::F((v - 57376 + 13) as u8),
        57428 => KeyCode::Media(MediaKeyCode::Play),
        57429 => KeyCode::Media(MediaKeyCode::Pause),
        57430 => KeyCode::Media(MediaKeyCode::PlayPause),
        57431 => KeyCode::Media(MediaKeyCode::Reverse),
        57432 => KeyCode::Media(MediaKeyCode::Stop),
        57433 => KeyCode::Media(MediaKeyCode::FastForward),
        57434 => KeyCode::Media(MediaKeyCode::Rewind),
        57435 => KeyCode::Media(MediaKeyCode::TrackNext),
        57436 => KeyCode::Media(MediaKeyCode::TrackPrevious),
        57437 => KeyCode::Media(MediaKeyCode::Record),
        57438 => KeyCode::Media(MediaKeyCode::LowerVolume),
        57439 => KeyCode::Media(MediaKeyCode::RaiseVolume),
        57440 => KeyCode::Media(MediaKeyCode::MuteVolume),
        57441 => KeyCode::Modifier(ModifierKeyCode::LeftShift),
        57442 => KeyCode::Modifier(ModifierKeyCode::LeftControl),
        57443 => KeyCode::Modifier(ModifierKeyCode::LeftAlt),
        57444 => KeyCode::Modifier(ModifierKeyCode::LeftSuper),
        57445 => KeyCode::Modifier(ModifierKeyCode::LeftHyper),
        57446 => KeyCode::Modifier(ModifierKeyCode::LeftMeta),
        57447 => KeyCode::Modifier(ModifierKeyCode::RightShift),
        57448 => KeyCode::Modifier(ModifierKeyCode::RightControl),
        57449 => KeyCode::Modifier(ModifierKeyCode::RightAlt),
        57450 => KeyCode::Modifier(ModifierKeyCode::RightSuper),
        57451 => KeyCode::Modifier(ModifierKeyCode::RightHyper),
        57452 => KeyCode::Modifier(ModifierKeyCode::RightMeta),
        57453 => KeyCode::Modifier(ModifierKeyCode::IsoLevel3Shift),
        57454 => KeyCode::Modifier(ModifierKeyCode::IsoLevel5Shift),
        _ => return None,
    };
    Some((code, KeyEventState::empty()))
}

fn parse_csi_u(body: &[u8]) -> Option<Event> {
    let s = std::str::from_utf8(body).ok()?;
    let mut split = s.split(';');
    let mut codepoints = split.next()?.split(':');
    let codepoint = codepoints.next()?.parse::<u32>().ok()?;

    let (mut modifiers, kind, state_from_modifiers) =
        if let Some((mask, kind_code)) = parse_modifier_and_kind(split.next()) {
            (
                parse_modifiers(mask),
                parse_key_event_kind(kind_code),
                parse_modifiers_to_state(mask),
            )
        } else {
            (KeyModifiers::NONE, KeyEventKind::Press, KeyEventState::NONE)
        };

    let (mut keycode, state_from_keycode) =
        if let Some(functional) = translate_kitty_functional_key(codepoint) {
            functional
        } else {
            (
                decode_codepoint_key(codepoint, modifiers)?,
                KeyEventState::empty(),
            )
        };

    if let KeyCode::Modifier(m) = keycode {
        match m {
            ModifierKeyCode::LeftAlt | ModifierKeyCode::RightAlt => {
                modifiers.insert(KeyModifiers::ALT)
            }
            ModifierKeyCode::LeftControl | ModifierKeyCode::RightControl => {
                modifiers.insert(KeyModifiers::CONTROL)
            }
            ModifierKeyCode::LeftShift | ModifierKeyCode::RightShift => {
                modifiers.insert(KeyModifiers::SHIFT)
            }
            ModifierKeyCode::LeftSuper | ModifierKeyCode::RightSuper => {
                modifiers.insert(KeyModifiers::SUPER)
            }
            ModifierKeyCode::LeftHyper | ModifierKeyCode::RightHyper => {
                modifiers.insert(KeyModifiers::HYPER)
            }
            ModifierKeyCode::LeftMeta | ModifierKeyCode::RightMeta => {
                modifiers.insert(KeyModifiers::META)
            }
            _ => {}
        }
    }

    if modifiers.contains(KeyModifiers::SHIFT)
        && let Some(shifted) = codepoints
            .next()
            .and_then(|cp| cp.parse::<u32>().ok())
            .and_then(char::from_u32)
    {
        keycode = KeyCode::Char(shifted);
        modifiers.remove(KeyModifiers::SHIFT);
    }

    Some(Event::Key(KeyEvent::new_with_kind_and_state(
        keycode,
        modifiers,
        kind,
        state_from_keycode | state_from_modifiers,
    )))
}

fn step_utf8(buf: &[u8]) -> StepOutcome {
    let lead = buf[0];
    let required = match lead {
        0x00..=0x7f => 1,
        0xc2..=0xdf => 2,
        0xe0..=0xef => 3,
        0xf0..=0xf4 => 4,
        // Invalid UTF-8 lead byte: drop 1 byte.
        _ => {
            return StepOutcome::Consumed {
                consumed: 1,
                emitted: None,
            };
        }
    };

    if buf.len() < required {
        for &b in &buf[1..] {
            if (b & 0xc0) != 0x80 {
                return StepOutcome::Consumed {
                    consumed: 1,
                    emitted: None,
                };
            }
        }
        return StepOutcome::Incomplete(PendingKind::Sequence);
    }

    match std::str::from_utf8(&buf[..required]) {
        Ok(s) => {
            let Some(ch) = s.chars().next() else {
                return StepOutcome::Consumed {
                    consumed: required,
                    emitted: None,
                };
            };
            let modifiers = if ch.is_uppercase() {
                KeyModifiers::SHIFT
            } else {
                KeyModifiers::NONE
            };
            StepOutcome::Consumed {
                consumed: required,
                emitted: Some(TerminalInput::Event(Event::Key(KeyEvent::new(
                    KeyCode::Char(ch),
                    modifiers,
                )))),
            }
        }
        Err(_) => StepOutcome::Consumed {
            consumed: 1,
            emitted: None,
        },
    }
}
