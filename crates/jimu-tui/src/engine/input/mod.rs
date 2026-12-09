pub mod key;
pub mod keyboard_normalizer;
pub mod line_editor;
#[cfg(target_os = "macos")]
pub mod macos_modifiers;
pub mod mouse;
pub mod terminal;
pub mod terminal_support;
pub mod tty_parser;
pub mod tty_stream;

pub use keyboard_normalizer::{KeyboardNormalizer, ModifierState};
pub use terminal_support::{
    is_apple_terminal_newline_modifier_held, is_delivered_super_enter, is_mod_enter,
    os_modifier_rescue_suppressed, suppress_os_modifier_rescue,
};
pub use tty_parser::{ESCAPE_TIMEOUT, SEQUENCE_TIMEOUT, TerminalInput, TerminalInputParser};
pub use tty_stream::TerminalInputStream;
