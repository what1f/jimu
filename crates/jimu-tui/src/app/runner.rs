use super::{Outcome, TuiApp, TuiInput, screen::Screen};
use crate::{
    engine::{
        inline::Terminal,
        input::{TerminalInput, TerminalInputStream},
        terminal::{
            SetDefaultCursor,
            image::{probe_unknown_capabilities, set_probed_kitty_graphics},
            negotiated_kitty_flags,
            osc7501::{ProgramStatus, ProgramStatusReporter},
            osc7577::ProgramResumeReporter,
            set_pushed_kitty_flags, terminal_context,
        },
        theme::system_appearance::SystemAppearance,
    },
    harness::{NoticeLevel, TuiEvent},
};
use crossterm::{
    cursor::{SetCursorStyle, Show},
    event::{
        DisableBracketedPaste, DisableFocusChange, DisableMouseCapture, EnableBracketedPaste,
        EnableFocusChange, EnableMouseCapture, KeyboardEnhancementFlags,
        PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
    },
    execute,
    terminal::{
        EndSynchronizedUpdate, EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode,
        enable_raw_mode,
    },
};
use futures_channel::mpsc;
use futures_core::Stream;
use futures_util::{FutureExt, StreamExt, select_biased};
use ratatui::backend::{Backend, CrosstermBackend};
use std::{
    io::{self, Write},
    sync::{
        Once,
        atomic::{AtomicBool, AtomicU8, Ordering},
    },
    thread,
    time::Duration,
};

const ACTIVE: u8 = 1;
const RAW: u8 = 2;
const PASTE: u8 = 4;
const ALT: u8 = 8;
const KEYS: u8 = 16;
const REPORTED: u8 = 32;
static TERMINAL: AtomicU8 = AtomicU8::new(0);
static PANIC_HOOK: Once = Once::new();
static SIGCONT_PENDING: AtomicBool = AtomicBool::new(false);

#[cfg(all(unix, not(target_os = "ios")))]
extern "C" fn handle_sigcont(_sig: libc::c_int) {
    SIGCONT_PENDING.store(true, Ordering::Release);
}

fn take_sigcont_pending() -> bool {
    SIGCONT_PENDING.swap(false, Ordering::AcqRel)
}

/// Restore the terminal on ordinary exit, partial setup, and aborting panics.
pub(super) struct TerminalGuard {
    flags: KeyboardEnhancementFlags,
    #[cfg(all(unix, not(target_os = "ios")))]
    prev_sigcont: Option<libc::sigaction>,
}

impl TerminalGuard {
    fn enter() -> io::Result<Self> {
        PANIC_HOOK.call_once(|| {
            let previous = std::panic::take_hook();
            std::panic::set_hook(Box::new(move |info| {
                if cfg!(panic = "abort") {
                    restore_terminal(TERMINAL.swap(0, Ordering::AcqRel));
                }
                previous(info);
            }));
        });
        TERMINAL
            .compare_exchange(0, ACTIVE, Ordering::AcqRel, Ordering::Acquire)
            .map_err(|_| io::Error::other("A terminal session is already open"))?;
        SIGCONT_PENDING.store(false, Ordering::Release);
        #[cfg(all(unix, not(target_os = "ios")))]
        let prev_sigcont = install_sigcont_handler();
        let mut guard = Self {
            flags: KeyboardEnhancementFlags::empty(),
            #[cfg(all(unix, not(target_os = "ios")))]
            prev_sigcont,
        };
        if !crossterm::terminal::is_raw_mode_enabled()? {
            TERMINAL.fetch_or(RAW, Ordering::Release);
            enable_raw_mode()?;
        }
        TERMINAL.fetch_or(PASTE, Ordering::Release);
        execute!(io::stdout(), EnableBracketedPaste, EnableFocusChange)?;
        let context = terminal_context();
        if context.should_probe_unknown_capabilities() && !cfg!(target_os = "windows") {
            let probed = probe_unknown_capabilities();
            if context.graphics_protocol_skip_reason().is_none() {
                set_probed_kitty_graphics(probed.kitty_graphics);
            }
            if probed.kitty_keyboard {
                guard.flags = negotiated_kitty_flags(None, None);
            }
        } else if context.kitty_skip_reason().is_none()
            && crossterm::terminal::supports_keyboard_enhancement().unwrap_or(false)
        {
            guard.flags = negotiated_kitty_flags(None, None);
        }
        #[cfg(all(feature = "mermaid", feature = "inline-image"))]
        if crate::engine::terminal::image::scrollback_inline_overlay_active() {
            static WARM_FONTS: Once = Once::new();
            WARM_FONTS.call_once(|| {
                let _ = thread::Builder::new()
                    .name("merrow-font-warm".to_string())
                    .spawn(merrow::warm_font_cache);
            });
        }
        Ok(guard)
    }

    pub(super) fn alternate(&self) -> bool {
        TERMINAL.load(Ordering::Acquire) & ALT != 0
    }

    pub(super) fn set_alternate(&mut self, mut out: impl Write, alternate: bool) -> io::Result<()> {
        let old = self.alternate();
        if old != alternate && TERMINAL.load(Ordering::Acquire) & KEYS != 0 {
            execute!(out, PopKeyboardEnhancementFlags)?;
            TERMINAL.fetch_and(!KEYS, Ordering::Release);
            set_pushed_kitty_flags(KeyboardEnhancementFlags::empty());
        }
        if alternate && !old {
            TERMINAL.fetch_or(ALT, Ordering::Release);
            execute!(out, EnterAlternateScreen, EnableMouseCapture)?;
        } else if old && !alternate {
            execute!(
                out,
                SetDefaultCursor,
                DisableMouseCapture,
                LeaveAlternateScreen
            )?;
            TERMINAL.fetch_and(!ALT, Ordering::Release);
        }
        if !self.flags.is_empty() && TERMINAL.load(Ordering::Acquire) & KEYS == 0 {
            TERMINAL.fetch_or(KEYS, Ordering::Release);
            execute!(out, PushKeyboardEnhancementFlags(self.flags))?;
            set_pushed_kitty_flags(self.flags);
        }
        Ok(())
    }

    /// Temporarily yield the terminal to an external fullscreen editor (`$VISUAL`/`$EDITOR`).
    fn suspend(&mut self) -> io::Result<()> {
        let mut out = io::stdout();
        let state = TERMINAL.load(Ordering::Acquire);
        let _ = execute!(out, EndSynchronizedUpdate);
        if state & KEYS != 0 {
            let _ = execute!(out, PopKeyboardEnhancementFlags);
            TERMINAL.fetch_and(!KEYS, Ordering::Release);
            set_pushed_kitty_flags(KeyboardEnhancementFlags::empty());
        }
        if state & ALT != 0 {
            let _ = execute!(out, DisableMouseCapture, LeaveAlternateScreen);
            TERMINAL.fetch_and(!ALT, Ordering::Release);
        }
        if state & PASTE != 0 {
            let _ = execute!(out, DisableBracketedPaste, DisableFocusChange);
            TERMINAL.fetch_and(!PASTE, Ordering::Release);
        }
        let _ = execute!(
            out,
            SetDefaultCursor,
            SetCursorStyle::DefaultUserShape,
            Show
        );
        if state & RAW != 0 {
            let _ = disable_raw_mode();
            TERMINAL.fetch_and(!RAW, Ordering::Release);
        }
        out.flush()
    }

    /// Re-acquire terminal modes after an external editor exits.
    fn resume(&mut self, alternate: bool) -> io::Result<()> {
        if !crossterm::terminal::is_raw_mode_enabled()? {
            TERMINAL.fetch_or(RAW, Ordering::Release);
            enable_raw_mode()?;
        }
        let mut out = io::stdout();
        TERMINAL.fetch_or(PASTE, Ordering::Release);
        execute!(out, EnableBracketedPaste, EnableFocusChange)?;
        self.set_alternate(&mut out, alternate)?;
        out.flush()
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        #[cfg(all(unix, not(target_os = "ios")))]
        if let Some(prev) = self.prev_sigcont.take() {
            unsafe {
                libc::sigaction(libc::SIGCONT, &prev, std::ptr::null_mut());
            }
        }
        restore_terminal(TERMINAL.load(Ordering::Acquire));
        TERMINAL.store(0, Ordering::Release);
    }
}

#[cfg(all(unix, not(target_os = "ios")))]
fn install_sigcont_handler() -> Option<libc::sigaction> {
    unsafe {
        let mut act: libc::sigaction = std::mem::zeroed();
        libc::sigemptyset(&mut act.sa_mask);
        act.sa_flags = libc::SA_RESTART;
        act.sa_sigaction = handle_sigcont as *const () as usize;
        let mut prev: libc::sigaction = std::mem::zeroed();
        if libc::sigaction(libc::SIGCONT, &act, &mut prev) == 0 {
            Some(prev)
        } else {
            None
        }
    }
}

fn restore_terminal(state: u8) {
    if state == 0 {
        return;
    }
    let mut out = io::stdout();
    let _ = execute!(out, EndSynchronizedUpdate);
    if state & REPORTED != 0 {
        let wire = ProgramStatus::clear().encode_for_terminal(std::env::var_os("TMUX").is_some());
        let _ = out.write_all(wire.as_bytes());
    }
    if state & KEYS != 0 {
        let _ = execute!(out, PopKeyboardEnhancementFlags);
        set_pushed_kitty_flags(KeyboardEnhancementFlags::empty());
    }
    if state & ALT != 0 {
        let _ = execute!(out, DisableMouseCapture, LeaveAlternateScreen);
    }
    if state & PASTE != 0 {
        let _ = execute!(out, DisableBracketedPaste, DisableFocusChange);
    }
    let _ = execute!(
        out,
        SetDefaultCursor,
        SetCursorStyle::DefaultUserShape,
        Show
    );
    if state & RAW != 0 {
        let _ = disable_raw_mode();
    }
}

struct StatusOutput<W: Write> {
    reporter: ProgramStatusReporter,
    resume: ProgramResumeReporter,
    writer: W,
    native: bool,
    clear_attempted: bool,
}

impl<W: Write> StatusOutput<W> {
    fn new(app: &TuiApp, writer: W, native: bool) -> Self {
        let chrome = &app.config.chrome;
        let resume = if native {
            ProgramResumeReporter::new(chrome.osc7577_enabled, app.config.osc7577_token.clone())
        } else {
            ProgramResumeReporter::from_token(
                chrome.osc7577_enabled,
                app.config.osc7577_token.clone(),
            )
        };
        Self {
            reporter: ProgramStatusReporter::new(chrome.osc7501_enabled, chrome.app_name.clone()),
            resume,
            writer,
            native,
            clear_attempted: false,
        }
    }

    fn emit(&mut self, status: ProgramStatus) -> io::Result<()> {
        if self.native && self.reporter.is_enabled() {
            TERMINAL.fetch_or(REPORTED, Ordering::Release);
        }
        self.reporter.emit(&mut self.writer, status)
    }

    fn sync_resume(&mut self, app: &TuiApp, force: bool) -> io::Result<()> {
        if !self.resume.is_active() {
            return Ok(());
        }
        let cmd = app.config.resume_command.as_ref().and_then(|f| f());
        if force {
            self.resume.rereport(&mut self.writer, cmd.as_ref())
        } else {
            self.resume.report(&mut self.writer, cmd.as_ref())
        }
    }

    /// Clear the active OSC 7577 resume record.
    ///
    /// MUST ONLY be called when the user explicitly quits the program — never on `SIGHUP`,
    /// `SIGTERM`, panic, or loss of terminal.
    fn clear_resume(&mut self) -> io::Result<()> {
        self.resume.clear(&mut self.writer)
    }

    fn clear(&mut self) -> io::Result<()> {
        if std::mem::replace(&mut self.clear_attempted, true) {
            return Ok(());
        }
        self.reporter.clear(&mut self.writer)?;
        if self.native {
            TERMINAL.fetch_and(!REPORTED, Ordering::Release);
        }
        Ok(())
    }
}

impl<W: Write> Drop for StatusOutput<W> {
    fn drop(&mut self) {
        // Only clear OSC 7501 status on drop. Never clear OSC 7577 resume records on drop so
        // abnormal exits, panics, SIGHUP, SIGTERM, or lost terminals keep the resume record.
        let _ = self.clear();
    }
}

enum LoopInput {
    App(TuiInput),
    BackgroundColor(SystemAppearance),
}

impl TuiApp {
    pub async fn run(mut self) -> io::Result<()> {
        let mut guard = TerminalGuard::enter()?;
        self.start(true);
        let mut backend = CrosstermBackend::new(io::stdout());
        let origin = backend.get_cursor_position()?;
        let size = backend.size()?;
        let area = ratatui::layout::Rect::new(
            0,
            origin.y.min(size.height.saturating_sub(1)),
            size.width,
            1,
        );
        let mut term = Terminal::with_options(
            backend,
            ratatui::TerminalOptions {
                viewport: ratatui::Viewport::Fixed(area),
            },
        )?;
        let mut screen = Screen::default();
        let (mut tx, mut ticks) = mpsc::channel(1);
        // No async runtime dependency. Dropping the receiver wakes the producer on its next tick.
        thread::Builder::new()
            .name("tui-pulse".into())
            .spawn(move || {
                loop {
                    thread::park_timeout(Duration::from_millis(16));
                    if tx.try_send(()).is_err_and(|e| e.is_disconnected()) {
                        break;
                    }
                }
            })?;
        let mut status = StatusOutput::new(&self, io::stdout(), true);
        let mut events = self.harness.subscribe().fuse();
        self.apply_startup_actions();
        let result = loop {
            let input = TerminalInputStream::new()?.map(|item| {
                item.map(|ti| match ti {
                    TerminalInput::Event(ev) => LoopInput::App(TuiInput::Terminal(ev)),
                    TerminalInput::BackgroundColor(a) => LoopInput::BackgroundColor(a),
                })
            });
            let res = self
                .drive(&mut events, input, ticks.by_ref(), &mut status, |app| {
                    screen.native(&mut term, app, &mut guard)
                })
                .await;
            if let Some(draft) = self.pending_external_editor.take() {
                if let Err(err) = res {
                    break Err(err);
                }
                let edit_result = if let Some(runner) = self.config.external_editor.clone() {
                    runner(&draft, self.config.directory.as_deref())
                } else {
                    let was_alt = guard.alternate();
                    guard.suspend()?;
                    let out = super::external_editor::run_external_editor(
                        &draft,
                        self.config.directory.as_deref(),
                    );
                    guard.resume(was_alt)?;
                    let _ = status.sync_resume(&self, true);
                    self.invalidate_graphics_state();
                    let _ = term.clear();
                    out
                };
                self.apply_external_editor_result(edit_result);
                continue;
            }
            break res;
        };
        self.teardown().await;
        let graphics_clear = self.clear_graphics_on_exit(term.backend_mut());
        let resume_clear = if self.quit && !self.terminated && result.is_ok() {
            status.clear_resume()
        } else {
            Ok(())
        };
        let clear = status.clear();
        let screen_clear = if guard.alternate() {
            Ok(())
        } else {
            term.clear()
        };
        result
            .and(graphics_clear)
            .and(resume_clear)
            .and(clear)
            .and(screen_clear)
    }

    /// Drive a supplied backend without touching the process terminal. The returned
    /// terminal retains its final frame and can be inspected by the embedding host.
    pub async fn run_on<B: Backend, S: Stream<Item = TuiInput>>(
        self,
        backend: B,
        input: S,
    ) -> io::Result<Terminal<B>> {
        self.run_on_with_status(backend, input, io::sink()).await
    }

    /// Drive an injected backend and send OSC 7501 reports to a host-provided writer.
    /// The writer is flushed at each transition and receives a final clear on exit.
    pub async fn run_on_with_status<B: Backend, S: Stream<Item = TuiInput>, W: Write>(
        mut self,
        backend: B,
        input: S,
        writer: W,
    ) -> io::Result<Terminal<B>> {
        self.start(false);
        let mut term = Terminal::new(backend)?;
        let mut screen = Screen::default();
        let mut status = StatusOutput::new(&self, writer, false);
        let mut events = self.harness.subscribe().fuse();
        self.apply_startup_actions();
        let result = self
            .drive(
                &mut events,
                input.map(|i| Ok(LoopInput::App(i))),
                futures_util::stream::pending(),
                &mut status,
                |app| screen.backend(&mut term, app),
            )
            .await;
        self.teardown().await;
        let resume_clear = if self.quit && !self.terminated && result.is_ok() {
            status.clear_resume()
        } else {
            Ok(())
        };
        result.and(resume_clear).and(status.clear())?;
        Ok(term)
    }

    fn apply_startup_actions(&mut self) {
        if self.config.open_resume_picker {
            self.config.open_resume_picker = false;
            if let Some(prompt) = self
                .config
                .initial_prompt
                .take()
                .filter(|p| !p.trim().is_empty())
            {
                self.composer.set_text(&prompt);
                self.refresh_completion();
            }
            self.command("resume");
        } else if let Some(prompt) = self
            .config
            .initial_prompt
            .take()
            .filter(|p| !p.trim().is_empty())
        {
            self.submit(crate::harness::UserInput::text(prompt), false);
        }
    }

    async fn teardown(&mut self) {
        self.modals.clear();
        self.controls.close();
        while self.controls.try_recv().is_ok() {}
        if let Some(cancel) = self.bash_cancel.take() {
            cancel.store(true, Ordering::Relaxed);
            // Await the shell worker so the process group is killed and reaped before exit.
            while let Some(outcome) = self.jobs.next().await {
                if matches!(outcome, Outcome::ShellDone { .. }) {
                    break;
                }
            }
        }
        if let Some(abort) = self.aborting.take() {
            abort.await;
        } else if self.running {
            self.harness.abort().await;
        }
    }

    async fn drive(
        &mut self,
        events: &mut futures_util::stream::Fuse<crate::harness::BoxEventStream>,
        input: impl Stream<Item = io::Result<LoopInput>>,
        ticks: impl Stream<Item = ()>,
        status: &mut StatusOutput<impl Write>,
        mut draw: impl FnMut(&mut Self) -> io::Result<()>,
    ) -> io::Result<()> {
        let mut input = Box::pin(input.fuse());
        let mut ticks = Box::pin(ticks.fuse());
        let mut dirty = true;
        let mut burst = false;
        status.emit(ProgramStatus::idle())?;
        status.sync_resume(self, false)?;
        'drive: loop {
            self.modals.retain(|m| !m.cancelled());
            if let Err(e) = status.emit(self.program_status()) {
                break Err(e);
            }
            if self.native && take_sigcont_pending() {
                self.resume_refresh_needed = false;
                if let Err(e) = status.sync_resume(self, true) {
                    break Err(e);
                }
            } else if std::mem::take(&mut self.resume_refresh_needed)
                && let Err(e) = status.sync_resume(self, false)
            {
                break Err(e);
            }
            if !self.native
                && let Some(draft) = self.pending_external_editor.take()
            {
                let res = if let Some(runner) = self.config.external_editor.clone() {
                    runner(&draft, self.config.directory.as_deref())
                } else {
                    Err("External editor requires an interactive terminal".to_owned())
                };
                self.apply_external_editor_result(res);
                if let Err(e) = status.sync_resume(self, true) {
                    break Err(e);
                }
                dirty = true;
            }
            if dirty && let Err(e) = draw(self) {
                break Err(e);
            }
            if self.native && self.effective_base_kind().is_auto() && !self.background_probe_sent {
                self.background_probe_sent = true;
                #[cfg(unix)]
                {
                    let _ = crate::engine::input::terminal::probe::write_query(b"\x1b]11;?\x07");
                }
            }
            if self.quit
                || self.terminated
                || (self.native && self.pending_external_editor.is_some())
            {
                break Ok(());
            }
            dirty = true;
            // Give a waiting key a turn even when the provider continuously produces deltas.
            if std::mem::take(&mut burst)
                && let Some(Some(item)) = input.next().now_or_never()
            {
                match item {
                    Ok(i) => self.deliver_input(i),
                    Err(e) => break Err(e),
                }
                continue;
            }
            let jobs_pending = !self.jobs.is_empty();
            // A drained FuturesUnordered is immediately ready with None. Mask it
            // until something is scheduled, leaving idle loops asleep.
            let job = async {
                if jobs_pending {
                    self.jobs.next().await
                } else {
                    std::future::pending().await
                }
            }
            .fuse();
            let abort = async {
                match self.aborting.as_mut() {
                    Some(abort) => abort.await,
                    None => std::future::pending().await,
                }
            }
            .fuse();
            futures_util::pin_mut!(job, abort);
            select_biased! {
                ()=abort=>{
                    self.aborting=None;
                    if self.running {
                        self.event(TuiEvent::TurnEnded);
                    }
                },
                control=self.controls.next().fuse()=>if let Some(cmd)=control {
                    self.control(cmd);
                },
                outcome=job=>if let Some(outcome)=outcome {
                    self.finish_job(outcome);
                },
                event=events.select_next_some()=>{
                    self.history.defer_deltas = true;
                    if matches!(event, TuiEvent::TurnEnded) {
                        self.resume_refresh_needed = true;
                    }
                    self.event(event);
                    for n in 1..32 {
                        if let Err(e) = status.emit(self.program_status()) {
                            self.history.defer_deltas = false;
                            self.history.flush_deferred_deltas();
                            break 'drive Err(e);
                        }
                        // Render a newly opened request before any more events or mouse input.
                        if self.modals.front().is_some_and(super::Modal::is_interaction) {
                            break;
                        }
                        let Some(Some(next))=events.next().now_or_never() else {break;};
                        if matches!(next, TuiEvent::TurnEnded) {
                            self.resume_refresh_needed = true;
                        }
                        self.event(next);
                        burst=n==31;
                    }
                    self.history.defer_deltas = false;
                    self.history.flush_deferred_deltas();
                },
                item=input.next()=>match item {
                    Some(Ok(i))=>self.deliver_input(i),
                    Some(Err(e))=>break Err(e),
                    None=>break Ok(())
                },
                ()=ticks.select_next_some()=>{
                    dirty = self.appearance_changed();
                    dirty |= self.history.state.tick();
                    dirty |= self.history.state.poll_search();
                    dirty |= self.pointer_tick();
                    #[cfg(feature = "history-search")]
                    {
                        dirty |= self.composer.poll_history();
                    }
                    #[cfg(feature = "syntax")]
                    if !self.running {
                        crate::engine::render::syntax::release_idle_syntect(
                            std::time::Duration::from_secs(10),
                        );
                    }
                }
            }
        }
    }
    fn deliver_input(&mut self, input: LoopInput) {
        // A host future may enqueue a modal and return Pending during the same
        // select poll in which the next key becomes ready.
        while let Ok(cmd) = self.controls.try_recv() {
            self.control(cmd);
        }
        if !self.quit && !self.terminated {
            match input {
                LoopInput::App(app_input) => self.input(app_input),
                LoopInput::BackgroundColor(a) => {
                    self.background_color_received = true;
                    self.auto_palette =
                        crate::engine::theme::system_appearance::to_theme_kind(a, None, None);
                    if self.effective_base_kind().is_auto() {
                        self.recompute_active_theme();
                    }
                }
            }
        }
    }
    fn finish_job(&mut self, outcome: Outcome) {
        match outcome {
            Outcome::Submitted(Err((error, draft))) => {
                self.starting_turn = false;
                self.running = false;
                self.history.finish_pending();
                self.restore_composer_draft(draft);
                self.status = ProgramStatus::error(&error);
                self.history.notice(NoticeLevel::Error, error);
            }
            Outcome::Queued(Err((error, draft))) => {
                self.restore_composer_draft(draft);
                self.history.notice(NoticeLevel::Error, error);
            }
            Outcome::Result(Err(error))
            | Outcome::Session(Err(error))
            | Outcome::Rewind(Err(error)) => self.history.notice(NoticeLevel::Error, error),
            Outcome::Session(Ok(())) => {
                self.restore();
                self.resume_refresh_needed = true;
            }
            Outcome::Rewind(Ok(crate::harness::RewindOutcome::Unchanged)) => {}
            Outcome::Rewind(Ok(crate::harness::RewindOutcome::Rewound { draft })) => {
                self.restore();
                self.resume_refresh_needed = true;
                if let Some(text) = draft {
                    self.focus_prompt();
                    self.composer.set_text(&text);
                    self.refresh_completion();
                }
            }
            Outcome::ShellDone { call_id, result } => {
                self.bash_cancel = None;
                if !self.running {
                    self.status = ProgramStatus::idle();
                }
                let output = match result {
                    Ok(res) => {
                        let is_error = res.interrupted || res.exit_code.is_some_and(|c| c != 0);
                        let mut text = res.output;
                        if res.interrupted {
                            if !text.is_empty() && !text.ends_with('\n') {
                                text.push('\n');
                            }
                            text.push_str("[interrupted]");
                        } else if let Some(code) = res.exit_code
                            && code != 0
                        {
                            if !text.is_empty() && !text.ends_with('\n') {
                                text.push('\n');
                            }
                            text.push_str(&format!("[exit {code}]"));
                        }
                        crate::harness::ToolOutput {
                            text,
                            is_error,
                            ..Default::default()
                        }
                    }
                    Err(err) => crate::harness::ToolOutput {
                        text: err,
                        is_error: true,
                        ..Default::default()
                    },
                };
                self.event(TuiEvent::ToolEnd {
                    call_id,
                    name: "bash".to_owned(),
                    effective_name: Some("!".to_owned()),
                    output,
                });
            }
            Outcome::Done
            | Outcome::Result(Ok(()))
            | Outcome::Submitted(Ok(()))
            | Outcome::Queued(Ok(())) => self.refresh_meters_and_queue(),
        }
    }
}
