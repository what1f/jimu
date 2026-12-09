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
fn configure_allocator() {
    fn collect_mimalloc() {
        // SAFETY: `mi_collect(true)` is a thread-safe mimalloc C entry point that collects
        // abandoned segments and immediately purges empty OS pages back to the kernel.
        unsafe {
            libmimalloc_sys::mi_collect(true);
        }
    }
    jimu_kit::register_allocator_reclaim_hook(collect_mimalloc);
    #[cfg(feature = "tui")]
    jimu_tui::engine::util::register_allocator_reclaim_hook(collect_mimalloc);
}

fn main() -> ExitCode {
    #[cfg(not(target_arch = "wasm32"))]
    configure_allocator();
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
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .worker_threads(worker_threads)
        .max_blocking_threads(16)
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(err) => {
            eprintln!("error: failed to initialize async runtime: {err}");
            return ExitCode::FAILURE;
        }
    };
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
