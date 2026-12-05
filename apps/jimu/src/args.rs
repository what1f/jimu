use jimu::config::{
    ConfigLoader, SettingsSource, parse_instruction_max_bytes, parse_walk_boundary,
};
use jimu::mcp::{McpServerConfig, parse_cli_mcp_server};
use jimu::tools::ToolSelection;
use jimu_ai::{ApiKind, ThinkingLevel};
use serde_json::json;
use std::{collections::BTreeMap, path::PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CliMode {
    Tui,
    Rpc,
    Acp,
    Json,
    Text,
}

#[derive(Debug, Clone)]
pub struct CliArgs {
    pub loader: ConfigLoader,
    pub mode: CliMode,
    pub cwd: PathBuf,
    pub jimu_home: Option<PathBuf>,
    pub provider: Option<String>,
    pub model: Option<String>,
    pub api: Option<ApiKind>,
    pub base_url: Option<String>,
    pub api_key_env: Option<String>,
    pub session: Option<PathBuf>,
    pub no_session: bool,
    pub continue_last: bool,
    #[cfg_attr(not(feature = "tui"), allow(dead_code))]
    pub open_resume_picker: bool,
    pub mcp_configs: Vec<PathBuf>,
    pub mcp_servers: BTreeMap<String, McpServerConfig>,
    pub context_window: Option<u32>,
    pub max_output_tokens: Option<u32>,
    #[cfg_attr(not(feature = "tui"), allow(dead_code))]
    pub resume_passthrough_args: Vec<String>,
    #[cfg_attr(not(feature = "tui"), allow(dead_code))]
    pub resume_initial_model_args: Vec<String>,
    pub prompt: Option<String>,
}

#[derive(Debug, Clone)]
pub enum CliAction {
    Help,
    Version,
    Login(Box<CliArgs>),
    Logout(Box<CliArgs>),
    Run(Box<CliArgs>),
}

pub fn help_text() -> &'static str {
    jimu::core::localized(
        include_str!("../locales/en/help.txt"),
        include_str!("../locales/zh/help.txt"),
    )
}

pub fn version_text() -> String {
    let version = env!("CARGO_PKG_VERSION");
    match option_env!("JIMU_GIT_SHA").filter(|sha| !sha.is_empty()) {
        Some(sha) => format!("jimu {version} ({sha})"),
        None => format!("jimu {version}"),
    }
}

fn resolve_resume_path(base_cwd: Option<&std::path::Path>, raw: &str) -> String {
    let path = PathBuf::from(raw);
    let abs = if path.is_absolute() {
        path
    } else if let Some(base) = base_cwd {
        base.join(path)
    } else {
        path
    };
    std::fs::canonicalize(&abs)
        .unwrap_or(abs)
        .to_string_lossy()
        .into_owned()
}

pub fn parse_api_kind(raw: &str) -> Result<ApiKind, String> {
    match raw.trim() {
        "openai-responses" => Ok(ApiKind::OpenaiResponses),
        "openai-codex-responses" => Ok(ApiKind::OpenaiCodexResponses),
        "openai-completions" => Ok(ApiKind::OpenaiCompletions),
        "anthropic-messages" => Ok(ApiKind::AnthropicMessages),
        "google-generative-ai" => Ok(ApiKind::GoogleGenerativeAi),
        other => Err(format!(
            "unsupported --api `{other}` (expected openai-responses, openai-codex-responses, openai-completions, anthropic-messages, or google-generative-ai)"
        )),
    }
}

pub fn parse_thinking_level(raw: &str) -> Result<ThinkingLevel, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "off" => Ok(ThinkingLevel::Off),
        "none" | "disable" => Ok(ThinkingLevel::None),
        "minimal" => Ok(ThinkingLevel::Minimal),
        "low" => Ok(ThinkingLevel::Low),
        "medium" => Ok(ThinkingLevel::Medium),
        "high" => Ok(ThinkingLevel::High),
        "xhigh" => Ok(ThinkingLevel::Xhigh),
        "max" => Ok(ThinkingLevel::Max),
        other => Err(format!(
            "unsupported --thinking `{other}` (expected off, none, minimal, low, medium, high, xhigh, or max)"
        )),
    }
}

fn push_path(field: &mut serde_json::Value, path: String) {
    if field.is_null() {
        *field = json!([]);
    }
    field.as_array_mut().unwrap().push(json!(path));
}

pub fn parse_args<I>(iter: I) -> Result<CliAction, String>
where
    I: IntoIterator<Item = String>,
{
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Subcommand {
        Acp,
        Rpc,
        Login,
        Logout,
    }

    let raw: Vec<String> = iter.into_iter().collect();
    let mut subcommand: Option<Subcommand> = None;
    let mut mode: Option<CliMode> = None;
    let mut print_mode = false;
    let mut cwd: Option<PathBuf> = None;
    let mut jimu_home = None;
    let mut provider: Option<String> = None;
    let mut model: Option<String> = None;
    let mut api: Option<ApiKind> = None;
    let mut base_url: Option<String> = None;
    let mut api_key_env: Option<String> = None;
    let mut session: Option<PathBuf> = None;
    let mut no_session = false;
    let mut continue_last = false;
    let mut open_resume_picker = false;
    let mut flags = json!({});
    let mut loader = ConfigLoader::default();
    let mut mcp_configs: Vec<PathBuf> = Vec::new();
    let mut mcp_servers: BTreeMap<String, McpServerConfig> = BTreeMap::new();
    let mut no_tools = false;
    let mut context_window: Option<u32> = None;
    let mut max_output_tokens: Option<u32> = None;
    let mut permission_mode = None;
    let mut resume_passthrough_args: Vec<String> = Vec::new();
    let mut resume_initial_model_args: Vec<String> = Vec::new();
    let mut resource_args = Vec::new();
    let launch_cwd = std::env::current_dir().ok();
    let mut positionals: Vec<String> = Vec::new();

    let mut i = 0usize;
    let mut after_double_dash = false;

    while i < raw.len() {
        let arg = &raw[i];

        if after_double_dash {
            positionals.push(arg.clone());
            i += 1;
            continue;
        }

        if arg == "--" {
            after_double_dash = true;
            i += 1;
            continue;
        }

        if i == 0 {
            match arg.as_str() {
                "acp" => {
                    subcommand = Some(Subcommand::Acp);
                    i += 1;
                    continue;
                }
                "rpc" => {
                    subcommand = Some(Subcommand::Rpc);
                    i += 1;
                    continue;
                }
                "login" => {
                    subcommand = Some(Subcommand::Login);
                    i += 1;
                    continue;
                }
                "logout" => {
                    subcommand = Some(Subcommand::Logout);
                    i += 1;
                    continue;
                }
                _ => {}
            }
        }

        if arg == "-h" || arg == "--help" {
            return Ok(CliAction::Help);
        }
        if arg == "-V" || arg == "--version" {
            return Ok(CliAction::Version);
        }

        if !arg.starts_with('-') {
            positionals.push(arg.clone());
            i += 1;
            continue;
        }

        let (flag, inline_val) = match arg.split_once('=') {
            Some((k, v)) => (k, Some(v)),
            None => (arg.as_str(), None),
        };

        let take_value = |flag: &str,
                          inline: Option<&str>,
                          idx: &mut usize,
                          all: &[String]|
         -> Result<String, String> {
            if let Some(v) = inline {
                Ok(v.to_string())
            } else if *idx + 1 < all.len() {
                *idx += 1;
                Ok(all[*idx].clone())
            } else {
                Err(format!("missing value for `{flag}`"))
            }
        };

        match flag {
            "-p" | "--print" => {
                if inline_val.is_some() {
                    return Err(format!("`{flag}` does not take a value"));
                }
                print_mode = true;
            }
            "--mode" => {
                let val = take_value(flag, inline_val, &mut i, &raw)?;
                mode = Some(match val.as_str() {
                    "text" => CliMode::Text,
                    "json" => CliMode::Json,
                    "rpc" => CliMode::Rpc,
                    other => {
                        return Err(format!(
                            "unsupported --mode `{other}` (expected text, json, or rpc)"
                        ));
                    }
                });
            }
            "-C" | "--cwd" => {
                let val = take_value(flag, inline_val, &mut i, &raw)?;
                resume_passthrough_args.push("-C".to_string());
                resume_passthrough_args.push(resolve_resume_path(launch_cwd.as_deref(), &val));
                cwd = Some(PathBuf::from(val));
            }
            "--jimu-home" => {
                let val = take_value(flag, inline_val, &mut i, &raw)?;
                resume_passthrough_args.push("--jimu-home".to_string());
                resume_passthrough_args.push(resolve_resume_path(launch_cwd.as_deref(), &val));
                jimu_home = Some(PathBuf::from(val));
            }
            "--provider" => {
                let val = take_value(flag, inline_val, &mut i, &raw)?;
                resume_initial_model_args.push("--provider".to_string());
                resume_initial_model_args.push(val.clone());
                provider = Some(val);
            }
            "-m" | "--model" => {
                let val = take_value(flag, inline_val, &mut i, &raw)?;
                resume_initial_model_args.push("--model".to_string());
                resume_initial_model_args.push(val.clone());
                flags["model"] = json!(val);
                model = Some(val);
            }
            "--api" => {
                let val = take_value(flag, inline_val, &mut i, &raw)?;
                api = Some(parse_api_kind(&val)?);
                resume_passthrough_args.push("--api".to_string());
                resume_passthrough_args.push(val);
            }
            "--base-url" => {
                let val = take_value(flag, inline_val, &mut i, &raw)?;
                if jimu::providers::parse_base_url(&val).is_none() {
                    return Err(
                        "invalid --base-url: must be an http/https URL without credentials, query string, or fragment"
                            .to_string(),
                    );
                }
                resume_passthrough_args.push("--base-url".to_string());
                resume_passthrough_args.push(val.clone());
                base_url = Some(val);
            }
            "--api-key-env" => {
                let val = take_value(flag, inline_val, &mut i, &raw)?;
                resume_passthrough_args.push("--api-key-env".to_string());
                resume_passthrough_args.push(val.clone());
                api_key_env = Some(val);
            }
            "-c" | "--continue" => {
                if inline_val.is_some() {
                    return Err(format!("`{flag}` does not take a value"));
                }
                continue_last = true;
            }
            "-r" | "--resume" => {
                if let Some(val) = inline_val {
                    if val.trim().is_empty() {
                        return Err(format!("missing value for `{flag}`"));
                    }
                    if session.is_some() {
                        return Err(
                            "cannot combine `--resume` with `--session` or multiple session targets"
                                .to_string(),
                        );
                    }
                    session = Some(PathBuf::from(val));
                } else if let Some(next) = raw.get(i + 1)
                    && !next.is_empty()
                    && !next.starts_with('-')
                    && !next.chars().any(char::is_whitespace)
                {
                    if session.is_some() {
                        return Err(
                            "cannot combine `--resume` with `--session` or multiple session targets"
                                .to_string(),
                        );
                    }
                    i += 1;
                    session = Some(PathBuf::from(next));
                } else {
                    open_resume_picker = true;
                }
            }
            "--session" => {
                let val = take_value(flag, inline_val, &mut i, &raw)?;
                if session.is_some() {
                    return Err(
                        "cannot combine `--session` with `--resume` or multiple session targets"
                            .to_string(),
                    );
                }
                session = Some(PathBuf::from(val));
            }
            "--no-session" => {
                if inline_val.is_some() {
                    return Err("`--no-session` does not take a value".to_string());
                }
                no_session = true;
            }
            "--skill-dir" => {
                let val = take_value(flag, inline_val, &mut i, &raw)?;
                resume_passthrough_args.push("--skill-dir".to_string());
                resource_args.push((resume_passthrough_args.len(), true));
                resume_passthrough_args.push(val.clone());
                push_path(&mut flags["skills"]["dirs"], val);
            }
            "--walk-boundary" => {
                let val = take_value(flag, inline_val, &mut i, &raw)?;
                parse_walk_boundary(&val)?;
                flags["instructions"]["walk_boundary"] = json!(val);
                flags["skills"]["walk_boundary"] = json!(val);
                resume_passthrough_args.push("--walk-boundary".to_string());
                resume_passthrough_args.push(val);
            }
            "--instruction-max-bytes" => {
                let val = take_value(flag, inline_val, &mut i, &raw)?;
                flags["instructions"]["max_bytes"] = json!(parse_instruction_max_bytes(&val)?);
                resume_passthrough_args.push("--instruction-max-bytes".to_string());
                resume_passthrough_args.push(val);
            }
            "--instruction-file" => {
                let val = take_value(flag, inline_val, &mut i, &raw)?;
                resume_passthrough_args.push("--instruction-file".to_string());
                resource_args.push((resume_passthrough_args.len(), true));
                resume_passthrough_args.push(val.clone());
                push_path(&mut flags["instructions"]["files"], val);
            }
            "--no-user-instructions" | "--no-instructions" => {
                if inline_val.is_some() {
                    return Err(format!("`{flag}` does not take a value"));
                }
                resume_passthrough_args.push(flag.to_string());
                if flag == "--no-user-instructions" {
                    flags["instructions"]["include_user"] = json!(false);
                } else {
                    flags["instructions"]["enabled"] = json!(false);
                }
            }
            "--mcp-config" => {
                let val = take_value(flag, inline_val, &mut i, &raw)?;
                resume_passthrough_args.push("--mcp-config".to_string());
                resource_args.push((resume_passthrough_args.len(), false));
                resume_passthrough_args.push(val.clone());
                mcp_configs.push(PathBuf::from(val));
            }
            "--mcp-server" => {
                let val = take_value(flag, inline_val, &mut i, &raw)?;
                let (name, cfg) = parse_cli_mcp_server(&val)?;
                mcp_servers.insert(name, cfg);
                resume_passthrough_args.push("--mcp-server".to_string());
                resume_passthrough_args.push(val);
            }
            "--tools" => {
                let val = take_value(flag, inline_val, &mut i, &raw)?;
                resume_passthrough_args.push("--tools".to_string());
                resume_passthrough_args.push(val.clone());
                let names: Vec<_> = val.split(',').map(str::trim).collect();
                ToolSelection::none().apply(&names)?;
                loader
                    .tool_specs
                    .push(names.into_iter().map(str::to_owned).collect());
            }
            "--settings" | "--setting-sources" | "-e" | "--env" => {
                let val = take_value(flag, inline_val, &mut i, &raw)?;

                let mut resume_value = val.clone();
                match flag {
                    "--settings" => {
                        if val.trim_start().starts_with('{') {
                            let object = serde_json::from_str::<
                                serde_json::Map<String, serde_json::Value>,
                            >(&val)
                            .map_err(|e| e.to_string());
                            if let Ok(obj) = &object {
                                // OSC resume arguments must be free of literal control characters.
                                resume_value =
                                    serde_json::to_string(obj).map_err(|e| e.to_string())?;
                            }
                            loader.settings.push(SettingsSource::Inline(object));
                        } else {
                            resource_args.push((resume_passthrough_args.len() + 1, false));
                            loader
                                .settings
                                .push(SettingsSource::File(PathBuf::from(&val)));
                        }
                    }
                    "--setting-sources" => {
                        let sources: Vec<_> = val
                            .split(',')
                            .map(str::trim)
                            .filter(|v| !v.is_empty())
                            .collect();
                        if sources
                            .iter()
                            .any(|s| !matches!(*s, "user" | "project" | "local"))
                        {
                            return Err("expected user,project,local for --setting-sources".into());
                        }
                        loader.setting_sources =
                            Some(sources.into_iter().map(str::to_owned).collect());
                    }
                    _ => {
                        let (key, value) = val
                            .split_once('=')
                            .filter(|(k, _)| !k.is_empty())
                            .ok_or("expected KEY=VALUE for --env")?;
                        flags["env"][key] = json!(value);
                    }
                }
                resume_passthrough_args.extend([flag.to_owned(), resume_value]);
            }
            "--trust-project" => {
                if inline_val.is_some() {
                    return Err("--trust-project does not take a value".into());
                }
                loader.trust_project = true;
                resume_passthrough_args.push(flag.into());
            }
            "--no-tools" => {
                if inline_val.is_some() {
                    return Err("`--no-tools` does not take a value".to_string());
                }
                resume_passthrough_args.push("--no-tools".to_string());
                no_tools = true;
            }
            "--compact-tokens" => {
                let val = take_value(flag, inline_val, &mut i, &raw)?;
                let parsed: u32 = val
                    .parse()
                    .map_err(|_| format!("invalid --compact-tokens `{val}` (expected u32)"))?;
                resume_passthrough_args.push("--compact-tokens".to_string());
                resume_passthrough_args.push(val);
                flags["compaction"]["reserve_tokens"] = json!(parsed);
            }
            "--context-window" => {
                let val = take_value(flag, inline_val, &mut i, &raw)?;
                let parsed: u32 = val
                    .parse()
                    .map_err(|_| format!("invalid --context-window `{val}` (expected u32)"))?;
                resume_passthrough_args.push("--context-window".to_string());
                resume_passthrough_args.push(val);
                context_window = Some(parsed);
            }
            "--max-output-tokens" => {
                let val = take_value(flag, inline_val, &mut i, &raw)?;
                let parsed: u32 = val
                    .parse()
                    .map_err(|_| format!("invalid --max-output-tokens `{val}` (expected u32)"))?;
                resume_passthrough_args.push("--max-output-tokens".to_string());
                resume_passthrough_args.push(val);
                max_output_tokens = Some(parsed);
            }
            "--thinking" => {
                let val = take_value(flag, inline_val, &mut i, &raw)?;
                flags["thinking"] = json!(parse_thinking_level(&val)?);
                resume_passthrough_args.push("--thinking".to_string());
                resume_passthrough_args.push(val);
            }
            "--fast" => {
                let val = take_value(flag, inline_val, &mut i, &raw)?;
                let fast = match val.as_str() {
                    "on" => true,
                    "off" => false,
                    _ => return Err(format!("invalid --fast value `{val}` (expected on or off)")),
                };
                flags["fast"] = json!(fast);
                resume_passthrough_args.extend([flag.to_owned(), val]);
            }
            "--permission-mode" => {
                let val = take_value(flag, inline_val, &mut i, &raw)?;
                resume_passthrough_args.push("--permission-mode".to_string());
                resume_passthrough_args.push(val.clone());
                if !matches!(
                    val.as_str(),
                    "default" | "acceptEdits" | "bypassPermissions"
                ) {
                    return Err("unknown permission mode".into());
                }
                flags["permission_mode"] = json!(val);
                permission_mode = Some(val);
            }
            "--system-prompt" => {
                let val = take_value(flag, inline_val, &mut i, &raw)?;
                resume_passthrough_args.push("--system-prompt".to_string());
                resume_passthrough_args.push(val.clone());
                flags["system_prompt"] = json!(val);
            }
            "--theme" => {
                let val = take_value(flag, inline_val, &mut i, &raw)?;
                resume_passthrough_args.push("--theme".to_string());
                resume_passthrough_args.push(val.clone());
                flags["tui"]["theme"] = json!(val);
            }
            unknown => {
                return Err(format!("unknown flag `{unknown}` (run `jimu --help`)"));
            }
        }

        i += 1;
    }

    if no_session && session.is_some() {
        return Err("cannot specify both `--session` and `--no-session`".to_string());
    }
    if continue_last && (session.is_some() || no_session) {
        return Err("cannot combine `--continue` with `--session` or `--no-session`".to_string());
    }
    if open_resume_picker && (session.is_some() || no_session || continue_last) {
        return Err(
            "cannot combine `--resume` with `--session`, `--no-session`, or `--continue`"
                .to_string(),
        );
    }

    if no_tools {
        if !loader.tool_specs.is_empty() {
            return Err("cannot combine --no-tools and --tools".into());
        }
        loader.tool_specs.push(Vec::new());
    }
    loader.flags = flags.as_object().unwrap().clone();

    let resolved_cwd = match cwd {
        Some(path) => path,
        None => std::env::current_dir()
            .map_err(|err| format!("failed to determine current directory: {err}"))?,
    };

    let resolved_cwd = std::path::absolute(resolved_cwd).map_err(|e| e.to_string())?;
    loader.base_dir = resolved_cwd.clone();
    for path in &mut mcp_configs {
        *path = resolved_cwd.join(&*path);
    }
    for (index, allow_exclusion) in resource_args {
        let arg = &mut resume_passthrough_args[index];
        let (prefix, path) = if allow_exclusion && let Some(path) = arg.strip_prefix('-') {
            ("-", path)
        } else {
            ("", arg.as_str())
        };
        let expanded = path
            .strip_prefix("~/")
            .and_then(|rest| std::env::home_dir().map(|p| p.join(rest)));
        let value = expanded.as_ref().and_then(|p| p.to_str()).unwrap_or(path);
        *arg = format!(
            "{prefix}{}",
            resolve_resume_path(Some(&resolved_cwd), value)
        );
    }

    let has_session = session.is_some();
    let explicit_permission_mode = permission_mode.clone();

    let build_args = |effective_mode: CliMode, prompt: Option<String>| {
        Box::new(CliArgs {
            mode: effective_mode,
            cwd: resolved_cwd,
            jimu_home,
            provider,
            model,
            api,
            base_url,
            api_key_env,
            session,
            no_session,
            continue_last,
            open_resume_picker,
            loader,
            mcp_configs,
            mcp_servers,
            context_window,
            max_output_tokens,
            resume_passthrough_args,
            resume_initial_model_args,
            prompt,
        })
    };

    if let Some(auth_cmd @ (Subcommand::Login | Subcommand::Logout)) = subcommand {
        if print_mode || mode.is_some() || !positionals.is_empty() {
            return Err(
                "`login`/`logout` does not accept `--print`, `--mode`, or positional arguments"
                    .into(),
            );
        }
        let args = build_args(CliMode::Acp, None);
        return Ok(match auth_cmd {
            Subcommand::Login => CliAction::Login(args),
            Subcommand::Logout => CliAction::Logout(args),
            _ => unreachable!(),
        });
    }

    let effective_mode = match subcommand {
        Some(Subcommand::Acp) => {
            if print_mode || mode.is_some() {
                return Err("`jimu acp` cannot be combined with `--print` or `--mode`".into());
            }
            CliMode::Acp
        }
        Some(Subcommand::Rpc) => {
            if print_mode || matches!(mode, Some(CliMode::Text | CliMode::Json)) {
                return Err(
                    "`jimu rpc` cannot be combined with `--print` or `--mode text|json`".into(),
                );
            }
            CliMode::Rpc
        }
        None => {
            if print_mode {
                match mode {
                    None => CliMode::Text,
                    Some(CliMode::Text | CliMode::Json) => mode.unwrap(),
                    Some(CliMode::Rpc) => {
                        return Err("cannot combine `--print` with `--mode rpc`".into());
                    }
                    Some(CliMode::Tui | CliMode::Acp) => unreachable!(),
                }
            } else {
                mode.unwrap_or(CliMode::Tui)
            }
        }
        Some(Subcommand::Login | Subcommand::Logout) => unreachable!(),
    };

    if effective_mode == CliMode::Rpc && !positionals.is_empty() {
        return Err(
            "RPC mode does not accept positional prompt arguments; send `prompt` commands over stdin"
                .to_string(),
        );
    }

    if effective_mode == CliMode::Acp && !positionals.is_empty() {
        return Err("ACP mode does not accept positional arguments.".into());
    }
    if effective_mode == CliMode::Acp && (has_session || continue_last || open_resume_picker) {
        return Err("Use --jimu-home or --no-session in ACP mode.".into());
    }
    if effective_mode != CliMode::Tui && open_resume_picker {
        return Err("`--resume` is only supported in interactive TUI mode.".into());
    }
    if matches!(effective_mode, CliMode::Rpc | CliMode::Text | CliMode::Json)
        && let Some(ref pm) = explicit_permission_mode
        && pm.trim() != "bypassPermissions"
    {
        return Err(format!(
            "`--permission-mode {}` requires an interactive host (TUI or ACP); in headless mode omit it, pass `bypassPermissions`, or restrict tools with `--tools`",
            pm.trim()
        ));
    }

    let prompt = if positionals.is_empty() {
        None
    } else {
        Some(positionals.join(" "))
    };

    if matches!(effective_mode, CliMode::Json | CliMode::Text) && prompt.is_none() {
        return Err(
            "one-shot mode requires a prompt argument (e.g. `jimu -p \"Hello\"`)".to_string(),
        );
    }

    Ok(CliAction::Run(build_args(effective_mode, prompt)))
}
