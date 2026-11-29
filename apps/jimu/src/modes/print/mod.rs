use super::*;
pub(crate) async fn run_oneshot(mut cli: args::CliArgs) -> ExitCode {
    resolve_continue_session(&mut cli);
    let prompt = cli.prompt.clone().unwrap_or_default();
    let mode = cli.mode;
    let host = build_host_config(&cli);
    let mut signals = ShutdownSignals::new();
    let startup_cancel = jimu_ai::CancelToken::new();
    let writer_guard = JsonlWriterGuard::spawn_stdout();

    let runtime = {
        let init_fut = RpcRuntime::new(host, &cli, writer_guard.writer(), startup_cancel.clone());
        tokio::pin!(init_fut);
        let init_res = tokio::select! {
            biased;
            res = &mut init_fut => res,
            _ = signals.recv() => {
                startup_cancel.cancel();
                init_fut.await
            }
        };
        match init_res {
            Ok(rt) => rt,
            Err(err) => {
                if !startup_cancel.is_cancelled() {
                    eprintln!("error: {err}");
                }
                writer_guard.finish().await;
                return ExitCode::FAILURE;
            }
        }
    };

    let mut triggered_by_signal = false;
    let res = {
        let run_fut = runtime.run_oneshot(prompt, mode);
        tokio::pin!(run_fut);
        tokio::select! {
            biased;
            res = &mut run_fut => res,
            _ = signals.recv() => {
                triggered_by_signal = true;
                runtime.abort_now_sync();
                let _ = run_fut.await;
                Err("Operation aborted".to_string())
            }
        }
    };

    let shutdown_fut = async {
        if triggered_by_signal {
            runtime.abort_active().await;
        }
        runtime.shutdown_tools().await;
    };
    tokio::select! {
        biased;
        () = shutdown_fut => {}
        _ = signals.recv() => {
            runtime.abort_now_sync();
        }
    }
    drop(runtime);
    writer_guard.finish().await;

    match res {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            if !triggered_by_signal {
                eprintln!("error: {err}");
            }
            ExitCode::FAILURE
        }
    }
}
