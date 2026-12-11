use jimu_agent::{AgentTool, AgentToolResult};
use jimu_ai::CancelToken;
use jimu_schema::CompiledSchema;
use jimu_tools::{SleepTool, WakeGate};
use serde_json::{Value, json};
use std::sync::Arc;

async fn call(tool: &dyn AgentTool, args: Value) -> Result<AgentToolResult, String> {
    let schema = CompiledSchema::compile(tool.definition().parameters).unwrap();
    let args = schema
        .coerce_and_validate(&args)
        .map_err(|err| err.to_string())?;
    tool.execute("test".into(), args, CancelToken::new(), Arc::new(|_| {}))
        .await
}

#[tokio::test]
async fn sleep_wakes_on_signal_and_observes_cancellation() {
    let gate = WakeGate::new();
    let tool = SleepTool::new(gate.clone());
    gate.notify("old event");
    let result = tool
        .execute(
            "wait".into(),
            json!({"duration_ms": 43_200_000, "reason": "waiting for a signal"}),
            CancelToken::new(),
            Arc::new(move |_| gate.notify("new input")),
        )
        .await
        .unwrap();
    assert_eq!(result.details["woken_early"], true);
    assert_eq!(result.details["wake_reason"], "new input");

    let cancel = CancelToken::new();
    cancel.cancel();
    let error = tool
        .execute(
            "cancelled".into(),
            json!({"duration_ms": 1}),
            cancel,
            Arc::new(|_| {}),
        )
        .await
        .unwrap_err();
    assert_eq!(error, "Operation aborted");
    let done = call(&tool, json!({"duration_ms": 1})).await.unwrap();
    assert_eq!(done.details["woken_early"], false);
}

#[cfg(all(unix, not(target_os = "ios")))]
mod subprocesses {
    use super::*;
    use jimu_ai::ContentPart;
    use jimu_tools::{
        BackgroundEventCallback, BackgroundToolEvent, ExecCommandTool, MonitorConfig,
        MonitorManager, MonitorStopReason, MonitorTool, ProcessSessionManager,
        WorkspaceToolsConfig, WriteStdinTool, format_background_events_xml,
    };
    use std::ffi::CString;
    use std::fs;
    use std::os::unix::ffi::OsStrExt;
    use std::path::Path;
    use tempfile::TempDir;
    use tokio::io::AsyncReadExt;
    use tokio::sync::{mpsc, oneshot};

    fn text(result: &AgentToolResult) -> &str {
        let ContentPart::Text(text) = &result.content[0] else {
            panic!("expected text");
        };
        &text.text
    }

    fn events() -> (
        BackgroundEventCallback,
        mpsc::UnboundedReceiver<BackgroundToolEvent>,
    ) {
        let (tx, rx) = mpsc::unbounded_channel();
        (Arc::new(move |event| tx.send(event).unwrap()), rx)
    }

    fn fifo(path: &Path) {
        let name = CString::new(path.as_os_str().as_bytes()).unwrap();
        // SAFETY: name is a valid, NUL-terminated path in the test's private directory.
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
    }

    async fn await_output(stdin: &WriteStdinTool, id: &Value, mut output: String, expected: &str) {
        while !output.contains(expected) {
            let next = call(stdin, json!({"session_id": id})).await.unwrap();
            assert!(
                !text(&next).is_empty(),
                "no output while waiting for {expected:?}: {output:?}"
            );
            output.push_str(text(&next));
        }
    }

    #[tokio::test]
    async fn foreground_and_naturally_completed_background_commands_return_output() {
        let dir = TempDir::new().unwrap();
        fs::create_dir(dir.path().join("sub")).unwrap();
        let workspace = Arc::new(
            WorkspaceToolsConfig::new(dir.path())
                .with_default_exec_timeout_ms(Some(0))
                .with_env_provider(Arc::new(|| {
                    Box::pin(async { vec![("JIMU_TEST_VAR".into(), "provided".into())] })
                })),
        );
        let wake_gate = WakeGate::new();
        let manager = ProcessSessionManager::new(workspace, wake_gate.clone());
        let exec = ExecCommandTool::new(manager.clone());
        let stdin = WriteStdinTool::new(manager);
        let sleep = SleepTool::new(wake_gate);
        let (progress, mut chunks) = mpsc::unbounded_channel();
        let result = exec
            .execute(
                "foreground".into(),
                json!({
                    "command": "printf '%s|%s' \"${AI_AGENT:-unset}\" \"$JIMU_TEST_VAR\"; exit 7",
                    "cwd": "sub", "timeout_ms": 10_000,
                }),
                CancelToken::new(),
                Arc::new(move |chunk| progress.send(chunk).unwrap()),
            )
            .await
            .unwrap();
        assert_eq!(result.details["status"], "exited");
        assert_eq!(result.details["exit_code"], 7);
        assert_eq!(result.details["cwd"], json!(dir.path().join("sub")));
        assert_eq!(text(&result), "unset|provided\nCommand exited with code 7.");
        assert!(result.is_error);
        assert_eq!(text(&chunks.recv().await.unwrap()), "unset|provided");

        // Non-TTY stdin is /dev/null (immediate EOF), so interactive reads exit instead of hanging.
        let eof = call(
            &exec,
            json!({"command": "read -r line", "timeout_ms": 10_000}),
        )
        .await
        .unwrap();
        assert_eq!(eof.details["status"], "exited");
        assert_eq!(eof.details["exit_code"], 1);
        assert!(eof.details.get("timed_out").is_none());

        let timeout_gate = dir.path().join("fg_timeout_gate");
        fifo(&timeout_gate);
        let timeout = call(&exec, json!({"command": "exec cat fg_timeout_gate"}))
            .await
            .unwrap();
        assert!(timeout.is_error);
        assert_eq!(text(&timeout), "Command timed out.");

        // Explicit background=true is pull-only: it wakes SleepTool on exit and exposes unread
        // output + exit code via write_stdin.
        let bg_gate = dir.path().join("bg_output_gate");
        fifo(&bg_gate);
        let result = call(
            &exec,
            json!({
                "command": "cat bg_output_gate >/dev/null; printf 'bg-result'",
                "background": true,
            }),
        )
        .await
        .unwrap();
        let id = result.details["session_id"].as_u64().unwrap() as u32;
        assert_eq!(result.details["status"], "running");
        let running_text = text(&result);
        assert!(
            running_text.contains(&format!("[session_id: {id}, status: running]")),
            "running exec_command output must expose session_id to the model: {running_text}",
        );
        assert!(
            running_text.contains("Running in the background")
                && running_text.contains(&format!("write_stdin(session_id={id}, kill=true)")),
            "running exec_command output must guide background handling and termination: {running_text}",
        );
        let (ready_tx, ready_rx) = oneshot::channel();
        let ready_tx = std::sync::Mutex::new(Some(ready_tx));
        let wait = sleep.execute(
            "wait-bg".into(),
            json!({"duration_ms": 10_000, "reason": "waiting"}),
            CancelToken::new(),
            Arc::new(move |_| ready_tx.lock().unwrap().take().unwrap().send(()).unwrap()),
        );
        let release = async {
            ready_rx.await.unwrap();
            fs::write(&bg_gate, "go\n").unwrap();
        };
        let (wake, ()) = tokio::join!(wait, release);
        let wake = wake.unwrap();
        assert_eq!(wake.details["woken_early"], true);
        assert_eq!(wake.details["wake_reason"], "Background command finished.");
        let end = call(&stdin, json!({"session_id": id})).await.unwrap();
        assert_eq!(end.details["status"], "exited");
        assert_eq!(end.details["exit_code"], 0);
        assert_eq!(text(&end), "bg-result");
    }

    #[tokio::test]
    async fn progress_decodes_split_utf8_on_each_pipe() {
        let dir = TempDir::new().unwrap();
        let gate = dir.path().join("gate");
        fifo(&gate);
        let workspace = Arc::new(WorkspaceToolsConfig::new(dir.path()));
        let manager = ProcessSessionManager::new(workspace.clone(), WakeGate::new());
        for exec in [
            ExecCommandTool::new(manager),
            ExecCommandTool::one_shot(workspace),
        ] {
            let (tx, mut rx) = mpsc::unbounded_channel();
            let gate = gate.clone();
            let result = exec.execute("split".into(), json!({"command":
                r"printf 'start\360'; read -r x <gate; printf 'middle' >&2; read -r x <gate; printf '\237\230\200\342'"
            }), CancelToken::new(), Arc::new(move |part| {
                let text = text(&part);
                if text.contains("start") || text.contains("middle") {
                    fs::write(&gate, b"\n").unwrap();
                }
                tx.send(text.to_owned()).unwrap();
            })).await.unwrap();
            assert!(!result.is_error);
            let mut output = String::new();
            while let Some(part) = rx.recv().await {
                output.push_str(&part);
            }
            assert_eq!(output, "startmiddle😀�");
        }
    }

    #[tokio::test]
    async fn terminal_yields_accepts_input_and_kills() {
        let dir = TempDir::new().unwrap();
        let manager = ProcessSessionManager::with_max_sessions(
            Arc::new(WorkspaceToolsConfig::new(dir.path())),
            WakeGate::new(),
            1,
        );
        let exec = ExecCommandTool::new(manager.clone());
        let stdin = WriteStdinTool::new(manager.clone());

        let start = call(&exec, json!({
            "command": "test -t 0 && test -t 1 && test -t 2 || exit 8; stty echo; printf 'prompt\\n'; read -r line; printf 'got:%s\\n' \"$line\"; read -r line",
            "tty": true,
            "yield_time_ms": 0,
        })).await.unwrap();
        let id = &start.details["session_id"];
        assert!(id.is_u64());
        await_output(&stdin, id, text(&start).into(), "prompt").await;
        assert!(
            call(&exec, json!({"command": "true", "background": true}))
                .await
                .is_err()
        );
        let short = call(&exec, json!({"command": "printf available"}))
            .await
            .unwrap();
        assert_eq!(text(&short), "available");
        let reply = call(&stdin, json!({"session_id": id, "chars": "hello\n"}))
            .await
            .unwrap();
        assert!(text(&reply).contains("got:hello"), "{}", text(&reply));
        let stop = call(&stdin, json!({"session_id": id, "kill": true}))
            .await
            .unwrap();
        assert_eq!(stop.details["status"], "exited");
        let timeout_gate = dir.path().join("term_timeout_gate");
        fifo(&timeout_gate);
        let timeout = call(
            &exec,
            json!({"command": "exec cat term_timeout_gate", "timeout_ms": 1}),
        )
        .await
        .unwrap();
        assert_eq!(timeout.details["status"], "exited");
        assert_eq!(timeout.details["timed_out"], true);
        manager.shutdown().await;
    }

    #[tokio::test]
    async fn shutdown_and_drop_close_a_descendants_pipe() {
        let dir = TempDir::new().unwrap();
        fifo(&dir.path().join("lifetime"));
        fifo(&dir.path().join("hold"));
        let workspace = Arc::new(WorkspaceToolsConfig::new(dir.path()));
        let gate = WakeGate::new();
        let command = "(exec 3>lifetime; printf x >&3; exec cat hold) & wait";

        let connect = || async {
            let mut pipe = tokio::fs::File::open(dir.path().join("lifetime"))
                .await
                .unwrap();
            assert_eq!(pipe.read_u8().await.unwrap(), b'x');
            pipe
        };

        let exec =
            ExecCommandTool::new(ProcessSessionManager::new(workspace.clone(), gate.clone()));
        call(&exec, json!({"command": command, "background": true}))
            .await
            .unwrap();
        let mut pipe = connect().await;
        drop(exec);
        assert_eq!(pipe.read(&mut [0]).await.unwrap(), 0);

        for shutdown in [true, false] {
            let (callback, mut events) = events();
            let manager = MonitorManager::new(workspace.clone(), gate.clone(), Some(callback));
            let monitor = MonitorTool::new(manager.clone());
            call(
                &monitor,
                json!({"action": "start", "name": "cleanup", "command": command}),
            )
            .await
            .unwrap();
            let mut pipe = connect().await;
            if shutdown {
                manager.shutdown().await;
            }
            drop(monitor);
            drop(manager);
            assert_eq!(pipe.read(&mut [0]).await.unwrap(), 0);
            assert!(events.try_recv().is_err());
        }
    }

    #[tokio::test]
    async fn monitor_batches_stdout_wakes_sleep_and_stops_silently() {
        let dir = TempDir::new().unwrap();
        fifo(&dir.path().join("hold"));
        let gate = WakeGate::new();
        let (callback, mut events) = events();
        let manager = MonitorManager::with_config(
            Arc::new(WorkspaceToolsConfig::new(dir.path())),
            gate.clone(),
            Some(callback),
            MonitorConfig {
                max_active: 1,
                monitor_log_dir: Some("logs".into()),
                ..MonitorConfig::default()
            },
        );
        let tool = MonitorTool::new(manager.clone());
        let [start, stop, list] = MonitorTool::split(manager.clone());
        let sleep = SleepTool::new(gate);
        let (ready, waiting) = oneshot::channel();
        let ready = std::sync::Mutex::new(Some(ready));
        let wait = sleep.execute(
            "sleep".into(),
            json!({"duration_ms": 43_200_000, "reason": "monitor"}),
            CancelToken::new(),
            Arc::new(move |_| ready.lock().unwrap().take().unwrap().send(()).unwrap()),
        );
        let start_monitor = async {
            waiting.await.unwrap();
            call(
                &start,
                json!({
                    "name": "line & monitor",
                    "command": "printf 'one\\ntwo\\n'; printf 'hidden\\n' >&2; exec cat hold",
                }),
            )
            .await
            .unwrap()
        };
        let (wake, monitor) = tokio::join!(wait, start_monitor);
        assert_eq!(
            wake.unwrap().details["wake_reason"],
            "New output from line & monitor."
        );
        let id = &monitor.details["id"];
        let event = events.recv().await.unwrap();
        let BackgroundToolEvent::MonitorLines {
            lines, log_path, ..
        } = &event
        else {
            panic!("expected monitor lines");
        };
        assert_eq!(lines, "one\ntwo");
        assert!(
            format_background_events_xml(std::slice::from_ref(&event))
                .contains("name=\"line &amp; monitor\"")
        );
        assert_eq!(
            call(&list, json!({})).await.unwrap().details["monitors"][0]["id"],
            *id
        );
        assert!(
            call(
                &tool,
                json!({"action": "start", "name": "extra", "command": "true"})
            )
            .await
            .is_err()
        );
        call(&stop, json!({"id": id})).await.unwrap();
        assert!(events.try_recv().is_err());
        assert_eq!(
            call(&tool, json!({"action": "list"}))
                .await
                .unwrap()
                .details["monitors"],
            json!([])
        );
        assert!(log_path.starts_with(dir.path().join("logs")));
        assert!(fs::read_to_string(log_path).unwrap().contains("hidden"));
        call(
            &start,
            json!({"name": "error", "command": "printf 'first\\nlast' >&2; exit 7"}),
        )
        .await
        .unwrap();
        let Some(BackgroundToolEvent::MonitorExited { tail_lines, .. }) = events.recv().await
        else {
            panic!("expected monitor exit");
        };
        assert_eq!(tail_lines, "first\nlast");
        manager.shutdown().await;
    }

    #[tokio::test]
    async fn monitor_reports_exit_flood_and_timeout() {
        let dir = TempDir::new().unwrap();
        fifo(&dir.path().join("hold"));
        let (callback, mut events) = events();
        let tool = MonitorTool::new(MonitorManager::new(
            Arc::new(WorkspaceToolsConfig::new(dir.path())),
            WakeGate::new(),
            Some(callback),
        ));
        let output =
            "i=1; while [ \"$i\" -le 201 ]; do printf 'line%s\\n' \"$i\"; i=$((i+1)); done";
        for (notify, command, expected) in [
            (
                "exit",
                format!("{output}; printf 'stderr\\n' >&2; exit 7"),
                MonitorStopReason::Exited,
            ),
            (
                "lines",
                format!("{output}; exec cat hold"),
                MonitorStopReason::Flood,
            ),
            ("exit", "exec cat hold".into(), MonitorStopReason::Timeout),
        ] {
            let mut args =
                json!({"action": "start", "name": notify, "command": command, "notify": notify});
            if expected == MonitorStopReason::Timeout {
                args["timeout_ms"] = json!(1);
            }
            let started = call(&tool, args).await.unwrap();
            let event = loop {
                match events.recv().await.unwrap() {
                    BackgroundToolEvent::MonitorLines { .. }
                        if expected == MonitorStopReason::Flood => {}
                    event => break event,
                }
            };
            let BackgroundToolEvent::MonitorExited {
                id,
                exit_code,
                reason,
                tail_lines,
                log_path,
                ..
            } = &event
            else {
                panic!("expected monitor exit");
            };
            assert_eq!(*reason, expected);
            assert_eq!(started.details["id"], *id);
            assert_eq!(
                call(&tool, json!({"action": "list"}))
                    .await
                    .unwrap()
                    .details["monitors"],
                json!([])
            );
            if expected == MonitorStopReason::Exited {
                assert_eq!(*exit_code, Some(7));
                assert_eq!(tail_lines.lines().count(), 50);
                assert!(tail_lines.contains("line201"));
                let log = fs::read_to_string(log_path).unwrap();
                assert!(log.contains("line1\n") && log.contains("stderr\n"));
            } else {
                assert_eq!(*exit_code, None);
            }
            if expected == MonitorStopReason::Flood {
                assert!(format_background_events_xml(&[event]).contains("grep --line-buffered"));
            }
        }
    }

    #[tokio::test]
    async fn sequential_modes_background_timeout_wakeup_nonblocking_stdin_and_secure_log_dir() {
        use jimu_agent::ToolExecutionMode;
        use std::os::unix::fs::PermissionsExt;

        let dir = TempDir::new().unwrap();
        let workspace = Arc::new(WorkspaceToolsConfig::new(dir.path()));
        let wake_gate = WakeGate::new();
        let (callback, mut events) = events();
        let proc_mgr = ProcessSessionManager::new(workspace.clone(), wake_gate.clone());
        let mon_mgr = MonitorManager::new(workspace, wake_gate.clone(), Some(callback));
        let exec = ExecCommandTool::new(proc_mgr.clone());
        let stdin = WriteStdinTool::new(proc_mgr.clone());
        let monitor = MonitorTool::new(mon_mgr.clone());
        let sleep_tool = SleepTool::new(wake_gate);

        assert_eq!(exec.execution_mode(), ToolExecutionMode::Sequential);
        assert_eq!(stdin.execution_mode(), ToolExecutionMode::Sequential);
        assert_eq!(monitor.execution_mode(), ToolExecutionMode::Sequential);
        assert_eq!(sleep_tool.execution_mode(), ToolExecutionMode::Sequential);

        // Background command timeout wakes SleepTool without emitting a background callback,
        // and exposes timed_out status via write_stdin.
        let gate = dir.path().join("hold_timeout");
        fifo(&gate);
        let (ready_tx, ready_rx) = oneshot::channel();
        let ready_tx = std::sync::Mutex::new(Some(ready_tx));
        let wait = sleep_tool.execute(
            "wait-timeout".into(),
            json!({"duration_ms": 10_000, "reason": "waiting"}),
            CancelToken::new(),
            Arc::new(move |_| ready_tx.lock().unwrap().take().unwrap().send(()).unwrap()),
        );
        let start = async {
            ready_rx.await.unwrap();
            call(
                &exec,
                json!({
                    "command": "exec cat hold_timeout",
                    "background": true,
                    "timeout_ms": 50,
                }),
            )
            .await
            .unwrap()
        };
        let (woke, started) = tokio::join!(wait, start);
        let woke = woke.unwrap();
        let timeout_id = started.details["session_id"].as_u64().unwrap() as u32;
        assert!(text(&started).contains(&format!("[session_id: {timeout_id}, status: running]")));
        assert_eq!(woke.details["woken_early"], true);
        assert_eq!(woke.details["wake_reason"], "Background command timed out.");
        assert!(events.try_recv().is_err());
        let timed_out = call(&stdin, json!({"session_id": timeout_id}))
            .await
            .unwrap();
        assert_eq!(timed_out.details["timed_out"], true);

        // Non-TTY sessions reject stdin writes but still allow polling and kill.
        let non_tty_fifo = dir.path().join("non_tty_hold");
        fifo(&non_tty_fifo);
        let non_tty = call(
            &exec,
            json!({
                "command": "exec cat non_tty_hold",
                "background": true,
            }),
        )
        .await
        .unwrap();
        let non_tty_id = non_tty.details["session_id"].as_u64().unwrap() as u32;
        let stdin_err = call(&stdin, json!({"session_id": non_tty_id, "chars": "hi\n"}))
            .await
            .unwrap_err();
        assert!(
            stdin_err.contains("tty=true"),
            "expected tty=true guidance, got: {stdin_err}"
        );
        let _ = call(&stdin, json!({"session_id": non_tty_id, "kill": true}))
            .await
            .unwrap();

        // write_stdin with yield_time_ms: 0 must NOT hang when TTY child never reads stdin and buffer fills.
        let block_fifo = dir.path().join("block_stdin");
        fifo(&block_fifo);
        let blocked = call(
            &exec,
            json!({
                "command": "exec cat block_stdin",
                "background": true,
                "tty": true,
            }),
        )
        .await
        .unwrap();
        let blocked_id = blocked.details["session_id"].as_u64().unwrap() as u32;
        let payload = "x".repeat(256 * 1024);
        let write_res = call(
            &stdin,
            json!({
                "session_id": blocked_id,
                "chars": payload,
                "yield_time_ms": 0,
            }),
        )
        .await
        .unwrap();
        assert_eq!(write_res.details["status"], "running");
        assert!(text(&write_res).contains(&format!("[session_id: {blocked_id}, status: running]")));
        let _ = call(&stdin, json!({"session_id": blocked_id, "kill": true}))
            .await
            .unwrap();

        // Default monitor log dir is per-user with 0700 permissions.
        let mon_started = call(
            &monitor,
            json!({"action": "start", "name": "perm-check", "command": "printf hi\\n", "notify": "exit"}),
        )
        .await
        .unwrap();
        let log_path = Path::new(mon_started.details["log_path"].as_str().unwrap());
        let parent = log_path.parent().unwrap();
        let expected_dir_name = format!("agent-monitors-{}", unsafe { libc::geteuid() });
        assert_eq!(
            parent.file_name().unwrap().to_str().unwrap(),
            expected_dir_name
        );
        assert_eq!(
            parent.metadata().unwrap().permissions().mode() & 0o777,
            0o700
        );

        // Non-PTY exec_command must detach into a new session (`setsid`) so interactive
        // subshells (e.g. `zsh -ic`) cannot open `/dev/tty` and grab the parent TUI's
        // foreground process group.
        let detach_res = call(
            &exec,
            json!({
                "command": "ps -o pid=,pgid= -p $$; if (: </dev/tty) 2>/dev/null; then echo HAS_TTY; else echo NO_TTY; fi",
            }),
        )
        .await
        .unwrap();
        assert_eq!(detach_res.details["status"], "exited");
        assert_eq!(detach_res.details["exit_code"], 0);
        let out = text(&detach_res);
        assert!(
            out.contains("NO_TTY"),
            "child still had controlling tty: {out}"
        );
        let cols: Vec<i32> = out
            .lines()
            .next()
            .unwrap_or_default()
            .split_whitespace()
            .filter_map(|part| part.parse::<i32>().ok())
            .collect();
        assert_eq!(cols.len(), 2, "unexpected ps output: {out}");
        assert_eq!(cols[0], cols[1]);

        proc_mgr.shutdown().await;
        mon_mgr.shutdown().await;
    }

    #[tokio::test]
    async fn yielded_and_background_commands_are_pull_only_and_wake_sleep() {
        let dir = TempDir::new().unwrap();
        let workspace = Arc::new(WorkspaceToolsConfig::new(dir.path()));
        let wake_gate = WakeGate::new();
        let manager = ProcessSessionManager::new(workspace, wake_gate.clone());
        let exec = ExecCommandTool::new(manager.clone());
        let stdin = WriteStdinTool::new(manager.clone());
        let sleep = SleepTool::new(wake_gate);

        // 1. Passively yielded command (background=false) wakes sleep on exit and lets
        //    write_stdin poll the final output and exit code.
        let yield_gate = dir.path().join("yield_gate");
        fifo(&yield_gate);
        let yielded = call(
            &exec,
            json!({
                "command": "cat yield_gate >/dev/null; printf 'yielded-ok'",
                "yield_time_ms": 0,
            }),
        )
        .await
        .unwrap();
        let yielded_id = yielded.details["session_id"].as_u64().unwrap() as u32;
        assert!(
            text(&yielded).contains("Running in the background"),
            "yielded status line should guide write_stdin polling: {}",
            text(&yielded)
        );
        let (ready_tx, ready_rx) = oneshot::channel();
        let ready_tx = std::sync::Mutex::new(Some(ready_tx));
        let wait = sleep.execute(
            "wait-yield".into(),
            json!({"duration_ms": 10_000, "reason": "waiting"}),
            CancelToken::new(),
            Arc::new(move |_| ready_tx.lock().unwrap().take().unwrap().send(()).unwrap()),
        );
        let release = async {
            ready_rx.await.unwrap();
            fs::write(&yield_gate, b"go\n").unwrap();
        };
        let (wake, ()) = tokio::join!(wait, release);
        let wake = wake.unwrap();
        assert_eq!(wake.details["woken_early"], true);
        assert_eq!(wake.details["wake_reason"], "Background command finished.");
        let polled = call(&stdin, json!({"session_id": yielded_id}))
            .await
            .unwrap();
        assert_eq!(polled.details["status"], "exited");
        assert_eq!(polled.details["exit_code"], 0);
        assert_eq!(text(&polled), "yielded-ok");

        // 2. Passively yielded command hitting hard timeout wakes sleep and reports timed_out via write_stdin.
        let timeout_gate = dir.path().join("yield_timeout_gate");
        fifo(&timeout_gate);
        let (ready_tx, ready_rx) = oneshot::channel();
        let ready_tx = std::sync::Mutex::new(Some(ready_tx));
        let wait_timeout = sleep.execute(
            "wait-yield-timeout".into(),
            json!({"duration_ms": 10_000, "reason": "waiting-timeout"}),
            CancelToken::new(),
            Arc::new(move |_| ready_tx.lock().unwrap().take().unwrap().send(()).unwrap()),
        );
        let start_timeout = async {
            ready_rx.await.unwrap();
            call(
                &exec,
                json!({
                    "command": "exec cat yield_timeout_gate",
                    "yield_time_ms": 0,
                    "timeout_ms": 50,
                }),
            )
            .await
            .unwrap()
        };
        let (wake_to, yielded_to) = tokio::join!(wait_timeout, start_timeout);
        let yielded_to_id = yielded_to.details["session_id"].as_u64().unwrap() as u32;
        assert_eq!(wake_to.unwrap().details["woken_early"], true);
        let polled_to = call(&stdin, json!({"session_id": yielded_to_id}))
            .await
            .unwrap();
        assert_eq!(polled_to.details["timed_out"], true);

        // 3. Explicit background=true with TTY allows interactive stdin and returns final output cleanly.
        let bg = call(
            &exec,
            json!({
                "command": "IFS= read -r line; printf 'done:%s' \"$line\"",
                "background": true,
                "tty": true,
            }),
        )
        .await
        .unwrap();
        let bg_id = bg.details["session_id"].as_u64().unwrap() as u32;
        let consumed = call(
            &stdin,
            json!({
                "session_id": bg_id,
                "chars": "ok\n",
                "yield_time_ms": 10_000,
            }),
        )
        .await
        .unwrap();
        assert_eq!(consumed.details["status"], "exited");
        assert_eq!(consumed.details["exit_code"], 0);
        assert!(text(&consumed).contains("done:ok"), "{}", text(&consumed));

        manager.shutdown().await;
    }

    #[tokio::test]
    async fn user_can_manually_background_running_foreground_and_polling_commands() {
        let dir = TempDir::new().unwrap();
        let workspace = Arc::new(WorkspaceToolsConfig::new(dir.path()));
        let gate = dir.path().join("manual_bg_gate");
        fifo(&gate);

        let manager = ProcessSessionManager::new(workspace, WakeGate::new());
        let exec = ExecCommandTool::new(manager.clone());
        let stdin = WriteStdinTool::new(manager.clone());

        // 1. Start a foreground command blocked on a FIFO; signal background_foreground() once
        //    its first chunk arrives so exec_command yields immediately without killing it.
        let (started_tx, started_rx) = oneshot::channel();
        let started_tx = std::sync::Mutex::new(Some(started_tx));
        let fg_call = exec.execute(
            "manual-bg".into(),
            json!({
                "command": "printf 'ready\\n'; cat manual_bg_gate >/dev/null; printf 'finished'",
                "yield_time_ms": 60_000,
            }),
            CancelToken::new(),
            Arc::new(move |chunk| {
                if text(&chunk).contains("ready")
                    && let Some(tx) = started_tx.lock().unwrap().take()
                {
                    let _ = tx.send(());
                }
            }),
        );
        let trigger = async {
            started_rx.await.unwrap();
            let running = manager.list_running();
            assert_eq!(running.len(), 1);
            assert!(!running[0].backgrounded);
            manager.background_foreground()
        };
        let (fg_res, moved_ids) = tokio::join!(fg_call, trigger);
        let fg_res = fg_res.unwrap();
        let id = fg_res.details["session_id"].as_u64().unwrap() as u32;
        assert_eq!(moved_ids, vec![id]);
        assert_eq!(fg_res.details["status"], "running");
        assert_eq!(fg_res.details["backgrounded_by_user"], true);
        assert!(
            text(&fg_res).contains("Moved to the background by the user"),
            "tool result should inform the model of user backgrounding: {}",
            text(&fg_res)
        );
        let running = manager.list_running();
        assert_eq!(running.len(), 1);
        assert!(running[0].backgrounded);

        // 2. A blocking write_stdin poll also yields immediately when move_to_background() is called.
        let poll_handle = tokio::spawn({
            let stdin = stdin.clone();
            async move {
                call(&stdin, json!({"session_id": id, "yield_time_ms": 60_000}))
                    .await
                    .unwrap()
            }
        });
        while !manager.move_to_background(id) {
            tokio::task::yield_now().await;
        }
        let interrupted_poll = poll_handle.await.unwrap();
        assert_eq!(interrupted_poll.details["status"], "running");
        assert_eq!(interrupted_poll.details["backgrounded_by_user"], true);

        // 3. The command is still alive and finishes cleanly once unblocked.
        fs::write(&gate, b"go\n").unwrap();
        let mut final_output = String::new();
        let mut final_res = call(&stdin, json!({"session_id": id, "yield_time_ms": 60_000}))
            .await
            .unwrap();
        final_output.push_str(text(&final_res));
        while final_res.details["status"] == "running" {
            final_res = call(&stdin, json!({"session_id": id, "yield_time_ms": 60_000}))
                .await
                .unwrap();
            final_output.push_str(text(&final_res));
        }
        assert_eq!(final_res.details["status"], "exited");
        assert_eq!(final_res.details["exit_code"], 0);
        assert!(final_output.contains("finished"), "{final_output:?}");

        manager.shutdown().await;
    }
}
