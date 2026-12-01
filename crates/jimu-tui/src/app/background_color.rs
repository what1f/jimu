//! Crossterm represents OSC as ordinary key events. Only intercept a solicited
//! OSC 11 response, before shortcut processing. Replay false starts unchanged.
use crate::engine::theme::{osc11, system_appearance::SystemAppearance};
use crossterm::event::{Event, KeyCode, KeyEventKind, KeyModifiers as M};
use std::time::{Duration, Instant};

#[derive(Default)]
pub(super) struct BackgroundColorProbe {
    queried: Option<Instant>,
    waiting: bool,
    received: bool,
    prefix: String,
    held: Vec<Event>,
    last_byte: Option<Instant>,
}

impl BackgroundColorProbe {
    pub fn request(&mut self) {
        if cfg!(unix) && self.queried.is_none() {
            self.queried = Some(Instant::now());
            self.waiting = crate::engine::input::terminal::probe::write_query(b"\x1b]11;?\x07");
        }
    }

    pub fn received(&self) -> bool {
        self.received
    }

    pub fn expired(&mut self) -> Vec<Event> {
        if self
            .last_byte
            .is_some_and(|t| t.elapsed() >= Duration::from_millis(100))
        {
            self.release()
        } else {
            Vec::new()
        }
    }

    fn release(&mut self) -> Vec<Event> {
        self.prefix.clear();
        self.last_byte = None;
        std::mem::take(&mut self.held)
    }

    /// None on the common path: ordinary keys and mouse events need no buffering.
    pub fn intercept(&mut self, event: &Event) -> Option<(Vec<Event>, Option<SystemAppearance>)> {
        if !self.waiting {
            return None;
        }
        let in_progress = !self.held.is_empty();
        let mut ch = None;
        if let Event::Key(k) = event
            && k.kind == KeyEventKind::Press
        {
            match (k.code, k.modifiers) {
                (KeyCode::Char(']'), M::ALT) if !in_progress => self.prefix.push_str("\x1b]"),
                // A split read may separate ESC from either the introducer or ST.
                (KeyCode::Esc, M::NONE)
                    if in_progress
                        || self
                            .queried
                            .is_some_and(|t| t.elapsed() < Duration::from_millis(500)) =>
                {
                    self.prefix.push('\x1b')
                }
                (KeyCode::Char('g'), M::CONTROL) | (KeyCode::Char('\\'), M::ALT) if in_progress => {
                    ch = Some('\x07')
                }
                (KeyCode::Char(c), mods)
                    if in_progress && c.is_ascii() && (mods.is_empty() || mods == M::SHIFT) =>
                {
                    ch = Some(c)
                }
                _ if !in_progress => return None,
                _ => ch = Some('\0'),
            }
        } else if !in_progress {
            return None;
        } else {
            ch = Some('\0');
        }
        self.held.push(event.clone());
        if let Some(c) = ch {
            self.prefix.push(c);
        }
        const HEADER: &str = "\x1b]11;rgb:";
        if !HEADER.starts_with(&self.prefix) {
            if let Some(rgb) = self.prefix.strip_prefix(HEADER) {
                if (rgb.ends_with('\x07') || rgb.ends_with("\x1b\\"))
                    && let Some((r, g, b)) = osc11::parse_osc11_rgb(&self.prefix)
                {
                    self.release();
                    self.waiting = false;
                    self.received = true;
                    return Some((Vec::new(), Some(osc11::classify_luminance(r, g, b))));
                }
                let body = rgb.strip_suffix('\x1b').unwrap_or(rgb);
                if body.len() > 14
                    || body.split('/').count() > 3
                    || !body
                        .split('/')
                        .all(|p| p.len() <= 4 && p.bytes().all(|b| b.is_ascii_hexdigit()))
                {
                    return Some((self.release(), None));
                }
            } else {
                return Some((self.release(), None));
            }
        }
        self.last_byte = Some(Instant::now());
        Some((Vec::new(), None))
    }
}
