//! Single unified approval and hook orchestration middleware shared across TUI, ACP, RPC, and SDKs.
//!
//! Every front end implements the thin [`ApprovalBroker`] trait instead of writing its own
//! `AgentMiddleware` or duplicating permission-mode / hook state machines.

use crate::hooks::{HookPermissionOverride, HookRuntime, PermissionRequestDecision};
use jimu_agent::{
    AfterToolCallCtx, AfterToolCallResult, AgentMiddleware, BeforeToolCallCtx,
    BeforeToolCallResult, FinishTurnCtx, TurnDecision,
};
use jimu_ai::{BoxFuture, CancelToken, ServerToolApproval};
use jimu_tools::{
    PLAN_MODE_DENIAL_MESSAGE, PermissionMode, ToolPermissionClass, classify_tool_permission,
};
use serde_json::Value;
use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use tokio::sync::Mutex as AsyncMutex;

/// Decision returned by an [`ApprovalBroker`] for an interactive local/external tool approval prompt.
#[derive(Debug, Clone)]
pub enum ApprovalDecision {
    /// Approve the tool call as-is.
    Allow,
    /// Approve the tool call with rewritten JSON arguments.
    AllowWithUpdatedInput(Value),
    /// Deny the tool call with an optional model-facing reason and optional turn interrupt.
    Deny {
        reason: Option<String>,
        interrupt: bool,
    },
}

/// Optional preparation outcome returned by [`ApprovalBroker::prepare_tool`] prior to approval.
#[derive(Debug, Clone, Default)]
pub struct ToolPrepareOutcome {
    /// If `Some`, immediately fail/block the tool call before running approval hooks or prompts.
    pub abort_reason: Option<String>,
    /// Override whether an `Edit` tool call may auto-approve under [`PermissionMode::AcceptEdits`]
    /// (for example, ACP only auto-approves edits targeting paths inside workspace roots).
    pub allow_auto_accept_edit: Option<bool>,
}

/// Optional session-scoped cached approval decision checked before invoking `PermissionRequest` hooks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CachedApproval {
    Allow,
    Deny,
}

/// Context passed to [`ApprovalBroker::approve_tool`] and [`ApprovalBroker::check_cached_approval`].
#[derive(Debug, Clone)]
pub struct ToolApprovalRequest<'a> {
    pub tool_call_id: &'a str,
    pub tool_name: &'a str,
    pub args: &'a Value,
    pub permission_class: ToolPermissionClass,
    pub permission_mode: PermissionMode,
    /// `true` when a `PreToolUse` hook explicitly forced an interactive prompt (`ask`).
    pub force_ask: bool,
    /// Optional custom scope identifier for secondary checks (e.g. `"web_fetch:<origin>"`).
    pub custom_scope: Option<&'a str>,
}

/// Thin front-end adapter bridging interactive permission prompts and optional tool-call
/// observation into [`UnifiedApprovalMiddleware`].
pub trait ApprovalBroker: Send + Sync {
    /// Whether interactive approval is currently active.
    ///
    /// When `false` (for example headless RPC before `set_approval_enabled(true)`), local tools
    /// pass through without prompting while [`PermissionMode::Plan`] is still enforced.
    fn is_enabled(&self) -> bool {
        true
    }

    /// Decision returned by `approve_server_tool` when [`Self::is_enabled`] is `false`.
    fn server_tool_fallback(&self) -> Option<bool> {
        Some(false)
    }

    /// Optional preparation hook invoked before policy checks (skipped for `call_tool` and `exec`).
    fn prepare_tool<'a>(
        &'a self,
        _tool_call_id: &'a str,
        _tool_name: &'a str,
        _args: &'a Value,
        _mode: PermissionMode,
        _cancel: CancelToken,
    ) -> BoxFuture<'a, ToolPrepareOutcome> {
        Box::pin(async { ToolPrepareOutcome::default() })
    }

    /// Check a session-scoped cached allow/deny grant for a local/external tool call.
    fn check_cached_approval(&self, _req: &ToolApprovalRequest<'_>) -> Option<CachedApproval> {
        None
    }

    /// Check a session-scoped cached allow/deny grant for a remote server tool call.
    fn check_cached_server_approval(
        &self,
        _request: &ServerToolApproval,
    ) -> Option<CachedApproval> {
        None
    }

    /// Prompt the host/user to approve a local or external tool call.
    fn approve_tool<'a>(
        &'a self,
        req: ToolApprovalRequest<'a>,
        cancel: CancelToken,
    ) -> BoxFuture<'a, ApprovalDecision>;

    /// Prompt the host/user to approve a remote server tool call.
    fn approve_server_tool<'a>(
        &'a self,
        request: &'a ServerToolApproval,
        parsed_args: &'a Value,
        cancel: CancelToken,
    ) -> BoxFuture<'a, bool>;

    /// Optional post-approval check (e.g. ACP `web_fetch` private-origin authorization).
    ///
    /// Return `Ok(Some(scope))` to trigger a secondary approval gate for `scope`, `Ok(None)` to
    /// proceed directly, or `Err(reason)` to block execution.
    fn post_approval_check<'a>(
        &'a self,
        _tool_call_id: &'a str,
        _tool_name: &'a str,
        _args: &'a Value,
        _hook_allowed: bool,
        _cancel: CancelToken,
    ) -> BoxFuture<'a, Result<Option<String>, String>> {
        Box::pin(async { Ok(None) })
    }

    /// Called once a tool call clears approval and is about to execute.
    fn on_tool_approved(&self, _tool_call_id: &str, _tool_name: &str) {}

    /// Called when a tool call is blocked or aborted prior to execution.
    fn on_tool_denied(&self, _tool_call_id: &str, _tool_name: &str, _reason: &str) {}

    /// Called before evaluating a remote server tool approval request.
    fn on_server_tool_begin(&self, _request: &ServerToolApproval, _parsed_args: &Value) {}

    /// Called once a remote server tool approval decision has been reached.
    fn on_server_tool_end(
        &self,
        _request: &ServerToolApproval,
        _allowed: bool,
        _reason: Option<&str>,
    ) {
    }

    /// Optional observation hook invoked during `AgentMiddleware::after_tool_call`.
    fn on_after_tool_call(&self, _ctx: &AfterToolCallCtx<'_>) {}

    /// Optional observation hook invoked during `AgentMiddleware::finish_turn`.
    fn on_finish_turn(&self, _ctx: &FinishTurnCtx<'_>) {}
}

/// Single repository-wide `AgentMiddleware` orchestrating `HookPermissionOverrides`,
/// [`PermissionMode`] policy (including `Plan`), `PermissionRequest` / `Notification` hooks,
/// serialized interactive [`ApprovalBroker`] prompts, and remote `ServerToolApproval`.
pub struct UnifiedApprovalMiddleware {
    mode: Arc<Mutex<PermissionMode>>,
    broker: Arc<dyn ApprovalBroker>,
    hook_runtime: Option<Arc<HookRuntime>>,
    builtin_names: Option<Arc<HashSet<String>>>,
    permission_gate: AsyncMutex<()>,
}

impl UnifiedApprovalMiddleware {
    pub fn new(
        mode: Arc<Mutex<PermissionMode>>,
        broker: Arc<dyn ApprovalBroker>,
        hook_runtime: Option<Arc<HookRuntime>>,
    ) -> Self {
        Self {
            mode,
            broker,
            hook_runtime,
            builtin_names: None,
            permission_gate: AsyncMutex::new(()),
        }
    }

    /// Restrict built-in permission classification (`ReadOnly` / `Edit`) strictly to tools whose
    /// canonical names are present in `builtins`; any other non-gateway tool is treated as `Execute`.
    pub fn with_builtin_names(mut self, builtins: Arc<HashSet<String>>) -> Self {
        self.builtin_names = Some(builtins);
        self
    }

    /// Return the current effective [`PermissionMode`].
    pub fn permission_mode(&self) -> PermissionMode {
        *self.mode.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn effective_class(&self, name: &str) -> ToolPermissionClass {
        let class = classify_tool_permission(name);
        if let Some(builtins) = &self.builtin_names
            && !matches!(class, ToolPermissionClass::Gateway)
            && !builtins.contains(name)
        {
            return ToolPermissionClass::Execute;
        }
        class
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_tool_gate(
        &self,
        tool_call_id: &str,
        tool_name: &str,
        args: &Value,
        permission_class: ToolPermissionClass,
        permission_mode: PermissionMode,
        force_ask: bool,
        custom_scope: Option<&str>,
        cancel: &CancelToken,
    ) -> Result<Option<Value>, (String, bool)> {
        let _guard = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(("Operation cancelled.".into(), false)),
            guard = self.permission_gate.lock() => guard,
        };

        let req = ToolApprovalRequest {
            tool_call_id,
            tool_name,
            args,
            permission_class,
            permission_mode,
            force_ask,
            custom_scope,
        };

        if !force_ask && let Some(cached) = self.broker.check_cached_approval(&req) {
            return match cached {
                CachedApproval::Allow => Ok(None),
                CachedApproval::Deny => Err(("Permission was denied.".into(), false)),
            };
        }

        if let Some(hooks) = &self.hook_runtime {
            match hooks
                .run_permission_request(tool_name, tool_call_id, args, cancel.clone())
                .await
            {
                PermissionRequestDecision::Allow { updated_input } => return Ok(updated_input),
                PermissionRequestDecision::Deny { message, interrupt } => {
                    return Err((message, interrupt));
                }
                PermissionRequestDecision::Ask => {}
            }
            hooks
                .run_notification(
                    "permission_prompt",
                    &format!("Approval required for tool `{tool_name}`"),
                    Some("Permission Required"),
                    cancel.clone(),
                )
                .await;
        }

        match self.broker.approve_tool(req, cancel.clone()).await {
            ApprovalDecision::Allow => Ok(None),
            ApprovalDecision::AllowWithUpdatedInput(updated) => Ok(Some(updated)),
            ApprovalDecision::Deny { reason, interrupt } => Err((
                reason.unwrap_or_else(|| "Permission denied".into()),
                interrupt,
            )),
        }
    }
}

impl AgentMiddleware for UnifiedApprovalMiddleware {
    fn approve_server_tool<'a>(
        &'a self,
        request: &'a ServerToolApproval,
        cancel: CancelToken,
    ) -> BoxFuture<'a, Option<bool>> {
        Box::pin(async move {
            if !self.broker.is_enabled() {
                return self.broker.server_tool_fallback();
            }
            let args = serde_json::from_str::<Value>(&request.arguments)
                .unwrap_or_else(|_| Value::String(request.arguments.clone()));
            self.broker.on_server_tool_begin(request, &args);

            let mode = self.permission_mode();
            if mode == PermissionMode::Plan {
                self.broker
                    .on_server_tool_end(request, false, Some(PLAN_MODE_DENIAL_MESSAGE));
                return Some(false);
            }
            if mode == PermissionMode::BypassPermissions {
                self.broker.on_server_tool_end(request, true, None);
                return Some(true);
            }

            let _guard = tokio::select! {
                biased;
                () = cancel.cancelled() => {
                    self.broker.on_server_tool_end(request, false, Some("Operation cancelled."));
                    return Some(false);
                }
                guard = self.permission_gate.lock() => guard,
            };

            if let Some(cached) = self.broker.check_cached_server_approval(request) {
                let allowed = cached == CachedApproval::Allow;
                self.broker.on_server_tool_end(
                    request,
                    allowed,
                    (!allowed).then_some("Permission was denied."),
                );
                return Some(allowed);
            }

            if let Some(hooks) = &self.hook_runtime {
                match hooks
                    .run_permission_request(&request.name, &request.id, &args, cancel.clone())
                    .await
                {
                    PermissionRequestDecision::Allow { .. } => {
                        self.broker.on_server_tool_end(request, true, None);
                        return Some(true);
                    }
                    PermissionRequestDecision::Deny { message, .. } => {
                        self.broker
                            .on_server_tool_end(request, false, Some(&message));
                        return Some(false);
                    }
                    PermissionRequestDecision::Ask => {}
                }
                hooks
                    .run_notification(
                        "permission_prompt",
                        &format!(
                            "Approval required for remote tool `{} / {}`",
                            request.server_label, request.name
                        ),
                        Some("Permission Required"),
                        cancel.clone(),
                    )
                    .await;
            }

            let allowed = self
                .broker
                .approve_server_tool(request, &args, cancel.clone())
                .await;
            let deny_reason = if allowed {
                None
            } else if cancel.is_cancelled() {
                Some("Operation cancelled.")
            } else {
                Some("Permission was denied.")
            };
            self.broker
                .on_server_tool_end(request, allowed, deny_reason);
            Some(allowed)
        })
    }

    fn before_tool_call<'a>(
        &'a self,
        ctx: BeforeToolCallCtx<'a>,
        cancel: CancelToken,
    ) -> BoxFuture<'a, Option<BeforeToolCallResult>> {
        Box::pin(async move {
            let id = ctx.tool_call.id.as_str();
            let name = ctx.tool_call.name.as_str();

            let hook_override = self
                .hook_runtime
                .as_ref()
                .and_then(|hooks| hooks.permission_overrides().take(id));

            // Delegating gateway tools (`call_tool`, `exec`) pass their inner tools through this
            // middleware individually and do not emit separate outer approval/UI lifecycle events.
            if matches!(name, "call_tool" | "exec") {
                return None;
            }

            let mode = self.permission_mode();
            let class = self.effective_class(name);

            let prep = self
                .broker
                .prepare_tool(id, name, ctx.args, mode, cancel.clone())
                .await;

            if mode == PermissionMode::Plan
                && matches!(
                    class,
                    ToolPermissionClass::Edit | ToolPermissionClass::Execute
                )
            {
                self.broker
                    .on_tool_denied(id, name, PLAN_MODE_DENIAL_MESSAGE);
                return Some(BeforeToolCallResult {
                    block: true,
                    reason: Some(PLAN_MODE_DENIAL_MESSAGE.to_owned()),
                    terminate: false,
                    args_override: None,
                });
            }

            if let Some(reason) = prep.abort_reason {
                self.broker.on_tool_denied(id, name, &reason);
                return Some(BeforeToolCallResult {
                    block: true,
                    reason: Some(reason),
                    terminate: false,
                    args_override: None,
                });
            }

            let mut updated_args = None;
            if self.broker.is_enabled() {
                let (needs_approval, force_ask) = match hook_override {
                    Some(HookPermissionOverride::Allow) => (false, false),
                    Some(HookPermissionOverride::Ask) => (true, true),
                    None => {
                        let requires = match class {
                            ToolPermissionClass::Gateway | ToolPermissionClass::ReadOnly => false,
                            ToolPermissionClass::Edit => match mode {
                                PermissionMode::BypassPermissions => false,
                                PermissionMode::AcceptEdits => {
                                    !prep.allow_auto_accept_edit.unwrap_or(true)
                                }
                                PermissionMode::Default | PermissionMode::Plan => true,
                            },
                            ToolPermissionClass::Execute => {
                                !matches!(mode, PermissionMode::BypassPermissions)
                            }
                        };
                        (requires, false)
                    }
                };

                if needs_approval {
                    match self
                        .run_tool_gate(id, name, ctx.args, class, mode, force_ask, None, &cancel)
                        .await
                    {
                        Ok(override_args) => updated_args = override_args,
                        Err((reason, interrupt)) => {
                            self.broker.on_tool_denied(id, name, &reason);
                            return Some(BeforeToolCallResult {
                                block: true,
                                reason: Some(reason),
                                terminate: interrupt,
                                args_override: None,
                            });
                        }
                    }
                }
            }

            let effective_args = updated_args.as_ref().unwrap_or(ctx.args);
            let hook_allowed = hook_override == Some(HookPermissionOverride::Allow);
            match self
                .broker
                .post_approval_check(id, name, effective_args, hook_allowed, cancel.clone())
                .await
            {
                Ok(Some(custom_scope)) => {
                    if self.broker.is_enabled() && mode != PermissionMode::BypassPermissions {
                        match self
                            .run_tool_gate(
                                id,
                                name,
                                effective_args,
                                class,
                                mode,
                                false,
                                Some(&custom_scope),
                                &cancel,
                            )
                            .await
                        {
                            Ok(Some(override_args)) => updated_args = Some(override_args),
                            Ok(None) => {}
                            Err((reason, interrupt)) => {
                                self.broker.on_tool_denied(id, name, &reason);
                                return Some(BeforeToolCallResult {
                                    block: true,
                                    reason: Some(reason),
                                    terminate: interrupt,
                                    args_override: None,
                                });
                            }
                        }
                    }
                }
                Ok(None) => {}
                Err(reason) => {
                    self.broker.on_tool_denied(id, name, &reason);
                    return Some(BeforeToolCallResult {
                        block: true,
                        reason: Some(reason),
                        terminate: false,
                        args_override: None,
                    });
                }
            }

            if cancel.is_cancelled() {
                let reason = "Operation cancelled.";
                self.broker.on_tool_denied(id, name, reason);
                return Some(BeforeToolCallResult {
                    block: true,
                    reason: Some(reason.to_owned()),
                    terminate: false,
                    args_override: None,
                });
            }

            self.broker.on_tool_approved(id, name);
            updated_args.map(|args| BeforeToolCallResult {
                block: false,
                reason: None,
                terminate: false,
                args_override: Some(args),
            })
        })
    }

    fn after_tool_call<'a>(
        &'a self,
        ctx: AfterToolCallCtx<'a>,
        _cancel: CancelToken,
    ) -> BoxFuture<'a, Option<AfterToolCallResult>> {
        Box::pin(async move {
            self.broker.on_after_tool_call(&ctx);
            None
        })
    }

    fn finish_turn<'a>(
        &'a self,
        ctx: FinishTurnCtx<'a>,
        _cancel: CancelToken,
    ) -> BoxFuture<'a, Option<TurnDecision>> {
        Box::pin(async move {
            self.broker.on_finish_turn(&ctx);
            None
        })
    }
}
