#[cfg(all(unix, feature = "tui"))]
mod config_fixture;
#[cfg(all(unix, feature = "tui"))]
#[path = "config_fixture/model.rs"]
mod model_fixture;
use jimu::{
    config::{ConfigLoader, SettingsSource, save_preference},
    core::trust,
};
use serde_json::{Value, json};
use std::{fs, path::Path};

fn write_json(path: &Path, value: &Value) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, value.to_string()).unwrap();
}

#[test]
fn layers_filter_merge_resources_and_save_only_the_changed_preference() {
    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path().canonicalize().unwrap();
    let home = base.join("home");
    let root = base.join("project");
    let project = root.join(".jimu");
    let overlay = root.join("overrides/settings.json");
    let user = json!({"model":"user","custom":{"keep":1},
        "command_tools":{"user_tool":{"command":"echo user","description":"user tool"}},
        "hooks":{"Stop":[{"hooks":[{"type":"command","command":"true"}]}]},
        "instructions":{"files":["user.md"]},"skills":{"dirs":["user-skills"]},
        "tui":{"theme":"light","show_header":true,"tree_show_all":true,"status_line":{"command":"user"}}});
    let shared = json!({"model":"project","tools":["+monitor"],
        "command_tools":{"proj_tool":{"command":"echo proj","description":"proj tool"}},
        "instructions":{"files":["project.md"]},"skills":{"dirs":["project-skills"]},
        "tui":{"theme":"blocked","show_header":false,"tree_show_all":false,"status_line":{"command":"blocked"}}});
    let local = json!({"model":"local","tools":["-exec"],
        "command_tools":{"proj_tool":null},
        "instructions":{"files":["-project.md"]},"skills":{"dirs":["-project-skills"]},
        "tui":{"theme":"dark","show_header":false,"tree_show_all":false,"status_line":{"command":"local"}}});
    write_json(&home.join("settings.json"), &user);
    write_json(&project.join("settings.json"), &shared);
    write_json(&project.join("settings.local.json"), &local);
    write_json(
        &overlay,
        &json!({"model":"file",
        "command_tools":{"extra_tool":{"command":"echo extra","description":"extra tool"}},
        "instructions":{"files":["extra.md"]},"skills":{"dirs":["extra-skills"]},
        "tui":{"theme":"terminal","show_header":true,"tree_show_all":true,"status_line":{"command":"overlay"}}}),
    );

    let mut loader = ConfigLoader {
        trust_project: true,
        ..Default::default()
    };
    for (sources, model) in [
        ("user", "user"),
        ("project", "project"),
        ("local", "local"),
        ("user,project", "project"),
        ("user,project,local", "local"),
    ] {
        loader.setting_sources = Some(sources.split(',').map(String::from).collect());
        let cfg = loader.resolve(&home, &root);
        assert_eq!(cfg.model.as_deref(), Some(model));
        if sources == "user,project" {
            assert_eq!(cfg.tui.theme.as_deref(), Some("light"));
            assert!(cfg.tui.show_header);
            assert!(cfg.tui.tree_show_all);
            assert_eq!(cfg.tui.status_line.unwrap().command, "user");
            assert!(
                cfg.warnings
                    .iter()
                    .any(|w| w.contains("project settings cannot set tui"))
            );
            assert!(cfg.tools.is_enabled("monitor") && cfg.tools.is_enabled("exec"));
            assert!(cfg.command_tools.contains_key("proj_tool"));
            assert_eq!(cfg.hooks.stop.len(), 1);
            assert!(
                cfg.instructions
                    .extra_files
                    .contains(&project.join("project.md"))
            );
            assert!(cfg.skill_dirs.contains(&project.join("project-skills")));
        }
    }
    let cfg = loader.resolve(&home, &root);
    assert_eq!(cfg.tui.theme.as_deref(), Some("dark"));
    assert!(!cfg.tui.show_header);
    assert!(!cfg.tui.tree_show_all);
    assert_eq!(cfg.tui.status_line.unwrap().command, "local");
    assert!(cfg.tools.is_enabled("monitor") && !cfg.tools.is_enabled("exec"));

    loader
        .settings
        .push(SettingsSource::File("overrides/settings.json".into()));
    let cfg = loader.resolve(&home, &root);
    assert_eq!(cfg.model.as_deref(), Some("file"));
    assert_eq!(cfg.tui.theme.as_deref(), Some("terminal"));
    assert!(cfg.tui.show_header);
    assert!(cfg.tui.tree_show_all);
    assert_eq!(cfg.tui.status_line.unwrap().command, "overlay");
    let dir = overlay.parent().unwrap();
    let tool_names: Vec<&str> = cfg.command_tools.keys().map(String::as_str).collect();
    assert_eq!(tool_names, ["extra_tool", "user_tool"]);
    assert_eq!(
        cfg.instructions.extra_files,
        [home.join("user.md"), dir.join("extra.md")]
    );
    assert_eq!(
        cfg.skill_dirs,
        [home.join("user-skills"), dir.join("extra-skills")]
    );

    loader
        .settings
        .push(SettingsSource::Inline(Ok(serde_json::from_value(
            json!({"model":"inline","skills":{"dirs":["inline-skills"]}}),
        )
        .unwrap())));
    let cfg = loader.resolve(&home, &root);
    assert_eq!(cfg.model.as_deref(), Some("inline"));
    assert_eq!(cfg.skill_dirs.last(), Some(&root.join("inline-skills")));
    loader.flags.insert("model".into(), json!("cli"));
    assert_eq!(loader.resolve(&home, &root).model.as_deref(), Some("cli"));

    save_preference(&home, Some("tui"), "theme", "auto").unwrap();
    let mut expected = user;
    expected["tui"]["theme"] = json!("auto");
    for (file, value) in [
        (home.join("settings.json"), expected),
        (project.join("settings.json"), shared),
        (project.join("settings.local.json"), local),
    ] {
        assert_eq!(
            serde_json::from_slice::<Value>(&fs::read(file).unwrap()).unwrap(),
            value
        );
    }
}

#[cfg(unix)]
#[test]
fn remembered_project_matches_symlink_and_is_private() {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("project");
    let alias = tmp.path().join("alias");
    let home = tmp.path().join("home");
    fs::create_dir(&root).unwrap();
    symlink(&root, &alias).unwrap();
    trust::remember(&home, &alias).unwrap();
    assert!(trust::is_trusted(&home, &alias).unwrap());
    assert!(trust::is_trusted(&home, &root).unwrap());
    let file = home.join("trusted_projects.json");
    assert_eq!(
        fs::metadata(&file).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(
        serde_json::from_slice::<Value>(&fs::read(file).unwrap()).unwrap(),
        json!([root.canonicalize().unwrap()])
    );
}

#[cfg(all(unix, feature = "tui"))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tui_trust_choices_load_project_settings_and_report_resumable_args() {
    use base64::{Engine, engine::general_purpose::STANDARD};
    use model_fixture::{ModelFixture, text, tool};
    use std::{fs, process::Command};
    let home = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let cwd = workspace.path().canonicalize().unwrap();
    fs::create_dir(cwd.join(".jimu")).unwrap();
    fs::write(
        cwd.join(".jimu/settings.json"),
        r#"{"system_prompt":"TRUSTED_PROJECT_PROMPT"}"#,
    )
    .unwrap();
    let probe = r#"printf 'ENV-%s-%s-%s-%s-%s' "$JIMU_INHERITED" "$JIMU_LAYER" "$JIMU_TRIAL" "${JIMU_REMOVED-unset}" "${OSC7577_TOKEN-unset}""#;
    let expected_env = "ENV-process-settings-ok-unset-unset";
    fs::write(cwd.join("extra.json"), json!({
        "permission_mode":"bypassPermissions",
        "env":{"JIMU_LAYER":"settings","JIMU_TRIAL":"settings","JIMU_REMOVED":null,"OSC7577_TOKEN":"ignored"},
        "tui":{"status_line":{"command":format!("printf STATUS-; {probe}")}}
    }).to_string()).unwrap();
    for (answer, trusted) in [(Some("n"), false), (Some("y"), true), (None, true)] {
        let model = ModelFixture::start(vec![
            tool("probe", "exec_command", json!({"command":probe})),
            text("fixture reply"),
        ])
        .await;
        let mut cmd = Command::new("sh");
        cmd.args([
            "-c",
            r#"stty rows 35 cols 120 && exec "$@""#,
            "fixture",
            env!("CARGO_BIN_EXE_jimu"),
        ])
        .args([
            "--cwd",
            cwd.to_str().unwrap(),
            "--jimu-home",
            home.path().to_str().unwrap(),
            "--settings",
            "extra.json",
            "--setting-sources",
            "project",
            "-e",
            "JIMU_TRIAL=ok",
            "--provider",
            "openai",
            "-m",
            "test-model",
            "--api",
            "openai-completions",
            "--base-url",
            &model.url,
        ])
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap())
        .env("HOME", home.path())
        .env("JIMU_INHERITED", "process")
        .env("JIMU_LAYER", "process")
        .env("JIMU_REMOVED", "process")
        .env("TERM", "xterm-256color")
        .env("LC_ALL", "C")
        .env("NO_PROXY", "*")
        .env("OSC7577_TOKEN", "fixture")
        .env("OPENAI_API_KEY", "fixture");
        if answer.is_none() {
            cmd.args([
                "--trust-project",
                "--tools",
                "-monitor,+monitor",
                "--settings",
                "{\n  \"fast\":true\n}",
                "--fast=off",
            ]);
        } else {
            cmd.arg("--no-session");
        }
        cmd.arg("hello");
        let mut terminal = rexpect::session::spawn_command(cmd, None).unwrap();
        if let Some(answer) = answer {
            let prompt = terminal.exp_string("[y/N]").unwrap();
            assert!(prompt.contains(".jimu/settings.json"));
            terminal.send_line(answer).unwrap();
        }
        // Answer the cursor-position query until the terminal receives the resume report.
        let mut startup_output = String::new();
        loop {
            let (output, query) = terminal.exp_regex(r"\x1b(?:\[6n|\]7577;)").unwrap();
            startup_output.push_str(&output);
            if query.ends_with("7577;") {
                break;
            }
            terminal.send("\x1b[1;1R").unwrap();
            terminal.flush().unwrap();
        }
        let (_, field) = terminal.exp_regex("argv=[A-Za-z0-9+/=,]+:").unwrap();
        let argv: Vec<_> = field[5..field.len() - 1]
            .split(',')
            .map(|s| String::from_utf8(STANDARD.decode(s).unwrap()).unwrap())
            .collect();
        for (flag, value) in [
            ("--settings", cwd.join("extra.json").to_str().unwrap()),
            ("--setting-sources", "project"),
            ("-e", "JIMU_TRIAL=ok"),
        ] {
            assert!(
                argv.windows(2).any(|args| args == [flag, value]),
                "{argv:?}"
            );
        }
        if answer.is_none() {
            assert!(
                argv.windows(2)
                    .any(|args| args == ["--tools", "-monitor,+monitor"])
            );
            assert!(
                argv.windows(2)
                    .any(|args| args == ["--settings", r#"{"fast":true}"#])
            );
            assert!(argv.windows(2).any(|args| args == ["--fast", "off"]));
        }
        assert_eq!(
            argv.iter().any(|arg| arg == "--trust-project"),
            answer.is_none()
        );
        if answer.is_none() {
            let resume_pair = argv
                .windows(2)
                .find(|args| args[0] == "--resume")
                .unwrap_or_else(|| panic!("expected --resume <id> in OSC 7577 argv: {argv:?}"));
            assert!(
                !resume_pair[1].contains('/') && !resume_pair[1].ends_with(".jsonl"),
                "expected session id rather than jsonl path: {argv:?}"
            );
        } else {
            assert!(argv.iter().any(|arg| arg == "--no-session"), "{argv:?}");
        }
        let status = format!("STATUS-{expected_env}");
        if !startup_output.contains(&status) {
            terminal.exp_string(&status).unwrap();
        }
        let requests = model.finish().await;
        assert!(
            requests[1]["messages"]
                .as_array()
                .unwrap()
                .iter()
                .any(|message| message["role"] == "tool"
                    && message["content"]
                        .as_str()
                        .is_some_and(|s| s.contains(expected_env)))
        );
        config_fixture::assert_default_tools(&requests[0]["tools"]);
        assert_eq!(
            requests[0]["messages"][0]["content"]
                .as_str()
                .unwrap()
                .contains("TRUSTED_PROJECT_PROMPT"),
            trusted
        );
        assert_eq!(
            jimu::core::trust::is_trusted(home.path(), &cwd).unwrap(),
            trusted
        );
        terminal
            .process
            .signal(rexpect::process::Signal::SIGTERM)
            .unwrap();
        terminal.process.wait().unwrap();
    }
}

#[test]
fn default_thinking_is_high_provider_headers_merge_and_session_rename_persists() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let cwd = tmp.path().join("work");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&cwd).unwrap();

    // 1. Default thinking level is High.
    let loaded = ConfigLoader::default().resolve(&home, &cwd);
    assert_eq!(loaded.thinking, jimu_ai::ThinkingLevel::High);

    // 2. providers.json provider-level and model-level headers merge onto resolved models.
    write_json(
        &home.join("providers.json"),
        &json!({
            "custom-gw": {
                "api": "anthropic-messages",
                "base_url": "https://gw.example.com/v1",
                "headers": {
                    "x-tenant": "team-a",
                    "x-shared": "from-provider"
                },
                "models": [
                    {
                        "id": "claude-sonnet-4-6",
                        "headers": {
                            "x-shared": "from-model",
                            "x-model-tag": "sonnet"
                        }
                    }
                ]
            }
        }),
    );
    let store = jimu::providers::ProviderStore::new(jimu::providers::ProviderStoreConfig {
        env: loaded.env.clone(),
        settings_model: None,
        jimu_home: home.clone(),
        provider: None,
        model: None,
        api: None,
        base_url: None,
        api_key_env: None,
        context_window: None,
        max_output_tokens: None,
        provider_override: false,
    });
    let model = store.model("custom-gw", "claude-sonnet-4-6");
    let header_value = |name: &str| {
        model
            .headers
            .iter()
            .rev()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    };
    assert_eq!(header_value("x-tenant"), Some("team-a"));
    assert_eq!(header_value("x-shared"), Some("from-model"));
    assert_eq!(header_value("x-model-tag"), Some("sonnet"));

    // 3. Session rename persists title into .meta.json without clobbering existing fields.
    let sessions_dir = home.join("sessions");
    fs::create_dir_all(&sessions_dir).unwrap();
    let session_id = "01a259ec-ec89-7000-8000-000000000001";
    let transcript = sessions_dir.join(format!("{session_id}.jsonl"));
    let meta_path = sessions_dir.join(format!("{session_id}.meta.json"));
    let header = serde_json::json!({
        "record": "header",
        "version": 3,
        "id": session_id,
        "created_at": 1000,
        "cwd": cwd.to_string_lossy(),
    });
    fs::write(&transcript, format!("{header}\n")).unwrap();
    write_json(
        &meta_path,
        &json!({
            "session_id": session_id,
            "archived": false,
            "custom_keep": "yes"
        }),
    );

    let title = jimu::session::update_session_title(&transcript, session_id, "  Fix   cache  bug ")
        .unwrap();
    assert_eq!(title, "Fix cache bug");

    let saved: Value = serde_json::from_str(&fs::read_to_string(&meta_path).unwrap()).unwrap();
    assert_eq!(saved["title"], "Fix cache bug");
    assert_eq!(saved["custom_keep"], "yes");

    let scanned = jimu::session::scan_session_records(&sessions_dir, Some(&cwd), false);
    assert_eq!(scanned.len(), 1);
    assert_eq!(scanned[0].title.as_deref(), Some("Fix cache bug"));
}
