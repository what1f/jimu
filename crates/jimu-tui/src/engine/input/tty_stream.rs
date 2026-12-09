//! Native terminal input stream backed by [`super::tty_parser::TerminalInputParser`].
//!
//! On Unix, reads raw bytes directly from the controlling TTY on a dedicated background thread
//! using `poll(2)` without mutating `O_NONBLOCK` on shared `stdin`, handles `SIGWINCH` via a
//! self-pipe, and tears down cleanly via a wake pipe on drop (essential when suspending the TUI
//! for an external editor).
//!
//! On non-Unix platforms (Windows), falls back to `crossterm::event::EventStream`.

use super::tty_parser::TerminalInput;
use futures_core::Stream;
use std::io;
use std::pin::Pin;
use std::task::{Context, Poll};

#[cfg(unix)]
mod imp {
    use super::*;
    use crate::engine::input::tty_parser::TerminalInputParser;
    use crossterm::event::Event;
    use futures_channel::mpsc::{self, UnboundedReceiver};
    use std::os::unix::io::RawFd;
    use std::sync::atomic::{AtomicI32, Ordering};
    use std::thread::{self, JoinHandle};
    use std::time::Instant;

    const READ_BUF_SIZE: usize = 1024;
    static WINCH_WRITE_FD: AtomicI32 = AtomicI32::new(-1);

    extern "C" fn handle_sigwinch(_sig: libc::c_int) {
        let fd = WINCH_WRITE_FD.load(Ordering::Acquire);
        if fd >= 0 {
            let byte: u8 = 1;
            // SAFETY: `write(2)` on a non-blocking pipe fd is async-signal-safe.
            let _ = unsafe { libc::write(fd, (&byte as *const u8).cast(), 1) };
        }
    }

    fn make_nonblocking_pipe() -> io::Result<(RawFd, RawFd)> {
        let mut fds = [0 as libc::c_int; 2];
        // SAFETY: `fds` is a valid 2-element array.
        if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        for fd in fds {
            let set_flags = (|| -> io::Result<()> {
                // SAFETY: `fd` is a valid pipe descriptor just created above.
                let fd_flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
                if fd_flags < 0
                    || unsafe { libc::fcntl(fd, libc::F_SETFD, fd_flags | libc::FD_CLOEXEC) } < 0
                {
                    return Err(io::Error::last_os_error());
                }
                let fl = unsafe { libc::fcntl(fd, libc::F_GETFL) };
                if fl < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, fl | libc::O_NONBLOCK) } < 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            })();
            if let Err(err) = set_flags {
                unsafe {
                    libc::close(fds[0]);
                    libc::close(fds[1]);
                }
                return Err(err);
            }
        }
        Ok((fds[0], fds[1]))
    }

    fn open_tty_fd() -> io::Result<(RawFd, bool)> {
        // SAFETY: `isatty` is safe on standard file descriptors.
        if unsafe { libc::isatty(libc::STDIN_FILENO) } == 1 {
            return Ok((libc::STDIN_FILENO, false));
        }
        let path = c"/dev/tty";
        // SAFETY: `path` is a valid NUL-terminated C string literal.
        let fd = unsafe { libc::open(path.as_ptr(), libc::O_RDONLY | libc::O_CLOEXEC) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok((fd, true))
    }

    fn install_sigwinch(write_fd: RawFd) -> Option<libc::sigaction> {
        WINCH_WRITE_FD.store(write_fd, Ordering::Release);
        unsafe {
            let mut act: libc::sigaction = std::mem::zeroed();
            libc::sigemptyset(&mut act.sa_mask);
            act.sa_flags = libc::SA_RESTART;
            act.sa_sigaction = handle_sigwinch as *const () as usize;
            let mut prev: libc::sigaction = std::mem::zeroed();
            if libc::sigaction(libc::SIGWINCH, &act, &mut prev) == 0 {
                Some(prev)
            } else {
                WINCH_WRITE_FD.store(-1, Ordering::Release);
                None
            }
        }
    }

    fn drain_pipe(fd: RawFd) {
        let mut scratch = [0u8; 64];
        loop {
            // SAFETY: `fd` is a valid non-blocking pipe read end.
            let n = unsafe { libc::read(fd, scratch.as_mut_ptr().cast(), scratch.len()) };
            if n <= 0 {
                break;
            }
        }
    }

    fn read_once(fd: RawFd, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            // SAFETY: `fd` is a valid readable descriptor and `buf` is valid writable memory.
            let n = unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) };
            if n >= 0 {
                return Ok(n as usize);
            }
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
    }

    fn has_immediate_input(fd: RawFd) -> bool {
        let mut pfd = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: `pfd` is a valid 1-element pollfd array.
        let ret = unsafe { libc::poll(&mut pfd, 1, 0) };
        ret > 0 && (pfd.revents & libc::POLLIN) != 0
    }

    pub struct TerminalInputStream {
        rx: UnboundedReceiver<io::Result<TerminalInput>>,
        wake_tx: RawFd,
        winch_tx: RawFd,
        prev_sigwinch: Option<libc::sigaction>,
        thread: Option<JoinHandle<()>>,
    }

    impl TerminalInputStream {
        pub fn new() -> io::Result<Self> {
            let (tty_fd, owns_tty) = open_tty_fd()?;
            let (wake_rx, wake_tx) = match make_nonblocking_pipe() {
                Ok(p) => p,
                Err(e) => {
                    if owns_tty {
                        unsafe { libc::close(tty_fd) };
                    }
                    return Err(e);
                }
            };
            let (winch_rx, winch_tx) = match make_nonblocking_pipe() {
                Ok(p) => p,
                Err(e) => {
                    unsafe {
                        libc::close(wake_rx);
                        libc::close(wake_tx);
                        if owns_tty {
                            libc::close(tty_fd);
                        }
                    }
                    return Err(e);
                }
            };
            let prev_sigwinch = install_sigwinch(winch_tx);
            let (tx, rx) = mpsc::unbounded();

            let spawn = thread::Builder::new()
                .name("tui-tty-input".into())
                .spawn(move || {
                    reader_loop(tty_fd, owns_tty, wake_rx, winch_rx, tx);
                });

            match spawn {
                Ok(handle) => Ok(Self {
                    rx,
                    wake_tx,
                    winch_tx,
                    prev_sigwinch,
                    thread: Some(handle),
                }),
                Err(e) => {
                    WINCH_WRITE_FD.store(-1, Ordering::Release);
                    if let Some(prev) = prev_sigwinch {
                        unsafe { libc::sigaction(libc::SIGWINCH, &prev, std::ptr::null_mut()) };
                    }
                    unsafe {
                        libc::close(wake_rx);
                        libc::close(wake_tx);
                        libc::close(winch_rx);
                        libc::close(winch_tx);
                        if owns_tty {
                            libc::close(tty_fd);
                        }
                    }
                    Err(e)
                }
            }
        }
    }

    fn reader_loop(
        tty_fd: RawFd,
        owns_tty: bool,
        wake_rx: RawFd,
        winch_rx: RawFd,
        tx: mpsc::UnboundedSender<io::Result<TerminalInput>>,
    ) {
        let mut parser = TerminalInputParser::new();
        let mut buf = [0u8; READ_BUF_SIZE];

        let mut fds = [
            libc::pollfd {
                fd: tty_fd,
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: wake_rx,
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: winch_rx,
                events: libc::POLLIN,
                revents: 0,
            },
        ];

        'outer: loop {
            // Compute timeout from the parser's next pending escape/sequence deadline.
            let timeout_ms = loop {
                match parser.next_deadline() {
                    Some(deadline) => {
                        let now = Instant::now();
                        if now >= deadline {
                            parser.flush_expired(now);
                            while let Some(item) = parser.pop() {
                                if tx.unbounded_send(Ok(item)).is_err() {
                                    break 'outer;
                                }
                            }
                            continue;
                        }
                        let ms = deadline
                            .saturating_duration_since(now)
                            .as_millis()
                            .clamp(1, i32::MAX as u128) as i32;
                        break ms;
                    }
                    None => break -1,
                }
            };

            for pfd in &mut fds {
                pfd.revents = 0;
            }
            // SAFETY: `fds` is a valid 3-element pollfd array.
            let ret =
                unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout_ms) };
            if ret < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                let _ = tx.unbounded_send(Err(err));
                break;
            }

            if (fds[1].revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR)) != 0 {
                drain_pipe(wake_rx);
                break;
            }

            if (fds[2].revents & libc::POLLIN) != 0 {
                drain_pipe(winch_rx);
                if let Ok((cols, rows)) = crossterm::terminal::size()
                    && tx
                        .unbounded_send(Ok(TerminalInput::Event(Event::Resize(cols, rows))))
                        .is_err()
                {
                    break;
                }
            }

            if ret == 0 {
                parser.flush_expired(Instant::now());
                while let Some(item) = parser.pop() {
                    if tx.unbounded_send(Ok(item)).is_err() {
                        break 'outer;
                    }
                }
                continue;
            }

            if (fds[0].revents & libc::POLLIN) != 0 {
                loop {
                    match read_once(tty_fd, &mut buf) {
                        Ok(0) => break 'outer,
                        Ok(n) => {
                            parser.push(&buf[..n], Instant::now());
                            while let Some(item) = parser.pop() {
                                if tx.unbounded_send(Ok(item)).is_err() {
                                    break 'outer;
                                }
                            }
                            if n < buf.len() || !has_immediate_input(tty_fd) {
                                break;
                            }
                        }
                        Err(err) => {
                            let _ = tx.unbounded_send(Err(err));
                            break 'outer;
                        }
                    }
                }
            } else if (fds[0].revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL)) != 0 {
                break;
            }
        }

        unsafe {
            libc::close(wake_rx);
            libc::close(winch_rx);
            if owns_tty {
                libc::close(tty_fd);
            }
        }
    }

    impl Stream for TerminalInputStream {
        type Item = io::Result<TerminalInput>;

        fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
            Pin::new(&mut self.rx).poll_next(cx)
        }
    }

    impl Drop for TerminalInputStream {
        fn drop(&mut self) {
            WINCH_WRITE_FD.store(-1, Ordering::Release);
            if let Some(prev) = self.prev_sigwinch.take() {
                unsafe { libc::sigaction(libc::SIGWINCH, &prev, std::ptr::null_mut()) };
            }
            let byte: u8 = 1;
            // SAFETY: `wake_tx` is open until after the reader thread exits.
            let _ = unsafe { libc::write(self.wake_tx, (&byte as *const u8).cast(), 1) };
            if let Some(handle) = self.thread.take() {
                let _ = handle.join();
            }
            unsafe {
                libc::close(self.wake_tx);
                libc::close(self.winch_tx);
            }
        }
    }
}

#[cfg(not(unix))]
mod imp {
    use super::*;
    use crossterm::event::EventStream;

    pub struct TerminalInputStream {
        inner: EventStream,
    }

    impl TerminalInputStream {
        pub fn new() -> io::Result<Self> {
            Ok(Self {
                inner: EventStream::new(),
            })
        }
    }

    impl Stream for TerminalInputStream {
        type Item = io::Result<TerminalInput>;

        fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
            match Pin::new(&mut self.inner).poll_next(cx) {
                Poll::Ready(Some(Ok(ev))) => Poll::Ready(Some(Ok(TerminalInput::Event(ev)))),
                Poll::Ready(Some(Err(err))) => Poll::Ready(Some(Err(err))),
                Poll::Ready(None) => Poll::Ready(None),
                Poll::Pending => Poll::Pending,
            }
        }
    }
}

pub use imp::TerminalInputStream;
