use crate::session::global_pool;
use crate::transport::SendHttpCallbacks;
use futures_channel::oneshot;
use futures_util::future::select;
use jimu_agent::{
    AfterToolCallCtx, AfterToolCallResult, AgentMiddleware, BeforeToolCallCtx, BeforeToolCallResult,
};
use jimu_ai::{BoxFuture, CancelToken, ServerToolApproval};
use serde::{Deserialize, Serialize};
use std::ffi::{CString, c_char, c_void};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

pub type JimuMiddlewareHookFn = extern "C" fn(
    ctx: *mut c_void,
    call_handle_id: u64,
    payload_json: *const c_char,
    completion: *mut JimuMiddlewareCompletion,
);

pub type JimuMiddlewareCancelFn = extern "C" fn(ctx: *mut c_void, call_handle_id: u64);

#[repr(C)]
#[derive(Clone, Copy)]
pub struct JimuMiddlewareCallbacks {
    pub ctx: *mut c_void,
    pub before_tool_call: Option<JimuMiddlewareHookFn>,
    pub after_tool_call: Option<JimuMiddlewareHookFn>,
    pub approve_server_tool: Option<JimuMiddlewareHookFn>,
    pub cancel: Option<JimuMiddlewareCancelFn>,
}

impl JimuMiddlewareCallbacks {
    pub(crate) fn has_hooks(&self) -> bool {
        self.before_tool_call.is_some()
            || self.after_tool_call.is_some()
            || self.approve_server_tool.is_some()
    }
}

#[derive(Clone)]
pub(crate) struct SendMiddlewareCallbacks {
    raw: JimuMiddlewareCallbacks,
    _keep_alive: Option<Arc<SendHttpCallbacks>>,
}

// SAFETY: Host guarantees `ctx` and callback pointers remain valid and thread-safe for the
// lifetime of `SendHttpCallbacks` (which owns `bridgePtr` release).
unsafe impl Send for SendMiddlewareCallbacks {}
unsafe impl Sync for SendMiddlewareCallbacks {}

impl SendMiddlewareCallbacks {
    pub(crate) fn new(
        raw: JimuMiddlewareCallbacks,
        keep_alive: Option<Arc<SendHttpCallbacks>>,
    ) -> Self {
        Self {
            raw,
            _keep_alive: keep_alive,
        }
    }

    fn fire_cancel(&self, call_handle_id: u64) {
        if let Some(cancel) = self.raw.cancel {
            cancel(self.raw.ctx, call_handle_id);
        }
    }
}

/// Opaque completion handle owned by the host until [`crate::jimu_middleware_complete`] is called.
pub struct JimuMiddlewareCompletion {
    done_tx: Mutex<Option<oneshot::Sender<Option<String>>>>,
    finished: Arc<AtomicBool>,
    finish_notify: Mutex<Option<oneshot::Sender<()>>>,
}

impl JimuMiddlewareCompletion {
    pub(crate) fn complete(self, result_json: Option<String>) {
        self.finished.store(true, Ordering::Release);
        if let Some(notify) = self
            .finish_notify
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            let _ = notify.send(());
        }
        if let Some(tx) = self
            .done_tx
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            let _ = tx.send(result_json);
        }
    }
}

#[derive(Serialize)]
struct BeforePayload<'a> {
    tool_call_id: &'a str,
    tool_name: &'a str,
    arguments: &'a serde_json::Value,
}

#[derive(Serialize)]
struct AfterPayload<'a> {
    tool_call_id: &'a str,
    tool_name: &'a str,
    arguments: &'a serde_json::Value,
    result: &'a jimu_agent::AgentToolResult,
}

#[derive(Serialize)]
struct ApproveServerToolPayload<'a> {
    id: &'a str,
    endpoint: &'a str,
    server_label: &'a str,
    name: &'a str,
    arguments: &'a str,
}

#[derive(Deserialize)]
struct ApproveServerToolResponse {
    approved: bool,
}

pub(crate) struct FfiAgentMiddleware {
    callbacks: SendMiddlewareCallbacks,
    next_call_id: AtomicU64,
}

impl FfiAgentMiddleware {
    pub(crate) fn new(callbacks: SendMiddlewareCallbacks) -> Self {
        Self {
            callbacks,
            next_call_id: AtomicU64::new(1),
        }
    }

    async fn invoke(
        &self,
        hook: JimuMiddlewareHookFn,
        payload_json: String,
        cancel: CancelToken,
    ) -> Option<String> {
        let payload_c = CString::new(payload_json).ok()?;
        let call_handle_id = self.next_call_id.fetch_add(1, Ordering::Relaxed);
        let (done_tx, done_rx) = oneshot::channel();
        let (finish_tx, finish_rx) = oneshot::channel();
        let finished = Arc::new(AtomicBool::new(false));
        let completion = Box::into_raw(Box::new(JimuMiddlewareCompletion {
            done_tx: Mutex::new(Some(done_tx)),
            finished: Arc::clone(&finished),
            finish_notify: Mutex::new(Some(finish_tx)),
        }));

        {
            let cancel_watch = cancel.clone();
            let finished_watch = Arc::clone(&finished);
            let cancel_callbacks = self.callbacks.clone();
            global_pool().spawn_ok(async move {
                let _ = select(cancel_watch.cancelled(), finish_rx).await;
                if cancel_watch.is_cancelled() && !finished_watch.load(Ordering::Acquire) {
                    cancel_callbacks.fire_cancel(call_handle_id);
                }
            });
        }

        hook(
            self.callbacks.raw.ctx,
            call_handle_id,
            payload_c.as_ptr(),
            completion,
        );

        done_rx.await.ok().flatten()
    }
}

impl AgentMiddleware for FfiAgentMiddleware {
    fn approve_server_tool<'a>(
        &'a self,
        request: &'a ServerToolApproval,
        cancel: CancelToken,
    ) -> BoxFuture<'a, Option<bool>> {
        let Some(hook) = self.callbacks.raw.approve_server_tool else {
            return Box::pin(async { None });
        };
        let payload = serde_json::to_string(&ApproveServerToolPayload {
            id: &request.id,
            endpoint: &request.endpoint,
            server_label: &request.server_label,
            name: &request.name,
            arguments: &request.arguments,
        });
        Box::pin(async move {
            let Ok(payload_json) = payload else {
                return Some(false);
            };
            let raw = self.invoke(hook, payload_json, cancel).await?;
            let trimmed = raw.trim();
            if trimmed == "null" {
                return None;
            }
            match serde_json::from_str::<ApproveServerToolResponse>(trimmed) {
                Ok(decision) => Some(decision.approved),
                Err(_) => Some(false),
            }
        })
    }

    fn before_tool_call<'a>(
        &'a self,
        ctx: BeforeToolCallCtx<'a>,
        cancel: CancelToken,
    ) -> BoxFuture<'a, Option<BeforeToolCallResult>> {
        let Some(hook) = self.callbacks.raw.before_tool_call else {
            return Box::pin(async { None });
        };
        let payload = serde_json::to_string(&BeforePayload {
            tool_call_id: &ctx.tool_call.id,
            tool_name: &ctx.tool_call.name,
            arguments: ctx.args,
        });
        Box::pin(async move {
            let Ok(payload_json) = payload else {
                return None;
            };
            let raw = self.invoke(hook, payload_json, cancel).await?;
            match serde_json::from_str::<BeforeToolCallResult>(&raw) {
                Ok(decision) => Some(decision),
                Err(err) => Some(BeforeToolCallResult {
                    block: true,
                    reason: Some(format!(
                        "Invalid before_tool_call middleware response: {err}"
                    )),
                    terminate: false,
                    args_override: None,
                }),
            }
        })
    }

    fn after_tool_call<'a>(
        &'a self,
        ctx: AfterToolCallCtx<'a>,
        cancel: CancelToken,
    ) -> BoxFuture<'a, Option<AfterToolCallResult>> {
        let Some(hook) = self.callbacks.raw.after_tool_call else {
            return Box::pin(async { None });
        };
        let payload = serde_json::to_string(&AfterPayload {
            tool_call_id: &ctx.tool_call.id,
            tool_name: &ctx.tool_call.name,
            arguments: ctx.args,
            result: ctx.result,
        });
        Box::pin(async move {
            let Ok(payload_json) = payload else {
                return None;
            };
            let raw = self.invoke(hook, payload_json, cancel).await?;
            serde_json::from_str::<AfterToolCallResult>(&raw).ok()
        })
    }
}
