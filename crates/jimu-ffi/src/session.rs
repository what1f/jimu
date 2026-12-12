use crate::middleware::{FfiAgentMiddleware, JimuMiddlewareCallbacks, SendMiddlewareCallbacks};
use crate::tools::{FfiAgentTool, JimuToolCallbacks, SendToolCallbacks};
use crate::transport::{FfiHttpTransport, JimuHttpCallbacks, SendHttpCallbacks};
use crate::types::{
    FfiBackgroundNotification, FfiCompactionResultJson, FfiEvent, FfiPromptRequest,
    FfiSessionConfig, FfiSessionInfo, FfiToolSpec, JimuStatus,
};
use futures_channel::oneshot;
use futures_executor::ThreadPool;
use futures_util::StreamExt;
use jimu_agent::{AgentError, AgentEvent, AgentMessage, AgentTool};
use jimu_ai::{
    AssistantBlock, AssistantMessageEvent, Client, ContentPart, Message, Model, StopReason,
    ThinkingLevel,
};
#[cfg(not(target_os = "ios"))]
use jimu_kit::BackgroundEventSender;
use jimu_kit::{
    BackgroundNotification, CALL_TOOL_NAME, CODEMODE_EXEC_TOOL_NAME, KitError, KitEvent,
    KitEventStream, KitSession, KitSessionConfig, KitToolSpec, SkillDiscoveryConfig,
    TOOL_SEARCH_NAME, WorkspaceFileRestorer,
};
use jimu_session::{
    JsonlSessionStore, MemorySessionStore, SessionEntry, SessionError, SessionEvent, SessionStore,
};
use std::ffi::{CString, c_char, c_void};
use std::path::PathBuf;
use std::sync::atomic::AtomicU64;
use std::sync::{Arc, Mutex, OnceLock};

pub type JimuEventFn = extern "C" fn(ctx: *mut c_void, event_json: *const c_char);
pub type JimuStreamDoneFn =
    extern "C" fn(ctx: *mut c_void, status: JimuStatus, error_message: *const c_char);
pub type JimuVoidDoneFn = extern "C" fn(ctx: *mut c_void);
pub type JimuResultDoneFn = extern "C" fn(
    ctx: *mut c_void,
    status: JimuStatus,
    result_json: *const c_char,
    error_message: *const c_char,
);

#[derive(Clone, Copy)]
pub(crate) struct SendCallbackCtx(pub *mut c_void);

impl SendCallbackCtx {
    #[inline]
    pub(crate) fn as_ptr(self) -> *mut c_void {
        self.0
    }
}

// SAFETY: Host guarantees callback context pointers are thread-safe until completion fires.
unsafe impl Send for SendCallbackCtx {}
unsafe impl Sync for SendCallbackCtx {}

pub(crate) fn global_pool() -> &'static ThreadPool {
    static POOL: OnceLock<ThreadPool> = OnceLock::new();
    POOL.get_or_init(|| ThreadPool::new().expect("failed to initialize Jimu FFI ThreadPool"))
}

struct LifecycleState {
    closed: bool,
    active_waiters: Option<Vec<oneshot::Sender<()>>>,
}

pub struct FfiSession {
    kit: Arc<KitSession>,
    tool_callbacks: SendToolCallbacks,
    next_tool_call_id: Arc<AtomicU64>,
    lifecycle: Mutex<LifecycleState>,
}

/// Opaque C handle wrapping `Arc<FfiSession>`.
pub struct JimuSession {
    pub(crate) inner: Arc<FfiSession>,
}

impl FfiSession {
    pub(crate) fn create(
        config: FfiSessionConfig,
        http_callbacks: JimuHttpCallbacks,
        tool_callbacks: JimuToolCallbacks,
        middleware_callbacks: JimuMiddlewareCallbacks,
    ) -> Result<Arc<Self>, (JimuStatus, String)> {
        let http_cb = SendHttpCallbacks::new(http_callbacks)
            .map_err(|e| (JimuStatus::ErrInvalidArgument, e))?;
        let tool_cb = SendToolCallbacks::new(tool_callbacks, Some(Arc::clone(&http_cb)));
        let middleware_cb = middleware_callbacks.has_hooks().then(|| {
            SendMiddlewareCallbacks::new(middleware_callbacks, Some(Arc::clone(&http_cb)))
        });
        let next_tool_call_id = Arc::new(AtomicU64::new(1));

        let transport = Arc::new(FfiHttpTransport::new(Arc::clone(&http_cb)));
        let provider = Arc::new(Client::new(transport));

        let store: Arc<dyn SessionStore> = match &config.persistence_path {
            Some(path) if !path.is_empty() => Arc::new(JsonlSessionStore::new(path)),
            _ => Arc::new(MemorySessionStore::new()),
        };

        let skill_discovery = if let Some(mut discovery) = config.skill_discovery {
            if discovery.cwd.is_none() {
                discovery.cwd = config.cwd.as_ref().map(PathBuf::from);
            }
            discovery
                .extra_roots
                .extend(config.skill_roots.into_iter().map(PathBuf::from));
            discovery
        } else if !config.skill_roots.is_empty() {
            SkillDiscoveryConfig {
                extra_roots: config.skill_roots.into_iter().map(PathBuf::from).collect(),
                include_user_skills: false,
                include_agents_skills: false,
                ..SkillDiscoveryConfig::default()
            }
        } else {
            SkillDiscoveryConfig {
                include_user_skills: false,
                include_agents_skills: false,
                ..SkillDiscoveryConfig::default()
            }
        };

        let auto_defer = config
            .auto_defer_threshold_bytes
            .filter(|_| config.enable_deferred_gateway);
        let is_reserved = |name: &str| {
            [TOOL_SEARCH_NAME, CALL_TOOL_NAME, CODEMODE_EXEC_TOOL_NAME].contains(&name)
        };

        let has_read_tool = config.tools.iter().any(|spec| spec.name == "read");
        let restore_files = config.compaction.as_ref().is_none_or(|c| c.restore_files);
        let mut compaction: jimu_session::CompactionConfig =
            config.compaction.map(Into::into).unwrap_or_default();
        if !has_read_tool {
            compaction.include_transcript_path = false;
        }

        let mut kit_cfg = KitSessionConfig::new(config.model)
            .with_system_prompt(config.system_prompt)
            .with_skill_discovery(skill_discovery)
            .with_auto_reload_skills(config.auto_reload_skills)
            .with_codemode(config.enable_codemode)
            .with_store(store)
            .with_compaction(compaction)
            .with_rollback_first_turn_on_failure(config.rollback_first_turn_on_failure);
        if has_read_tool
            && restore_files
            && let Some(cwd) = config.cwd.as_deref().filter(|cwd| !cwd.is_empty())
        {
            kit_cfg = kit_cfg.with_post_compact_restorer(Arc::new(WorkspaceFileRestorer::new(cwd)));
        }
        kit_cfg.thinking_level = config.thinking_level;
        kit_cfg.fast = config.fast;
        kit_cfg.api_key = config.api_key;
        kit_cfg.temperature = config.temperature;
        kit_cfg.max_tokens = config.max_tokens;
        kit_cfg.cache_retention = config.cache_retention;
        kit_cfg.headers = config.headers;
        kit_cfg.sampling_params = config.sampling_params;
        kit_cfg.instruction_discovery = config.instruction_discovery;
        kit_cfg.auto_defer_threshold_bytes = auto_defer;
        kit_cfg.enable_deferred_gateway = config.enable_deferred_gateway;
        kit_cfg.codemode_options = config.codemode_options.map(Into::into).unwrap_or_default();
        kit_cfg.cwd = config.cwd;
        kit_cfg.tool_execution_mode = config.tool_execution_mode;
        kit_cfg.steering_mode = config.steering_mode;
        kit_cfg.follow_up_mode = config.follow_up_mode;

        for spec in &config.tools {
            let tool =
                FfiAgentTool::from_spec(spec, tool_cb.clone(), Arc::clone(&next_tool_call_id));
            let kit_spec = if spec.deferred {
                KitToolSpec::deferred(tool)
            } else if auto_defer.is_some() && !is_reserved(&spec.name) {
                KitToolSpec::auto(tool)
            } else {
                KitToolSpec::resident(tool)
            };
            kit_cfg.tools.push(kit_spec);
        }

        if let Some(middleware_cb) = middleware_cb {
            kit_cfg
                .middlewares
                .push(Arc::new(FfiAgentMiddleware::new(middleware_cb)));
        }

        let kit = Arc::new(KitSession::new(provider, kit_cfg).map_err(|e| {
            let (code, msg) = map_kit_error(e);
            (code, format!("failed to open session: {msg}"))
        })?);

        http_cb.take_ownership();
        Ok(Arc::new(Self {
            kit,
            tool_callbacks: tool_cb,
            next_tool_call_id,
            lifecycle: Mutex::new(LifecycleState {
                closed: false,
                active_waiters: None,
            }),
        }))
    }

    fn is_closed(&self) -> bool {
        self.lifecycle
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .closed
    }

    fn is_busy(&self) -> bool {
        let state = self.lifecycle.lock().unwrap_or_else(|e| e.into_inner());
        state.active_waiters.is_some() || self.kit.is_running() || self.kit.is_compacting()
    }

    fn check_open(&self) -> Result<(), (JimuStatus, String)> {
        if self.is_closed() {
            return Err((JimuStatus::ErrClosed, "session is closed".to_string()));
        }
        Ok(())
    }

    fn check_open_and_idle(&self) -> Result<(), (JimuStatus, String)> {
        let state = self.lifecycle.lock().unwrap_or_else(|e| e.into_inner());
        if state.closed {
            return Err((JimuStatus::ErrClosed, "session is closed".to_string()));
        }
        if state.active_waiters.is_some() || self.kit.is_running() || self.kit.is_compacting() {
            return Err((JimuStatus::ErrBusy, "session is currently busy".to_string()));
        }
        Ok(())
    }

    fn finish_active_run(&self) -> Vec<oneshot::Sender<()>> {
        self.lifecycle
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .active_waiters
            .take()
            .unwrap_or_default()
    }

    pub(crate) fn start_prompt(
        self: &Arc<Self>,
        req: FfiPromptRequest,
        ctx: SendCallbackCtx,
        on_event: JimuEventFn,
        on_done: JimuStreamDoneFn,
    ) -> Result<(), (JimuStatus, String)> {
        if req.content.is_empty() {
            return Err((
                JimuStatus::ErrInvalidArgument,
                "prompt content must not be empty".to_string(),
            ));
        }

        let stream = {
            let mut state = self.lifecycle.lock().unwrap_or_else(|e| e.into_inner());
            if state.closed {
                return Err((JimuStatus::ErrClosed, "session is closed".to_string()));
            }
            if state.active_waiters.is_some() {
                return Err((JimuStatus::ErrBusy, "session is currently busy".to_string()));
            }
            let stream = self
                .kit
                .prompt_parts_stream_owned(req.content, req.is_meta)
                .map_err(map_kit_error)?;
            state.active_waiters = Some(Vec::new());
            stream
        };

        self.drive_kit_stream(stream, ctx, on_event, on_done);
        Ok(())
    }

    pub(crate) fn enqueue_background_event(
        &self,
        req: FfiBackgroundNotification,
    ) -> Result<(), (JimuStatus, String)> {
        self.check_open()?;
        let timestamp_ms = req.timestamp_ms.unwrap_or_else(|| {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0)
        });
        self.kit.background_sender().send(BackgroundNotification {
            source_id: req.source_id,
            kind: req.kind,
            summary: req.summary,
            xml_payload: req.xml_payload,
            timestamp_ms,
        });
        Ok(())
    }

    #[cfg(not(target_os = "ios"))]
    pub(crate) fn background_sender(&self) -> Result<BackgroundEventSender, (JimuStatus, String)> {
        self.check_open()?;
        Ok(self.kit.background_sender())
    }

    pub(crate) fn start_background_turn(
        self: &Arc<Self>,
        ctx: SendCallbackCtx,
        on_event: JimuEventFn,
        on_done: JimuStreamDoneFn,
    ) -> Result<bool, (JimuStatus, String)> {
        let stream = {
            let mut state = self.lifecycle.lock().unwrap_or_else(|e| e.into_inner());
            if state.closed {
                return Err((JimuStatus::ErrClosed, "session is closed".to_string()));
            }
            if state.active_waiters.is_some() {
                return Err((JimuStatus::ErrBusy, "session is currently busy".to_string()));
            }
            let Some(stream) = self
                .kit
                .run_background_turn_owned()
                .map_err(map_kit_error)?
            else {
                return Ok(false);
            };
            state.active_waiters = Some(Vec::new());
            stream
        };

        self.drive_kit_stream(stream, ctx, on_event, on_done);
        Ok(true)
    }

    fn drive_kit_stream(
        self: &Arc<Self>,
        mut stream: KitEventStream<'static>,
        ctx: SendCallbackCtx,
        on_event: JimuEventFn,
        on_done: JimuStreamDoneFn,
    ) {
        let this = Arc::clone(self);
        global_pool().spawn_ok(async move {
            let emit = move |event: &FfiEvent| {
                if let Ok(json) = serde_json::to_string(event)
                    && let Ok(cstr) = CString::new(json)
                {
                    on_event(ctx.as_ptr(), cstr.as_ptr());
                }
            };

            let mut saw_turn_end = false;
            let mut last_stop_reason = StopReason::Stop;
            let mut last_error_message: Option<String> = None;
            let mut user_message_kept = true;
            let mut stream_error: Option<String> = None;

            while let Some(event) = stream.next().await {
                match event {
                    KitEvent::Session(SessionEvent::ContextAppended { name, text }) => {
                        emit(&FfiEvent::ContextAppended { name, text });
                    }
                    KitEvent::Session(SessionEvent::CompactionStart { tokens_before }) => {
                        emit(&FfiEvent::CompactionStarted { tokens_before });
                    }
                    KitEvent::Session(SessionEvent::CompactionEnd {
                        summary,
                        tokens_before,
                        first_kept_entry_id,
                        usage,
                    }) => {
                        emit(&FfiEvent::CompactionEnded {
                            summary,
                            tokens_before,
                            first_kept_entry_id,
                            usage,
                        });
                    }
                    KitEvent::Session(_) => {}
                    KitEvent::Agent(agent_event) => match agent_event {
                        AgentEvent::TurnStart => emit(&FfiEvent::TurnStarted),
                        AgentEvent::MessageUpdate {
                            assistant_message_event,
                            ..
                        } => match assistant_message_event {
                            AssistantMessageEvent::TextDelta {
                                content_index,
                                delta,
                            } => emit(&FfiEvent::TextDelta {
                                content_index,
                                delta,
                            }),
                            AssistantMessageEvent::ThinkingDelta {
                                content_index,
                                delta,
                            } => emit(&FfiEvent::ThinkingDelta {
                                content_index,
                                delta,
                            }),
                            _ => {}
                        },
                        AgentEvent::MessageEnd { message } => {
                            if let AgentMessage::Llm(Message::Assistant(assistant)) = message {
                                for (content_index, block) in assistant.content.iter().enumerate() {
                                    let data = match block {
                                        AssistantBlock::Provider(p) => p.data.clone(),
                                        AssistantBlock::Text(t) if !t.annotations.is_empty() => {
                                            serde_json::json!({"annotations": t.annotations})
                                        }
                                        _ => continue,
                                    };
                                    emit(&FfiEvent::ProviderOutput {
                                        content_index,
                                        data,
                                    });
                                }
                            }
                        }
                        AgentEvent::ToolExecutionStart {
                            tool_call_id,
                            tool_name,
                            args,
                        } => emit(&FfiEvent::ToolStarted {
                            tool_call_id,
                            tool_name,
                            args,
                        }),
                        AgentEvent::ToolExecutionUpdate {
                            tool_call_id,
                            tool_name,
                            args,
                            partial_result,
                        } => emit(&FfiEvent::ToolUpdated {
                            tool_call_id,
                            tool_name,
                            args,
                            partial_result,
                        }),
                        AgentEvent::ToolExecutionEnd {
                            tool_call_id,
                            tool_name,
                            result,
                            is_error,
                        } => emit(&FfiEvent::ToolFinished {
                            tool_call_id,
                            tool_name,
                            result,
                            is_error,
                        }),
                        AgentEvent::RequestUsage {
                            model,
                            provider,
                            usage,
                        } => emit(&FfiEvent::RequestUsage {
                            model,
                            provider,
                            usage,
                        }),
                        AgentEvent::Steered { id, text } => emit(&FfiEvent::Steered { id, text }),
                        AgentEvent::TurnEnd { message, .. } => {
                            saw_turn_end = true;
                            last_stop_reason = message.stop_reason;
                            last_error_message = message.error_message;
                        }
                        AgentEvent::AgentEnd {
                            user_message_kept: kept,
                            ..
                        } => {
                            user_message_kept = kept;
                        }
                        AgentEvent::AgentStart | AgentEvent::MessageStart { .. } => {}
                    },
                    KitEvent::Error(err) => {
                        stream_error = Some(err);
                    }
                }
            }

            drop(stream);
            this.kit.wait_for_idle().await;

            if let Some(err) = stream_error {
                last_stop_reason = StopReason::Error;
                if last_error_message.is_none() {
                    last_error_message = Some(err);
                }
            } else if !saw_turn_end {
                last_stop_reason = StopReason::Aborted;
                user_message_kept = false;
                last_error_message = Some("Operation aborted".to_string());
            }

            // Release busy state BEFORE emitting `.turnEnded` and `on_done` so any Swift consumer
            // reacting to `.turnEnded` or exiting `for try await` can immediately call
            // `prompt`/`setModel`/`upsertTools` with zero spurious `busy` errors.
            let waiters = this.finish_active_run();

            emit(&FfiEvent::TurnEnded {
                stop_reason: last_stop_reason,
                user_message_kept,
                error_message: last_error_message,
            });
            on_done(ctx.as_ptr(), JimuStatus::Ok, std::ptr::null());

            for w in waiters {
                let _ = w.send(());
            }
        });
    }

    pub(crate) fn steer(&self, id: String, text: String, is_meta: bool) -> bool {
        if self.is_closed() || self.kit.is_compacting() {
            return false;
        }
        self.kit.try_steer(id, text, is_meta)
    }

    pub(crate) fn steer_parts(&self, id: String, content: Vec<ContentPart>, is_meta: bool) -> bool {
        if self.is_closed() || self.kit.is_compacting() {
            return false;
        }
        self.kit.try_steer_parts(id, content, is_meta)
    }

    pub(crate) fn follow_up(
        &self,
        id: String,
        text: String,
        is_meta: bool,
    ) -> Result<(), (JimuStatus, String)> {
        self.check_open()?;
        if is_meta {
            self.kit.follow_up_meta(id, text);
        } else {
            self.kit.follow_up(id, text);
        }
        Ok(())
    }

    pub(crate) fn interrupt_async(self: &Arc<Self>, ctx: SendCallbackCtx, on_done: JimuVoidDoneFn) {
        let waiter = {
            let mut state = self.lifecycle.lock().unwrap_or_else(|e| e.into_inner());
            self.kit.abort_now();
            state.active_waiters.as_mut().map(|list| {
                let (tx, rx) = oneshot::channel();
                list.push(tx);
                rx
            })
        };

        let this = Arc::clone(self);
        global_pool().spawn_ok(async move {
            this.kit.abort().await;
            if let Some(rx) = waiter {
                let _ = rx.await;
            }
            on_done(ctx.as_ptr());
        });
    }

    pub(crate) fn close_async(self: &Arc<Self>, ctx: SendCallbackCtx, on_done: JimuVoidDoneFn) {
        let waiter = {
            let mut state = self.lifecycle.lock().unwrap_or_else(|e| e.into_inner());
            state.closed = true;
            self.kit.abort_now();
            state.active_waiters.as_mut().map(|list| {
                let (tx, rx) = oneshot::channel();
                list.push(tx);
                rx
            })
        };

        let this = Arc::clone(self);
        global_pool().spawn_ok(async move {
            this.kit.abort().await;
            if let Some(rx) = waiter {
                let _ = rx.await;
            }
            on_done(ctx.as_ptr());
        });
    }

    pub(crate) fn cancel_for_destroy(&self) {
        {
            let mut state = self.lifecycle.lock().unwrap_or_else(|e| e.into_inner());
            state.closed = true;
        }
        self.kit.abort_now();
    }

    pub(crate) fn set_context(
        &self,
        name: String,
        text: String,
    ) -> Result<bool, (JimuStatus, String)> {
        self.check_open()?;
        Ok(self.kit.set_context(name, text))
    }

    pub(crate) fn append_named_context(
        &self,
        name: String,
        text: String,
    ) -> Result<(), (JimuStatus, String)> {
        self.check_open()?;
        self.kit.append_named_context(name, text);
        Ok(())
    }

    pub(crate) fn append_meta(&self, text: String) -> Result<(), (JimuStatus, String)> {
        self.check_open()?;
        self.kit.append_meta(text);
        Ok(())
    }

    pub(crate) fn set_system_prompt(&self, prompt: String) -> Result<(), (JimuStatus, String)> {
        self.check_open_and_idle()?;
        self.kit.set_system_prompt(prompt).map_err(map_kit_error)
    }

    pub(crate) fn set_model(&self, model: Model) -> Result<(), (JimuStatus, String)> {
        self.check_open_and_idle()?;
        self.kit.set_model(model).map_err(map_kit_error)
    }

    pub(crate) fn set_thinking_level(
        &self,
        level: ThinkingLevel,
    ) -> Result<(), (JimuStatus, String)> {
        self.check_open_and_idle()?;
        self.kit.set_thinking_level(level).map_err(map_kit_error)
    }

    pub(crate) fn set_fast(&self, fast: bool) -> Result<(), (JimuStatus, String)> {
        self.check_open_and_idle()?;
        self.kit.set_fast(fast).map_err(map_kit_error)
    }

    pub(crate) fn set_api_key(&self, api_key: Option<String>) -> Result<(), (JimuStatus, String)> {
        self.check_open_and_idle()?;
        self.kit.set_api_key(api_key).map_err(map_kit_error)
    }

    pub(crate) fn upsert_tools(&self, specs: Vec<FfiToolSpec>) -> Result<(), (JimuStatus, String)> {
        self.check_open_and_idle()?;
        let resident_defs = self.kit.resident_tool_definitions();
        for spec in &specs {
            if resident_defs.iter().any(|t| t.name == spec.name) {
                return Err((
                    JimuStatus::ErrInvalidArgument,
                    format!(
                        "cannot upsert tool `{}`: collides with a resident tool",
                        spec.name
                    ),
                ));
            }
        }
        let tools: Vec<Arc<dyn AgentTool>> = specs
            .iter()
            .map(|spec| {
                FfiAgentTool::from_spec(
                    spec,
                    self.tool_callbacks.clone(),
                    Arc::clone(&self.next_tool_call_id),
                )
            })
            .collect();
        self.kit.upsert_tools(tools).map_err(map_kit_error)
    }

    pub(crate) fn remove_tools(&self, names: &[String]) -> Result<usize, (JimuStatus, String)> {
        self.check_open_and_idle()?;
        let refs: Vec<&str> = names.iter().map(String::as_str).collect();
        self.kit.remove_tools(&refs).map_err(map_kit_error)
    }

    pub(crate) fn compact_async(self: &Arc<Self>, ctx: SendCallbackCtx, on_done: JimuResultDoneFn) {
        let compact_fut = {
            let mut state = self.lifecycle.lock().unwrap_or_else(|e| e.into_inner());
            if state.closed {
                drop(state);
                let err_c = CString::new("session is closed").ok();
                on_done(
                    ctx.as_ptr(),
                    JimuStatus::ErrClosed,
                    std::ptr::null(),
                    err_c.as_ref().map_or(std::ptr::null(), |c| c.as_ptr()),
                );
                return;
            }
            if state.active_waiters.is_some() {
                drop(state);
                let err_c = CString::new("session is currently busy").ok();
                on_done(
                    ctx.as_ptr(),
                    JimuStatus::ErrBusy,
                    std::ptr::null(),
                    err_c.as_ref().map_or(std::ptr::null(), |c| c.as_ptr()),
                );
                return;
            }
            match self.kit.start_compact_with_instructions(None, |_| {}) {
                Ok(fut) => {
                    state.active_waiters = Some(Vec::new());
                    fut
                }
                Err(err) => {
                    drop(state);
                    let (status, msg) = map_kit_error(err);
                    let err_c = CString::new(msg).ok();
                    on_done(
                        ctx.as_ptr(),
                        status,
                        std::ptr::null(),
                        err_c.as_ref().map_or(std::ptr::null(), |c| c.as_ptr()),
                    );
                    return;
                }
            }
        };

        let this = Arc::clone(self);
        global_pool().spawn_ok(async move {
            let outcome = compact_fut.await;
            let waiters = this.finish_active_run();
            match outcome {
                Ok(Some(res)) => {
                    let payload = FfiCompactionResultJson {
                        entry_id: res.entry_id,
                        summary: res.summary,
                        first_kept_entry_id: res.first_kept_entry_id,
                        tokens_before: res.tokens_before,
                        usage: res.usage,
                    };
                    match serde_json::to_string(&payload)
                        .ok()
                        .and_then(|s| CString::new(s).ok())
                    {
                        Some(json_c) => on_done(
                            ctx.as_ptr(),
                            JimuStatus::Ok,
                            json_c.as_ptr(),
                            std::ptr::null(),
                        ),
                        None => {
                            let err_c = CString::new("failed to serialize compaction result").ok();
                            on_done(
                                ctx.as_ptr(),
                                JimuStatus::ErrInternal,
                                std::ptr::null(),
                                err_c.as_ref().map_or(std::ptr::null(), |c| c.as_ptr()),
                            );
                        }
                    }
                }
                Ok(None) => {
                    on_done(
                        ctx.as_ptr(),
                        JimuStatus::Ok,
                        std::ptr::null(),
                        std::ptr::null(),
                    );
                }
                Err(err) => {
                    let (status, msg) = map_kit_error(err);
                    let err_c = CString::new(msg).ok();
                    on_done(
                        ctx.as_ptr(),
                        status,
                        std::ptr::null(),
                        err_c.as_ref().map_or(std::ptr::null(), |c| c.as_ptr()),
                    );
                }
            }
            for w in waiters {
                let _ = w.send(());
            }
        });
    }

    pub(crate) fn fork(&self, entry_id: &str) -> Result<(), (JimuStatus, String)> {
        self.check_open_and_idle()?;
        self.kit.fork(entry_id).map_err(map_kit_error)
    }

    pub(crate) fn entries(&self) -> Result<Vec<SessionEntry>, (JimuStatus, String)> {
        self.check_open()?;
        Ok(self.kit.entries())
    }

    pub(crate) fn set_session_name(&self, name: &str) -> Result<String, (JimuStatus, String)> {
        self.check_open()?;
        self.kit.set_session_name(name).map_err(map_kit_error)
    }

    pub(crate) fn info(&self) -> Result<FfiSessionInfo, (JimuStatus, String)> {
        self.check_open()?;
        Ok(FfiSessionInfo {
            session_id: self.kit.session_id(),
            session_name: self.kit.session_name(),
            leaf_id: self.kit.leaf_id(),
            model: self.kit.model(),
            thinking_level: self.kit.thinking_level(),
            fast: self.kit.fast(),
            is_running: self.is_busy(),
            resident_tools: self.kit.resident_tool_definitions(),
            deferred_tools: self.kit.deferred_tools(),
        })
    }

    pub(crate) fn reload_skills(&self) -> Result<bool, (JimuStatus, String)> {
        self.check_open()?;
        Ok(self.kit.reload_skills())
    }

    pub(crate) fn reload_instructions(&self) -> Result<bool, (JimuStatus, String)> {
        self.check_open()?;
        Ok(self.kit.reload_instructions())
    }
}

fn map_kit_error(err: KitError) -> (JimuStatus, String) {
    let status = match &err {
        KitError::Busy | KitError::Agent(AgentError::Busy) => JimuStatus::ErrBusy,
        KitError::Aborted => JimuStatus::ErrCancelled,
        KitError::Session(SessionError::EntryNotFound(_)) => JimuStatus::ErrNotFound,
        KitError::Session(SessionError::InvalidInput(_)) => JimuStatus::ErrInvalidArgument,
        KitError::Session(SessionError::Serialization(_) | SessionError::InvalidSessionFile(_)) => {
            JimuStatus::ErrCorruptSession
        }
        KitError::Session(SessionError::Io(_)) | KitError::Io(_) => JimuStatus::ErrIo,
        _ => JimuStatus::ErrInternal,
    };
    (status, err.to_string())
}
