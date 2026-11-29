//! OSC 7577 — Program Resume Protocol (rev 0.5, Nov 2026).
//!
//! Wire format:
//! `ESC ] 7577 ; key=value:key=value...:mac=<64-hex> ESC \`
//!
//! Supported keys:
//! - `pid=` (required): owning process ID (`[1-9][0-9]*`)
//! - `time=` (required): report timestamp in Unix epoch seconds (`[1-9][0-9]*`)
//! - `argv=` (required unless `clear=1`): comma-separated standard base64 UTF-8 arguments
//!   (no control characters; `argv[0]` must be a bare command name not starting with `-`
//!   or an absolute path)
//! - `cwd=` (optional): standard base64 absolute UTF-8 working directory (no control chars)
//! - `clear=1` (required unless `argv=`): removes the terminal's resume record for `pid`
//! - `mac=` (required, MUST be last): lowercase hex SHA-256 of `<body_before_mac>:<token>`
//!
//! Security & transport notes:
//! - Feature detection is solely the presence of a non-empty `OSC7577_TOKEN` environment variable.
//! - The token belongs to the immediate PTY terminal/multiplexer; sequences are emitted raw
//!   (never wrapped in tmux DCS passthrough) and the token MUST NEVER be logged or forwarded
//!   to child processes.
//! - Programs MUST NOT send `clear=1` when exiting due to `SIGHUP`, `SIGTERM`, or terminal loss;
//!   `clear=1` is only sent when the user explicitly ends the program or when the resume command
//!   becomes unreportable.

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use sha2::{Digest, Sha256};
use std::ffi::OsStr;
use std::fmt;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// Environment variable set by OSC 7577-capable terminals for the initial PTY process.
pub const OSC7577_TOKEN_ENV: &str = "OSC7577_TOKEN";

/// Minimum total escape sequence byte length guaranteed to be accepted by compliant terminals
/// (includes `\x1b]7577;` prefix and `\x1b\\` terminator).
pub const MIN_MAX_SEQUENCE_BYTES: usize = 2048;

/// Minimum `argv` element count guaranteed to be accepted by compliant terminals.
pub const MIN_MAX_ARGV_ELEMENTS: usize = 64;

/// Validation error while encoding an OSC 7577 report.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ProgramResumeError {
    #[error("OSC 7577 pid must be non-zero")]
    InvalidPid,
    #[error("OSC 7577 timestamp must be positive Unix epoch seconds")]
    InvalidTime,
    #[error("OSC 7577 token must not be empty")]
    EmptyToken,
    #[error("OSC 7577 argv must contain at least one element")]
    EmptyArgv,
    #[error(
        "OSC 7577 argv[0] must be a bare command name (not starting with '-') or an absolute path"
    )]
    InvalidExecutable,
    #[error("OSC 7577 argument contains disallowed control characters")]
    ControlCharacterInArgv,
    #[error("OSC 7577 cwd must be valid UTF-8, an absolute path, and free of control characters")]
    InvalidCwd,
}

/// Command and optional working directory to report via OSC 7577.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProgramResumeCommand {
    pub argv: Vec<String>,
    pub cwd: Option<PathBuf>,
}

impl ProgramResumeCommand {
    pub fn new(argv: Vec<String>) -> Self {
        Self { argv, cwd: None }
    }

    pub fn with_cwd(mut self, cwd: impl Into<PathBuf>) -> Self {
        self.cwd = Some(cwd.into());
        self
    }

    /// Validate `argv` and `cwd` against the OSC 7577 syntax and safety constraints.
    pub fn validate(&self) -> Result<(), ProgramResumeError> {
        let Some(program) = self.argv.first() else {
            return Err(ProgramResumeError::EmptyArgv);
        };
        if !is_valid_executable_arg0(program) {
            return Err(ProgramResumeError::InvalidExecutable);
        }
        for arg in &self.argv {
            if has_control_chars(arg) {
                return Err(ProgramResumeError::ControlCharacterInArgv);
            }
        }
        if let Some(cwd) = &self.cwd {
            let Some(cwd_str) = cwd.to_str() else {
                return Err(ProgramResumeError::InvalidCwd);
            };
            if cwd_str.is_empty() || !cwd.is_absolute() || has_control_chars(cwd_str) {
                return Err(ProgramResumeError::InvalidCwd);
            }
        }
        Ok(())
    }
}

/// Resolve an OSC 7577-compliant `argv[0]` from the process's raw `argv[0]` and `current_exe()`.
///
/// Prefers a bare command name (e.g. `"jimu"`) or an already-absolute path so upgrades keep
/// resolving on `PATH`. Relative invocations (e.g. `./target/debug/jimu`) fall back to the
/// absolute `current_exe` path.
pub fn resolve_executable_arg0(arg0: Option<&OsStr>, current_exe: Option<&Path>) -> Option<String> {
    if let Some(raw) = arg0.and_then(OsStr::to_str)
        && is_valid_executable_arg0(raw)
    {
        return Some(raw.to_owned());
    }
    let exe = current_exe?;
    let exe_str = exe.to_str()?;
    if exe.is_absolute() && !exe_str.is_empty() && !has_control_chars(exe_str) {
        return Some(exe_str.to_owned());
    }
    None
}

/// Encode a validated OSC 7577 resume report (`\x1b]7577;...;mac=...\x1b\\`).
pub fn encode_report(
    pid: u32,
    time_secs: u64,
    command: &ProgramResumeCommand,
    token: &str,
) -> Result<String, ProgramResumeError> {
    if pid == 0 {
        return Err(ProgramResumeError::InvalidPid);
    }
    if time_secs == 0 {
        return Err(ProgramResumeError::InvalidTime);
    }
    if token.is_empty() {
        return Err(ProgramResumeError::EmptyToken);
    }
    command.validate()?;

    let encoded_argv = command
        .argv
        .iter()
        .map(|arg| STANDARD.encode(arg.as_bytes()))
        .collect::<Vec<_>>()
        .join(",");

    let mut body = format!("pid={pid}:time={time_secs}:argv={encoded_argv}");
    if let Some(cwd) = &command.cwd
        && let Some(cwd_str) = cwd.to_str()
    {
        body.push_str(":cwd=");
        body.push_str(&STANDARD.encode(cwd_str.as_bytes()));
    }
    Ok(finalize_sequence(&body, token))
}

/// Encode an OSC 7577 `clear=1` report (`\x1b]7577;pid=...:time=...:clear=1:mac=...\x1b\\`).
pub fn encode_clear(pid: u32, time_secs: u64, token: &str) -> Result<String, ProgramResumeError> {
    if pid == 0 {
        return Err(ProgramResumeError::InvalidPid);
    }
    if time_secs == 0 {
        return Err(ProgramResumeError::InvalidTime);
    }
    if token.is_empty() {
        return Err(ProgramResumeError::EmptyToken);
    }
    let body = format!("pid={pid}:time={time_secs}:clear=1");
    Ok(finalize_sequence(&body, token))
}

/// Stateful, deduplicating OSC 7577 reporter owned by the TUI host.
///
/// The secret token is never formatted in `Debug` output.
#[derive(Clone)]
pub struct ProgramResumeReporter {
    enabled: bool,
    token: Option<String>,
    pid: u32,
    last_command: Option<ProgramResumeCommand>,
    last_time_secs: u64,
    reported: bool,
}

impl fmt::Debug for ProgramResumeReporter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProgramResumeReporter")
            .field("enabled", &self.enabled)
            .field("has_token", &self.token.is_some())
            .field("pid", &self.pid)
            .field("reported", &self.reported)
            .field("last_time_secs", &self.last_time_secs)
            .finish()
    }
}

impl ProgramResumeReporter {
    /// Create a reporter using an explicit token if supplied, or reading `OSC7577_TOKEN` from the
    /// current process environment otherwise.
    pub fn new(enabled: bool, token: Option<String>) -> Self {
        let resolved = token.filter(|t| !t.is_empty()).or_else(|| {
            std::env::var(OSC7577_TOKEN_ENV)
                .ok()
                .filter(|t| !t.is_empty())
        });
        Self::from_token(enabled, resolved)
    }

    /// Create a reporter strictly from `token` without reading process environment variables.
    pub fn from_token(enabled: bool, token: Option<String>) -> Self {
        Self {
            enabled,
            token: token.filter(|t| !t.is_empty()),
            pid: std::process::id(),
            last_command: None,
            last_time_secs: 0,
            reported: false,
        }
    }

    /// Override the reported owning PID (useful for wrappers or deterministic tests).
    pub fn with_pid(mut self, pid: u32) -> Self {
        self.pid = pid;
        self
    }

    /// Whether this reporter is enabled and possesses a non-empty terminal token.
    pub fn is_active(&self) -> bool {
        self.enabled && self.token.is_some()
    }

    /// Whether an active record has been sent and not yet cleared.
    pub fn has_active_record(&self) -> bool {
        self.reported
    }

    /// Report `command` if it changed since the last report, or send `clear=1` when `command` is
    /// `None` or cannot be encoded under OSC 7577 rules.
    pub fn report<W: Write>(
        &mut self,
        writer: &mut W,
        command: Option<&ProgramResumeCommand>,
    ) -> io::Result<()> {
        self.report_at(writer, command, current_unix_secs(), false)
    }

    /// Re-emit the active resume command with a fresh timestamp (e.g. after returning from an
    /// external editor or `SIGCONT`), even if the command itself did not change.
    pub fn rereport<W: Write>(
        &mut self,
        writer: &mut W,
        command: Option<&ProgramResumeCommand>,
    ) -> io::Result<()> {
        self.report_at(writer, command, current_unix_secs(), true)
    }

    /// Emit `clear=1` if a resume record is currently active.
    ///
    /// Callers MUST ONLY invoke this when the user explicitly exits the program — NEVER on
    /// `SIGHUP`, `SIGTERM`, panic, or terminal loss.
    pub fn clear<W: Write>(&mut self, writer: &mut W) -> io::Result<()> {
        self.clear_at(writer, current_unix_secs())
    }

    /// Deterministic timestamp variant of [`Self::report`] / [`Self::rereport`].
    pub fn report_at<W: Write>(
        &mut self,
        writer: &mut W,
        command: Option<&ProgramResumeCommand>,
        now_secs: u64,
        force: bool,
    ) -> io::Result<()> {
        if !self.is_active() {
            return Ok(());
        }
        let Some(cmd) = command else {
            return self.clear_at(writer, now_secs);
        };
        if !force && self.reported && self.last_command.as_ref() == Some(cmd) {
            return Ok(());
        }
        let Some(token) = self.token.clone() else {
            return Ok(());
        };
        let ts = self.next_timestamp(now_secs);
        let Ok(seq) = encode_report(self.pid, ts, cmd, &token) else {
            // Spec: if a program's command changes to one that cannot be reported, send clear so
            // the stale earlier command is not resumed in its place.
            return self.clear_at(writer, ts);
        };
        // Spec: if the new command exceeds minimum guaranteed terminal limits, send clear first so
        // terminals with smaller parsers do not keep an outdated record, then emit the larger
        // report for terminals that accept it.
        if (seq.len() > MIN_MAX_SEQUENCE_BYTES || cmd.argv.len() > MIN_MAX_ARGV_ELEMENTS)
            && self.reported
            && let Ok(clear_seq) = encode_clear(self.pid, ts, &token)
        {
            writer.write_all(clear_seq.as_bytes())?;
        }
        writer.write_all(seq.as_bytes())?;
        writer.flush()?;
        self.last_time_secs = ts;
        self.last_command = Some(cmd.clone());
        self.reported = true;
        Ok(())
    }

    /// Deterministic timestamp variant of [`Self::clear`].
    pub fn clear_at<W: Write>(&mut self, writer: &mut W, now_secs: u64) -> io::Result<()> {
        if !self.is_active() || !self.reported {
            return Ok(());
        }
        let Some(token) = self.token.clone() else {
            return Ok(());
        };
        let ts = self.next_timestamp(now_secs);
        if let Ok(seq) = encode_clear(self.pid, ts, &token) {
            writer.write_all(seq.as_bytes())?;
            writer.flush()?;
            self.last_time_secs = ts;
        }
        self.last_command = None;
        self.reported = false;
        Ok(())
    }

    fn next_timestamp(&self, now_secs: u64) -> u64 {
        now_secs.max(self.last_time_secs).max(1)
    }
}

fn finalize_sequence(body: &str, token: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(body.as_bytes());
    hasher.update(b":");
    hasher.update(token.as_bytes());
    let digest = hasher.finalize();

    let mut mac = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut mac, "{byte:02x}");
    }
    format!("\x1b]7577;{body}:mac={mac}\x1b\\")
}

fn is_valid_executable_arg0(program: &str) -> bool {
    if program.is_empty() || has_control_chars(program) {
        return false;
    }
    if Path::new(program).is_absolute() {
        return true;
    }
    // Bare command name: no path separators and cannot start with '-'.
    !program.starts_with('-') && !program.contains('/') && !program.contains('\\')
}

fn has_control_chars(s: &str) -> bool {
    s.chars().any(char::is_control)
}

fn current_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(1)
        .max(1)
}
