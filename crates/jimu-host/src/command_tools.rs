//! Declarative one-shot command tools configured via `settings.json` (`command_tools`).
//!
//! Each invocation spawns a short-lived isolated shell process, pipes the JSON tool arguments to
//! `stdin`, and reads the tool output from `stdout` (accepting either plain text or a structured
//! JSON tool-result object).

use crate::env::ResolvedEnv;
#[cfg(not(target_os = "ios"))]
use crate::subprocess::{ShellRunOptions, run_shell_command};
use jimu_agent::{AgentTool, AgentToolResult, ToolExecutionMode, ToolProgressCallback};
use jimu_ai::{BoxFuture, CancelToken, ContentPart, ImageContent, TextContent, ToolDefinition};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashSet},
    path::{Path, PathBuf},
    sync::Arc,
};

/// Default per-call timeout for a one-shot command tool (60 seconds).
pub const DEFAULT_COMMAND_TOOL_TIMEOUT_MS: u64 = 60_000;

/// Maximum captured stdout/stderr bytes per command tool invocation (512 KiB).
pub const MAX_COMMAND_TOOL_OUTPUT_BYTES: usize = 512 * 1024;

/// Configuration entry for one declarative command tool under `settings.json` -> `command_tools`.
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
pub struct CommandToolConfig {
    /// Shell command executed via `sh -c <command>` (Windows: `cmd /C <command>`).
    pub command: String,
    /// Human/model-facing tool description.
    #[serde(default)]
    pub description: String,
    /// JSON Schema describing the tool's input object (defaults to `{ "type": "object" }`).
    #[serde(default = "default_tool_parameters")]
    pub parameters: Value,
    /// Optional working directory for execution (resolved relative to the declaring config file).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    /// Optional per-call timeout in milliseconds (defaults to 60_000).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
    /// Parallel or sequential scheduling within a turn (defaults to `parallel`).
    #[serde(default = "default_execution_mode")]
    pub execution_mode: ToolExecutionMode,
    /// Temporarily disable a tool without removing its configuration.
    #[serde(default)]
    pub disabled: bool,
    /// Optional resolved base directory recorded when loaded from a file.
    #[serde(skip)]
    pub base_dir: Option<PathBuf>,
}

fn default_tool_parameters() -> Value {
    json!({
        "type": "object",
        "properties": {}
    })
}

fn default_execution_mode() -> ToolExecutionMode {
    ToolExecutionMode::Parallel
}

/// Validate a command tool entry at config load time.
pub fn validate_command_tool(name: &str, cfg: &CommandToolConfig) -> Result<(), String> {
    let trimmed = name.trim();
    if trimmed.is_empty() || trimmed != name {
        return Err("tool name must be non-empty without surrounding whitespace".into());
    }
    if cfg.command.trim().is_empty() {
        return Err("requires a non-empty `command`".into());
    }
    if !cfg.parameters.is_object() && !cfg.parameters.is_boolean() {
        return Err("`parameters` must be a JSON Schema object or boolean".into());
    }
    if matches!(cfg.timeout_ms, Some(0)) {
        return Err("`timeout_ms` must be positive".into());
    }
    Ok(())
}

/// Build validated `AgentTool` instances for all enabled configured command tools.
pub fn build_command_tools(
    configured: &BTreeMap<String, CommandToolConfig>,
    workspace_cwd: &Path,
    env: &ResolvedEnv,
    reserved_names: &HashSet<String>,
) -> Result<Vec<Arc<dyn AgentTool>>, String> {
    let mut tools: Vec<Arc<dyn AgentTool>> = Vec::new();
    let mut seen = reserved_names.clone();

    for (name, cfg) in configured {
        if cfg.disabled {
            continue;
        }
        validate_command_tool(name, cfg)
            .map_err(|err| format!("command tool `{name}` is invalid: {err}"))?;
        if !seen.insert(name.clone()) {
            return Err(format!(
                "command tool `{name}` conflicts with a reserved or duplicate tool name"
            ));
        }

        let exec_cwd = match cfg.cwd.as_deref() {
            Some(raw) if !raw.trim().is_empty() => {
                let base = cfg.base_dir.as_deref().unwrap_or(workspace_cwd);
                crate::session::expand_user_path(Path::new(raw), base)
            }
            _ => workspace_cwd.to_path_buf(),
        };

        tools.push(Arc::new(CommandTool {
            name: name.clone(),
            description: cfg.description.clone(),
            parameters: cfg.parameters.clone(),
            command: cfg.command.clone(),
            cwd: exec_cwd,
            env: env.clone(),
            timeout_ms: cfg.timeout_ms.unwrap_or(DEFAULT_COMMAND_TOOL_TIMEOUT_MS),
            execution_mode: cfg.execution_mode,
        }));
    }

    Ok(tools)
}

struct CommandTool {
    name: String,
    description: String,
    parameters: Value,
    command: String,
    cwd: PathBuf,
    env: ResolvedEnv,
    timeout_ms: u64,
    execution_mode: ToolExecutionMode,
}

#[derive(Deserialize)]
struct StructuredToolResult {
    #[serde(default)]
    content: Option<Vec<StructuredContentPart>>,
    #[serde(default)]
    details: Option<Value>,
    #[serde(default, alias = "structuredContent")]
    structured_content: Option<Value>,
    #[serde(default, alias = "isError")]
    is_error: Option<bool>,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum StructuredContentPart {
    Text {
        text: String,
    },
    Image {
        data: String,
        #[serde(alias = "mimeType")]
        mime_type: String,
    },
}

fn parse_stdout_result(stdout: &str, stderr: &str) -> AgentToolResult {
    let trimmed = stdout.trim();
    if trimmed.starts_with('{')
        && let Ok(parsed) = serde_json::from_str::<StructuredToolResult>(trimmed)
        && (parsed.content.is_some()
            || parsed.is_error.is_some()
            || parsed.structured_content.is_some())
    {
        let content = parsed
            .content
            .map(|parts| {
                parts
                    .into_iter()
                    .map(|p| match p {
                        StructuredContentPart::Text { text } => {
                            ContentPart::Text(TextContent::plain(text))
                        }
                        StructuredContentPart::Image { data, mime_type } => {
                            ContentPart::Image(ImageContent { data, mime_type })
                        }
                    })
                    .collect()
            })
            .unwrap_or_else(|| vec![ContentPart::Text(TextContent::plain(String::new()))]);
        return AgentToolResult {
            content,
            details: parsed.details.unwrap_or(Value::Null),
            structured_content: parsed.structured_content,
            is_error: parsed.is_error.unwrap_or(false),
            terminate: false,
        };
    }

    let mut text = stdout.to_owned();
    if text.trim().is_empty() && !stderr.trim().is_empty() {
        text = stderr.to_owned();
    }
    AgentToolResult::text(text)
}

impl AgentTool for CommandTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: self.name.clone(),
            description: self.description.clone(),
            parameters: self.parameters.clone(),
        }
    }

    fn execution_mode(&self) -> ToolExecutionMode {
        self.execution_mode
    }

    fn execute(
        &self,
        tool_call_id: String,
        args: Value,
        cancel: CancelToken,
        _on_update: ToolProgressCallback,
    ) -> BoxFuture<'_, Result<AgentToolResult, String>> {
        Box::pin(async move {
            #[cfg(target_os = "ios")]
            {
                let _ = (tool_call_id, args, cancel);
                Err(format!(
                    "command tool `{}` is not supported on iOS",
                    self.name
                ))
            }
            #[cfg(not(target_os = "ios"))]
            {
                let input_bytes = serde_json::to_vec(&args)
                    .map_err(|err| format!("failed to serialize tool arguments: {err}"))?;
                let cwd_str = self.cwd.to_string_lossy().into_owned();
                let extra_env = [
                    ("JIMU_TOOL_NAME", self.name.as_str()),
                    ("JIMU_TOOL_CALL_ID", tool_call_id.as_str()),
                    ("JIMU_CWD", cwd_str.as_str()),
                ];

                let output = run_shell_command(
                    ShellRunOptions {
                        command: &self.command,
                        cwd: &self.cwd,
                        env: &self.env,
                        extra_env: &extra_env,
                        stdin: &input_bytes,
                        timeout_ms: self.timeout_ms,
                        max_stdout_bytes: MAX_COMMAND_TOOL_OUTPUT_BYTES,
                        max_stderr_bytes: MAX_COMMAND_TOOL_OUTPUT_BYTES,
                        capture_stderr: true,
                    },
                    cancel,
                )
                .await
                .map_err(|err| format!("command tool `{}` failed: {err}", self.name))?;

                let mut stdout = String::from_utf8_lossy(&output.stdout).into_owned();
                if output.stdout_truncated {
                    stdout.push_str("\n[output truncated]");
                }
                let mut stderr = String::from_utf8_lossy(&output.stderr).into_owned();
                if output.stderr_truncated {
                    stderr.push_str("\n[stderr truncated]");
                }

                if output.exit_code != 0 {
                    let mut msg = format!(
                        "Command tool `{}` exited with status {}",
                        self.name, output.exit_code
                    );
                    if !stderr.trim().is_empty() {
                        msg.push_str("\nstderr:\n");
                        msg.push_str(stderr.trim_end());
                    }
                    if !stdout.trim().is_empty() {
                        msg.push_str("\nstdout:\n");
                        msg.push_str(stdout.trim_end());
                    }
                    return Ok(AgentToolResult {
                        content: vec![ContentPart::Text(TextContent::plain(msg))],
                        details: Value::Null,
                        structured_content: None,
                        is_error: true,
                        terminate: false,
                    });
                }

                Ok(parse_stdout_result(&stdout, &stderr))
            }
        })
    }
}
