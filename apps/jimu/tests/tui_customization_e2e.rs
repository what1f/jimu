#![cfg(feature = "tui")]

use jimu::{
    config::{ConfigLoader, StatusLineConfig},
    session::should_enable_deferred_gateway,
    tools::ToolSelection,
    tui::status_line::{
        ModelTokenUsage, StatusLinePerformance, StatusLineRunner, StatusLineSnapshot,
        parse_ansi_lines, run_command_once,
    },
    tui::themes::discover_custom_themes,
};
use ratatui::style::{Color, Modifier};
use std::{fs, path::Path, sync::Arc, time::Duration};
use tempfile::tempdir;
use tokio::sync::Notify;

fn sample_snapshot(cwd: &Path) -> StatusLineSnapshot {
    StatusLineSnapshot {
        version: "0.1.0".into(),
        session_id: "sess-123".into(),
        transcript_path: cwd.join("sess-123.jsonl").to_string_lossy().into_owned(),
        model_id: "gpt-5.4".into(),
        model_display_name: "GPT-5.4".into(),
        current_dir: cwd.to_string_lossy().into_owned(),
        project_dir: cwd.to_string_lossy().into_owned(),
        git_branch: "main".into(),
        context_window_size: 200_000,
        used_percentage: 12.34,
        input_tokens: 1_200,
        output_tokens: 340,
        cache_read_input_tokens: 800,
        cache_creation_input_tokens: 100,
        total_input_tokens: 12_000,
        total_output_tokens: 3_400,
        total_cache_read_input_tokens: 8_000,
        total_cache_creation_input_tokens: 1_000,
        usage_by_model: vec![ModelTokenUsage {
            model_id: "gpt-5.4".into(),
            input_tokens: 12_000,
            output_tokens: 3_400,
            cache_read_input_tokens: 8_000,
            cache_creation_input_tokens: 1_000,
        }],
        total_cost_usd: 0.0125,
        total_duration_ms: 4_200,
        total_api_duration_ms: 2_150,
        performance: StatusLinePerformance {
            ttft_ms: Some(420),
            tps: Some(82.36),
            api_duration_ms: Some(2_150),
            output_tokens: 340,
            avg_ttft_ms: Some(450),
            avg_tps: Some(79.14),
            requests: 2,
        },
        effort: "high".into(),
        fast_mode: true,
        permission_mode: "acceptEdits".into(),
        running: false,
        terminal_width: 120,
    }
}

#[tokio::test]
async fn status_line_stdin_json_ansi_parsing_and_timeout_pgid_cleanup() {
    let dir = tempdir().expect("tempdir");
    let snap = sample_snapshot(dir.path());
    let payload = snap.to_json();
    assert_eq!(payload["terminal_width"], 120);
    assert_eq!(payload["model"]["id"], "gpt-5.4");
    assert_eq!(payload["git_branch"], "main");
    assert_eq!(payload["context_window"]["used_percentage"], 12.3);
    assert_eq!(payload["context_window"]["total_input_tokens"], 12_000);
    assert_eq!(payload["total_usage"]["cache_read_input_tokens"], 8_000);
    assert_eq!(payload["usage_by_model"][0]["model_id"], "gpt-5.4");
    assert_eq!(payload["cost"]["total_api_duration_ms"], 2_150);
    assert_eq!(payload["performance"]["ttft_ms"], 420);
    assert_eq!(payload["performance"]["tps"], 82.4);
    assert_eq!(payload["performance"]["api_duration_ms"], 2_150);
    assert_eq!(payload["performance"]["output_tokens"], 340);
    assert_eq!(payload["performance"]["avg_ttft_ms"], 450);
    assert_eq!(payload["performance"]["avg_tps"], 79.1);
    assert_eq!(payload["performance"]["requests"], 2);
    assert_eq!(payload["fast_mode"], true);

    // 1. Direct ANSI + stdin JSON command execution (verifies TrueColor, 256-color, bold, OSC strip).
    let cmd = r#"input=$(cat); case "$input" in *'"display_name":"GPT-5.4"'*'"git_branch":"main"'*) printf '\033]8;;https://example.com\007\033[1;38;2;12;34;56mGPT-5.4\033[0m \033[38;5;208mmain\033[0m\033]8;;\007\n' ;; *) echo "BAD_JSON"; exit 1 ;; esac"#;
    let lines = run_command_once(cmd, &Default::default(), dir.path(), &payload, 2_000)
        .await
        .expect("status_line command should succeed");
    assert_eq!(lines.len(), 1);
    let rendered_text: String = lines[0].spans.iter().map(|s| s.content.as_ref()).collect();
    assert_eq!(rendered_text, "GPT-5.4 main");
    assert_eq!(lines[0].spans[0].style.fg, Some(Color::Rgb(12, 34, 56)));
    assert!(
        lines[0].spans[0]
            .style
            .add_modifier
            .contains(Modifier::BOLD)
    );
    let branch_span = lines[0]
        .spans
        .iter()
        .find(|s| s.content.as_ref() == "main")
        .expect("branch span");
    assert_eq!(branch_span.style.fg, Some(Color::Indexed(208)));

    // 2. Async StatusLineRunner updates cache, invokes redraw callback, and clears cache when the
    //    command succeeds with empty / whitespace-only output.
    let output_file = dir.path().join("status.txt");
    fs::write(&output_file, "\x1b[32mREADY\x1b[0m\n").unwrap();
    let updated = Arc::new(Notify::new());
    let updated_cb = Arc::clone(&updated);
    let runner = StatusLineRunner::spawn(
        StatusLineConfig {
            command: format!("cat '{}'", output_file.display()),
            refresh_ms: None,
            timeout_ms: Some(2_000),
        },
        Default::default(),
        dir.path().to_path_buf(),
        Arc::new(move || updated_cb.notify_one()),
    );
    runner.update_snapshot(snap.clone());
    tokio::time::timeout(Duration::from_secs(3), updated.notified())
        .await
        .expect("runner should notify on first render");
    let cached = runner.current_lines().expect("cached status lines");
    assert_eq!(cached.len(), 1);
    assert_eq!(cached[0].spans[0].content.as_ref(), "READY");
    assert_eq!(cached[0].spans[0].style.fg, Some(Color::Green));

    // Overwrite with whitespace-only output and push a new snapshot -> cache must clear to None.
    fs::write(&output_file, "   \t\n\n").unwrap();
    let mut snap2 = snap;
    snap2.git_branch = "feature".into();
    runner.update_snapshot(snap2);
    tokio::time::timeout(Duration::from_secs(3), updated.notified())
        .await
        .expect("runner should notify when clearing cache on empty output");
    assert!(
        runner.current_lines().is_none(),
        "blank status_line output should clear stale cache"
    );
    drop(runner);

    // 3. Process-group cleanup on BOTH timeout AND normal exit (background grandchild).
    #[cfg(unix)]
    {
        use std::io::Read as _;

        // Helper: create a temporary FIFO and spawn a blocking reader that waits for the
        // grandchild's 1-byte ready marker and then blocks until EOF (kernel closes the fd the
        // instant SIGKILL terminates the grandchild — zero sleep polling).
        let spawn_fifo_watcher = |fifo: &Path| {
            let fifo_c = std::ffi::CString::new(fifo.to_string_lossy().as_bytes()).unwrap();
            // SAFETY: valid NUL-terminated path for creating a temporary FIFO in tempdir.
            assert_eq!(unsafe { libc::mkfifo(fifo_c.as_ptr(), 0o600) }, 0);
            let fifo_path = fifo.to_path_buf();
            tokio::task::spawn_blocking(move || {
                let mut f = fs::File::open(&fifo_path)?;
                let mut buf = Vec::new();
                f.read_to_end(&mut buf)?;
                Ok::<Vec<u8>, std::io::Error>(buf)
            })
        };

        // 3a. Timeout path: grandchild writes 'a' to FIFO and sleeps 30s; timeout kills -pgid,
        //     closing the grandchild's FIFO write end immediately.
        let timeout_fifo = dir.path().join("timeout.fifo");
        let timeout_watcher = spawn_fifo_watcher(&timeout_fifo);
        let slow_cmd = format!(
            "(printf 'a' >&3; exec sleep 30) </dev/null >/dev/null 2>&1 3>'{}' & wait",
            timeout_fifo.display(),
        );
        let err = run_command_once(&slow_cmd, &Default::default(), dir.path(), &payload, 400)
            .await
            .expect_err("slow status_line command should time out");
        assert!(err.contains("timed out"), "unexpected error: {err}");
        let timeout_bytes = tokio::time::timeout(Duration::from_secs(2), timeout_watcher)
            .await
            .expect("grandchild must be killed on timeout (FIFO EOF)")
            .expect("FIFO watcher join")
            .expect("FIFO watcher read");
        assert_eq!(
            timeout_bytes, b"a",
            "grandchild should have started before timeout"
        );

        // 3b. Normal-exit path: script waits via a ready FIFO until the detached background
        //     grandchild is live and holding `normal_fifo` open, then prints OK and exits 0.
        let normal_fifo = dir.path().join("normal.fifo");
        let ready_fifo = dir.path().join("normal-ready.fifo");
        let ready_c = std::ffi::CString::new(ready_fifo.to_string_lossy().as_bytes()).unwrap();
        // SAFETY: valid NUL-terminated path for creating a temporary FIFO in tempdir.
        assert_eq!(unsafe { libc::mkfifo(ready_c.as_ptr(), 0o600) }, 0);
        let normal_watcher = spawn_fifo_watcher(&normal_fifo);
        let normal_cmd = format!(
            "(printf 'a' >&3; printf 'r\\n' > '{}'; exec sleep 30) </dev/null >/dev/null 2>&1 3>'{}' & read _ < '{}'; printf 'OK\\n'",
            ready_fifo.display(),
            normal_fifo.display(),
            ready_fifo.display(),
        );
        let ok_lines = run_command_once(
            &normal_cmd,
            &Default::default(),
            dir.path(),
            &payload,
            2_000,
        )
        .await
        .expect("normal status_line command should succeed");
        assert_eq!(ok_lines.len(), 1);
        assert_eq!(ok_lines[0].spans[0].content.as_ref(), "OK");
        let normal_bytes = tokio::time::timeout(Duration::from_secs(2), normal_watcher)
            .await
            .expect("background grandchild must be killed on normal exit (FIFO EOF)")
            .expect("FIFO watcher join")
            .expect("FIFO watcher read");
        assert_eq!(
            normal_bytes, b"a",
            "background grandchild should have started before normal exit killed -pgid"
        );
    }

    // 4. Verify vte-based ANSI parser strips non-SGR CSI cleanly and NEVER panics on malformed
    //    or incomplete ESC sequences followed immediately by multi-byte UTF-8 text.
    let parsed = parse_ansi_lines("\x1b[2K\x1b[4;91merr\x1b[0m\r\n");
    assert_eq!(parsed.len(), 1);
    assert_eq!(parsed[0].spans[0].content.as_ref(), "err");
    assert_eq!(parsed[0].spans[0].style.fg, Some(Color::LightRed));
    assert!(
        parsed[0].spans[0]
            .style
            .add_modifier
            .contains(Modifier::UNDERLINED)
    );

    for malformed in ["\x1b(中文", "\x1b[31中文", "\x1b中文"] {
        let _ = parse_ansi_lines(malformed);
        let surrounded = format!("前缀{malformed}\x1b[0m正常中文");
        let lines = parse_ansi_lines(&surrounded);
        let combined: String = lines
            .iter()
            .flat_map(|l| l.spans.iter())
            .map(|s| s.content.as_ref())
            .collect();
        assert!(
            combined.contains("前缀") && combined.contains("正常中文"),
            "normal text around malformed ESC {malformed:?} must be preserved, got {combined:?}"
        );
    }
    let cjk_styled = parse_ansi_lines("\x1b(B\x1b[32m状态正常\x1b[0m");
    assert_eq!(cjk_styled.len(), 1);
    assert_eq!(cjk_styled[0].spans[0].content.as_ref(), "状态正常");
    assert_eq!(cjk_styled[0].spans[0].style.fg, Some(Color::Green));
}

#[test]
fn custom_theme_discovery_project_overrides_user_and_skips_invalid_json() {
    let home = tempdir().expect("home tempdir");
    let cwd = tempdir().expect("cwd tempdir");

    let user_themes = home.path().join("themes");
    let project_themes = cwd.path().join(".jimu").join("themes");
    fs::create_dir_all(&user_themes).unwrap();
    fs::create_dir_all(&project_themes).unwrap();

    fs::write(
        user_themes.join("ocean.json"),
        r##"{"base":"dark","colors":{"accent":"#112233","bg":"#010203"}}"##,
    )
    .unwrap();
    fs::write(
        user_themes.join("user-only.json"),
        r##"{"base":"light","colors":{"fg":"#222222"}}"##,
    )
    .unwrap();
    fs::write(user_themes.join("broken.json"), r#"{ not valid json"#).unwrap();

    // Project theme overrides user theme with matching name (case-insensitive).
    fs::write(
        project_themes.join("Ocean.json"),
        r##"{"base":"dark","colors":{"accent":"#abcdef"}}"##,
    )
    .unwrap();

    let (themes, warnings) = discover_custom_themes(home.path(), cwd.path());
    assert_eq!(
        warnings.len(),
        1,
        "expected 1 warning for broken.json: {warnings:?}"
    );
    assert!(warnings[0].contains("broken.json"));
    assert!(themes.contains_key("user-only"));
    assert!(
        !themes.contains_key("ocean"),
        "case-insensitive collision should be replaced"
    );
    let ocean = themes.get("Ocean").expect("project Ocean theme");
    assert_eq!(
        ocean.colors.get("accent").map(String::as_str),
        Some("#abcdef")
    );

    // Settings accepts custom theme names, status_line, show_header, command_tools, and hooks.
    fs::write(
        home.path().join("settings.json"),
        r#"{
            "tui": {"theme": "Ocean",
            "show_header": true,
            "status_line": { "command": "echo hi", "refresh_ms": 2000, "timeout_ms": 1000 }},
            "command_tools": {
                "ping_cmd": { "command": "echo pong", "description": "Ping command tool" }
            },
            "hooks": {
                "Stop": [{ "hooks": [{ "type": "command", "command": "true" }] }]
            }
        }"#,
    )
    .unwrap();
    let settings = ConfigLoader::default().resolve(home.path(), cwd.path());
    let settings_warnings = &settings.warnings;
    assert!(
        settings_warnings.is_empty(),
        "unexpected warnings: {settings_warnings:?}"
    );
    assert_eq!(settings.tui.theme.as_deref(), Some("Ocean"));
    assert!(settings.tui.show_header);
    assert_eq!(
        settings.tui.status_line,
        Some(StatusLineConfig {
            command: "echo hi".into(),
            refresh_ms: Some(2000),
            timeout_ms: Some(1000),
        })
    );
    assert!(settings.command_tools.contains_key("ping_cmd"));
    assert_eq!(settings.hooks.handler_count(), 1);
    assert!(should_enable_deferred_gateway(
        &ToolSelection::none(),
        !settings.command_tools.is_empty(),
        false,
    ));
    assert!(!should_enable_deferred_gateway(
        &ToolSelection::none(),
        false,
        false,
    ));
}
