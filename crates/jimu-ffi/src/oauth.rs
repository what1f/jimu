use crate::session::{JimuResultDoneFn, SendCallbackCtx, global_pool};
use crate::transport::{FfiHttpTransport, JimuHttpCallbacks, SendHttpCallbacks};
use crate::types::JimuStatus;
use jimu_ai::oauth::{
    CodexAuthorizationRequest, CodexCredentials, decode_jwt_claims, exchange_codex_code,
    fetch_codex_models, refresh_codex_credentials, start_codex_authorization,
};
use jimu_ai::{CancelToken, TransportError};
use serde::{Deserialize, Serialize};
use std::ffi::{CStr, CString, c_char, c_void};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;

#[derive(Deserialize)]
struct ExchangeRequest {
    auth: CodexAuthorizationRequest,
    callback: String,
}

#[derive(Deserialize)]
struct FetchModelsRequest {
    #[serde(default)]
    base_url: Option<String>,
    credentials: CodexCredentials,
    #[serde(default)]
    client_version: String,
}

#[derive(Serialize)]
struct FfiOAuthError {
    kind: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    status_code: Option<u16>,
    message: String,
}

#[derive(Deserialize)]
struct OAuthErrorEnvelope {
    error: Option<String>,
    error_description: Option<String>,
}

unsafe fn write_out_string(out: *mut *mut c_char, value: impl Into<String>) {
    if out.is_null() {
        return;
    }
    let sanitized = value.into().replace('\0', " ");
    if let Ok(cstr) = CString::new(sanitized) {
        // SAFETY: Caller provided a writable pointer for `out`.
        unsafe { *out = cstr.into_raw() };
    }
}

unsafe fn read_cstr<'a>(ptr: *const c_char, field: &str) -> Result<&'a str, String> {
    if ptr.is_null() {
        return Err(format!("{field} must not be null"));
    }
    // SAFETY: Caller guarantees `ptr` points to a valid NUL-terminated C string.
    unsafe { CStr::from_ptr(ptr) }
        .to_str()
        .map_err(|e| format!("{field} is not valid UTF-8: {e}"))
}

unsafe fn read_opt_cstr(ptr: *const c_char) -> Option<String> {
    if ptr.is_null() {
        return None;
    }
    // SAFETY: Caller guarantees `ptr` is a valid NUL-terminated C string when non-null.
    unsafe { CStr::from_ptr(ptr) }
        .to_str()
        .ok()
        .map(ToString::to_string)
}

fn take_owned_http_callbacks(raw: JimuHttpCallbacks) -> Result<Arc<SendHttpCallbacks>, String> {
    match SendHttpCallbacks::new(raw) {
        Ok(cb) => {
            cb.take_ownership();
            Ok(cb)
        }
        Err(err) => {
            if let Some(destroy) = raw.destroy {
                destroy(raw.ctx);
            }
            Err(err)
        }
    }
}

fn extract_safe_oauth_error_message(body: &str, status: u16) -> String {
    if let Ok(env) = serde_json::from_str::<OAuthErrorEnvelope>(body) {
        let parts: Vec<&str> = [env.error.as_deref(), env.error_description.as_deref()]
            .into_iter()
            .flatten()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .collect();
        if !parts.is_empty() {
            return parts.join(": ").chars().take(256).collect();
        }
    }
    format!("HTTP {status}")
}

fn encode_transport_error(err: TransportError) -> (JimuStatus, String) {
    let (status, payload) = match err {
        TransportError::HttpStatus { status, body, .. } => (
            JimuStatus::ErrIo,
            FfiOAuthError {
                kind: "http_status",
                status_code: Some(status),
                message: extract_safe_oauth_error_message(&body, status),
            },
        ),
        TransportError::Aborted => (
            JimuStatus::ErrCancelled,
            FfiOAuthError {
                kind: "cancelled",
                status_code: None,
                message: "Operation cancelled".to_string(),
            },
        ),
        TransportError::Network(msg) => {
            let (code, kind) = match msg.as_str() {
                "OAuth state mismatch" => (JimuStatus::ErrInvalidArgument, "state_mismatch"),
                "missing OAuth authorization code" => {
                    (JimuStatus::ErrInvalidArgument, "invalid_callback")
                }
                "missing refresh_token" | "access_token must not be empty" => {
                    (JimuStatus::ErrInvalidArgument, "invalid_credentials")
                }
                _ => (JimuStatus::ErrIo, "network"),
            };
            (
                code,
                FfiOAuthError {
                    kind,
                    status_code: (kind == "network").then_some(0),
                    message: msg,
                },
            )
        }
        other => (
            JimuStatus::ErrIo,
            FfiOAuthError {
                kind: "network",
                status_code: Some(0),
                message: other.to_string(),
            },
        ),
    };
    let json = serde_json::to_string(&payload).unwrap_or(payload.message);
    (status, json)
}

fn finish_result(
    ctx: SendCallbackCtx,
    on_done: JimuResultDoneFn,
    outcome: Result<String, (JimuStatus, String)>,
) {
    match outcome {
        Ok(json) => match CString::new(json) {
            Ok(json_c) => on_done(
                ctx.as_ptr(),
                JimuStatus::Ok,
                json_c.as_ptr(),
                std::ptr::null(),
            ),
            Err(_) => {
                let err_c = CString::new("response JSON contained NUL byte").ok();
                on_done(
                    ctx.as_ptr(),
                    JimuStatus::ErrInternal,
                    std::ptr::null(),
                    err_c.as_ref().map_or(std::ptr::null(), |c| c.as_ptr()),
                );
            }
        },
        Err((status, msg)) => {
            let err_c = CString::new(msg.replace('\0', " ")).ok();
            on_done(
                ctx.as_ptr(),
                status,
                std::ptr::null(),
                err_c.as_ref().map_or(std::ptr::null(), |c| c.as_ptr()),
            );
        }
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn jimu_codex_oauth_begin(
    redirect_uri: *const c_char,
    out_error: *mut *mut c_char,
) -> *mut c_char {
    catch_unwind(AssertUnwindSafe(|| {
        let begin = || {
            let redirect = unsafe { read_opt_cstr(redirect_uri) };
            let req = start_codex_authorization(redirect.as_deref())?;
            let json = serde_json::to_string(&req).map_err(|e| e.to_string())?;
            CString::new(json).map_err(|e| e.to_string())
        };
        match begin() {
            Ok(cstr) => cstr.into_raw(),
            Err(err) => {
                unsafe { write_out_string(out_error, err) };
                std::ptr::null_mut()
            }
        }
    }))
    .unwrap_or(std::ptr::null_mut())
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn jimu_codex_oauth_decode_jwt_claims(token: *const c_char) -> *mut c_char {
    catch_unwind(AssertUnwindSafe(|| {
        let Ok(token_str) = (unsafe { read_cstr(token, "token") }) else {
            return std::ptr::null_mut();
        };
        let Some(claims) = decode_jwt_claims(token_str) else {
            return std::ptr::null_mut();
        };
        serde_json::to_string(&claims)
            .ok()
            .and_then(|s| CString::new(s).ok())
            .map_or(std::ptr::null_mut(), CString::into_raw)
    }))
    .unwrap_or(std::ptr::null_mut())
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn jimu_codex_oauth_exchange(
    request_json: *const c_char,
    http_callbacks: JimuHttpCallbacks,
    ctx: *mut c_void,
    on_done: Option<JimuResultDoneFn>,
) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        let http_cb = take_owned_http_callbacks(http_callbacks);
        let Some(cb) = on_done else {
            return;
        };
        let send_ctx = SendCallbackCtx(ctx);
        let http_cb = match http_cb {
            Ok(v) => v,
            Err(err) => {
                finish_result(send_ctx, cb, Err((JimuStatus::ErrInvalidArgument, err)));
                return;
            }
        };
        let req: ExchangeRequest = match unsafe { read_cstr(request_json, "request_json") }
            .and_then(|s| serde_json::from_str(s).map_err(|e| format!("invalid request JSON: {e}")))
        {
            Ok(v) => v,
            Err(err) => {
                finish_result(send_ctx, cb, Err((JimuStatus::ErrInvalidArgument, err)));
                return;
            }
        };
        let transport = FfiHttpTransport::new(http_cb);
        global_pool().spawn_ok(async move {
            let outcome =
                exchange_codex_code(&transport, &req.auth, &req.callback, CancelToken::new())
                    .await
                    .map_err(encode_transport_error)
                    .and_then(|creds| {
                        serde_json::to_string(&creds)
                            .map_err(|e| (JimuStatus::ErrInternal, e.to_string()))
                    });
            finish_result(send_ctx, cb, outcome);
        });
    }));
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn jimu_codex_oauth_refresh(
    credentials_json: *const c_char,
    http_callbacks: JimuHttpCallbacks,
    ctx: *mut c_void,
    on_done: Option<JimuResultDoneFn>,
) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        let http_cb = take_owned_http_callbacks(http_callbacks);
        let Some(cb) = on_done else {
            return;
        };
        let send_ctx = SendCallbackCtx(ctx);
        let http_cb = match http_cb {
            Ok(v) => v,
            Err(err) => {
                finish_result(send_ctx, cb, Err((JimuStatus::ErrInvalidArgument, err)));
                return;
            }
        };
        let creds: CodexCredentials =
            match unsafe { read_cstr(credentials_json, "credentials_json") }.and_then(|s| {
                serde_json::from_str(s).map_err(|e| format!("invalid credentials JSON: {e}"))
            }) {
                Ok(v) => v,
                Err(err) => {
                    finish_result(send_ctx, cb, Err((JimuStatus::ErrInvalidArgument, err)));
                    return;
                }
            };
        let transport = FfiHttpTransport::new(http_cb);
        global_pool().spawn_ok(async move {
            let outcome = refresh_codex_credentials(&transport, &creds, CancelToken::new())
                .await
                .map_err(encode_transport_error)
                .and_then(|updated| {
                    serde_json::to_string(&updated)
                        .map_err(|e| (JimuStatus::ErrInternal, e.to_string()))
                });
            finish_result(send_ctx, cb, outcome);
        });
    }));
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn jimu_codex_fetch_models(
    request_json: *const c_char,
    http_callbacks: JimuHttpCallbacks,
    ctx: *mut c_void,
    on_done: Option<JimuResultDoneFn>,
) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        let http_cb = take_owned_http_callbacks(http_callbacks);
        let Some(cb) = on_done else {
            return;
        };
        let send_ctx = SendCallbackCtx(ctx);
        let http_cb = match http_cb {
            Ok(v) => v,
            Err(err) => {
                finish_result(send_ctx, cb, Err((JimuStatus::ErrInvalidArgument, err)));
                return;
            }
        };
        let req: FetchModelsRequest = match unsafe { read_cstr(request_json, "request_json") }
            .and_then(|s| serde_json::from_str(s).map_err(|e| format!("invalid request JSON: {e}")))
        {
            Ok(v) => v,
            Err(err) => {
                finish_result(send_ctx, cb, Err((JimuStatus::ErrInvalidArgument, err)));
                return;
            }
        };
        let transport = FfiHttpTransport::new(http_cb);
        global_pool().spawn_ok(async move {
            let outcome = fetch_codex_models(
                &transport,
                req.base_url.as_deref(),
                &req.credentials,
                &req.client_version,
                CancelToken::new(),
            )
            .await
            .map_err(encode_transport_error)
            .and_then(|mut models| {
                models.retain(|m| m.visibility.as_deref().is_none_or(|v| v == "list"));
                models.sort_by_key(|m| m.priority.unwrap_or(i64::MAX));
                serde_json::to_string(&models).map_err(|e| (JimuStatus::ErrInternal, e.to_string()))
            });
            finish_result(send_ctx, cb, outcome);
        });
    }));
}
