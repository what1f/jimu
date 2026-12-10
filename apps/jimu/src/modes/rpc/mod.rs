pub(crate) mod framing;
pub(crate) mod protocol;
pub(crate) mod runtime;
use super::*;
pub(crate) async fn run_rpc(mut cli: args::CliArgs) -> ExitCode {
    resolve_continue_session(&mut cli);
    let host = build_host_config(&cli);
    let mut signals = ShutdownSignals::new();
    let startup_cancel = jimu_ai::CancelToken::new();
    let writer_guard = JsonlWriterGuard::spawn_stdout();
    let writer = writer_guard.writer();

    let mut runtime = {
        let init_fut = RpcRuntime::new(host, &cli, writer.clone(), startup_cancel.clone());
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
                drop(writer);
                writer_guard.finish().await;
                return ExitCode::FAILURE;
            }
        }
    };

    let mut reader = JsonlReader::new(tokio::io::stdin());
    let mut triggered_by_signal = false;

    loop {
        tokio::select! {
            biased;
            _ = signals.recv() => {
                triggered_by_signal = true;
                break;
            }
            next = reader.next_record() => {
                match next {
                    Ok(None) => {
                        // Stdin EOF: orderly shutdown.
                        break;
                    }
                    Ok(Some(Err(utf8_err))) => {
                        writer.send_json(&RpcResponse::error(None, "parse", utf8_err));
                    }
                    Ok(Some(Ok(line))) => {
                        match parse_command_line(&line) {
                            Ok(parsed) => {
                                runtime.handle_command(parsed.id, parsed.command).await;
                            }
                            Err(err_resp) => {
                                writer.send_json(&err_resp);
                            }
                        }
                    }
                    Err(io_err) => {
                        eprintln!("[jimu-rpc] stdin read error: {io_err}");
                        break;
                    }
                }
            }
            Some(()) = runtime.next_background_wakeup() => {
                runtime.handle_background_wakeup().await;
            }
        }
    }

    // Orderly shutdown phase: wait for active work (on EOF) or abort active work (on signal).
    // A second termination signal forces immediate exit without hanging.
    let shutdown_fut = async {
        if triggered_by_signal {
            runtime.abort_active().await;
        } else {
            runtime.wait_for_active_run().await;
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

    // Drop runtime (tears down QuickJS worker thread) and flush every buffered JSONL stdout line.
    drop(runtime);
    drop(writer);
    writer_guard.finish().await;

    ExitCode::SUCCESS
}
