//! Claude Code-compatible lifecycle hooks covering all 12 single-session lifecycle events:
//! `SessionStart`, `SessionEnd`, `UserPromptSubmit`, `PreToolUse`, `PostToolUse`,
//! `PostToolUseFailure`, `PermissionRequest`, `PreCompact`, `PostCompact`, `Stop`,
//! `StopFailure`, and `Notification`.
//!
//! Configured under `settings.json` -> `hooks`. Supports `type: "command"` (one-shot isolated
//! shell subprocess receiving JSON on `stdin`) and `type: "http"` (JSON `POST` via
//! `HttpTransport`), both with optional `"async": true` background execution.
//!
//! Exit code & JSON output contract mirrors Claude Code:
//! - Exit `0`: allow; JSON on `stdout` supports `continue`, `stopReason`, `decision`, `reason`,
//!   `systemMessage`, `additionalContext`, and `hookSpecificOutput` (`permissionDecision`,
//!   `permissionDecisionReason`, `updatedInput`, `additionalContext`, `decision`). For context-
//!   injecting events (`SessionStart`, `UserPromptSubmit`, `PreCompact`), non-JSON plain text
//!   `stdout` is also accepted as `additionalContext` / extra instructions.
//! - Exit `2`: block the action and feed `stderr` back to the model / caller (`PreToolUse`,
//!   `UserPromptSubmit`, `PreCompact`, `PermissionRequest`, `Stop`, `PostToolUse`,
//!   `PostToolUseFailure`).
//! - Any other non-zero exit code: non-blocking error logged and recorded without aborting the turn.

#[cfg(not(target_os = "ios"))]
use crate::subprocess::{ShellRunOptions, run_shell_command};
use crate::{env::ResolvedEnv, session::project_root};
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
use jimu_kit::{
    AfterCompactionCtx, AfterCompactionResult, BeforeCompactionCtx, BeforeCompactionResult,
    BeforePromptCtx, BeforePromptResult, KitSession, SessionLifecycleHook,
};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::{
    collections::{BTreeMap, HashMap},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, RwLock},
};
use tokio::task::JoinHandle;
use uuid::Uuid;

/// Default per-hook timeout (60 seconds, matching Claude Code).
pub const DEFAULT_HOOK_TIMEOUT_MS: u64 = 60_000;

/// Maximum captured stdout/stderr/HTTP body bytes per hook execution (256 KiB).
pub const MAX_HOOK_OUTPUT_BYTES: usize = 256 * 1024;

/// Maximum consecutive `Stop` hook continuations within a single user prompt to prevent runaway loops.
const MAX_CONSECUTIVE_STOP_BLOCKS: u32 = 3;

/// Permission decision emitted by a `PreToolUse` hook and propagated to downstream approval
/// middlewares (TUI / RPC / ACP).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HookPermissionOverride {
    Allow,
    Ask,
}

/// Decision returned by a `PermissionRequest` hook before surfacing an interactive approval prompt.
#[derive(Debug, Clone, PartialEq)]
pub enum PermissionRequestDecision {
    Ask,
    Allow { updated_input: Option<Value> },
    Deny { message: String, interrupt: bool },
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
    #[serde(default, rename = "SessionStart")]
    pub session_start: Vec<HookMatcherGroup>,
    #[serde(default, rename = "SessionEnd")]
    pub session_end: Vec<HookMatcherGroup>,
    #[serde(default, rename = "UserPromptSubmit")]
    pub user_prompt_submit: Vec<HookMatcherGroup>,
    #[serde(default, rename = "PreToolUse")]
    pub pre_tool_use: Vec<HookMatcherGroup>,
    #[serde(default, rename = "PostToolUse")]
    pub post_tool_use: Vec<HookMatcherGroup>,
    #[serde(default, rename = "PostToolUseFailure")]
    pub post_tool_use_failure: Vec<HookMatcherGroup>,
    #[serde(default, rename = "PermissionRequest")]
    pub permission_request: Vec<HookMatcherGroup>,
    #[serde(default, rename = "PreCompact")]
    pub pre_compact: Vec<HookMatcherGroup>,
    #[serde(default, rename = "PostCompact")]
    pub post_compact: Vec<HookMatcherGroup>,
    #[serde(default, rename = "Stop")]
    pub stop: Vec<HookMatcherGroup>,
    #[serde(default, rename = "StopFailure")]
    pub stop_failure: Vec<HookMatcherGroup>,
    #[serde(default, rename = "Notification")]
    pub notification: Vec<HookMatcherGroup>,
}

impl HooksConfig {
    fn all_event_lists(&self) -> [(&'static str, &[HookMatcherGroup]); 12] {
        [
            ("SessionStart", &self.session_start),
            ("SessionEnd", &self.session_end),
            ("UserPromptSubmit", &self.user_prompt_submit),
            ("PreToolUse", &self.pre_tool_use),
            ("PostToolUse", &self.post_tool_use),
            ("PostToolUseFailure", &self.post_tool_use_failure),
            ("PermissionRequest", &self.permission_request),
            ("PreCompact", &self.pre_compact),
            ("PostCompact", &self.post_compact),
            ("Stop", &self.stop),
            ("StopFailure", &self.stop_failure),
            ("Notification", &self.notification),
        ]
    }

    pub fn is_empty(&self) -> bool {
        self.all_event_lists()
            .iter()
            .all(|(_, groups)| groups.is_empty())
    }

    pub fn handler_count(&self) -> usize {
        self.all_event_lists()
            .iter()
            .flat_map(|(_, groups)| groups.iter())
            .map(|g| g.hooks.len())
            .sum()
    }

    pub fn extend(&mut self, other: Self) {
        self.session_start.extend(other.session_start);
        self.session_end.extend(other.session_end);
        self.user_prompt_submit.extend(other.user_prompt_submit);
        self.pre_tool_use.extend(other.pre_tool_use);
        self.post_tool_use.extend(other.post_tool_use);
        self.post_tool_use_failure
            .extend(other.post_tool_use_failure);
        self.permission_request.extend(other.permission_request);
        self.pre_compact.extend(other.pre_compact);
        self.post_compact.extend(other.post_compact);
        self.stop.extend(other.stop);
        self.stop_failure.extend(other.stop_failure);
        self.notification.extend(other.notification);
    }
}

/// One matcher entry grouping a regex `matcher` and its ordered list of hook handlers.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct HookMatcherGroup {
    /// Optional regex matching the event target (`""` or `"*"` matches everything).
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
        /// Run in the background without blocking the active lifecycle step.
        #[serde(default, rename = "async", skip_serializing_if = "is_false")]
        is_async: bool,
        /// Optional custom status message metadata (Claude Code convention).
        #[serde(
            default,
            rename = "statusMessage",
            skip_serializing_if = "Option::is_none"
        )]
        status_message: Option<String>,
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
        /// Run in the background without blocking the active lifecycle step.
        #[serde(default, rename = "async", skip_serializing_if = "is_false")]
        is_async: bool,
        /// Optional custom status message metadata (Claude Code convention).
        #[serde(
            default,
            rename = "statusMessage",
            skip_serializing_if = "Option::is_none"
        )]
        status_message: Option<String>,
    },
}

fn is_false(v: &bool) -> bool {
    !*v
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

    fn is_async(&self) -> bool {
        match self {
            Self::Command { is_async, .. } | Self::Http { is_async, .. } => *is_async,
        }
    }
}

/// Validate a parsed `HooksConfig` (regex compilation, non-empty commands/URLs).
pub fn validate_hooks_config(cfg: &HooksConfig) -> Result<(), String> {
    for (event_name, groups) in cfg.all_event_lists() {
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
    #[serde(default)]
    decision: Option<PermissionDecisionJson>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PermissionDecisionJson {
    #[serde(default)]
    behavior: Option<String>,
    #[serde(default)]
    updated_input: Option<Value>,
    #[serde(default)]
    message: Option<String>,
    #[serde(default)]
    interrupt: Option<bool>,
}

enum HookOutcome {
    Ok(Option<Box<HookOutputJson>>),
    PlainText(String),
    Blocked(String),
    NonBlockingError(String),
}

struct ActiveHookConfig {
    hooks: HooksConfig,
    env: ResolvedEnv,
}

type FollowUpCallback = Arc<dyn Fn(String) + Send + Sync>;

/// Hot-reloadable runtime executing Claude Code-compatible lifecycle hooks across TUI, RPC, ACP,
/// and print modes.
pub struct HookRuntime {
    active: RwLock<ActiveHookConfig>,
    cwd: PathBuf,
    project_dir: PathBuf,
    transport: Arc<dyn HttpTransport>,
    session_id: RwLock<String>,
    transcript_path: RwLock<Option<PathBuf>>,
    permission_mode: RwLock<String>,
    on_stop_block: RwLock<Option<FollowUpCallback>>,
    pending_stop_feedback: Mutex<Option<String>>,
    pending_reminders: Mutex<Vec<String>>,
    permissions: HookPermissionOverrides,
    stop_block_count: Mutex<u32>,
    errors: Arc<Mutex<Vec<String>>>,
    async_cancel: CancelToken,
    async_tasks: Mutex<Vec<JoinHandle<()>>>,
}

impl Drop for HookRuntime {
    fn drop(&mut self) {
        self.async_cancel.cancel();
    }
}

impl HookRuntime {
    pub fn new(
        hooks: HooksConfig,
        cwd: PathBuf,
        env: ResolvedEnv,
        transport: Arc<dyn HttpTransport>,
    ) -> Self {
        let project_dir = project_root(&cwd);
        Self {
            active: RwLock::new(ActiveHookConfig { hooks, env }),
            cwd,
            project_dir,
            transport,
            session_id: RwLock::new(String::new()),
            transcript_path: RwLock::new(None),
            permission_mode: RwLock::new("default".to_owned()),
            on_stop_block: RwLock::new(None),
            pending_stop_feedback: Mutex::new(None),
            pending_reminders: Mutex::new(Vec::new()),
            permissions: HookPermissionOverrides::default(),
            stop_block_count: Mutex::new(0),
            errors: Arc::new(Mutex::new(Vec::new())),
            async_cancel: CancelToken::new(),
            async_tasks: Mutex::new(Vec::new()),
        }
    }

    pub fn set_session_id(&self, session_id: String) {
        *self.session_id.write().unwrap_or_else(|e| e.into_inner()) = session_id;
    }

    pub fn set_transcript_path(&self, path: Option<PathBuf>) {
        *self
            .transcript_path
            .write()
            .unwrap_or_else(|e| e.into_inner()) = path;
    }

    pub fn set_permission_mode(&self, mode: impl Into<String>) {
        *self
            .permission_mode
            .write()
            .unwrap_or_else(|e| e.into_inner()) = mode.into();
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

    /// Cancel any in-flight `async: true` hook tasks and wait briefly for cleanup.
    pub async fn shutdown(&self) {
        self.async_cancel.cancel();
        let handles =
            std::mem::take(&mut *self.async_tasks.lock().unwrap_or_else(|e| e.into_inner()));
        for handle in handles {
            let _ = handle.await;
        }
    }

    /// Wait for all currently spawned `async: true` hook tasks to finish (useful in tests and
    /// clean teardown).
    pub async fn wait_async_hooks(&self) {
        let handles =
            std::mem::take(&mut *self.async_tasks.lock().unwrap_or_else(|e| e.into_inner()));
        for handle in handles {
            let _ = handle.await;
        }
    }

    fn record_error(&self, msg: String) {
        record_error_into(&self.errors, msg);
    }

    fn session_id_str(&self) -> String {
        self.session_id
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn transcript_path_str(&self) -> String {
        self.transcript_path
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default()
    }

    fn permission_mode_str(&self) -> String {
        self.permission_mode
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn base_payload(&self, event_name: &str) -> Map<String, Value> {
        let mut map = Map::new();
        map.insert("session_id".into(), Value::String(self.session_id_str()));
        map.insert(
            "transcript_path".into(),
            Value::String(self.transcript_path_str()),
        );
        map.insert(
            "cwd".into(),
            Value::String(self.cwd.to_string_lossy().into_owned()),
        );
        map.insert(
            "permission_mode".into(),
            Value::String(self.permission_mode_str()),
        );
        map.insert("hook_event_name".into(), Value::String(event_name.into()));
        map
    }

    fn match_handlers<F>(
        &self,
        selector: F,
        candidate: &str,
    ) -> (Vec<HookHandlerConfig>, ResolvedEnv)
    where
        F: FnOnce(&HooksConfig) -> &[HookMatcherGroup],
    {
        let guard = self.active.read().unwrap_or_else(|e| e.into_inner());
        let matched = selector(&guard.hooks)
            .iter()
            .filter(|g| matcher_matches(g.matcher.as_deref(), candidate))
            .flat_map(|g| g.hooks.iter().cloned())
            .collect();
        (matched, guard.env.clone())
    }

    fn spawn_async_handler(
        &self,
        handler: HookHandlerConfig,
        env: ResolvedEnv,
        event_name: &'static str,
        payload: Value,
    ) {
        let Ok(rt_handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let cwd = self.cwd.clone();
        let project_dir = self.project_dir.clone();
        let session_id = self.session_id_str();
        let transport = Arc::clone(&self.transport);
        let errors = Arc::clone(&self.errors);
        let cancel = self.async_cancel.clone();
        let handle = rt_handle.spawn(async move {
            let outcome = execute_handler(
                &handler,
                &env,
                &cwd,
                &project_dir,
                &session_id,
                &transport,
                event_name,
                &payload,
                None,
                cancel,
            )
            .await;
            if let HookOutcome::NonBlockingError(err) = outcome {
                record_error_into(&errors, err);
            }
        });
        let mut tasks = self.async_tasks.lock().unwrap_or_else(|e| e.into_inner());
        tasks.retain(|h| !h.is_finished());
        tasks.push(handle);
    }

    async fn run_handler(
        &self,
        handler: &HookHandlerConfig,
        env: &ResolvedEnv,
        event_name: &'static str,
        payload: &Value,
        env_file: Option<&Path>,
        cancel: CancelToken,
    ) -> HookOutcome {
        if handler.is_async() {
            self.spawn_async_handler(handler.clone(), env.clone(), event_name, payload.clone());
            return HookOutcome::Ok(None);
        }
        let session_id = self.session_id_str();
        execute_handler(
            handler,
            env,
            &self.cwd,
            &self.project_dir,
            &session_id,
            &self.transport,
            event_name,
            payload,
            env_file,
            cancel,
        )
        .await
    }

    /// Fire `SessionStart` hooks for a new, resumed, cleared, or compacted session.
    ///
    /// Returns any collected `additionalContext` strings (and automatically writes them into
    /// `session.set_context("session_start_hook", ...)` when `session` is provided).
    pub async fn run_session_start(
        &self,
        source: &str,
        model_id: Option<&str>,
        session: Option<&KitSession>,
        cancel: CancelToken,
    ) -> Vec<String> {
        let (handlers, mut env) = self.match_handlers(|h| &h.session_start, source);
        if handlers.is_empty() {
            return Vec::new();
        }

        let mut map = self.base_payload("SessionStart");
        map.insert("source".into(), Value::String(source.to_owned()));
        if let Some(model) = model_id {
            map.insert("model".into(), Value::String(model.to_owned()));
        }
        let payload = Value::Object(map);

        let mut contexts: Vec<String> = Vec::new();
        let mut env_updates: Vec<(String, String)> = Vec::new();

        for handler in &handlers {
            let env_file_path = (!handler.is_async()
                && matches!(handler, HookHandlerConfig::Command { .. }))
            .then(|| {
                let path =
                    std::env::temp_dir().join(format!("jimu-hook-env-{}.sh", Uuid::now_v7()));
                let _ = std::fs::write(&path, "");
                path
            });

            let outcome = self
                .run_handler(
                    handler,
                    &env,
                    "SessionStart",
                    &payload,
                    env_file_path.as_deref(),
                    cancel.clone(),
                )
                .await;

            if let Some(path) = env_file_path {
                if let Ok(content) = std::fs::read_to_string(&path) {
                    let parsed = parse_env_file_assignments(&content);
                    if !parsed.is_empty() {
                        for (k, v) in &parsed {
                            let _ = env.set(k, Some(v.clone()));
                        }
                        env_updates.extend(parsed);
                    }
                }
                let _ = std::fs::remove_file(&path);
            }

            match outcome {
                HookOutcome::Ok(Some(out)) => collect_context_fields(&out, &mut contexts),
                HookOutcome::PlainText(text) => contexts.push(text),
                HookOutcome::Blocked(reason) => {
                    self.record_error(format!("SessionStart hook warning: {reason}"));
                }
                HookOutcome::NonBlockingError(err) => self.record_error(err),
                HookOutcome::Ok(None) => {}
            }
        }

        if !env_updates.is_empty() {
            let mut active = self.active.write().unwrap_or_else(|e| e.into_inner());
            for (k, v) in env_updates {
                let _ = active.env.set(&k, Some(v));
            }
        }

        if !contexts.is_empty()
            && let Some(session) = session
        {
            let _ = session.set_context("session_start_hook", contexts.join("\n\n"));
        }

        contexts
    }

    /// Fire `SessionEnd` hooks when closing, clearing, or switching away from a session.
    pub async fn run_session_end(&self, reason: &str, cancel: CancelToken) {
        let (handlers, env) = self.match_handlers(|h| &h.session_end, reason);
        if handlers.is_empty() {
            return;
        }
        let mut map = self.base_payload("SessionEnd");
        map.insert("reason".into(), Value::String(reason.to_owned()));
        let payload = Value::Object(map);

        for handler in &handlers {
            match self
                .run_handler(handler, &env, "SessionEnd", &payload, None, cancel.clone())
                .await
            {
                HookOutcome::NonBlockingError(err) => self.record_error(err),
                HookOutcome::Blocked(reason) => {
                    self.record_error(format!("SessionEnd hook warning: {reason}"));
                }
                HookOutcome::Ok(_) | HookOutcome::PlainText(_) => {}
            }
        }
    }

    /// Fire `PermissionRequest` hooks before surfacing an interactive approval dialog.
    pub async fn run_permission_request(
        &self,
        tool_name: &str,
        tool_use_id: &str,
        tool_input: &Value,
        cancel: CancelToken,
    ) -> PermissionRequestDecision {
        let (handlers, env) = self.match_handlers(|h| &h.permission_request, tool_name);
        if handlers.is_empty() {
            return PermissionRequestDecision::Ask;
        }

        let mut map = self.base_payload("PermissionRequest");
        map.insert("tool_name".into(), Value::String(tool_name.to_owned()));
        map.insert("tool_use_id".into(), Value::String(tool_use_id.to_owned()));
        map.insert("tool_input".into(), tool_input.clone());
        let payload = Value::Object(map);

        for handler in &handlers {
            match self
                .run_handler(
                    handler,
                    &env,
                    "PermissionRequest",
                    &payload,
                    None,
                    cancel.clone(),
                )
                .await
            {
                HookOutcome::Blocked(reason) => {
                    return PermissionRequestDecision::Deny {
                        message: reason,
                        interrupt: false,
                    };
                }
                HookOutcome::NonBlockingError(err) => self.record_error(err),
                HookOutcome::Ok(Some(out)) => {
                    if out.should_continue == Some(false) {
                        return PermissionRequestDecision::Deny {
                            message: out
                                .stop_reason
                                .or(out.reason)
                                .unwrap_or_else(|| "Denied by PermissionRequest hook".to_owned()),
                            interrupt: true,
                        };
                    }
                    if let Some(spec) = out.hook_specific_output {
                        if let Some(dec) = spec.decision
                            && let Some(behavior) = dec.behavior.as_deref()
                        {
                            if behavior.eq_ignore_ascii_case("allow") {
                                return PermissionRequestDecision::Allow {
                                    updated_input: dec.updated_input.or(spec.updated_input),
                                };
                            }
                            if behavior.eq_ignore_ascii_case("deny") {
                                return PermissionRequestDecision::Deny {
                                    message: dec
                                        .message
                                        .or(spec.permission_decision_reason)
                                        .or(out.reason)
                                        .unwrap_or_else(|| {
                                            "Denied by PermissionRequest hook".to_owned()
                                        }),
                                    interrupt: dec.interrupt.unwrap_or(false),
                                };
                            }
                        }
                        if let Some(perm) = spec.permission_decision.as_deref() {
                            if perm.eq_ignore_ascii_case("allow") {
                                return PermissionRequestDecision::Allow {
                                    updated_input: spec.updated_input,
                                };
                            }
                            if perm.eq_ignore_ascii_case("deny") {
                                return PermissionRequestDecision::Deny {
                                    message: spec
                                        .permission_decision_reason
                                        .or(out.reason)
                                        .unwrap_or_else(|| {
                                            "Denied by PermissionRequest hook".to_owned()
                                        }),
                                    interrupt: false,
                                };
                            }
                        }
                    }
                    if let Some(dec) = out.decision.as_deref() {
                        if dec.eq_ignore_ascii_case("allow") || dec.eq_ignore_ascii_case("approve")
                        {
                            return PermissionRequestDecision::Allow {
                                updated_input: None,
                            };
                        }
                        if dec.eq_ignore_ascii_case("deny") || dec.eq_ignore_ascii_case("block") {
                            return PermissionRequestDecision::Deny {
                                message: out.reason.unwrap_or_else(|| {
                                    "Denied by PermissionRequest hook".to_owned()
                                }),
                                interrupt: false,
                            };
                        }
                    }
                }
                HookOutcome::Ok(None) | HookOutcome::PlainText(_) => {}
            }
        }

        PermissionRequestDecision::Ask
    }

    /// Fire `Notification` hooks (`permission_prompt`, `idle_prompt`, `error`, etc.).
    pub async fn run_notification(
        &self,
        notification_type: &str,
        message: &str,
        title: Option<&str>,
        cancel: CancelToken,
    ) {
        let (handlers, env) = self.match_handlers(|h| &h.notification, notification_type);
        if handlers.is_empty() {
            return;
        }
        let mut map = self.base_payload("Notification");
        map.insert("message".into(), Value::String(message.to_owned()));
        map.insert(
            "notification_type".into(),
            Value::String(notification_type.to_owned()),
        );
        if let Some(t) = title {
            map.insert("title".into(), Value::String(t.to_owned()));
        }
        let payload = Value::Object(map);

        for handler in &handlers {
            match self
                .run_handler(
                    handler,
                    &env,
                    "Notification",
                    &payload,
                    None,
                    cancel.clone(),
                )
                .await
            {
                HookOutcome::NonBlockingError(err) => self.record_error(err),
                HookOutcome::Blocked(reason) => {
                    self.record_error(format!("Notification hook warning: {reason}"));
                }
                HookOutcome::Ok(_) | HookOutcome::PlainText(_) => {}
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn execute_handler(
    handler: &HookHandlerConfig,
    env: &ResolvedEnv,
    cwd: &Path,
    project_dir: &Path,
    session_id: &str,
    transport: &Arc<dyn HttpTransport>,
    event_name: &str,
    payload: &Value,
    env_file: Option<&Path>,
    cancel: CancelToken,
) -> HookOutcome {
    let timeout_ms = handler.timeout_ms();
    match handler {
        HookHandlerConfig::Command { command, .. } => {
            #[cfg(target_os = "ios")]
            {
                let _ = (
                    command,
                    env,
                    cwd,
                    project_dir,
                    session_id,
                    event_name,
                    payload,
                    env_file,
                    timeout_ms,
                    cancel,
                );
                HookOutcome::NonBlockingError("command hooks are not supported on iOS".to_owned())
            }
            #[cfg(not(target_os = "ios"))]
            {
                let Ok(input_bytes) = serde_json::to_vec(payload) else {
                    return HookOutcome::NonBlockingError(
                        "failed to serialize hook payload".into(),
                    );
                };
                let cwd_str = cwd.to_string_lossy().into_owned();
                let project_str = project_dir.to_string_lossy().into_owned();
                let env_file_str = env_file.map(|p| p.to_string_lossy().into_owned());
                let mut extra_env: Vec<(&str, &str)> = vec![
                    ("JIMU_HOOK_EVENT", event_name),
                    ("JIMU_CWD", cwd_str.as_str()),
                    ("JIMU_PROJECT_DIR", project_str.as_str()),
                    ("CLAUDE_PROJECT_DIR", project_str.as_str()),
                    ("JIMU_SESSION_ID", session_id),
                ];
                if let Some(path_str) = env_file_str.as_deref() {
                    extra_env.push(("JIMU_ENV_FILE", path_str));
                    extra_env.push(("CLAUDE_ENV_FILE", path_str));
                }
                match run_shell_command(
                    ShellRunOptions {
                        command,
                        cwd,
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
                            0 => parse_hook_stdout(event_name, command, &stdout),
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
        }
        HookHandlerConfig::Http { url, headers, .. } => {
            let Ok(body_bytes) = serde_json::to_vec(payload) else {
                return HookOutcome::NonBlockingError("failed to serialize hook payload".into());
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
            let resp = match transport.send(req, cancel).await {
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
            parse_hook_stdout(event_name, url, &body_str)
        }
    }
}

fn parse_hook_stdout(event_name: &str, label: &str, raw: &str) -> HookOutcome {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return HookOutcome::Ok(None);
    }
    if trimmed.starts_with('{') {
        match serde_json::from_str::<HookOutputJson>(trimmed) {
            Ok(parsed) => HookOutcome::Ok(Some(Box::new(parsed))),
            Err(err) => HookOutcome::NonBlockingError(format!(
                "{event_name} hook `{label}` returned invalid JSON: {err}"
            )),
        }
    } else {
        HookOutcome::PlainText(trimmed.to_owned())
    }
}

fn collect_context_fields(out: &HookOutputJson, dst: &mut Vec<String>) {
    if let Some(msg) = out.system_message.as_deref()
        && !msg.trim().is_empty()
    {
        dst.push(msg.trim().to_owned());
    }
    if let Some(ctx) = out.additional_context.as_deref()
        && !ctx.trim().is_empty()
    {
        dst.push(ctx.trim().to_owned());
    }
    if let Some(spec) = &out.hook_specific_output
        && let Some(ctx) = spec.additional_context.as_deref()
        && !ctx.trim().is_empty()
    {
        dst.push(ctx.trim().to_owned());
    }
}

fn parse_env_file_assignments(content: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for raw_line in content.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let line = line.strip_prefix("export ").map(str::trim).unwrap_or(line);
        let Some((key, val)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim();
        if key.is_empty()
            || !key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
            || key.chars().next().is_some_and(|c| c.is_ascii_digit())
        {
            continue;
        }
        let val = val.trim();
        let unquoted = if (val.starts_with('"') && val.ends_with('"') && val.len() >= 2)
            || (val.starts_with('\'') && val.ends_with('\'') && val.len() >= 2)
        {
            &val[1..val.len() - 1]
        } else {
            val
        };
        out.push((key.to_owned(), unquoted.to_owned()));
    }
    out
}

fn classify_stop_failure(error_message: Option<&str>) -> &'static str {
    let Some(raw) = error_message else {
        return "unknown";
    };
    let lower = raw.to_ascii_lowercase();
    if lower.contains("429") || lower.contains("rate limit") || lower.contains("too many requests")
    {
        "rate_limit"
    } else if lower.contains("401")
        || lower.contains("unauthorized")
        || lower.contains("invalid api key")
        || lower.contains("authentication")
    {
        "authentication_failed"
    } else if lower.contains("402")
        || lower.contains("billing")
        || lower.contains("insufficient_quota")
        || lower.contains("credit")
    {
        "billing_error"
    } else if lower.contains("max_tokens")
        || lower.contains("max output")
        || lower.contains("output token")
    {
        "max_output_tokens"
    } else if lower.contains("400")
        || lower.contains("invalid_request")
        || lower.contains("context_length")
        || lower.contains("too many tokens")
    {
        "invalid_request"
    } else if lower.contains("500")
        || lower.contains("502")
        || lower.contains("503")
        || lower.contains("504")
        || lower.contains("overloaded")
        || lower.contains("internal server error")
    {
        "server_error"
    } else {
        "unknown"
    }
}

fn record_error_into(errors: &Arc<Mutex<Vec<String>>>, msg: String) {
    tracing::warn!(target: "jimu::hooks", "{msg}");
    let mut guard = errors.lock().unwrap_or_else(|e| e.into_inner());
    const MAX_STORED_HOOK_ERRORS: usize = 128;
    if guard.len() >= MAX_STORED_HOOK_ERRORS {
        let excess = guard.len() + 1 - MAX_STORED_HOOK_ERRORS;
        guard.drain(..excess);
    }
    guard.push(msg);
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

impl SessionLifecycleHook for HookRuntime {
    fn before_prompt<'a>(
        &'a self,
        ctx: BeforePromptCtx<'a>,
        cancel: CancelToken,
    ) -> BoxFuture<'a, Option<BeforePromptResult>> {
        Box::pin(async move {
            let (handlers, env) = self.match_handlers(|h| &h.user_prompt_submit, "");
            if handlers.is_empty() {
                return None;
            }

            let mut map = self.base_payload("UserPromptSubmit");
            map.insert(
                "session_id".into(),
                Value::String(ctx.session_id.to_owned()),
            );
            map.insert("prompt".into(), Value::String(ctx.prompt.to_owned()));
            let payload = Value::Object(map);

            let mut contexts: Vec<String> = Vec::new();
            for handler in &handlers {
                match self
                    .run_handler(
                        handler,
                        &env,
                        "UserPromptSubmit",
                        &payload,
                        None,
                        cancel.clone(),
                    )
                    .await
                {
                    HookOutcome::Blocked(reason) => {
                        return Some(BeforePromptResult {
                            block: true,
                            reason: Some(reason),
                            additional_context: None,
                        });
                    }
                    HookOutcome::NonBlockingError(err) => self.record_error(err),
                    HookOutcome::PlainText(text) => contexts.push(text),
                    HookOutcome::Ok(Some(out)) => {
                        if out.should_continue == Some(false) {
                            return Some(BeforePromptResult {
                                block: true,
                                reason: Some(out.stop_reason.or(out.reason).unwrap_or_else(|| {
                                    "Blocked by UserPromptSubmit hook".to_owned()
                                })),
                                additional_context: None,
                            });
                        }
                        if out
                            .decision
                            .as_deref()
                            .is_some_and(|d| d.eq_ignore_ascii_case("block"))
                        {
                            return Some(BeforePromptResult {
                                block: true,
                                reason: Some(out.reason.unwrap_or_else(|| {
                                    "Blocked by UserPromptSubmit hook".to_owned()
                                })),
                                additional_context: None,
                            });
                        }
                        collect_context_fields(&out, &mut contexts);
                    }
                    HookOutcome::Ok(None) => {}
                }
            }

            if contexts.is_empty() {
                None
            } else {
                Some(BeforePromptResult {
                    block: false,
                    reason: None,
                    additional_context: Some(contexts.join("\n\n")),
                })
            }
        })
    }

    fn before_compaction<'a>(
        &'a self,
        ctx: BeforeCompactionCtx<'a>,
        cancel: CancelToken,
    ) -> BoxFuture<'a, Option<BeforeCompactionResult>> {
        Box::pin(async move {
            let trigger = ctx.trigger.as_str();
            let (handlers, env) = self.match_handlers(|h| &h.pre_compact, trigger);
            if handlers.is_empty() {
                return None;
            }

            let mut map = self.base_payload("PreCompact");
            map.insert(
                "session_id".into(),
                Value::String(ctx.session_id.to_owned()),
            );
            map.insert("trigger".into(), Value::String(trigger.to_owned()));
            map.insert("tokens_before".into(), json!(ctx.tokens_before));
            map.insert(
                "custom_instructions".into(),
                ctx.custom_instructions
                    .map(|s| Value::String(s.to_owned()))
                    .unwrap_or(Value::Null),
            );
            let payload = Value::Object(map);

            let mut extra_instructions: Vec<String> = Vec::new();
            for handler in &handlers {
                match self
                    .run_handler(handler, &env, "PreCompact", &payload, None, cancel.clone())
                    .await
                {
                    HookOutcome::Blocked(reason) => {
                        return Some(BeforeCompactionResult {
                            block: true,
                            reason: Some(reason),
                            custom_instructions: None,
                        });
                    }
                    HookOutcome::NonBlockingError(err) => self.record_error(err),
                    HookOutcome::PlainText(text) => extra_instructions.push(text),
                    HookOutcome::Ok(Some(out)) => {
                        if out.should_continue == Some(false)
                            || out
                                .decision
                                .as_deref()
                                .is_some_and(|d| d.eq_ignore_ascii_case("block"))
                        {
                            return Some(BeforeCompactionResult {
                                block: true,
                                reason: Some(
                                    out.stop_reason
                                        .or(out.reason)
                                        .unwrap_or_else(|| "Blocked by PreCompact hook".to_owned()),
                                ),
                                custom_instructions: None,
                            });
                        }
                        collect_context_fields(&out, &mut extra_instructions);
                    }
                    HookOutcome::Ok(None) => {}
                }
            }

            if extra_instructions.is_empty() {
                None
            } else {
                Some(BeforeCompactionResult {
                    block: false,
                    reason: None,
                    custom_instructions: Some(extra_instructions.join("\n\n")),
                })
            }
        })
    }

    fn after_compaction<'a>(
        &'a self,
        ctx: AfterCompactionCtx<'a>,
        cancel: CancelToken,
    ) -> BoxFuture<'a, Option<AfterCompactionResult>> {
        Box::pin(async move {
            let trigger = ctx.trigger.as_str();
            let (handlers, env) = self.match_handlers(|h| &h.post_compact, trigger);
            let mut contexts: Vec<String> = Vec::new();

            if !handlers.is_empty() {
                let mut map = self.base_payload("PostCompact");
                map.insert(
                    "session_id".into(),
                    Value::String(ctx.session_id.to_owned()),
                );
                map.insert("trigger".into(), Value::String(trigger.to_owned()));
                map.insert("tokens_before".into(), json!(ctx.tokens_before));
                map.insert(
                    "compact_summary".into(),
                    Value::String(ctx.summary.to_owned()),
                );
                map.insert(
                    "first_kept_entry_id".into(),
                    Value::String(ctx.first_kept_entry_id.to_owned()),
                );
                let payload = Value::Object(map);

                for handler in &handlers {
                    match self
                        .run_handler(handler, &env, "PostCompact", &payload, None, cancel.clone())
                        .await
                    {
                        HookOutcome::NonBlockingError(err) => self.record_error(err),
                        HookOutcome::Blocked(reason) => {
                            self.record_error(format!("PostCompact hook warning: {reason}"));
                        }
                        HookOutcome::PlainText(text) => contexts.push(text),
                        HookOutcome::Ok(Some(out)) => collect_context_fields(&out, &mut contexts),
                        HookOutcome::Ok(None) => {}
                    }
                }
            }

            // Also fire Claude Code-compatible `SessionStart(source="compact")` hooks if configured.
            let compact_start_contexts =
                self.run_session_start("compact", None, None, cancel).await;
            contexts.extend(compact_start_contexts);

            if contexts.is_empty() {
                None
            } else {
                Some(AfterCompactionResult {
                    additional_context: Some(contexts.join("\n\n")),
                })
            }
        })
    }
}

impl AgentMiddleware for HookRuntime {
    fn transform_context<'a>(
        &'a self,
        mut messages: Vec<AgentMessage>,
        _cancel: CancelToken,
    ) -> BoxFuture<'a, Vec<AgentMessage>> {
        Box::pin(async move {
            let reminders = std::mem::take(
                &mut *self
                    .pending_reminders
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()),
            );
            if !reminders.is_empty() {
                messages.push(AgentMessage::Llm(Message::User(UserMessage::meta_text(
                    format!(
                        "<system-reminder>\n{}\n</system-reminder>",
                        reminders.join("\n\n")
                    ),
                    crate::providers::now_ms(),
                ))));
            }
            if let Some(feedback) = self
                .pending_stop_feedback
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take()
            {
                messages.push(AgentMessage::Llm(Message::User(UserMessage::text(
                    feedback,
                    crate::providers::now_ms(),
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
            let (handlers, env) = self.match_handlers(|h| &h.pre_tool_use, &ctx.tool_call.name);
            if handlers.is_empty() {
                return None;
            }

            let mut current_args = ctx.args.clone();
            let mut args_modified = false;
            let mut perm_override: Option<HookPermissionOverride> = None;

            for handler in &handlers {
                let mut map = self.base_payload("PreToolUse");
                map.insert(
                    "tool_name".into(),
                    Value::String(ctx.tool_call.name.clone()),
                );
                map.insert(
                    "tool_use_id".into(),
                    Value::String(ctx.tool_call.id.clone()),
                );
                map.insert("tool_input".into(), current_args.clone());
                let payload = Value::Object(map);

                match self
                    .run_handler(handler, &env, "PreToolUse", &payload, None, cancel.clone())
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
                        let mut extra_ctx = Vec::new();
                        collect_context_fields(&out, &mut extra_ctx);
                        if !extra_ctx.is_empty() {
                            self.pending_reminders
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .extend(extra_ctx);
                        }

                        if out.should_continue == Some(false) {
                            self.permissions.remove(&ctx.tool_call.id);
                            return Some(BeforeToolCallResult {
                                block: true,
                                reason: Some(
                                    out.stop_reason
                                        .or(out.reason)
                                        .unwrap_or_else(|| "Stopped by PreToolUse hook".to_owned()),
                                ),
                                terminate: true,
                                args_override: None,
                            });
                        }

                        if let Some(spec) = out.hook_specific_output {
                            if let Some(updated) = spec.updated_input {
                                current_args = updated;
                                args_modified = true;
                            }
                            if let Some(decision) = spec.permission_decision.as_deref() {
                                if decision.eq_ignore_ascii_case("deny") {
                                    self.permissions.remove(&ctx.tool_call.id);
                                    return Some(BeforeToolCallResult {
                                        block: true,
                                        reason: Some(
                                            spec.permission_decision_reason
                                                .or(out.reason)
                                                .unwrap_or_else(|| {
                                                    "Denied by PreToolUse hook".to_owned()
                                                }),
                                        ),
                                        terminate: false,
                                        args_override: None,
                                    });
                                } else if decision.eq_ignore_ascii_case("allow") {
                                    perm_override = Some(HookPermissionOverride::Allow);
                                } else if decision.eq_ignore_ascii_case("ask") {
                                    perm_override = Some(HookPermissionOverride::Ask);
                                }
                            }
                        }

                        if let Some(decision) = out.decision.as_deref() {
                            if decision.eq_ignore_ascii_case("block")
                                || decision.eq_ignore_ascii_case("deny")
                            {
                                self.permissions.remove(&ctx.tool_call.id);
                                return Some(BeforeToolCallResult {
                                    block: true,
                                    reason: Some(out.reason.unwrap_or_else(|| {
                                        "Blocked by PreToolUse hook".to_owned()
                                    })),
                                    terminate: false,
                                    args_override: None,
                                });
                            } else if decision.eq_ignore_ascii_case("approve")
                                || decision.eq_ignore_ascii_case("allow")
                            {
                                perm_override = Some(HookPermissionOverride::Allow);
                            }
                        }
                    }
                    HookOutcome::Ok(None) | HookOutcome::PlainText(_) => {}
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

            let is_failure = ctx.result.is_error;
            let event_name = if is_failure {
                "PostToolUseFailure"
            } else {
                "PostToolUse"
            };
            let (handlers, env) = self.match_handlers(
                |h| {
                    if is_failure {
                        &h.post_tool_use_failure
                    } else {
                        &h.post_tool_use
                    }
                },
                &ctx.tool_call.name,
            );
            if handlers.is_empty() {
                return None;
            }

            let mut map = self.base_payload(event_name);
            map.insert(
                "tool_name".into(),
                Value::String(ctx.tool_call.name.clone()),
            );
            map.insert(
                "tool_use_id".into(),
                Value::String(ctx.tool_call.id.clone()),
            );
            map.insert("tool_input".into(), ctx.args.clone());
            if is_failure {
                map.insert(
                    "error".into(),
                    Value::String(tool_result_text(&ctx.result.content)),
                );
                map.insert("is_interrupt".into(), Value::Bool(cancel.is_cancelled()));
            } else {
                let response_value = ctx
                    .result
                    .structured_content
                    .clone()
                    .unwrap_or_else(|| Value::String(tool_result_text(&ctx.result.content)));
                map.insert("tool_response".into(), response_value);
            }
            let payload = Value::Object(map);

            let mut extra_notes: Vec<String> = Vec::new();
            let mut terminate: Option<bool> = None;

            for handler in &handlers {
                match self
                    .run_handler(handler, &env, event_name, &payload, None, cancel.clone())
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
                            && let Some(reason) = out.reason.clone()
                        {
                            extra_notes.push(reason);
                        }
                        collect_context_fields(&out, &mut extra_notes);
                    }
                    HookOutcome::Ok(None) | HookOutcome::PlainText(_) => {}
                }
            }

            if extra_notes.is_empty() && terminate.is_none() {
                return None;
            }

            let mut content = ctx.result.content.clone();
            if !extra_notes.is_empty() {
                content.push(ContentPart::Text(TextContent::plain(format!(
                    "\n[{event_name} hook feedback]\n{}",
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
            // Fire `StopFailure` when a turn terminates due to an API / provider error.
            if ctx.assistant_message.stop_reason == StopReason::Error {
                *self
                    .stop_block_count
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()) = 0;
                let error_kind =
                    classify_stop_failure(ctx.assistant_message.error_message.as_deref());
                let (handlers, env) = self.match_handlers(|h| &h.stop_failure, error_kind);
                if !handlers.is_empty() {
                    let mut map = self.base_payload("StopFailure");
                    map.insert("error".into(), Value::String(error_kind.to_owned()));
                    map.insert(
                        "error_details".into(),
                        Value::String(
                            ctx.assistant_message
                                .error_message
                                .clone()
                                .unwrap_or_default(),
                        ),
                    );
                    map.insert(
                        "last_assistant_message".into(),
                        Value::String(ctx.assistant_message.text_output()),
                    );
                    let payload = Value::Object(map);
                    // Use an independent cancel token so an error-exit turn can still deliver its
                    // failure hook cleanly unless the runtime itself is shutting down.
                    let hook_cancel = self.async_cancel.clone();
                    for handler in &handlers {
                        match self
                            .run_handler(
                                handler,
                                &env,
                                "StopFailure",
                                &payload,
                                None,
                                hook_cancel.clone(),
                            )
                            .await
                        {
                            HookOutcome::NonBlockingError(err) => self.record_error(err),
                            HookOutcome::Blocked(reason) => {
                                self.record_error(format!("StopFailure hook warning: {reason}"));
                            }
                            HookOutcome::Ok(_) | HookOutcome::PlainText(_) => {}
                        }
                    }
                }
                return None;
            }

            // Only fire `Stop` when the assistant is actually finishing a response (not mid tool-loop,
            // server pause_turn continuation, or on an abort exit).
            if !ctx.tool_results.is_empty()
                || matches!(
                    ctx.assistant_message.stop_reason,
                    StopReason::Pending
                        | StopReason::Pause
                        | StopReason::ToolUse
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

            let (handlers, env) = self.match_handlers(|h| &h.stop, stop_reason_str);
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
            let mut map = self.base_payload("Stop");
            map.insert("stop_hook_active".into(), Value::Bool(stop_hook_active));
            map.insert(
                "stop_reason".into(),
                Value::String(stop_reason_str.to_owned()),
            );
            map.insert(
                "last_assistant_message".into(),
                Value::String(last_assistant_message),
            );
            let payload = Value::Object(map);

            let mut block_reasons: Vec<String> = Vec::new();
            for handler in &handlers {
                match self
                    .run_handler(handler, &env, "Stop", &payload, None, cancel.clone())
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
                    HookOutcome::Ok(None) | HookOutcome::PlainText(_) => {}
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
