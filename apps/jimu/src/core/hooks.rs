//! Claude Code-compatible lifecycle hooks (`PreToolUse`, `PostToolUse`, `Stop`).
//!
//! Configured under `settings.json` -> `hooks`. Supports both `type: "command"` (one-shot isolated
//! shell subprocess receiving JSON on `stdin`) and `type: "http"` (JSON `POST` via `HttpTransport`).
//!
//! Exit code & JSON output contract mirrors Claude Code:
//! - Exit `0`: allow; optional JSON on `stdout` can return `continue`, `decision`, `reason`,
//!   `systemMessage`, `additionalContext`, or `hookSpecificOutput` (`permissionDecision`,
//!   `permissionDecisionReason`, `updatedInput`, `additionalContext`).
//! - Exit `2`: block the action and feed `stderr` back to the model (`PreToolUse` denies the tool
//!   call; `Stop` blocks stopping and queues `stderr` as a follow-up prompt so the agent continues).
//! - Any other non-zero exit code: non-blocking error logged and recorded without aborting the turn.

use crate::core::{
    env::ResolvedEnv,
    subprocess::{ShellRunOptions, run_shell_command},
};
use bytes::Bytes;
use futures_util::StreamExt;
use jimu_agent::{
    AfterToolCallCtx, AfterToolCallResult, AgentMessage, AgentMiddleware, BeforeToolCallCtx,
    BeforeToolCallResult, FinishTurnCtx, TurnDecision,
};
use jimu_ai::{
    BoxFuture, CancelToken, ContentPart, HttpRequest, HttpTransport, Message, StopReason,
    TextContent, UserMessage,
};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashMap},
    path::PathBuf,
    sync::{Arc, Mutex, RwLock},
};

/// Default per-hook timeout (60 seconds, matching Claude Code).
pub const DEFAULT_HOOK_TIMEOUT_MS: u64 = 60_000;

/// Maximum captured stdout/stderr/HTTP body bytes per hook execution (256 KiB).
pub const MAX_HOOK_OUTPUT_BYTES: usize = 256 * 1024;

/// Maximum consecutive `Stop` hook continuations within a single user prompt to prevent runaway loops.
const MAX_CONSECUTIVE_STOP_BLOCKS: u32 = 3;

/// Permission decision emitted by a `PreToolUse` hook and propagated to downstream approval
/// middlewares (TUI / RPC).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HookPermissionOverride {
    Allow,
    Ask,
}

/// Shared one-shot map passing `PreToolUse` `allow`/`ask` decisions to downstream approval logic.
#[derive(Clone, Default)]
pub struct HookPermissionOverrides {
    entries: Arc<Mutex<HashMap<String, HookPermissionOverride>>>,
}

impl HookPermissionOverrides {
    pub fn set(&self, tool_call_id: &str, decision: HookPermissionOverride) {
        self.entries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(tool_call_id.to_owned(), decision);
    }

    pub fn take(&self, tool_call_id: &str) -> Option<HookPermissionOverride> {
        self.entries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(tool_call_id)
    }

    pub fn remove(&self, tool_call_id: &str) {
        self.entries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(tool_call_id);
    }
}

/// Top-level `hooks` section in `settings.json` matching Claude Code's event layout.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
pub struct HooksConfig {
    #[serde(default, rename = "PreToolUse")]
    pub pre_tool_use: Vec<HookMatcherGroup>,
    #[serde(default, rename = "PostToolUse")]
    pub post_tool_use: Vec<HookMatcherGroup>,
    #[serde(default, rename = "Stop")]
    pub stop: Vec<HookMatcherGroup>,
}

impl HooksConfig {
    pub fn is_empty(&self) -> bool {
        self.pre_tool_use.is_empty() && self.post_tool_use.is_empty() && self.stop.is_empty()
    }

    pub fn handler_count(&self) -> usize {
        self.pre_tool_use
            .iter()
            .chain(&self.post_tool_use)
            .chain(&self.stop)
            .map(|g| g.hooks.len())
            .sum()
    }

    pub fn extend(&mut self, other: Self) {
        self.pre_tool_use.extend(other.pre_tool_use);
        self.post_tool_use.extend(other.post_tool_use);
        self.stop.extend(other.stop);
    }
}

/// One matcher entry grouping a regex `matcher` and its ordered list of hook handlers.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct HookMatcherGroup {
    /// Optional regex matching the tool name (`""` or `"*"` matches everything).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub matcher: Option<String>,
    #[serde(default)]
    pub hooks: Vec<HookHandlerConfig>,
}

/// Individual hook handler (`command` or `http`).
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum HookHandlerConfig {
    Command {
        command: String,
        /// Timeout in seconds (Claude Code convention).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timeout: Option<u64>,
        /// Optional timeout in milliseconds (takes precedence if set).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timeout_ms: Option<u64>,
    },
    Http {
        url: String,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        headers: BTreeMap<String, String>,
        /// Timeout in seconds (Claude Code convention).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timeout: Option<u64>,
        /// Optional timeout in milliseconds (takes precedence if set).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timeout_ms: Option<u64>,
    },
}

impl HookHandlerConfig {
    fn timeout_ms(&self) -> u64 {
        let (timeout, timeout_ms) = match self {
            Self::Command {
                timeout,
                timeout_ms,
                ..
            }
            | Self::Http {
                timeout,
                timeout_ms,
                ..
            } => (*timeout, *timeout_ms),
        };
        timeout_ms
            .or_else(|| timeout.map(|secs| secs.saturating_mul(1_000)))
            .filter(|&ms| ms > 0)
            .unwrap_or(DEFAULT_HOOK_TIMEOUT_MS)
    }
}

/// Validate a parsed `HooksConfig` (regex compilation, non-empty commands/URLs).
pub fn validate_hooks_config(cfg: &HooksConfig) -> Result<(), String> {
    for (event_name, groups) in [
        ("PreToolUse", &cfg.pre_tool_use),
        ("PostToolUse", &cfg.post_tool_use),
        ("Stop", &cfg.stop),
    ] {
        for (idx, group) in groups.iter().enumerate() {
            if let Some(pattern) = group.matcher.as_deref()
                && !pattern.is_empty()
                && pattern != "*"
            {
                Regex::new(pattern).map_err(|err| {
                    format!("{event_name}[{idx}].matcher `{pattern}` is invalid regex: {err}")
                })?;
            }
            for (hidx, handler) in group.hooks.iter().enumerate() {
                match handler {
                    HookHandlerConfig::Command { command, .. } if command.trim().is_empty() => {
                        return Err(format!(
                            "{event_name}[{idx}].hooks[{hidx}] requires a non-empty `command`"
                        ));
                    }
                    HookHandlerConfig::Http { url, .. }
                        if !url.starts_with("http://") && !url.starts_with("https://") =>
                    {
                        return Err(format!(
                            "{event_name}[{idx}].hooks[{hidx}] requires an http:// or https:// `url`"
                        ));
                    }
                    _ => {}
                }
            }
        }
    }
    Ok(())
}

fn matcher_matches(matcher: Option<&str>, candidate: &str) -> bool {
    let Some(pattern) = matcher
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != "*")
    else {
        return true;
    };
    static REGEX_CACHE: std::sync::OnceLock<Mutex<HashMap<String, Option<Regex>>>> =
        std::sync::OnceLock::new();
    let cache = REGEX_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(compiled) = guard.get(pattern) {
        return compiled.as_ref().is_some_and(|re| re.is_match(candidate));
    }
    if guard.len() >= 256 {
        guard.clear();
    }
    let compiled = Regex::new(pattern).ok();
    let matched = compiled.as_ref().is_some_and(|re| re.is_match(candidate));
    guard.insert(pattern.to_owned(), compiled);
    matched
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct HookOutputJson {
    #[serde(default, rename = "continue")]
    should_continue: Option<bool>,
    #[serde(default)]
    stop_reason: Option<String>,
    #[serde(default)]
    decision: Option<String>,
    #[serde(default)]
    reason: Option<String>,
    #[serde(default)]
    system_message: Option<String>,
    #[serde(default)]
    additional_context: Option<String>,
    #[serde(default)]
    hook_specific_output: Option<HookSpecificOutput>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct HookSpecificOutput {
    #[serde(default)]
    permission_decision: Option<String>,
    #[serde(default)]
    permission_decision_reason: Option<String>,
    #[serde(default)]
    updated_input: Option<Value>,
    #[serde(default)]
    additional_context: Option<String>,
}

enum HookOutcome {
    Ok(Option<Box<HookOutputJson>>),
    Blocked(String),
    NonBlockingError(String),
}

struct ActiveHookConfig {
    hooks: HooksConfig,
    env: ResolvedEnv,
}

type FollowUpCallback = Arc<dyn Fn(String) + Send + Sync>;

/// Hot-reloadable middleware executing Claude Code-compatible `PreToolUse`, `PostToolUse`, and
/// `Stop` hooks across TUI, RPC, ACP, and print modes.
pub struct HookRuntime {
    active: RwLock<ActiveHookConfig>,
    cwd: PathBuf,
    transport: Arc<dyn HttpTransport>,
    session_id: RwLock<String>,
    on_stop_block: RwLock<Option<FollowUpCallback>>,
    pending_stop_feedback: Mutex<Option<String>>,
    permissions: HookPermissionOverrides,
    stop_block_count: Mutex<u32>,
    errors: Mutex<Vec<String>>,
}

impl HookRuntime {
    pub fn new(
        hooks: HooksConfig,
        cwd: PathBuf,
        env: ResolvedEnv,
        transport: Arc<dyn HttpTransport>,
    ) -> Self {
        Self {
            active: RwLock::new(ActiveHookConfig { hooks, env }),
            cwd,
            transport,
            session_id: RwLock::new(String::new()),
            on_stop_block: RwLock::new(None),
            pending_stop_feedback: Mutex::new(None),
            permissions: HookPermissionOverrides::default(),
            stop_block_count: Mutex::new(0),
            errors: Mutex::new(Vec::new()),
        }
    }

    pub fn set_session_id(&self, session_id: String) {
        *self.session_id.write().unwrap_or_else(|e| e.into_inner()) = session_id;
    }

    pub fn bind_session(&self, session_id: String, on_stop_block: FollowUpCallback) {
        *self.session_id.write().unwrap_or_else(|e| e.into_inner()) = session_id;
        *self
            .on_stop_block
            .write()
            .unwrap_or_else(|e| e.into_inner()) = Some(on_stop_block);
    }

    pub fn permission_overrides(&self) -> HookPermissionOverrides {
        self.permissions.clone()
    }

    pub fn replace_config(&self, hooks: HooksConfig, env: ResolvedEnv) {
        *self.active.write().unwrap_or_else(|e| e.into_inner()) = ActiveHookConfig { hooks, env };
    }

    pub fn handler_count(&self) -> usize {
        self.active
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .hooks
            .handler_count()
    }

    pub fn take_errors(&self) -> Vec<String> {
        std::mem::take(&mut *self.errors.lock().unwrap_or_else(|e| e.into_inner()))
    }

    fn record_error(&self, msg: String) {
        tracing::warn!(target: "jimu::hooks", "{msg}");
        self.errors
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(msg);
    }

    fn session_id_str(&self) -> String {
        self.session_id
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    async fn run_handler(
        &self,
        handler: &HookHandlerConfig,
        env: &ResolvedEnv,
        event_name: &str,
        payload: &Value,
        cancel: CancelToken,
    ) -> HookOutcome {
        let timeout_ms = handler.timeout_ms();
        match handler {
            HookHandlerConfig::Command { command, .. } => {
                let Ok(input_bytes) = serde_json::to_vec(payload) else {
                    return HookOutcome::NonBlockingError(
                        "failed to serialize hook payload".into(),
                    );
                };
                let cwd_str = self.cwd.to_string_lossy().into_owned();
                let extra_env = [
                    ("JIMU_HOOK_EVENT", event_name),
                    ("JIMU_CWD", cwd_str.as_str()),
                ];
                match run_shell_command(
                    ShellRunOptions {
                        command,
                        cwd: &self.cwd,
                        env,
                        extra_env: &extra_env,
                        stdin: &input_bytes,
                        timeout_ms,
                        max_stdout_bytes: MAX_HOOK_OUTPUT_BYTES,
                        max_stderr_bytes: MAX_HOOK_OUTPUT_BYTES,
                        capture_stderr: true,
                    },
                    cancel,
                )
                .await
                {
                    Ok(out) => {
                        let stdout = String::from_utf8_lossy(&out.stdout);
                        let stderr = String::from_utf8_lossy(&out.stderr);
                        match out.exit_code {
                            0 => {
                                let trimmed = stdout.trim();
                                if trimmed.starts_with('{') {
                                    match serde_json::from_str::<HookOutputJson>(trimmed) {
                                        Ok(parsed) => HookOutcome::Ok(Some(Box::new(parsed))),
                                        Err(err) => HookOutcome::NonBlockingError(format!(
                                            "{event_name} hook `{command}` returned invalid JSON: {err}"
                                        )),
                                    }
                                } else {
                                    HookOutcome::Ok(None)
                                }
                            }
                            2 => {
                                let reason = if !stderr.trim().is_empty() {
                                    stderr.trim().to_owned()
                                } else if !stdout.trim().is_empty() {
                                    stdout.trim().to_owned()
                                } else {
                                    format!("Blocked by {event_name} hook")
                                };
                                HookOutcome::Blocked(reason)
                            }
                            code => {
                                let detail = stderr.trim();
                                HookOutcome::NonBlockingError(if detail.is_empty() {
                                    format!(
                                        "{event_name} hook `{command}` exited with status {code}"
                                    )
                                } else {
                                    format!(
                                        "{event_name} hook `{command}` exited with status {code}: {detail}"
                                    )
                                })
                            }
                        }
                    }
                    Err(err) => HookOutcome::NonBlockingError(format!(
                        "{event_name} hook `{command}` failed: {err}"
                    )),
                }
            }
            HookHandlerConfig::Http { url, headers, .. } => {
                let Ok(body_bytes) = serde_json::to_vec(payload) else {
                    return HookOutcome::NonBlockingError(
                        "failed to serialize hook payload".into(),
                    );
                };
                let mut req_headers = vec![
                    ("content-type".to_owned(), "application/json".to_owned()),
                    ("accept".to_owned(), "application/json".to_owned()),
                ];
                for (k, v) in headers {
                    req_headers.push((k.clone(), v.clone()));
                }
                let req = HttpRequest {
                    method: "POST".to_owned(),
                    url: url.clone(),
                    headers: req_headers,
                    body: Bytes::from(body_bytes),
                    timeout_ms: Some(timeout_ms),
                };
                let resp = match self.transport.send(req, cancel).await {
                    Ok(resp) => resp,
                    Err(err) => {
                        return HookOutcome::NonBlockingError(format!(
                            "{event_name} HTTP hook `{url}` failed: {err}"
                        ));
                    }
                };
                let status = resp.status;
                let mut body = Vec::new();
                let mut stream = resp.body;
                while let Some(chunk) = stream.next().await {
                    match chunk {
                        Ok(bytes) => {
                            let remaining = MAX_HOOK_OUTPUT_BYTES.saturating_sub(body.len());
                            if remaining == 0 {
                                break;
                            }
                            body.extend_from_slice(&bytes[..bytes.len().min(remaining)]);
                        }
                        Err(err) => {
                            return HookOutcome::NonBlockingError(format!(
                                "{event_name} HTTP hook `{url}` stream error: {err}"
                            ));
                        }
                    }
                }
                let body_str = String::from_utf8_lossy(&body);
                if !(200..300).contains(&status) {
                    return HookOutcome::NonBlockingError(format!(
                        "{event_name} HTTP hook `{url}` returned HTTP {status}: {}",
                        body_str.trim()
                    ));
                }
                let trimmed = body_str.trim();
                if trimmed.starts_with('{') {
                    match serde_json::from_str::<HookOutputJson>(trimmed) {
                        Ok(parsed) => HookOutcome::Ok(Some(Box::new(parsed))),
                        Err(err) => HookOutcome::NonBlockingError(format!(
                            "{event_name} HTTP hook `{url}` returned invalid JSON: {err}"
                        )),
                    }
                } else {
                    HookOutcome::Ok(None)
                }
            }
        }
    }
}

fn tool_result_text(parts: &[ContentPart]) -> String {
    let mut out = String::new();
    for part in parts {
        if let ContentPart::Text(t) = part {
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str(&t.text);
        }
    }
    out
}

impl AgentMiddleware for HookRuntime {
    fn transform_context<'a>(
        &'a self,
        mut messages: Vec<AgentMessage>,
        _cancel: CancelToken,
    ) -> BoxFuture<'a, Vec<AgentMessage>> {
        Box::pin(async move {
            if let Some(feedback) = self
                .pending_stop_feedback
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take()
            {
                messages.push(AgentMessage::Llm(Message::User(UserMessage::text(
                    feedback,
                    crate::core::providers::now_ms(),
                ))));
            }
            messages
        })
    }

    fn before_tool_call<'a>(
        &'a self,
        ctx: BeforeToolCallCtx<'a>,
        cancel: CancelToken,
    ) -> BoxFuture<'a, Option<BeforeToolCallResult>> {
        Box::pin(async move {
            let (handlers, env) = {
                let guard = self.active.read().unwrap_or_else(|e| e.into_inner());
                let matched: Vec<HookHandlerConfig> = guard
                    .hooks
                    .pre_tool_use
                    .iter()
                    .filter(|g| matcher_matches(g.matcher.as_deref(), &ctx.tool_call.name))
                    .flat_map(|g| g.hooks.iter().cloned())
                    .collect();
                (matched, guard.env.clone())
            };
            if handlers.is_empty() {
                return None;
            }

            let mut current_args = ctx.args.clone();
            let mut args_modified = false;
            let mut perm_override: Option<HookPermissionOverride> = None;

            for handler in &handlers {
                let payload = json!({
                    "session_id": self.session_id_str(),
                    "cwd": self.cwd.to_string_lossy(),
                    "hook_event_name": "PreToolUse",
                    "tool_name": ctx.tool_call.name,
                    "tool_use_id": ctx.tool_call.id,
                    "tool_input": current_args,
                });

                match self
                    .run_handler(handler, &env, "PreToolUse", &payload, cancel.clone())
                    .await
                {
                    HookOutcome::Blocked(reason) => {
                        self.permissions.remove(&ctx.tool_call.id);
                        return Some(BeforeToolCallResult {
                            block: true,
                            reason: Some(reason),
                            terminate: false,
                            args_override: None,
                        });
                    }
                    HookOutcome::NonBlockingError(err) => {
                        self.record_error(err);
                    }
                    HookOutcome::Ok(Some(out)) => {
                        if out.should_continue == Some(false) {
                            self.permissions.remove(&ctx.tool_call.id);
                            return Some(BeforeToolCallResult {
                                block: true,
                                reason: out
                                    .stop_reason
                                    .or(out.reason)
                                    .or_else(|| Some("Stopped by PreToolUse hook".to_owned())),
                                terminate: true,
                                args_override: None,
                            });
                        }
                        if out
                            .decision
                            .as_deref()
                            .is_some_and(|d| d.eq_ignore_ascii_case("block"))
                        {
                            self.permissions.remove(&ctx.tool_call.id);
                            return Some(BeforeToolCallResult {
                                block: true,
                                reason: out
                                    .reason
                                    .or_else(|| Some("Blocked by PreToolUse hook".to_owned())),
                                terminate: false,
                                args_override: None,
                            });
                        }
                        if let Some(spec) = out.hook_specific_output {
                            if let Some(updated) = spec.updated_input {
                                current_args = updated;
                                args_modified = true;
                            }
                            if let Some(decision) = spec.permission_decision.as_deref() {
                                match decision.to_ascii_lowercase().as_str() {
                                    "deny" => {
                                        self.permissions.remove(&ctx.tool_call.id);
                                        return Some(BeforeToolCallResult {
                                            block: true,
                                            reason: spec
                                                .permission_decision_reason
                                                .or(out.reason)
                                                .or_else(|| {
                                                    Some("Denied by PreToolUse hook".to_owned())
                                                }),
                                            terminate: false,
                                            args_override: None,
                                        });
                                    }
                                    "ask" => {
                                        perm_override = Some(HookPermissionOverride::Ask);
                                    }
                                    "allow"
                                        if perm_override != Some(HookPermissionOverride::Ask) =>
                                    {
                                        perm_override = Some(HookPermissionOverride::Allow);
                                    }
                                    _ => {}
                                }
                            }
                        }
                    }
                    HookOutcome::Ok(None) => {}
                }
            }

            if let Some(decision) = perm_override {
                self.permissions.set(&ctx.tool_call.id, decision);
            }

            if args_modified {
                Some(BeforeToolCallResult {
                    block: false,
                    reason: None,
                    terminate: false,
                    args_override: Some(current_args),
                })
            } else {
                None
            }
        })
    }

    fn after_tool_call<'a>(
        &'a self,
        ctx: AfterToolCallCtx<'a>,
        cancel: CancelToken,
    ) -> BoxFuture<'a, Option<AfterToolCallResult>> {
        Box::pin(async move {
            // Ensure no stale override remains if approval middleware did not run.
            self.permissions.remove(&ctx.tool_call.id);

            let (handlers, env) = {
                let guard = self.active.read().unwrap_or_else(|e| e.into_inner());
                let matched: Vec<HookHandlerConfig> = guard
                    .hooks
                    .post_tool_use
                    .iter()
                    .filter(|g| matcher_matches(g.matcher.as_deref(), &ctx.tool_call.name))
                    .flat_map(|g| g.hooks.iter().cloned())
                    .collect();
                (matched, guard.env.clone())
            };
            if handlers.is_empty() {
                return None;
            }

            let response_value = ctx
                .result
                .structured_content
                .clone()
                .unwrap_or_else(|| Value::String(tool_result_text(&ctx.result.content)));
            let payload = json!({
                "session_id": self.session_id_str(),
                "cwd": self.cwd.to_string_lossy(),
                "hook_event_name": "PostToolUse",
                "tool_name": ctx.tool_call.name,
                "tool_use_id": ctx.tool_call.id,
                "tool_input": ctx.args,
                "tool_response": response_value,
                "is_error": ctx.result.is_error,
            });

            let mut extra_notes: Vec<String> = Vec::new();
            let mut terminate: Option<bool> = None;

            for handler in &handlers {
                match self
                    .run_handler(handler, &env, "PostToolUse", &payload, cancel.clone())
                    .await
                {
                    HookOutcome::Blocked(reason) => {
                        extra_notes.push(reason);
                    }
                    HookOutcome::NonBlockingError(err) => {
                        self.record_error(err);
                    }
                    HookOutcome::Ok(Some(out)) => {
                        if out.should_continue == Some(false) {
                            terminate = Some(true);
                            if let Some(reason) = out.stop_reason.or(out.reason.clone()) {
                                extra_notes.push(reason);
                            }
                            break;
                        }
                        if out
                            .decision
                            .as_deref()
                            .is_some_and(|d| d.eq_ignore_ascii_case("block"))
                            && let Some(reason) = out.reason
                        {
                            extra_notes.push(reason);
                        }
                        if let Some(msg) = out.system_message {
                            extra_notes.push(msg);
                        }
                        if let Some(ctx_text) = out.additional_context {
                            extra_notes.push(ctx_text);
                        }
                        if let Some(spec) = out.hook_specific_output
                            && let Some(ctx_text) = spec.additional_context
                        {
                            extra_notes.push(ctx_text);
                        }
                    }
                    HookOutcome::Ok(None) => {}
                }
            }

            if extra_notes.is_empty() && terminate.is_none() {
                return None;
            }

            let mut content = ctx.result.content.clone();
            if !extra_notes.is_empty() {
                content.push(ContentPart::Text(TextContent::plain(format!(
                    "\n[PostToolUse hook feedback]\n{}",
                    extra_notes.join("\n")
                ))));
            }
            Some(AfterToolCallResult {
                content: Some(content),
                details: None,
                structured_content: None,
                is_error: None,
                terminate,
            })
        })
    }

    fn finish_turn<'a>(
        &'a self,
        ctx: FinishTurnCtx<'a>,
        cancel: CancelToken,
    ) -> BoxFuture<'a, Option<TurnDecision>> {
        Box::pin(async move {
            // Only fire `Stop` when the assistant is actually finishing a response (not mid tool-loop,
            // server pause_turn continuation, or on an error/abort exit).
            if !ctx.tool_results.is_empty()
                || matches!(
                    ctx.assistant_message.stop_reason,
                    StopReason::Pending
                        | StopReason::Pause
                        | StopReason::ToolUse
                        | StopReason::Error
                        | StopReason::Aborted
                )
            {
                return None;
            }

            let stop_reason_str = match ctx.assistant_message.stop_reason {
                StopReason::Stop => "stop",
                StopReason::Length => "length",
                StopReason::Pause => "pause",
                StopReason::Pending => "pending",
                StopReason::ToolUse => "tool_use",
                StopReason::Error => "error",
                StopReason::Aborted => "aborted",
            };

            let (handlers, env) = {
                let guard = self.active.read().unwrap_or_else(|e| e.into_inner());
                let matched: Vec<HookHandlerConfig> = guard
                    .hooks
                    .stop
                    .iter()
                    .filter(|g| matcher_matches(g.matcher.as_deref(), stop_reason_str))
                    .flat_map(|g| g.hooks.iter().cloned())
                    .collect();
                (matched, guard.env.clone())
            };
            if handlers.is_empty() {
                *self
                    .stop_block_count
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()) = 0;
                return None;
            }

            let prior_blocks = *self
                .stop_block_count
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let stop_hook_active = prior_blocks > 0;
            let last_assistant_message = ctx.assistant_message.text_output();
            let payload = json!({
                "session_id": self.session_id_str(),
                "cwd": self.cwd.to_string_lossy(),
                "hook_event_name": "Stop",
                "stop_hook_active": stop_hook_active,
                "stop_reason": stop_reason_str,
                "last_assistant_message": last_assistant_message,
            });

            let mut block_reasons: Vec<String> = Vec::new();
            for handler in &handlers {
                match self
                    .run_handler(handler, &env, "Stop", &payload, cancel.clone())
                    .await
                {
                    HookOutcome::Blocked(reason) => {
                        block_reasons.push(reason);
                    }
                    HookOutcome::NonBlockingError(err) => {
                        self.record_error(err);
                    }
                    HookOutcome::Ok(Some(out)) => {
                        if out.should_continue == Some(false) {
                            *self
                                .stop_block_count
                                .lock()
                                .unwrap_or_else(|e| e.into_inner()) = 0;
                            return Some(TurnDecision::End);
                        }
                        if out
                            .decision
                            .as_deref()
                            .is_some_and(|d| d.eq_ignore_ascii_case("block"))
                        {
                            block_reasons
                                .push(out.reason.unwrap_or_else(|| {
                                    "Continue working per Stop hook".to_owned()
                                }));
                        }
                    }
                    HookOutcome::Ok(None) => {}
                }
            }

            if block_reasons.is_empty() {
                *self
                    .stop_block_count
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()) = 0;
                return None;
            }

            if prior_blocks >= MAX_CONSECUTIVE_STOP_BLOCKS {
                self.record_error(format!(
                    "Stop hook blocked {MAX_CONSECUTIVE_STOP_BLOCKS} consecutive times; allowing turn to end"
                ));
                *self
                    .stop_block_count
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()) = 0;
                return None;
            }

            *self
                .stop_block_count
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = prior_blocks + 1;
            let combined = block_reasons.join("\n");
            let cb = self
                .on_stop_block
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            if let Some(cb) = cb {
                cb(combined);
                None
            } else {
                *self
                    .pending_stop_feedback
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()) = Some(combined);
                Some(TurnDecision::Continue)
            }
        })
    }
}
