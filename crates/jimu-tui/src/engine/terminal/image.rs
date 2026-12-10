//! Terminal inline image rendering (Kitty / iTerm2 protocols).
//!
//! Provides escape-sequence helpers for rendering images inside the existing preview overlay.
//! The text-fallback path in `engine::render::image_overlay` remains the primary preview.
//! This module adds pixel-level rendering for supported terminals.
//!
//! # Supported protocols
//!
//! - **Kitty graphics protocol**: used by Kitty, Ghostty, WezTerm, Warp, Rex, and probed Kitty terminals
//! - **iTerm2 inline images**: static overlays (Welcome logo, prompt preview) when `TERM_FEATURES`
//!   advertises `F` or over SSH; scrollback inline media remains off because OSC 1337 lacks
//!   placement/crop/clear primitives.
//!
//! # Usage
//!
//! 1. Call [`graphics_capabilities()`] to inspect protocol, static-overlay, and scrollback-inline support.
//! 2. During draw, if an image preview is active, call [`render_kitty_image()`] or [`render_iterm2_image()`] to build the escape sequence.
//! 3. Write the escape sequence to stderr **after** the ratatui cell flush but inside the synchronized-output block.
//! 4. Coordinate shared ID-1 ownership through [`super::overlay`].

use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};

use super::{MultiplexerKind, TerminalContext, TerminalName, terminal_context};

// -------------------------------------------------------------------------
// Graphics protocol detection
// -------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum GraphicsProtocol {
    /// Kitty graphics protocol (also used by Ghostty, WezTerm).
    Kitty,
    /// iTerm2 inline images protocol.
    ITerm2,
    /// No graphics protocol available; the text fallback is used instead.
    #[default]
    None,
}

impl GraphicsProtocol {
    pub fn supports_images(self) -> bool {
        !matches!(self, Self::None)
    }
}

static PROBED_KITTY_GRAPHICS: AtomicBool = AtomicBool::new(false);

/// Optional environment variable to force or disable terminal inline graphics rendering
/// (`kitty` / `1` / `true` / `on`, `iterm2` / `iterm`, or `none` / `off` / `0` / `false`).
pub const GRAPHICS_PROTOCOL_ENV: &str = "JIMU_TUI_GRAPHICS_PROTOCOL";

/// Parse an explicit [`GRAPHICS_PROTOCOL_ENV`] override value (case-insensitive).
pub fn parse_graphics_protocol_override(raw: &str) -> Option<GraphicsProtocol> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "kitty" | "1" | "true" | "on" => Some(GraphicsProtocol::Kitty),
        "iterm2" | "iterm" => Some(GraphicsProtocol::ITerm2),
        "none" | "off" | "0" | "false" => Some(GraphicsProtocol::None),
        _ => None,
    }
}

/// Explicit graphics protocol override from [`GRAPHICS_PROTOCOL_ENV`], if set to a recognized value.
pub fn graphics_protocol_env_override() -> Option<GraphicsProtocol> {
    std::env::var(GRAPHICS_PROTOCOL_ENV)
        .ok()
        .as_deref()
        .and_then(parse_graphics_protocol_override)
}

/// Result of a single-round-trip startup probe on an unclassified (`Unknown`) terminal.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct UnknownCapabilities {
    pub kitty_keyboard: bool,
    pub kitty_graphics: bool,
}

/// Record whether a runtime probe confirmed Kitty graphics protocol support on an unknown terminal.
pub fn set_probed_kitty_graphics(supported: bool) {
    PROBED_KITTY_GRAPHICS.store(supported, Ordering::Relaxed);
}

/// Whether a runtime probe confirmed Kitty graphics protocol support on an unknown terminal.
pub fn probed_kitty_graphics() -> bool {
    PROBED_KITTY_GRAPHICS.load(Ordering::Relaxed)
}

/// Parse a combined `CSI ? u` + Kitty graphics `a=q` + DA1 reply buffer.
pub fn parse_unknown_capability_reply(reply: &[u8]) -> UnknownCapabilities {
    let kitty_keyboard = reply.windows(3).enumerate().any(|(idx, win)| {
        if win != b"\x1b[?" {
            return false;
        }
        let rest = &reply[idx + 3..];
        let digits = rest.iter().take_while(|b| b.is_ascii_digit()).count();
        digits > 0 && rest.get(digits) == Some(&b'u')
    });
    let kitty_graphics = reply
        .windows(b"\x1b_Gi=31;OK".len())
        .any(|win| win == b"\x1b_Gi=31;OK");
    UnknownCapabilities {
        kitty_keyboard,
        kitty_graphics,
    }
}

/// Probe KKP and Kitty graphics in a single round trip with a DA1 sentinel.
/// Must run after `enable_raw_mode()` and before crossterm's `EventStream` starts reading stdin.
#[cfg(unix)]
pub(crate) fn probe_unknown_capabilities() -> UnknownCapabilities {
    use std::io::{IsTerminal, Write};
    use std::time::Duration;

    if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
        return UnknownCapabilities::default();
    }
    const QUERY: &[u8] = b"\x1b[?u\x1b_Gi=31,s=1,v=1,f=24,a=q,t=d;AAAA\x1b\\\x1b[c";
    let mut stdout = std::io::stdout().lock();
    if stdout.write_all(QUERY).is_err() || stdout.flush().is_err() {
        return UnknownCapabilities::default();
    }
    drop(stdout);

    let reply = super::probe::read_tty_reply(Duration::from_millis(250), is_da1_reply_end);
    reply
        .as_deref()
        .map(parse_unknown_capability_reply)
        .unwrap_or_default()
}

#[cfg(not(unix))]
pub(crate) fn probe_unknown_capabilities() -> UnknownCapabilities {
    UnknownCapabilities::default()
}

#[cfg(unix)]
fn is_da1_reply_end(buf: &[u8], byte: u8) -> bool {
    if byte != b'c' {
        return false;
    }
    let Some(pos) = buf.windows(3).rposition(|win| win == b"\x1b[?") else {
        return false;
    };
    let params = &buf[pos + 3..buf.len() - 1];
    !params.is_empty() && params.iter().all(|b| b.is_ascii_digit() || *b == b';')
}

/// Minimal mode never runs the draw loop, so overlays stay off and media uses the text affordance instead of blank image rows.
static INLINE_OVERLAY_FORCE_OFF: AtomicBool = AtomicBool::new(false);

/// Force scrollback inline-media overlays off (`off = true`) or restore the capability-based default (`off = false`) process-wide.
/// Called once at startup by the pager when minimal mode is active.
pub fn set_inline_overlay_force_off(off: bool) {
    INLINE_OVERLAY_FORCE_OFF.store(off, Ordering::Relaxed);
}

/// Whether scrollback inline-media overlays are currently forced off, i.e. the process is in minimal/scrollback-native mode.
/// That mode commits static text and never runs the interactive draw loop.
/// Also used to suppress affordances the draw loop paints (e.g. the mermaid button row) that would otherwise commit as blank rows.
pub fn scrollback_inline_overlay_forced_off() -> bool {
    INLINE_OVERLAY_FORCE_OFF.load(Ordering::Relaxed)
}

/// Unified terminal inline-graphics capability assessment.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct GraphicsCapabilities {
    /// Honest terminal graphics protocol (`Kitty`, `ITerm2`, or `None`).
    pub protocol: GraphicsProtocol,
    /// Whether fixed static overlays (Welcome logo, prompt image preview) can emit pixels.
    ///
    /// True for Kitty/Ghostty/WezTerm/Warp/Rex/Herdr/Orca(kitty)/probed-Kitty, and for iTerm2 when
    /// `TERM_FEATURES` advertises `F` or over SSH (where `TERM_FEATURES` does not propagate).
    pub static_overlay: bool,
    /// Whether alt-screen scrollback inline media (cropped, z-layered Kitty placements) is active.
    ///
    /// True when `!scrollback_inline_overlay_forced_off()` and the protocol is `Kitty` on
    /// `Kitty | Ghostty | WezTerm | Rex | Herdr | Orca(kitty)`, a probed Kitty terminal, or an explicit Kitty override.
    pub scrollback_inline: bool,
    /// Whether main-screen (Inline) native scrollback commits can emit inline images.
    ///
    /// Unlike alt-screen scrollback, native scrollback commits are one-shot and do not need
    /// placement/crop primitives, so both Kitty-capable terminals and iTerm2 (when `static_overlay`
    /// is allowed) support them unless forced off.
    pub main_screen_inline: bool,
}

impl GraphicsCapabilities {
    /// Effective protocol for static overlays (`None` when `static_overlay` is false).
    pub fn static_overlay_protocol(self) -> GraphicsProtocol {
        if self.static_overlay {
            self.protocol
        } else {
            GraphicsProtocol::None
        }
    }

    /// Effective protocol for main-screen native scrollback commits (`None` when disabled).
    pub fn native_scrollback_protocol(self) -> GraphicsProtocol {
        if self.main_screen_inline {
            self.protocol
        } else {
            GraphicsProtocol::None
        }
    }
}

/// Detect unified terminal graphics capabilities from environment overrides, terminal identity,
/// startup probes, and the scrollback inline force-off flag.
pub fn graphics_capabilities() -> GraphicsCapabilities {
    let ctx = terminal_context();
    graphics_capabilities_for_context(
        ctx,
        graphics_protocol_env_override(),
        cfg!(target_os = "windows"),
        probed_kitty_graphics(),
        scrollback_inline_overlay_forced_off(),
    )
}

/// Pure helper backing [`graphics_capabilities()`] that resolves the full [`TerminalContext`]
/// (including Herdr precedence and Orca's `ORCA_IMAGE_PROTOCOL=kitty` double check).
pub fn graphics_capabilities_for_context(
    ctx: &TerminalContext,
    env_override: Option<GraphicsProtocol>,
    is_windows: bool,
    probed_kitty: bool,
    inline_overlay_forced_off: bool,
) -> GraphicsCapabilities {
    if let Some(overridden) = env_override {
        return graphics_capabilities_for(
            Some(overridden),
            ctx.brand,
            is_windows,
            ctx.graphics_protocol_skip_reason().is_some(),
            ctx.term_features.as_deref(),
            ctx.is_ssh,
            probed_kitty,
            inline_overlay_forced_off,
        );
    }

    if is_windows || ctx.graphics_protocol_skip_reason().is_some() {
        return GraphicsCapabilities::default();
    }

    // Herdr supports Kitty graphics and must be checked before outer-terminal markers that leak into panes.
    if ctx.brand == TerminalName::Herdr || ctx.multiplexer == MultiplexerKind::Herdr {
        return GraphicsCapabilities {
            protocol: GraphicsProtocol::Kitty,
            static_overlay: true,
            scrollback_inline: !inline_overlay_forced_off,
            main_screen_inline: !inline_overlay_forced_off,
        };
    }

    // Orca supports Kitty graphics only when explicitly advertised via ORCA_IMAGE_PROTOCOL=kitty;
    // older Orca releases keep the text fallback instead of reserving empty image rows.
    if ctx.brand == TerminalName::Orca {
        if ctx
            .orca_image_protocol
            .as_deref()
            .is_some_and(|v| v.eq_ignore_ascii_case("kitty"))
        {
            return GraphicsCapabilities {
                protocol: GraphicsProtocol::Kitty,
                static_overlay: true,
                scrollback_inline: !inline_overlay_forced_off,
                main_screen_inline: !inline_overlay_forced_off,
            };
        }
        return GraphicsCapabilities::default();
    }

    graphics_capabilities_for(
        None,
        ctx.brand,
        is_windows,
        false,
        ctx.term_features.as_deref(),
        ctx.is_ssh,
        probed_kitty,
        inline_overlay_forced_off,
    )
}

/// Pure helper backing [`graphics_capabilities()`] for deterministic brand-level resolution.
#[allow(clippy::too_many_arguments)]
pub fn graphics_capabilities_for(
    env_override: Option<GraphicsProtocol>,
    brand: TerminalName,
    is_windows: bool,
    skip_protocol: bool,
    term_features: Option<&str>,
    is_ssh: bool,
    probed_kitty: bool,
    inline_overlay_forced_off: bool,
) -> GraphicsCapabilities {
    if let Some(overridden) = env_override {
        return match overridden {
            GraphicsProtocol::Kitty => GraphicsCapabilities {
                protocol: GraphicsProtocol::Kitty,
                static_overlay: true,
                scrollback_inline: !inline_overlay_forced_off,
                main_screen_inline: !inline_overlay_forced_off,
            },
            GraphicsProtocol::ITerm2 => GraphicsCapabilities {
                protocol: GraphicsProtocol::ITerm2,
                static_overlay: true,
                scrollback_inline: false,
                main_screen_inline: !inline_overlay_forced_off,
            },
            GraphicsProtocol::None => GraphicsCapabilities::default(),
        };
    }

    if is_windows || skip_protocol {
        return GraphicsCapabilities::default();
    }

    match protocol_for_brand(brand, is_windows) {
        GraphicsProtocol::Kitty => GraphicsCapabilities {
            protocol: GraphicsProtocol::Kitty,
            static_overlay: true,
            // Warp accepts static overlays but not the alt-screen placement/crop model.
            scrollback_inline: !inline_overlay_forced_off
                && matches!(
                    brand,
                    TerminalName::Kitty
                        | TerminalName::Ghostty
                        | TerminalName::WezTerm
                        | TerminalName::Rex
                        | TerminalName::Herdr
                ),
            main_screen_inline: !inline_overlay_forced_off,
        },
        GraphicsProtocol::ITerm2 => {
            // iTerm2 needs `TERM_FEATURES` `F` or OSC 1337 leaks base64. That var does not
            // cross SSH, so absence there is not a denial.
            let display_allowed = match term_features {
                Some(features) => features.contains('F'),
                None => is_ssh,
            };
            GraphicsCapabilities {
                protocol: GraphicsProtocol::ITerm2,
                static_overlay: display_allowed,
                // OSC 1337 lacks placement/clear/crop primitives for alt-screen scrollback tracking,
                // but works cleanly for one-shot main-screen native scrollback commits.
                scrollback_inline: false,
                main_screen_inline: display_allowed && !inline_overlay_forced_off,
            }
        }
        GraphicsProtocol::None => {
            if probed_kitty {
                GraphicsCapabilities {
                    protocol: GraphicsProtocol::Kitty,
                    static_overlay: true,
                    scrollback_inline: !inline_overlay_forced_off,
                    main_screen_inline: !inline_overlay_forced_off,
                }
            } else {
                GraphicsCapabilities::default()
            }
        }
    }
}

pub fn detect_graphics_protocol() -> GraphicsProtocol {
    graphics_capabilities().protocol
}

/// Narrower than Kitty graphics support. Warp accepts some escapes but not the placement/scrollback model, leaving stale pixels.
pub fn scrollback_inline_overlay_active() -> bool {
    graphics_capabilities().scrollback_inline
}

/// Whether main-screen (Inline) native scrollback commits may emit inline images.
pub fn main_screen_inline_media_active() -> bool {
    graphics_capabilities().main_screen_inline
}

/// Returns `None` on Windows because ConPTY strips the Kitty/iTerm2 APC escape sequences before they reach the host terminal.
///
/// Parameterised by `is_windows` so tests can exercise both paths on any OS.
pub fn protocol_for_brand(brand: TerminalName, is_windows: bool) -> GraphicsProtocol {
    if is_windows {
        return GraphicsProtocol::None;
    }
    match brand {
        TerminalName::Kitty
        | TerminalName::Ghostty
        | TerminalName::WezTerm
        | TerminalName::WarpTerminal
        | TerminalName::Rex
        | TerminalName::Herdr => GraphicsProtocol::Kitty,
        TerminalName::Iterm2 => GraphicsProtocol::ITerm2,
        _ => GraphicsProtocol::None,
    }
}

// -------------------------------------------------------------------------
// Kitty graphics protocol
// -------------------------------------------------------------------------

/// Shared placement ID; every renderer must coordinate through [`super::overlay`].
pub(super) const KITTY_PLACEMENT_ID: u32 = 1;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum KittyImageFormat {
    /// PNG image data (`f=100`).
    Png,
}

impl KittyImageFormat {
    fn code(self) -> u16 {
        match self {
            Self::Png => 100,
        }
    }
}

pub fn kitty_format_from_bytes(image_data: &[u8]) -> Option<KittyImageFormat> {
    match crate::engine::clipboard::mime_from_bytes(image_data) {
        "image/png" => Some(KittyImageFormat::Png),
        _ => None,
    }
}

/// Whether Kitty can directly render this encoded MIME type in raw-byte mode.
pub fn kitty_mime_is_directly_supported(mime_type: &str) -> bool {
    mime_type == "image/png"
}

/// Kitty `f=100` accepts PNG only. Keep off the draw path. macOS uses `sips` so ICC profiles survive; elsewhere the `image` crate.
pub fn prepare_kitty_overlay_image_bytes(image_data: &[u8]) -> Option<Vec<u8>> {
    if kitty_format_from_bytes(image_data).is_some() {
        return Some(image_data.to_vec());
    }

    // On macOS, convert via `sips` through a temp file
    // CoreGraphics handles ICC colour profiles correctly, avoiding the artifacts that the `image` crate's JPEG-to-PNG path can produce
    if cfg!(target_os = "macos")
        && let Some(png) = convert_via_sips(image_data)
    {
        return Some(png);
    }

    #[cfg(not(feature = "inline-image"))]
    return None;

    #[cfg(feature = "inline-image")]
    encode_png(image_data)
}

#[cfg(feature = "inline-image")]
fn encode_png(image_data: &[u8]) -> Option<Vec<u8>> {
    let img = image::ImageReader::new(std::io::Cursor::new(image_data))
        .with_guessed_format()
        .ok()?
        .decode()
        .ok()?;

    let mut png = Vec::new();
    {
        use image::ExtendedColorType;
        use image::ImageEncoder;
        use image::codecs::png::{CompressionType, FilterType, PngEncoder};

        let rgba = img.to_rgba8();
        let encoder =
            PngEncoder::new_with_quality(&mut png, CompressionType::Fast, FilterType::Adaptive);
        encoder
            .write_image(
                rgba.as_raw(),
                rgba.width(),
                rgba.height(),
                ExtendedColorType::Rgba8,
            )
            .ok()?;
    }
    Some(png)
}

/// Convert image bytes to PNG via macOS `sips` using temp files.
fn convert_via_sips(image_data: &[u8]) -> Option<Vec<u8>> {
    use std::io::Write;

    let tmp_dir = std::env::temp_dir();
    let id = std::process::id();
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let src = tmp_dir.join(format!("jimu-tui-sips-{id}-{ts}.dat"));
    let dst = tmp_dir.join(format!("jimu-tui-sips-{id}-{ts}.png"));

    // Write source bytes to temp file.
    let mut f = std::fs::File::create(&src).ok()?;
    f.write_all(image_data).ok()?;
    f.sync_all().ok()?;
    drop(f);

    let mut sips_cmd = std::process::Command::new("sips");
    sips_cmd
        .args(["-s", "format", "png"])
        .arg(&src)
        .arg("--out")
        .arg(&dst)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    crate::engine::tty::detach_command(&mut sips_cmd);
    let status = sips_cmd.status().ok()?;

    let _ = std::fs::remove_file(&src);

    if !status.success() || !dst.is_file() {
        let _ = std::fs::remove_file(&dst);
        return None;
    }

    let png = std::fs::read(&dst).ok()?;
    let _ = std::fs::remove_file(&dst);
    Some(png)
}

pub fn prepare_overlay_image_bytes(image_data: &[u8]) -> Option<Vec<u8>> {
    match graphics_capabilities().static_overlay_protocol() {
        GraphicsProtocol::Kitty => prepare_kitty_overlay_image_bytes(image_data),
        GraphicsProtocol::ITerm2 => Some(image_data.to_vec()),
        GraphicsProtocol::None => None,
    }
}

/// Terminal scales to the cell rect (it knows HiDPI). `C=1` preserves the cursor, `z=1` draws above text, `q=2` suppresses replies.
pub fn render_kitty_image(
    image_data: &[u8],
    format: KittyImageFormat,
    cols: u16,
    rows: u16,
) -> String {
    render_kitty_image_z(image_data, format, cols, rows, 1)
}

/// `z=1`: above text (modal overlays).
/// `z=-1`: below text, above background (inline scrollback media; dropdowns render on top).
pub fn render_kitty_image_z(
    image_data: &[u8],
    format: KittyImageFormat,
    cols: u16,
    rows: u16,
    z: i32,
) -> String {
    let header = format!(
        "a=T,f={},t=d,q=2,C=1,z={},i={},p={},c={},r={}",
        format.code(),
        z,
        KITTY_PLACEMENT_ID,
        KITTY_PLACEMENT_ID,
        cols,
        rows,
    );
    kitty_chunked_escape(image_data, &header)
}

/// Transmit image data to the terminal without displaying it (`a=t`).
/// Use `place_kitty_image` to display it at a position.
pub fn transmit_kitty_image(image_data: &[u8], format: KittyImageFormat, image_id: u32) -> String {
    let header = format!("a=t,f={},t=d,q=2,i={}", format.code(), image_id);
    kitty_chunked_escape(image_data, &header)
}

/// `first_chunk_header` is the metadata for the first chunk (action, format, etc.).
fn kitty_chunked_escape(image_data: &[u8], first_chunk_header: &str) -> String {
    use base64::Engine as _;
    let b64 = base64::engine::general_purpose::STANDARD.encode(image_data);

    let chunk_size = 4096;
    let chunks: Vec<&str> = b64
        .as_bytes()
        .chunks(chunk_size)
        .map(|c| std::str::from_utf8(c).unwrap_or(""))
        .collect();

    let mut out = String::new();
    for (i, chunk) in chunks.iter().enumerate() {
        let is_last = i == chunks.len() - 1;
        let m = if is_last { 0 } else { 1 };
        if i == 0 {
            out.push_str(&format!("\x1b_G{first_chunk_header},m={m};{chunk}\x1b\\"));
        } else {
            out.push_str(&format!("\x1b_Gq=2,m={m};{chunk}\x1b\\"));
        }
    }
    out
}

/// Place an already-transmitted image at the cursor position (`a=p`).
///
/// Tiny escape (~50 bytes): no image data, just placement metadata.
pub fn place_kitty_image(image_id: u32, cols: u16, rows: u16, z: i32) -> String {
    place_kitty_image_with_placement(image_id, image_id, cols, rows, z)
}

/// Place an already-transmitted image under an explicit `placement_id` (`a=p,i=...,p=...`).
/// Repeating with the same `(image_id, placement_id)` atomically moves/updates the placement
/// without re-uploading image data.
pub fn place_kitty_image_with_placement(
    image_id: u32,
    placement_id: u32,
    cols: u16,
    rows: u16,
    z: i32,
) -> String {
    format!(
        "\x1b_Ga=p,i={},p={},c={},r={},z={},C=1,q=2\x1b\\",
        image_id, placement_id, cols, rows, z,
    )
}

/// Place an already-transmitted image with source cropping (`a=p`).
///
/// `src_x, src_y, src_w, src_h`: pixel region of the source image to display.
#[allow(clippy::too_many_arguments)]
pub fn place_kitty_image_cropped(
    image_id: u32,
    cols: u16,
    rows: u16,
    z: i32,
    src_x: u32,
    src_y: u32,
    src_w: u32,
    src_h: u32,
) -> String {
    place_kitty_image_cropped_with_placement(
        image_id, image_id, cols, rows, z, src_x, src_y, src_w, src_h,
    )
}

/// Place an already-transmitted image with explicit `placement_id` and source crop (`a=p`).
#[allow(clippy::too_many_arguments)]
pub fn place_kitty_image_cropped_with_placement(
    image_id: u32,
    placement_id: u32,
    cols: u16,
    rows: u16,
    z: i32,
    src_x: u32,
    src_y: u32,
    src_w: u32,
    src_h: u32,
) -> String {
    format!(
        "\x1b_Ga=p,i={},p={},c={},r={},z={},x={},y={},w={},h={},C=1,q=2\x1b\\",
        image_id, placement_id, cols, rows, z, src_x, src_y, src_w, src_h,
    )
}

/// Build a Kitty escape sequence to delete placements for an image ID (keeping stored data).
pub fn clear_kitty_image(image_id: u32) -> String {
    format!("\x1b_Ga=d,d=i,i={image_id},q=2\x1b\\")
}

/// Delete one specific Kitty placement (`d=i`) while keeping the uploaded image data in terminal RAM
/// so scrolling back onto screen only needs a tiny `a=p` placement (~60 bytes, zero re-upload).
pub fn clear_kitty_placement(image_id: u32, placement_id: u32) -> String {
    format!("\x1b_Ga=d,d=i,i={image_id},p={placement_id},q=2\x1b\\")
}

/// One-shot Kitty transmit+display for native main-screen scrollback commits.
///
/// Omits fixed `i=`/`p=` IDs so committed scrollback images never overwrite earlier diagrams,
/// and sets `C=1` so cursor movement stays under caller control.
pub fn render_kitty_inline_scrollback_image(
    image_data: &[u8],
    format: KittyImageFormat,
    cols: u16,
    rows: u16,
) -> String {
    let header = format!(
        "a=T,f={},t=d,q=2,C=1,c={},r={}",
        format.code(),
        cols.max(1),
        rows.max(1),
    );
    kitty_chunked_escape(image_data, &header)
}

/// Encode an image for one-shot emission into native main-screen scrollback under `protocol`.
pub fn render_native_scrollback_image(
    protocol: GraphicsProtocol,
    image_data: &[u8],
    cols: u16,
    rows: u16,
) -> Option<String> {
    let cols = cols.max(1);
    let rows = rows.max(1);
    match protocol {
        GraphicsProtocol::Kitty => {
            let format = kitty_format_from_bytes(image_data)?;
            Some(render_kitty_inline_scrollback_image(
                image_data, format, cols, rows,
            ))
        }
        GraphicsProtocol::ITerm2 => Some(render_iterm2_image(image_data, cols, rows)),
        GraphicsProtocol::None => None,
    }
}

/// Delete all visible Kitty placements (`d=a`) while preserving uploaded image data in terminal RAM.
pub fn delete_all_kitty_placements() -> &'static str {
    "\x1b_Ga=d,d=a,q=2\x1b\\"
}

/// Delete all placements AND free the stored Kitty image data in terminal RAM (`d=I`).
pub fn free_kitty_image(image_id: u32) -> String {
    format!("\x1b_Ga=d,d=I,i={image_id},q=2\x1b\\")
}

// -------------------------------------------------------------------------
// iTerm2 inline images protocol
// -------------------------------------------------------------------------

/// `preserveAspectRatio=0`: callers already sized the rect. Re-preserving against real cell geometry letterboxes blank bands.
pub fn render_iterm2_image(image_data: &[u8], cols: u16, rows: u16) -> String {
    use base64::Engine as _;
    let b64 = base64::engine::general_purpose::STANDARD.encode(image_data);
    format!(
        "\x1b]1337;File=inline=1;width={cols}cells;height={rows}cells;preserveAspectRatio=0:{b64}\x07",
    )
}

// -------------------------------------------------------------------------
// Shared overlay helpers
// -------------------------------------------------------------------------

/// Delete-then-transmit: Warp ignores placement replace, so `a=p` would stack duplicates. Unchanged placements must not call this.
pub(super) fn build_overlay_image_escapes_for_protocol(
    protocol: GraphicsProtocol,
    image_data: &[u8],
    cols: u16,
    rows: u16,
    cell_x: u16,
    cell_y: u16,
) -> Option<String> {
    if protocol == GraphicsProtocol::None {
        return None;
    }

    let mut esc = String::new();
    // ANSI cursor positioning is 1-based.
    match protocol {
        GraphicsProtocol::Kitty => {
            let format = kitty_format_from_bytes(image_data)?;
            esc.push_str(&clear_kitty_image(KITTY_PLACEMENT_ID));
            esc.push_str(&format!("\x1b[{};{}H", cell_y + 1, cell_x + 1));
            esc.push_str(&render_kitty_image_z(
                image_data, format, cols, rows, 1, // above text (modal overlays)
            ));
        }
        GraphicsProtocol::ITerm2 => {
            // Unlike Kitty (`C=1`), OSC 1337 advances the cursor past the image, so save/restore it (DECSC/DECRC) around the write
            // These escapes are written post-flush, after ratatui parked the caret for the frame
            esc.push_str("\x1b7");
            esc.push_str(&format!("\x1b[{};{}H", cell_y + 1, cell_x + 1));
            esc.push_str(&render_iterm2_image(image_data, cols, rows));
            esc.push_str("\x1b8");
        }
        GraphicsProtocol::None => unreachable!(),
    }
    Some(esc)
}

/// Kitty: uploads with the given `image_id`.
/// iTerm2: no-op; the data is sent with each placement instead.
pub fn transmit_inline_image(image_data: &[u8], image_id: u32) -> Option<String> {
    let caps = graphics_capabilities();
    let protocol = if caps.scrollback_inline {
        GraphicsProtocol::Kitty
    } else {
        caps.static_overlay_protocol()
    };
    match protocol {
        GraphicsProtocol::Kitty => {
            let format = kitty_format_from_bytes(image_data)?;
            Some(transmit_kitty_image(image_data, format, image_id))
        }
        GraphicsProtocol::ITerm2 => Some(String::new()),
        GraphicsProtocol::None => None,
    }
}

/// Compute vertical source crop `(src_y, src_h)` in pixels using `floor(start)` and `ceil(end)`
/// so bottom edges never clip by 1–2 px when `img_h` is not divisible by `fit_rows`.
pub fn crop_source_y_range(
    img_h: u32,
    fit_rows: u16,
    top_crop_rows: u16,
    visible_rows: u16,
) -> (u32, u32) {
    if img_h == 0 || fit_rows == 0 || visible_rows == 0 {
        return (0, img_h.max(1));
    }
    let h = u64::from(img_h);
    let rows = u64::from(fit_rows);
    let start_row = u64::from(top_crop_rows).min(rows.saturating_sub(1));
    let end_row = start_row.saturating_add(u64::from(visible_rows)).min(rows);
    let src_y = ((h * start_row) / rows).min(h.saturating_sub(1)) as u32;
    let src_end = ((h * end_row).div_ceil(rows)).min(h) as u32;
    let src_h = src_end.saturating_sub(src_y).max(1);
    (src_y, src_h)
}

/// For Kitty: ~60 bytes (no image data, just placement with optional crop).
/// Left-aligned with `area.x` so diagrams sit cleanly beneath left-aligned Markdown content.
/// For iTerm2: sends full image data only when `emit_iterm_data` is true (no crop support).
#[allow(clippy::too_many_arguments)]
pub fn place_inline_image(
    image_data: &[u8],
    img_w: u32,
    img_h: u32,
    area: ratatui::layout::Rect,
    full_rows: u16,
    top_crop_rows: u16,
    image_id: u32,
    placement_id: u32,
    max_cols: Option<u16>,
    emit_iterm_data: bool,
) -> Option<String> {
    let caps = graphics_capabilities();
    let protocol = if caps.scrollback_inline {
        GraphicsProtocol::Kitty
    } else {
        caps.static_overlay_protocol()
    };
    if protocol == GraphicsProtocol::None {
        return None;
    }

    // Compute fit dimensions as if the full image were visible, respecting natural column cap.
    let col_budget = max_cols.map_or(area.width, |c| c.min(area.width)).max(1);
    let (fit_cols, fit_rows) = fit_image_to_cells(img_w, img_h, col_budget, full_rows);
    let img_x = area.x;
    let img_y = area.y;

    let mut esc = String::new();
    esc.push_str(&format!("\x1b[{};{}H", img_y + 1, img_x + 1));
    match protocol {
        GraphicsProtocol::Kitty => {
            let visible_rows = area.height.min(fit_rows);
            if visible_rows == 0 {
                return None;
            }
            if top_crop_rows > 0 || visible_rows < fit_rows {
                let (src_y, src_h) =
                    crop_source_y_range(img_h, fit_rows, top_crop_rows, visible_rows);
                esc.push_str(&place_kitty_image_cropped_with_placement(
                    image_id,
                    placement_id,
                    fit_cols,
                    visible_rows,
                    -1,
                    0,
                    src_y,
                    img_w,
                    src_h,
                ));
            } else {
                esc.push_str(&place_kitty_image_with_placement(
                    image_id,
                    placement_id,
                    fit_cols,
                    fit_rows,
                    -1,
                ));
            }
        }
        GraphicsProtocol::ITerm2 => {
            if emit_iterm_data {
                esc.push_str(&render_iterm2_image(image_data, fit_cols, area.height));
            }
        }
        GraphicsProtocol::None => unreachable!(),
    }
    Some(esc)
}

/// Measured terminal cell width/height ratio (fallback 0.5 for typical ~8×16 px monospace cells).
pub fn cell_aspect_ratio() -> f64 {
    cell_aspect()
}

/// Fallback cell width/height ratio (typical monospace cell ~8×16 px), used when the terminal does not report its pixel size.
const DEFAULT_CELL_ASPECT: f64 = 0.5;

/// Protocols fill the cell rect, so an assumed 1:2 cell stretches other fonts. Implausible reports (tmux, Windows, non-tty) use the default.
/// Once per process: zoom scales both axes.
fn cell_aspect() -> f64 {
    {
        static CELL_ASPECT: OnceLock<f64> = OnceLock::new();
        *CELL_ASPECT.get_or_init(|| {
            crossterm::terminal::window_size()
                .map(|ws| cell_aspect_from(&ws))
                .unwrap_or(DEFAULT_CELL_ASPECT)
        })
    }
}

/// Pure part of [`cell_aspect`]: the ratio math and the plausibility band.
fn cell_aspect_from(ws: &crossterm::terminal::WindowSize) -> f64 {
    if ws.columns == 0 || ws.rows == 0 || ws.width == 0 || ws.height == 0 {
        return DEFAULT_CELL_ASPECT;
    }
    let aspect =
        (f64::from(ws.width) / f64::from(ws.columns)) / (f64::from(ws.height) / f64::from(ws.rows));
    // Real monospace cells live in this band; anything outside means the report is bogus (e.g. display size instead of window size).
    if (0.3..=0.8).contains(&aspect) {
        aspect
    } else {
        DEFAULT_CELL_ASPECT
    }
}

/// Choose between `upper` (`ceil`) and `upper - 1` (`floor`) by minimizing multiplicative
/// aspect-ratio distortion `max(count / ideal, ideal / count)`.
fn choose_less_distorted_cell_count(upper: u16, ideal: f64) -> u16 {
    if upper <= 1 || !ideal.is_finite() || ideal <= 0.0 {
        return upper.max(1);
    }
    let lower = upper - 1;
    let upper_f = f64::from(upper);
    let lower_f = f64::from(lower);
    let upper_distortion = (upper_f / ideal).max(ideal / upper_f);
    let lower_distortion = (lower_f / ideal).max(ideal / lower_f);
    if lower_distortion < upper_distortion {
        lower
    } else {
        upper
    }
}

/// Pure helper backing [`fit_image_to_cells`] with an explicit `cell_aspect` (`cell_width_px / cell_height_px`).
///
/// Kitty stretches images to fill the full `cols × rows` cell rectangle, so picking between `floor`
/// and `ceil` by minimal aspect distortion avoids subtle squishing on small diagrams.
pub fn fit_image_to_cells_with_aspect(
    img_w: u32,
    img_h: u32,
    max_cols: u16,
    max_rows: u16,
    cell_aspect: f64,
) -> (u16, u16) {
    if img_w == 0 || img_h == 0 || max_cols == 0 || max_rows == 0 {
        return (max_cols.max(1), max_rows.max(1));
    }

    let cell_aspect = if cell_aspect.is_finite() && cell_aspect > 0.0 {
        cell_aspect
    } else {
        DEFAULT_CELL_ASPECT
    };

    let image_w = f64::from(img_w);
    let image_h = f64::from(img_h);
    let width_scale = (f64::from(max_cols) * cell_aspect) / image_w;
    let height_scale = f64::from(max_rows) / image_h;
    let scale = width_scale.min(height_scale);

    let scaled_cols = (image_w * scale) / cell_aspect;
    let scaled_rows = image_h * scale;
    let mut cols = (scaled_cols.ceil() as u16).clamp(1, max_cols);
    let mut rows = (scaled_rows.ceil() as u16).clamp(1, max_rows);

    if width_scale <= height_scale {
        let ideal_rows = (f64::from(cols) * cell_aspect * image_h) / image_w;
        rows = choose_less_distorted_cell_count(rows, ideal_rows).min(max_rows);
    } else {
        let ideal_cols = (f64::from(rows) * image_w) / (image_h * cell_aspect);
        cols = choose_less_distorted_cell_count(cols, ideal_cols).min(max_cols);
    }

    (cols.max(1), rows.max(1))
}

/// Uses measured [`cell_aspect`] so a 1:1 image stays visually square; cells are not square.
pub fn fit_image_to_cells(img_w: u32, img_h: u32, max_cols: u16, max_rows: u16) -> (u16, u16) {
    fit_image_to_cells_with_aspect(img_w, img_h, max_cols, max_rows, cell_aspect())
}
