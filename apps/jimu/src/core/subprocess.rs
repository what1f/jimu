//! Shared one-shot shell subprocess runner used by `status_line`, `command_tools`, and `hooks`.
//!
//! Enforces Unix session/process-group isolation (`setsid` with `setpgid` fallback) so child
//! commands never steal the TUI controlling terminal, strips `OSC7577_TOKEN`, bounds captured
//! stdout/stderr bytes, and kills the entire process group on timeout, cancellation, or drop.

use crate::core::env::ResolvedEnv;
use jimu_ai::CancelToken;
use std::{path::Path, process::Stdio, time::Duration};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWriteExt},
    process::{Child, Command},
    time,
};

/// Options controlling one-shot shell command execution.
pub struct ShellRunOptions<'a> {
    pub command: &'a str,
    pub cwd: &'a Path,
    pub env: &'a ResolvedEnv,
    pub extra_env: &'a [(&'a str, &'a str)],
    pub stdin: &'a [u8],
    pub timeout_ms: u64,
    pub max_stdout_bytes: usize,
    pub max_stderr_bytes: usize,
    pub capture_stderr: bool,
}

/// Captured output and exit code from a completed shell command.
#[derive(Debug, Clone)]
pub struct ShellRunOutput {
    pub exit_code: i32,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub stdout_truncated: bool,
    pub stderr_truncated: bool,
}

/// Failure modes for one-shot shell command execution.
#[derive(Debug, Clone)]
pub enum ShellRunError {
    Spawn(String),
    Timeout { timeout_ms: u64 },
    Cancelled,
    Wait(String),
}

impl std::fmt::Display for ShellRunError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Spawn(err) => write!(f, "failed to spawn command: {err}"),
            Self::Timeout { timeout_ms } => write!(f, "command timed out after {timeout_ms}ms"),
            Self::Cancelled => f.write_str("command cancelled"),
            Self::Wait(err) => write!(f, "failed waiting for command: {err}"),
        }
    }
}

impl std::error::Error for ShellRunError {}

#[cfg(unix)]
fn kill_process_group(pid: u32) {
    if let Ok(pgid) = i32::try_from(pid)
        && pgid > 0
    {
        // SAFETY: `pgid > 0` targets only the child process group created in `pre_exec`.
        unsafe {
            libc::kill(-pgid, libc::SIGKILL);
        }
    }
}

#[cfg(not(unix))]
fn kill_process_group(_pid: u32) {}

struct ProcessGroupGuard {
    pid: Option<u32>,
}

impl ProcessGroupGuard {
    fn new(child: &Child) -> Self {
        Self { pid: child.id() }
    }

    fn kill_now(&mut self) {
        if let Some(pid) = self.pid.take() {
            kill_process_group(pid);
        }
    }
}

impl Drop for ProcessGroupGuard {
    fn drop(&mut self) {
        self.kill_now();
    }
}

async fn read_bounded<R: AsyncRead + Unpin>(
    mut reader: Option<R>,
    max_bytes: usize,
) -> (Vec<u8>, bool) {
    let Some(handle) = reader.take() else {
        return (Vec::new(), false);
    };
    let mut buf = Vec::new();
    // Read up to `max_bytes + 1` to detect truncation without unbounded memory growth,
    // then drain any remaining bytes so the child never stalls on a full pipe buffer.
    let limit = (max_bytes as u64).saturating_add(1);
    let mut limited = handle.take(limit);
    let _ = limited.read_to_end(&mut buf).await;
    let truncated = buf.len() > max_bytes;
    if truncated {
        buf.truncate(max_bytes);
        let mut inner = limited.into_inner();
        let mut sink = [0u8; 4096];
        while let Ok(n) = inner.read(&mut sink).await {
            if n == 0 {
                break;
            }
        }
    }
    (buf, truncated)
}

/// Execute a one-shot shell command with isolated process group, bounded I/O, timeout, and cancel.
pub async fn run_shell_command(
    opts: ShellRunOptions<'_>,
    cancel: CancelToken,
) -> Result<ShellRunOutput, ShellRunError> {
    if cancel.is_cancelled() {
        return Err(ShellRunError::Cancelled);
    }

    let mut cmd = {
        #[cfg(unix)]
        {
            let mut c = Command::new("sh");
            c.arg("-c").arg(opts.command);
            // SAFETY: `setsid` and `setpgid` are async-signal-safe POSIX calls. Detaching from
            // the controlling terminal prevents non-interactive commands from triggering SIGTTIN.
            unsafe {
                c.pre_exec(|| {
                    if libc::setsid() != -1 {
                        return Ok(());
                    }
                    let err = std::io::Error::last_os_error();
                    if err.raw_os_error() != Some(libc::EPERM) {
                        return Err(err);
                    }
                    if libc::setpgid(0, 0) == -1 {
                        return Err(std::io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
            c
        }
        #[cfg(not(unix))]
        {
            let mut c = Command::new("cmd");
            c.arg("/C").arg(opts.command);
            c
        }
    };

    cmd.envs(opts.env.values());
    for key in opts.env.removed() {
        cmd.env_remove(key);
    }
    for &(key, val) in opts.extra_env {
        cmd.env(key, val);
    }
    cmd.env_remove("OSC7577_TOKEN")
        .current_dir(opts.cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(if opts.capture_stderr {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .kill_on_drop(true);

    let mut child = cmd
        .spawn()
        .map_err(|err| ShellRunError::Spawn(err.to_string()))?;
    let mut pg_guard = ProcessGroupGuard::new(&child);

    let mut stdin = child.stdin.take();
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let stdin_bytes = opts.stdin;
    let max_stdout = opts.max_stdout_bytes;
    let max_stderr = opts.max_stderr_bytes;

    let timeout_ms = opts.timeout_ms.max(1);
    let result = {
        let io_future = async {
            let write_fut = async {
                if let Some(mut handle) = stdin.take() {
                    if !stdin_bytes.is_empty() {
                        let _ = handle.write_all(stdin_bytes).await;
                    }
                    let _ = handle.shutdown().await;
                }
            };
            let stdout_fut = read_bounded(stdout, max_stdout);
            let stderr_fut = read_bounded(stderr, max_stderr);
            let (_, (stdout_buf, stdout_truncated), (stderr_buf, stderr_truncated)) =
                tokio::join!(write_fut, stdout_fut, stderr_fut);
            let status = child.wait().await;
            (
                stdout_buf,
                stdout_truncated,
                stderr_buf,
                stderr_truncated,
                status,
            )
        };
        let timeout_sleep = time::sleep(Duration::from_millis(timeout_ms));
        tokio::pin!(io_future);
        tokio::pin!(timeout_sleep);

        tokio::select! {
            biased;
            () = cancel.cancelled() => Err(ShellRunError::Cancelled),
            () = &mut timeout_sleep => Err(ShellRunError::Timeout { timeout_ms }),
            out = &mut io_future => Ok(out),
        }
    };

    match result {
        Ok((stdout, stdout_truncated, stderr, stderr_truncated, status_res)) => {
            // Reap any lingering descendant processes in the isolated process group.
            pg_guard.kill_now();
            let status = status_res.map_err(|err| ShellRunError::Wait(err.to_string()))?;
            let exit_code = status.code().unwrap_or(1);
            Ok(ShellRunOutput {
                exit_code,
                stdout,
                stderr,
                stdout_truncated,
                stderr_truncated,
            })
        }
        Err(err) => {
            pg_guard.kill_now();
            let _ = time::timeout(Duration::from_millis(250), child.wait()).await;
            Err(err)
        }
    }
}
