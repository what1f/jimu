mod args;
mod model_trace;
#[path = "modes/print/mod.rs"]
mod print;
#[path = "modes/rpc/mod.rs"]
mod rpc;

use args::{CliAction, CliMode, help_text, parse_args, version_text};
use rpc::framing::{JsonlReader, JsonlWriterGuard};
use rpc::protocol::{RpcResponse, parse_command_line};
use rpc::runtime::RpcRuntime;
use std::ffi::OsString;
use std::process::ExitCode;

#[cfg(not(target_arch = "wasm32"))]
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

#[cfg(not(target_arch = "wasm32"))]
mod allocator {
    use std::cell::Cell;
    use std::sync::OnceLock;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

    /// `mi_option_purge_delay` (`= 15` in mimalloc v2/v3 `mimalloc.h`; not re-exported by
    /// `libmimalloc-sys 0.1.49`, sitting directly between `mi_option_eager_commit_delay = 14`
    /// and `mi_option_use_numa_nodes = 16`).
    const MI_OPTION_PURGE_DELAY: libmimalloc_sys::mi_option_t = 15;

    /// Run before `std::rt` reserves mimalloc's initial 1 GiB arena so macOS `vmmap`/`footprint`
    /// tags the entire Rust heap as `App-Specific Tag 15` (254) instead of colliding with
    /// `VM_MEMORY_IOACCELERATOR` (100), and sets `purge_delay = 0` from the very first allocation.
    #[cfg(target_os = "macos")]
    #[unsafe(link_section = "__DATA,__mod_init_func")]
    #[used]
    static MACOS_MIMALLOC_EARLY_INIT: extern "C" fn() = {
        extern "C" fn init() {
            unsafe extern "C" {
                fn getenv(name: *const std::ffi::c_char) -> *const std::ffi::c_char;
            }
            // SAFETY: `getenv` and `mi_option_set` perform no heap allocations and only update
            // mimalloc's static option table prior to `std::rt` arena reservation.
            unsafe {
                if getenv(c"MIMALLOC_OS_TAG".as_ptr()).is_null() {
                    libmimalloc_sys::mi_option_set(libmimalloc_sys::mi_option_os_tag, 254);
                }
                if getenv(c"MIMALLOC_PURGE_DELAY".as_ptr()).is_null()
                    && getenv(c"MIMALLOC_RESET_DELAY".as_ptr()).is_null()
                {
                    libmimalloc_sys::mi_option_set(MI_OPTION_PURGE_DELAY, 0);
                }
            }
        }
        init
    };

    static RECLAIM_EPOCH: AtomicU64 = AtomicU64::new(0);
    static RECLAIM_IN_FLIGHT: AtomicBool = AtomicBool::new(false);
    static RUNTIME_HANDLE: OnceLock<(tokio::runtime::Handle, usize)> = OnceLock::new();

    thread_local! {
        static THREAD_RECLAIM_EPOCH: Cell<u64> = const { Cell::new(0) };
    }

    /// Run `mi_collect(true)` on the current thread if a global reclaim epoch was bumped since
    /// this thread last collected. Invoked on Tokio `on_thread_park` (fast path: 1 atomic load).
    pub(crate) fn collect_current_thread_if_stale() {
        let target = RECLAIM_EPOCH.load(Ordering::Acquire);
        THREAD_RECLAIM_EPOCH.with(|cell| {
            if cell.get() < target {
                // SAFETY: `mi_collect(true)` is thread-safe and collects only the calling
                // thread's heap plus shared abandoned/arena purge queues.
                unsafe {
                    libmimalloc_sys::mi_collect(true);
                }
                cell.set(target);
            }
        });
    }

    pub(crate) fn register_runtime(handle: tokio::runtime::Handle, worker_threads: usize) {
        let _ = RUNTIME_HANDLE.set((handle, worker_threads));
    }

    fn collect_mimalloc() {
        let target = RECLAIM_EPOCH.fetch_add(1, Ordering::AcqRel) + 1;
        // SAFETY: `mi_collect(true)` is a thread-safe mimalloc C entry point that collects
        // the calling thread's heap and immediately purges empty OS pages back to the kernel.
        unsafe {
            libmimalloc_sys::mi_collect(true);
        }
        THREAD_RECLAIM_EPOCH.with(|cell| {
            if cell.get() < target {
                cell.set(target);
            }
        });

        // Cross-thread frees land in the originating worker's `xthread_free` queue and cannot
        // be purged until that worker runs `mi_collect`. Nudge idle Tokio workers so they wake,
        // run `collect_current_thread_if_stale()`, and collect again on `on_thread_park`.
        if let Some((handle, worker_threads)) = RUNTIME_HANDLE.get()
            && RECLAIM_IN_FLIGHT
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
        {
            let handle = handle.clone();
            let count = (*worker_threads).max(1);
            handle.spawn(async move {
                let mut joins = Vec::with_capacity(count);
                for _ in 0..count {
                    joins.push(tokio::spawn(async {
                        collect_current_thread_if_stale();
                    }));
                }
                for join in joins {
                    let _ = join.await;
                }
                // One final local pass to purge pages freed while workers drained delayed lists.
                unsafe {
                    libmimalloc_sys::mi_collect(true);
                }
                RECLAIM_IN_FLIGHT.store(false, Ordering::Release);
            });
        }
    }

    pub(crate) fn configure() {
        // mimalloc v3 defaults `purge_delay` to 1000ms with no background sweeper thread, which
        // leaves multi-MB image/JSON buffers pinned dirty in macOS `phys_footprint` indefinitely
        // once worker threads go idle. Setting 0 purges empty pages immediately via
        // `MADV_FREE_REUSABLE` unless the user explicitly overrides via env.
        if std::env::var_os("MIMALLOC_PURGE_DELAY").is_none()
            && std::env::var_os("MIMALLOC_RESET_DELAY").is_none()
        {
            // SAFETY: single-threaded process entry before runtime startup; option 15 is valid.
            unsafe {
                libmimalloc_sys::mi_option_set(MI_OPTION_PURGE_DELAY, 0);
            }
        }

        // mimalloc's default macOS `os_tag = 100` collides with Apple's `VM_MEMORY_IOACCELERATOR`
        // (100), causing `vmmap`/`footprint` to mislabel Rust heap arenas as GPU/Metal buffers.
        // Tag 254 falls in Apple's reserved application-specific range (240..=255).
        #[cfg(target_os = "macos")]
        if std::env::var_os("MIMALLOC_OS_TAG").is_none() {
            // SAFETY: single-threaded process entry; `mi_option_os_tag` accepts 100..=255.
            unsafe {
                libmimalloc_sys::mi_option_set(libmimalloc_sys::mi_option_os_tag, 254);
            }
        }

        jimu_kit::register_allocator_reclaim_hook(collect_mimalloc);
        #[cfg(feature = "tui")]
        jimu_tui::engine::util::register_allocator_reclaim_hook(collect_mimalloc);
    }
}

fn main() -> ExitCode {
    #[cfg(not(target_arch = "wasm32"))]
    allocator::configure();
    // Capture and remove OSC7577_TOKEN while the process is still single-threaded so no worker
    // thread or spawned subprocess (shell tools, MCP servers, status line, external editor, etc.)
    // can ever inherit or abuse the terminal's program-resume token.
    let osc7577_token = std::env::var("OSC7577_TOKEN")
        .ok()
        .filter(|t| !t.is_empty());
    if std::env::var_os("OSC7577_TOKEN").is_some() {
        // SAFETY: executed at process entry before the Tokio runtime or any other thread starts.
        unsafe {
            std::env::remove_var("OSC7577_TOKEN");
        }
    }
    let executable_arg0 = std::env::args_os().next();

    let worker_threads = std::thread::available_parallelism().map_or(2, |n| n.get().clamp(2, 4));
    let mut builder = tokio::runtime::Builder::new_multi_thread();
    builder
        .worker_threads(worker_threads)
        .max_blocking_threads(16)
        .thread_keep_alive(std::time::Duration::from_secs(2))
        .enable_all();
    #[cfg(not(target_arch = "wasm32"))]
    builder.on_thread_park(allocator::collect_current_thread_if_stale);
    let runtime = match builder.build() {
        Ok(rt) => rt,
        Err(err) => {
            eprintln!("error: failed to initialize async runtime: {err}");
            return ExitCode::FAILURE;
        }
    };
    #[cfg(not(target_arch = "wasm32"))]
    allocator::register_runtime(runtime.handle().clone(), worker_threads);
    runtime.block_on(async_main(osc7577_token, executable_arg0))
}

#[cfg_attr(not(feature = "tui"), allow(unused_variables))]
async fn async_main(osc7577_token: Option<String>, executable_arg0: Option<OsString>) -> ExitCode {
    let action = match parse_args(std::env::args().skip(1)) {
        Ok(a) => a,
        Err(err) => {
            eprintln!("error: {err}");
            return ExitCode::from(2);
        }
    };

    match action {
        CliAction::Help => {
            print!("{}", help_text());
            ExitCode::SUCCESS
        }
        CliAction::Version => {
            println!("{}", version_text());
            ExitCode::SUCCESS
        }
        CliAction::Login(cli) => run_auth(*cli, true).await,
        CliAction::Logout(cli) => run_auth(*cli, false).await,
        CliAction::Run(mut cli) => {
            let home = resolve_jimu_home(&cli, &jimu::session::HostConfig::default());
            if let Err(err) = model_trace::install(&home) {
                eprintln!("warning: could not initialize model network log: {err}");
            }
            if let Some(raw_session) = cli.session.take() {
                let Some(raw_str) = raw_session.to_str() else {
                    eprintln!(
                        "error: session path `{}` is not valid UTF-8",
                        raw_session.display()
                    );
                    return ExitCode::FAILURE;
                };
                match jimu::resolve_session_target(&home.join("sessions"), raw_str) {
                    Ok(resolved) => cli.session = Some(resolved),
                    Err(err) => {
                        eprintln!("error: {err}");
                        return ExitCode::FAILURE;
                    }
                }
            }
            match cli.mode {
                CliMode::Tui => run_tui(*cli, osc7577_token, executable_arg0).await,
                CliMode::Rpc => rpc::run_rpc(*cli).await,
                CliMode::Acp => run_acp(*cli).await,
                CliMode::Json | CliMode::Text => print::run_oneshot(*cli).await,
            }
        }
    }
}

fn resolve_jimu_home(
    cli: &args::CliArgs,
    defaults: &jimu::session::HostConfig,
) -> std::path::PathBuf {
    defaults
        .cwd
        .join(cli.jimu_home.as_ref().unwrap_or(&defaults.jimu_home))
}

fn build_host_config(cli: &args::CliArgs) -> jimu::session::HostConfig {
    let defaults = jimu::session::HostConfig::default();
    let jimu_home = resolve_jimu_home(cli, &defaults);
    let cwd = defaults.cwd.join(&cli.cwd);
    let mut host = jimu::session::HostConfig {
        cwd,
        jimu_home,
        loader: cli.loader.clone(),
        provider: cli.provider.clone(),
        explicit_model: cli.model.clone(),
        api: cli.api.clone(),
        base_url: cli.base_url.clone(),
        api_key_env: cli.api_key_env.clone(),
        persist_sessions: !cli.no_session,
        context_window: cli.context_window,
        max_output_tokens: cli.max_output_tokens,
        mcp_configs: cli.mcp_configs.clone(),
        cli_servers: cli.mcp_servers.clone(),
        ..defaults
    };
    if !matches!(cli.mode, CliMode::Rpc | CliMode::Text | CliMode::Json) {
        host.resolve();
    }
    if cli.mode != CliMode::Tui {
        for warning in &host.warnings {
            eprintln!("warning: {warning}");
        }
    }
    host
}

async fn run_auth(cli: args::CliArgs, is_login: bool) -> ExitCode {
    let config = build_host_config(&cli);
    let result = if is_login {
        jimu::session::login(&config).await
    } else {
        jimu::session::logout(&config).await
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    }
}

async fn run_acp(cli: args::CliArgs) -> ExitCode {
    let config = build_host_config(&cli);
    match jimu::acp::serve_stdio(config).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(feature = "tui")]
async fn run_tui(
    cli: args::CliArgs,
    osc7577_token: Option<String>,
    executable_arg0: Option<OsString>,
) -> ExitCode {
    let host = build_host_config(&cli);
    let config = jimu::tui::TuiLaunchConfig {
        host,
        session_file: cli.session,
        continue_last: cli.continue_last,
        open_resume_picker: cli.open_resume_picker,
        initial_prompt: cli.prompt,
        executable_arg0,
        osc7577_token,
        resume_passthrough_args: cli.resume_passthrough_args,
        resume_initial_model_args: cli.resume_initial_model_args,
    };
    match jimu::tui::run(config).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("error: {error}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(not(feature = "tui"))]
async fn run_tui(
    _cli: args::CliArgs,
    _osc7577_token: Option<String>,
    _executable_arg0: Option<OsString>,
) -> ExitCode {
    eprintln!(
        "error: jimu was built without the `tui` feature (rebuild with `--features tui`, or use `jimu -p <prompt>`, `jimu rpc`, or `jimu acp`)"
    );
    ExitCode::from(2)
}

fn resolve_continue_session(cli: &mut args::CliArgs) {
    if cli.continue_last && cli.session.is_none() && !cli.no_session {
        let home = cli
            .jimu_home
            .clone()
            .unwrap_or_else(|| jimu::session::HostConfig::default().jimu_home);
        if let Some((_id, path)) =
            jimu::find_latest_session_for_cwd(&home.join("sessions"), &cli.cwd)
        {
            cli.session = Some(path);
        }
    }
}

struct ShutdownSignals {
    #[cfg(unix)]
    sigterm: Option<tokio::signal::unix::Signal>,
    #[cfg(unix)]
    sigint: Option<tokio::signal::unix::Signal>,
    #[cfg(unix)]
    sighup: Option<tokio::signal::unix::Signal>,
}

impl ShutdownSignals {
    fn new() -> Self {
        #[cfg(unix)]
        {
            use tokio::signal::unix::{SignalKind, signal};
            Self {
                sigterm: signal(SignalKind::terminate()).ok(),
                sigint: signal(SignalKind::interrupt()).ok(),
                sighup: signal(SignalKind::hangup()).ok(),
            }
        }
        #[cfg(not(unix))]
        {
            Self {}
        }
    }

    async fn recv(&mut self) {
        #[cfg(unix)]
        {
            let term = async {
                if let Some(s) = self.sigterm.as_mut() {
                    let _ = s.recv().await;
                } else {
                    std::future::pending::<()>().await;
                }
            };
            let int = async {
                if let Some(s) = self.sigint.as_mut() {
                    let _ = s.recv().await;
                } else {
                    std::future::pending::<()>().await;
                }
            };
            let hup = async {
                if let Some(s) = self.sighup.as_mut() {
                    let _ = s.recv().await;
                } else {
                    std::future::pending::<()>().await;
                }
            };
            tokio::select! {
                () = term => {}
                () = int => {}
                () = hup => {}
            }
        }
        #[cfg(not(unix))]
        {
            let _ = tokio::signal::ctrl_c().await;
        }
    }
}
