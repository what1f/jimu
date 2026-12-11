use crate::session::{JimuEventFn, JimuResultDoneFn, JimuSession, JimuVoidDoneFn, SendCallbackCtx};
use crate::transport::{FfiHttpTransport, JimuHttpCallbacks, SendHttpCallbacks};
use crate::{JimuStatus, read_cstr, write_out_string};
use futures_channel::oneshot;
use futures_util::FutureExt;
use jimu_agent::{AgentTool, AgentToolResult, ToolProgressCallback};
use jimu_ai::{BoxFuture, CancelToken, HttpTransport};
#[cfg(not(target_os = "ios"))]
use jimu_kit::{BackgroundEventSender, BackgroundNotification};
#[cfg(not(target_os = "ios"))]
use jimu_tools::{
    BackgroundEventCallback, BackgroundToolEvent, ExecCommandTool, MonitorManager, MonitorTool,
    ProcessChangeCallback, ProcessSessionManager, WriteStdinTool, format_background_events_xml,
};
use jimu_tools::{
    EditTool, FindTool, GrepTool, ReadTool, SleepTool, ToolDefinitionOverride, WakeGate,
    WebFetchConfig, WebFetchTool, WorkspaceToolsConfig, WriteTool, wrap_tool_with_override,
};
use serde::Deserialize;
use serde_json::Value;
#[cfg(not(target_os = "ios"))]
use std::any::Any;
use std::collections::HashMap;
use std::ffi::{CString, c_char, c_void};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;
use std::ptr::null_mut;
use std::sync::{Arc, Mutex, OnceLock};
use tokio::runtime::{Builder, Runtime};
use tokio::sync::{Notify, watch};

fn runtime() -> Result<&'static Runtime, String> {
    static RUNTIME: OnceLock<Result<Runtime, String>> = OnceLock::new();
    RUNTIME
        .get_or_init(|| {
            Builder::new_multi_thread()
                .worker_threads(2)
                .thread_name("jimu-builtins")
                .enable_all()
                .build()
                .map_err(|e| format!("could not start workspace tool runtime: {e}"))
        })
        .as_ref()
        .map_err(Clone::clone)
}

pub type JimuBuiltinEnvProviderFn =
    extern "C" fn(ctx: *mut c_void, completion: *mut JimuBuiltinEnvCompletion);

#[repr(C)]
#[derive(Clone, Copy)]
pub struct JimuBuiltinCallbacks {
    pub ctx: *mut c_void,
    pub environment: Option<JimuBuiltinEnvProviderFn>,
    pub background_event: Option<JimuEventFn>,
    pub exec_sessions_changed: Option<JimuVoidDoneFn>,
    pub destroy: Option<JimuVoidDoneFn>,
}

struct HostCallbacks {
    ctx: SendCallbackCtx,
    environment: Option<JimuBuiltinEnvProviderFn>,
    #[cfg(not(target_os = "ios"))]
    background_event: Option<JimuEventFn>,
    #[cfg(not(target_os = "ios"))]
    exec_sessions_changed: Option<JimuVoidDoneFn>,
    destroy: Option<JimuVoidDoneFn>,
}

impl Drop for HostCallbacks {
    fn drop(&mut self) {
        if let Some(destroy) = self.destroy {
            destroy(self.ctx.as_ptr());
        }
    }
}

pub struct JimuBuiltinEnvCompletion(oneshot::Sender<Vec<(String, String)>>);

#[derive(Deserialize)]
struct EnvConfig {
    cwd: PathBuf,
    max_output_bytes: Option<usize>,
    default_exec_timeout_ms: Option<u64>,
    #[cfg(not(target_os = "ios"))]
    shell_max_output_bytes: Option<usize>,
}

type Cleanup = Box<dyn FnOnce() -> BoxFuture<'static, ()> + Send>;
// Erasing the manager type keeps its destructor out of binaries that omit its factories.
#[cfg(not(target_os = "ios"))]
type ManagerSlot = OnceLock<Box<dyn Any + Send + Sync>>;

#[derive(Default)]
struct RunState {
    closed: bool,
    next_id: u64,
    active: HashMap<u64, CancelToken>,
    cleanup: Vec<Cleanup>,
}

struct BuiltinEnv {
    config: Arc<WorkspaceToolsConfig>,
    #[cfg(not(target_os = "ios"))]
    shell_max_output_bytes: Option<usize>,
    transport: Option<Arc<dyn HttpTransport>>,
    wake_gate: WakeGate,
    #[cfg(not(target_os = "ios"))]
    background_event: Option<BackgroundEventCallback>,
    #[cfg(not(target_os = "ios"))]
    session_senders: Arc<Mutex<Vec<BackgroundEventSender>>>,
    #[cfg(not(target_os = "ios"))]
    exec_sessions_changed: Option<ProcessChangeCallback>,
    #[cfg(not(target_os = "ios"))]
    process_manager: ManagerSlot,
    #[cfg(not(target_os = "ios"))]
    monitor_manager: ManagerSlot,
    state: Mutex<RunState>,
    idle: Notify,
    shutdown_done: watch::Sender<bool>,
}

impl BuiltinEnv {
    fn register(self: &Arc<Self>, cancel: CancelToken) -> Option<ActiveRun> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.closed {
            return None;
        }
        let id = state.next_id;
        state.next_id += 1;
        state.active.insert(id, cancel);
        Some(ActiveRun {
            env: self.clone(),
            id,
        })
    }

    fn begin_shutdown(self: &Arc<Self>) -> bool {
        let (active, cleanup) = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if state.closed {
                return *self.shutdown_done.borrow();
            }
            state.closed = true;
            let active = state.active.values().cloned().collect::<Vec<_>>();
            (active, std::mem::take(&mut state.cleanup))
        };
        #[cfg(not(target_os = "ios"))]
        self.session_senders
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        if active.is_empty() && cleanup.is_empty() {
            self.shutdown_done.send_replace(true);
            return true;
        }
        for cancel in active {
            cancel.cancel();
        }
        let env = self.clone();
        match runtime() {
            Ok(rt) => {
                rt.spawn(async move {
                    futures_util::future::join_all(cleanup.into_iter().map(|close| close())).await;
                    loop {
                        let notified = env.idle.notified();
                        if env
                            .state
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .active
                            .is_empty()
                        {
                            break;
                        }
                        notified.await;
                    }
                    env.shutdown_done.send_replace(true);
                });
                false
            }
            Err(_) => {
                self.shutdown_done.send_replace(true);
                true
            }
        }
    }

    #[cfg(not(target_os = "ios"))]
    fn manager<T: Clone + Send + Sync + 'static>(
        &self,
        slot: &ManagerSlot,
        create: impl FnOnce(Arc<WorkspaceToolsConfig>, WakeGate, Option<BackgroundEventCallback>) -> T,
        shutdown: impl FnOnce(T) -> BoxFuture<'static, ()> + Send + 'static,
    ) -> Result<T, String> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.closed {
            return Err("Workspace tools are closed".into());
        }
        let resource = slot.get_or_init(|| {
            let manager = create(
                self.config.clone(),
                self.wake_gate.clone(),
                self.background_event.clone(),
            );
            let owned = manager.clone();
            state.cleanup.push(Box::new(move || shutdown(owned)));
            Box::new(manager)
        });
        Ok(resource
            .downcast_ref::<T>()
            .expect("manager slot type")
            .clone())
    }

    #[cfg(not(target_os = "ios"))]
    fn process_manager(&self) -> Result<ProcessSessionManager, String> {
        let on_change = self.exec_sessions_changed.clone();
        self.manager(
            &self.process_manager,
            move |config, wake_gate, _background_event| {
                let manager = ProcessSessionManager::new(config, wake_gate);
                manager.set_on_change(on_change);
                manager
            },
            |manager| Box::pin(async move { manager.shutdown().await }),
        )
    }

    #[cfg(not(target_os = "ios"))]
    fn monitor_manager(&self) -> Result<MonitorManager, String> {
        self.manager(&self.monitor_manager, MonitorManager::new, |manager| {
            Box::pin(async move { manager.shutdown().await })
        })
    }
}

struct ActiveRun {
    env: Arc<BuiltinEnv>,
    id: u64,
}

impl Drop for ActiveRun {
    fn drop(&mut self) {
        self.env
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .active
            .remove(&self.id);
        self.env.idle.notify_one();
    }
}

pub struct JimuBuiltinEnv(Arc<BuiltinEnv>);

pub struct JimuBuiltinTool {
    env: Arc<BuiltinEnv>,
    tool: Arc<dyn AgentTool>,
    blocking: bool,
}

pub struct JimuBuiltinRun(CancelToken);

fn catch_handle<T>(out_error: *mut *mut c_char, f: impl FnOnce() -> Result<T, String>) -> *mut T {
    let result = match catch_unwind(AssertUnwindSafe(f)) {
        Ok(res) => res,
        Err(_) => Err("panic inside jimu builtin FFI".into()),
    };
    into_handle(result, out_error)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn jimu_builtin_env_create(
    config_json: *const c_char,
    callbacks: *const JimuBuiltinCallbacks,
    http_callbacks: *const JimuHttpCallbacks,
    out_error: *mut *mut c_char,
) -> *mut JimuBuiltinEnv {
    catch_handle(out_error, || {
        let config = unsafe { read_cstr(config_json, "config_json") }?;
        let config: EnvConfig = serde_json::from_str(config).map_err(|e| e.to_string())?;
        if config.cwd.as_os_str().is_empty() {
            return Err("Specify a workspace directory".into());
        }
        let http = unsafe { http_callbacks.as_ref() }
            .map(|callbacks| SendHttpCallbacks::new(*callbacks))
            .transpose()?;
        let host = unsafe { callbacks.as_ref() }.map(|callbacks| {
            Arc::new(HostCallbacks {
                ctx: SendCallbackCtx(callbacks.ctx),
                environment: callbacks.environment,
                #[cfg(not(target_os = "ios"))]
                background_event: callbacks.background_event,
                #[cfg(not(target_os = "ios"))]
                exec_sessions_changed: callbacks.exec_sessions_changed,
                destroy: callbacks.destroy,
            })
        });
        let mut workspace = WorkspaceToolsConfig::new(config.cwd);
        if let Some(max) = config.max_output_bytes {
            workspace.max_output_bytes = max;
        }
        if let Some(timeout_ms) = config.default_exec_timeout_ms {
            workspace.default_exec_timeout_ms = Some(timeout_ms);
        }
        if let Some(host) = &host
            && let Some(provide) = host.environment
        {
            let host = host.clone();
            workspace.env_provider = Some(Arc::new(move || {
                let (tx, rx) = oneshot::channel();
                provide(
                    host.ctx.as_ptr(),
                    Box::into_raw(Box::new(JimuBuiltinEnvCompletion(tx))),
                );
                Box::pin(async move { rx.await.unwrap_or_default() })
            }));
        }
        #[cfg(not(target_os = "ios"))]
        let session_senders: Arc<Mutex<Vec<BackgroundEventSender>>> =
            Arc::new(Mutex::new(Vec::new()));
        #[cfg(not(target_os = "ios"))]
        let background_event = {
            let host_cb = host.as_ref().and_then(|host| {
                let send = host.background_event?;
                Some((host.clone(), send))
            });
            let senders = Arc::clone(&session_senders);
            let callback: BackgroundEventCallback = Arc::new(move |event| {
                // Enqueue into attached session wakeup inboxes BEFORE notifying the Swift host
                // stream so consumers reacting to `agent.backgroundEvents` can immediately call
                // `runBackgroundTurn()` without racing the inbox push.
                let attached = senders.lock().unwrap_or_else(|e| e.into_inner()).clone();
                if !attached.is_empty() {
                    let notification = background_tool_event_to_notification(&event);
                    for sender in attached {
                        sender.send(notification.clone());
                    }
                }
                if let Some((host, send)) = &host_cb
                    && let Ok(json) = serde_json::to_string(&event)
                    && let Ok(json) = CString::new(json)
                {
                    send(host.ctx.as_ptr(), json.as_ptr());
                }
            });
            Some(callback)
        };
        #[cfg(not(target_os = "ios"))]
        let exec_sessions_changed = host.and_then(|host| {
            let notify = host.exec_sessions_changed?;
            let callback: ProcessChangeCallback = Arc::new(move || {
                notify(host.ctx.as_ptr());
            });
            Some(callback)
        });
        let transport = http.map(|http| {
            http.take_ownership();
            Arc::new(FfiHttpTransport::new(http)) as Arc<dyn HttpTransport>
        });
        Ok(JimuBuiltinEnv(Arc::new(BuiltinEnv {
            config: Arc::new(workspace),
            #[cfg(not(target_os = "ios"))]
            shell_max_output_bytes: config.shell_max_output_bytes,
            transport,
            wake_gate: WakeGate::new(),
            #[cfg(not(target_os = "ios"))]
            background_event,
            #[cfg(not(target_os = "ios"))]
            session_senders,
            #[cfg(not(target_os = "ios"))]
            exec_sessions_changed,
            #[cfg(not(target_os = "ios"))]
            process_manager: OnceLock::new(),
            #[cfg(not(target_os = "ios"))]
            monitor_manager: OnceLock::new(),
            state: Mutex::default(),
            idle: Notify::new(),
            shutdown_done: watch::channel(false).0,
        })))
    })
}

fn into_handle<T>(result: Result<T, String>, out_error: *mut *mut c_char) -> *mut T {
    match result {
        Ok(value) => Box::into_raw(Box::new(value)),
        Err(error) => {
            unsafe { write_out_string(out_error, error) };
            null_mut()
        }
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn jimu_builtin_env_complete(
    completion: *mut JimuBuiltinEnvCompletion,
    environment_json: *const c_char,
) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        if !completion.is_null() {
            let completion = unsafe { Box::from_raw(completion) };
            let environment: HashMap<String, String> =
                unsafe { read_cstr(environment_json, "environment_json") }
                    .ok()
                    .and_then(|json| serde_json::from_str(json).ok())
                    .unwrap_or_default();
            let _ = completion.0.send(environment.into_iter().collect());
        }
    }));
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn jimu_builtin_env_shutdown(
    env: *mut JimuBuiltinEnv,
    ctx: *mut c_void,
    on_done: Option<JimuVoidDoneFn>,
) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        let Some(env) = (unsafe { env.as_ref() }) else {
            if let Some(done) = on_done {
                done(ctx);
            }
            return;
        };
        let done_now = env.0.begin_shutdown();
        if let Some(done) = on_done {
            if done_now || *env.0.shutdown_done.borrow() {
                done(ctx);
            } else {
                let ctx = SendCallbackCtx(ctx);
                let mut finished = env.0.shutdown_done.subscribe();
                match runtime() {
                    Ok(rt) => {
                        rt.spawn(async move {
                            let _ = finished.wait_for(|done| *done).await;
                            done(ctx.as_ptr());
                        });
                    }
                    Err(_) => {
                        done(ctx.as_ptr());
                    }
                }
            }
        }
    }));
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn jimu_builtin_env_destroy(env: *mut JimuBuiltinEnv) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        if !env.is_null() {
            let env = unsafe { Box::from_raw(env) };
            let _ = env.0.begin_shutdown();
        }
    }));
}

fn factory<T: AgentTool + 'static>(
    env: *mut JimuBuiltinEnv,
    out_error: *mut *mut c_char,
    blocking: bool,
    make: impl FnOnce(&BuiltinEnv) -> Result<T, String>,
) -> *mut JimuBuiltinTool {
    catch_handle(out_error, || {
        let env = unsafe { env.as_ref() }.ok_or("Specify a workspace environment")?;
        if env.0.state.lock().unwrap_or_else(|e| e.into_inner()).closed {
            return Err("Workspace tools are closed".into());
        }
        Ok(JimuBuiltinTool {
            env: env.0.clone(),
            tool: Arc::new(make(&env.0)?),
            blocking,
        })
    })
}

macro_rules! builtin_factory {
    ($(#[$attr:meta])* $name:ident, $blocking:literal, $make:expr) => {
        $(#[$attr])*
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $name(
            env: *mut JimuBuiltinEnv,
            out_error: *mut *mut c_char,
        ) -> *mut JimuBuiltinTool {
            factory(env, out_error, $blocking, $make)
        }
    };
}

builtin_factory!(jimu_builtin_tool_read, true, |env| Ok(ReadTool::new(
    env.config.clone()
)));
builtin_factory!(jimu_builtin_tool_write, true, |env| Ok(WriteTool::new(
    env.config.clone()
)));
builtin_factory!(jimu_builtin_tool_edit, true, |env| Ok(EditTool::new(
    env.config.clone()
)));
builtin_factory!(jimu_builtin_tool_find, true, |env| Ok(FindTool::new(
    env.config.clone()
)));
builtin_factory!(jimu_builtin_tool_grep, true, |env| Ok(GrepTool::new(
    env.config.clone()
)));
builtin_factory!(jimu_builtin_tool_sleep, false, |env| Ok(SleepTool::new(
    env.wake_gate.clone()
)));
builtin_factory!(jimu_builtin_tool_web_fetch, false, |env| {
    let transport = env
        .transport
        .clone()
        .ok_or("Provide an HTTP client to use web_fetch")?;
    Ok(WebFetchTool::new(
        transport,
        WebFetchConfig {
            max_output_bytes: env.config.max_output_bytes,
            ..WebFetchConfig::default()
        },
    ))
});
builtin_factory!(
    #[cfg(not(target_os = "ios"))]
    jimu_builtin_tool_exec_command_oneshot,
    false,
    |env| {
        match env.shell_max_output_bytes {
            Some(max) => {
                let config = Arc::new((*env.config).clone().with_max_output_bytes(max));
                Ok(ExecCommandTool::one_shot_with_structured_cap(config, max))
            }
            None => Ok(ExecCommandTool::one_shot(env.config.clone())),
        }
    }
);
builtin_factory!(
    #[cfg(not(target_os = "ios"))]
    jimu_builtin_tool_exec_command,
    false,
    |env| Ok(ExecCommandTool::new(env.process_manager()?))
);
builtin_factory!(
    #[cfg(not(target_os = "ios"))]
    jimu_builtin_tool_write_stdin,
    false,
    |env| Ok(WriteStdinTool::new(env.process_manager()?))
);
builtin_factory!(
    #[cfg(not(target_os = "ios"))]
    jimu_builtin_tool_monitor,
    false,
    |env| Ok(MonitorTool::new(env.monitor_manager()?))
);

#[cfg(target_os = "ios")]
macro_rules! unavailable_subprocess {
    ($(#[$attr:meta])* $name:ident) => {
        $(#[$attr])*
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $name(
            _env: *mut JimuBuiltinEnv,
            out_error: *mut *mut c_char,
        ) -> *mut JimuBuiltinTool {
            catch_handle(out_error, || {
                Err("subprocess tools are unavailable on iOS".into())
            })
        }
    };
}

#[cfg(target_os = "ios")]
unavailable_subprocess!(jimu_builtin_tool_exec_command_oneshot);
#[cfg(target_os = "ios")]
unavailable_subprocess!(jimu_builtin_tool_exec_command);
#[cfg(target_os = "ios")]
unavailable_subprocess!(jimu_builtin_tool_write_stdin);
#[cfg(target_os = "ios")]
unavailable_subprocess!(jimu_builtin_tool_monitor);

#[unsafe(no_mangle)]
pub unsafe extern "C" fn jimu_builtin_tool_override(
    tool: *const JimuBuiltinTool,
    override_json: *const c_char,
    out_error: *mut *mut c_char,
) -> *mut JimuBuiltinTool {
    catch_handle(out_error, || {
        let tool = unsafe { tool.as_ref() }.ok_or("Specify a workspace tool")?;
        let spec = unsafe { read_cstr(override_json, "override_json") }?;
        let spec: ToolDefinitionOverride = serde_json::from_str(spec).map_err(|e| e.to_string())?;
        Ok(JimuBuiltinTool {
            env: tool.env.clone(),
            tool: wrap_tool_with_override(tool.tool.clone(), spec)?,
            blocking: tool.blocking,
        })
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn jimu_builtin_tool_definition_json(
    tool: *const JimuBuiltinTool,
) -> *mut c_char {
    catch_unwind(AssertUnwindSafe(|| {
        unsafe { tool.as_ref() }
            .and_then(|tool| {
                CString::new(serde_json::to_string(&tool.tool.definition()).ok()?).ok()
            })
            .map_or(null_mut(), CString::into_raw)
    }))
    .unwrap_or(null_mut())
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn jimu_builtin_tool_is_sequential(tool: *const JimuBuiltinTool) -> bool {
    catch_unwind(AssertUnwindSafe(|| {
        unsafe { tool.as_ref() }.is_some_and(|tool| {
            tool.tool.execution_mode() == jimu_agent::ToolExecutionMode::Sequential
        })
    }))
    .unwrap_or(false)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn jimu_builtin_tool_execute(
    tool: *const JimuBuiltinTool,
    call_id: *const c_char,
    arguments_json: *const c_char,
    ctx: *mut c_void,
    progress: Option<JimuEventFn>,
    done: Option<JimuResultDoneFn>,
    out_error: *mut *mut c_char,
) -> *mut JimuBuiltinRun {
    catch_handle(out_error, || {
        let tool = unsafe { tool.as_ref() }.ok_or("Specify a workspace tool")?;
        let done = done.ok_or("Specify a tool completion callback")?;
        let call_id = unsafe { read_cstr(call_id, "call_id") }?.to_owned();
        let args = unsafe { read_cstr(arguments_json, "arguments_json") }?;
        let args: Value = serde_json::from_str(args).map_err(|e| e.to_string())?;
        let rt = runtime()?;
        let cancel = CancelToken::new();
        let active = tool
            .env
            .register(cancel.clone())
            .ok_or("Workspace tools are closed")?;
        let inner = tool.tool.clone();
        let run_cancel = cancel.clone();
        let ctx = SendCallbackCtx(ctx);
        let update: ToolProgressCallback = Arc::new(move |result| {
            if let Some(progress) = progress
                && let Some(json) = serialize_result(&result)
            {
                progress(ctx.as_ptr(), json.as_ptr());
            }
        });
        let execute = async move {
            let execution = async {
                if run_cancel.is_cancelled() {
                    return Err("Operation aborted".into());
                }
                inner
                    .execute(call_id, args, run_cancel.clone(), update)
                    .await
            };
            let result = AssertUnwindSafe(execution).catch_unwind().await;
            let (status, json) = if run_cancel.is_cancelled() {
                (JimuStatus::ErrCancelled, None)
            } else {
                match result {
                    Ok(result) => (
                        JimuStatus::Ok,
                        serialize_result(&result.unwrap_or_else(AgentToolResult::error)),
                    ),
                    Err(_) => (JimuStatus::ErrInternal, None),
                }
            };
            let status = if status == JimuStatus::Ok && json.is_none() {
                JimuStatus::ErrInternal
            } else {
                status
            };
            done(
                ctx.as_ptr(),
                status,
                json.as_ref().map_or(std::ptr::null(), |s| s.as_ptr()),
                std::ptr::null(),
            );
            drop(active);
        };
        if tool.blocking {
            let handle = rt.handle().clone();
            rt.spawn_blocking(move || handle.block_on(execute));
        } else {
            rt.spawn(execute);
        }
        Ok(JimuBuiltinRun(cancel))
    })
}

fn serialize_result(result: &AgentToolResult) -> Option<CString> {
    CString::new(serde_json::to_string(result).ok()?).ok()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn jimu_builtin_tool_cancel(run: *const JimuBuiltinRun) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        if let Some(run) = unsafe { run.as_ref() } {
            run.0.cancel();
        }
    }));
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn jimu_builtin_run_destroy(run: *mut JimuBuiltinRun) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        if !run.is_null() {
            drop(unsafe { Box::from_raw(run) });
        }
    }));
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn jimu_builtin_env_list_exec_sessions(
    env: *mut JimuBuiltinEnv,
    out_json: *mut *mut c_char,
    out_error: *mut *mut c_char,
) -> JimuStatus {
    catch_unwind(AssertUnwindSafe(|| {
        if out_json.is_null() {
            unsafe { write_out_string(out_error, "out_json is null") };
            return JimuStatus::ErrInvalidArgument;
        }
        unsafe { *out_json = null_mut() };
        let Some(env) = (unsafe { env.as_ref() }) else {
            unsafe { write_out_string(out_error, "env is null") };
            return JimuStatus::ErrInvalidArgument;
        };
        #[cfg(not(target_os = "ios"))]
        let json = {
            let sessions = env
                .0
                .process_manager
                .get()
                .and_then(|slot| slot.downcast_ref::<ProcessSessionManager>())
                .map(ProcessSessionManager::list_running)
                .unwrap_or_default();
            match serde_json::to_string(&sessions) {
                Ok(json) => json,
                Err(e) => {
                    unsafe { write_out_string(out_error, e.to_string()) };
                    return JimuStatus::ErrInternal;
                }
            }
        };
        #[cfg(target_os = "ios")]
        let json = {
            let _ = env;
            "[]".to_string()
        };
        unsafe { write_out_string(out_json, json) };
        JimuStatus::Ok
    }))
    .unwrap_or_else(|_| {
        unsafe {
            write_out_string(
                out_error,
                "panic inside jimu_builtin_env_list_exec_sessions",
            )
        };
        JimuStatus::ErrInternal
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn jimu_builtin_env_kill_exec_session(
    env: *mut JimuBuiltinEnv,
    session_id: u32,
    out_killed: *mut bool,
    out_error: *mut *mut c_char,
) -> JimuStatus {
    catch_unwind(AssertUnwindSafe(|| {
        let Some(env) = (unsafe { env.as_ref() }) else {
            unsafe { write_out_string(out_error, "env is null") };
            return JimuStatus::ErrInvalidArgument;
        };
        #[cfg(not(target_os = "ios"))]
        let killed = env
            .0
            .process_manager
            .get()
            .and_then(|slot| slot.downcast_ref::<ProcessSessionManager>())
            .map(|manager| manager.kill(session_id))
            .unwrap_or(false);
        #[cfg(target_os = "ios")]
        let killed = {
            let _ = (env, session_id);
            false
        };
        if !out_killed.is_null() {
            unsafe { *out_killed = killed };
        }
        JimuStatus::Ok
    }))
    .unwrap_or_else(|_| {
        unsafe { write_out_string(out_error, "panic inside jimu_builtin_env_kill_exec_session") };
        JimuStatus::ErrInternal
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn jimu_builtin_env_background_exec_session(
    env: *mut JimuBuiltinEnv,
    session_id: u32,
    out_backgrounded: *mut bool,
    out_error: *mut *mut c_char,
) -> JimuStatus {
    catch_unwind(AssertUnwindSafe(|| {
        let Some(env) = (unsafe { env.as_ref() }) else {
            unsafe { write_out_string(out_error, "env is null") };
            return JimuStatus::ErrInvalidArgument;
        };
        #[cfg(not(target_os = "ios"))]
        let moved = env
            .0
            .process_manager
            .get()
            .and_then(|slot| slot.downcast_ref::<ProcessSessionManager>())
            .map(|manager| {
                if session_id == 0 {
                    !manager.background_foreground().is_empty()
                } else {
                    manager.move_to_background(session_id)
                }
            })
            .unwrap_or(false);
        #[cfg(target_os = "ios")]
        let moved = {
            let _ = (env, session_id);
            false
        };
        if !out_backgrounded.is_null() {
            unsafe { *out_backgrounded = moved };
        }
        JimuStatus::Ok
    }))
    .unwrap_or_else(|_| {
        unsafe {
            write_out_string(
                out_error,
                "panic inside jimu_builtin_env_background_exec_session",
            )
        };
        JimuStatus::ErrInternal
    })
}

#[cfg(not(target_os = "ios"))]
fn background_tool_event_to_notification(event: &BackgroundToolEvent) -> BackgroundNotification {
    let (source_id, kind, summary) = match event {
        BackgroundToolEvent::MonitorLines { id, name, .. } => (
            id.clone(),
            "monitor_lines".to_string(),
            format!("Monitor {name} produced output"),
        ),
        BackgroundToolEvent::MonitorExited { id, name, .. } => (
            id.clone(),
            "monitor_exited".to_string(),
            format!("Monitor {name} exited"),
        ),
    };
    let xml_payload = format_background_events_xml(std::slice::from_ref(event));
    BackgroundNotification {
        source_id,
        kind,
        summary,
        xml_payload,
        timestamp_ms: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0),
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn jimu_builtin_env_attach_session(
    env: *mut JimuBuiltinEnv,
    session: *mut JimuSession,
    out_error: *mut *mut c_char,
) -> JimuStatus {
    catch_unwind(AssertUnwindSafe(|| {
        let Some(env) = (unsafe { env.as_ref() }) else {
            unsafe { write_out_string(out_error, "env is null") };
            return JimuStatus::ErrInvalidArgument;
        };
        let Some(session) = (unsafe { session.as_ref() }) else {
            unsafe { write_out_string(out_error, "session handle must not be null") };
            return JimuStatus::ErrInvalidArgument;
        };
        #[cfg(not(target_os = "ios"))]
        {
            let sender = match session.inner.background_sender() {
                Ok(sender) => sender,
                Err((code, msg)) => {
                    unsafe { write_out_string(out_error, msg) };
                    return code;
                }
            };
            let closed = env.0.state.lock().unwrap_or_else(|e| e.into_inner()).closed;
            if closed {
                unsafe { write_out_string(out_error, "Workspace tools are closed") };
                return JimuStatus::ErrClosed;
            }
            env.0
                .session_senders
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(sender);
        }
        #[cfg(target_os = "ios")]
        {
            let _ = (env, session);
        }
        JimuStatus::Ok
    }))
    .unwrap_or_else(|_| {
        unsafe { write_out_string(out_error, "panic inside jimu_builtin_env_attach_session") };
        JimuStatus::ErrInternal
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn jimu_builtin_tool_destroy(tool: *mut JimuBuiltinTool) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        if !tool.is_null() {
            drop(unsafe { Box::from_raw(tool) });
        }
    }));
}
