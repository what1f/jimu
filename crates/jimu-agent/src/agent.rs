use crate::context::{ConvertToLlmFn, now_ms};
use crate::error::AgentError;
use crate::loop_runner::{
    AgentLoopConfig, ApiKeyResolver, PauseReason, QueueSource, QueuedInput, agent_loop_with_queues,
    validate_continuable,
};
use crate::{AgentEvent, AgentMessage, AgentMiddleware, AgentTool, QueueMode, ToolExecutionMode};
use futures_channel::{mpsc, oneshot};
use futures_core::Stream;
use futures_util::lock::{Mutex as AsyncMutex, OwnedMutexGuard};
use futures_util::task::AtomicWaker;
use jimu_ai::{
    BoxFuture, CacheRetention, CancelToken, ContentPart, Message, Model, StreamProvider,
    ThinkingLevel, ToolDefinition, UserMessage,
};
use serde_json::{Map, Value};
use std::collections::VecDeque;
use std::marker::PhantomData;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};

/// Queue bucket for a pending user input.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum QueuedInputKind {
    Steering,
    FollowUp,
}

/// Read-only summary of a pending steering or follow-up message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueuedInputSummary {
    pub id: String,
    pub kind: QueuedInputKind,
    pub text: String,
    pub is_meta: bool,
}

/// Identifier for an event subscription returned by [`Agent::subscribe`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SubscriptionId(u64);

type EventListener = Arc<dyn Fn(&AgentEvent) + Send + Sync>;

/// Configuration for constructing an [`Agent`].
#[derive(Clone)]
pub struct AgentConfig {
    pub model: Model,
    pub system_prompt: String,
    pub tools: Vec<Arc<dyn AgentTool>>,
    pub thinking_level: ThinkingLevel,
    pub fast: bool,
    pub tool_execution_mode: ToolExecutionMode,
    pub steering_mode: QueueMode,
    pub follow_up_mode: QueueMode,
    pub middlewares: Vec<Arc<dyn AgentMiddleware>>,
    pub convert_to_llm: Option<ConvertToLlmFn>,
    pub api_key: Option<String>,
    pub get_api_key: Option<ApiKeyResolver>,
    pub temperature: Option<f64>,
    pub max_tokens: Option<u32>,
    pub cache_retention: CacheRetention,
    pub session_id: Option<String>,
    pub headers: Vec<(String, Option<String>)>,
    pub metadata: Map<String, Value>,
    pub sampling_params: Map<String, Value>,
    pub initial_messages: Vec<AgentMessage>,
    /// Hard UTF-8 byte ceiling applied across all `ContentPart::Text` blocks of a single
    /// LLM-facing [`ToolResultMessage`] (including MCP, host FFI, and extension tools).
    /// Defaults to `Some(DEFAULT_MAX_TOOL_RESULT_BYTES)` (64 KiB); set to `None` to disable.
    pub max_tool_result_bytes: Option<usize>,
    /// When `true`, if a prompt run fails or is aborted on the very first model request before
    /// any assistant response completes or any tool executes, the newly added prompt message is
    /// rolled back from `Agent` history and `AgentEvent::AgentEnd { user_message_kept: false }`
    /// is emitted. Defaults to `false`.
    pub rollback_first_turn_on_failure: bool,
    /// When `true`, the loop pauses with [`PauseReason::Steering`] / [`PauseReason::FollowUp`]
    /// instead of draining queued inputs inline, letting a host (e.g. `KitSession`) run its
    /// unified turn-admission pipeline before resuming. Defaults to `false`.
    pub pause_before_queued_input: bool,
}

impl AgentConfig {
    pub fn new(model: Model) -> Self {
        Self {
            model,
            system_prompt: String::new(),
            tools: Vec::new(),
            thinking_level: ThinkingLevel::Off,
            fast: false,
            tool_execution_mode: ToolExecutionMode::Parallel,
            steering_mode: QueueMode::OneAtATime,
            follow_up_mode: QueueMode::OneAtATime,
            middlewares: Vec::new(),
            convert_to_llm: None,
            api_key: None,
            get_api_key: None,
            temperature: None,
            max_tokens: None,
            cache_retention: CacheRetention::default(),
            session_id: None,
            headers: Vec::new(),
            metadata: Map::new(),
            sampling_params: Map::new(),
            initial_messages: Vec::new(),
            max_tool_result_bytes: Some(crate::DEFAULT_MAX_TOOL_RESULT_BYTES),
            rollback_first_turn_on_failure: false,
            pause_before_queued_input: false,
        }
    }

    pub fn with_system_prompt(mut self, prompt: impl Into<String>) -> Self {
        self.system_prompt = prompt.into();
        self
    }

    pub fn with_tools(mut self, tools: Vec<Arc<dyn AgentTool>>) -> Self {
        self.tools = tools;
        self
    }

    pub fn with_tool(mut self, tool: Arc<dyn AgentTool>) -> Self {
        self.tools.push(tool);
        self
    }

    pub fn with_thinking_level(mut self, level: ThinkingLevel) -> Self {
        self.thinking_level = level;
        self
    }

    pub fn with_fast(mut self, fast: bool) -> Self {
        self.fast = fast;
        self
    }

    pub fn with_tool_execution_mode(mut self, mode: ToolExecutionMode) -> Self {
        self.tool_execution_mode = mode;
        self
    }

    pub fn with_steering_mode(mut self, mode: QueueMode) -> Self {
        self.steering_mode = mode;
        self
    }

    pub fn with_follow_up_mode(mut self, mode: QueueMode) -> Self {
        self.follow_up_mode = mode;
        self
    }

    pub fn with_middleware(mut self, middleware: Arc<dyn AgentMiddleware>) -> Self {
        self.middlewares.push(middleware);
        self
    }

    pub fn with_rollback_first_turn_on_failure(mut self, rollback: bool) -> Self {
        self.rollback_first_turn_on_failure = rollback;
        self
    }

    pub fn with_max_tool_result_bytes(mut self, max_bytes: Option<usize>) -> Self {
        self.max_tool_result_bytes = max_bytes;
        self
    }

    pub fn with_pause_before_queued_input(mut self, pause: bool) -> Self {
        self.pause_before_queued_input = pause;
        self
    }
}

struct PendingQueue {
    mode: QueueMode,
    items: VecDeque<QueuedInput>,
}

impl PendingQueue {
    fn new(mode: QueueMode) -> Self {
        Self {
            mode,
            items: VecDeque::new(),
        }
    }

    fn enqueue(&mut self, item: QueuedInput) {
        self.items.push_back(item);
    }

    fn drain(&mut self) -> Vec<QueuedInput> {
        match self.mode {
            QueueMode::All => self.items.drain(..).collect(),
            QueueMode::OneAtATime => self.items.pop_front().into_iter().collect(),
        }
    }

    fn clear_summaries(&mut self, kind: QueuedInputKind) -> Vec<QueuedInputSummary> {
        self.items
            .drain(..)
            .map(|item| QueuedInputSummary {
                id: item.id,
                kind,
                text: item.text,
                is_meta: item.is_meta,
            })
            .collect()
    }

    fn clear(&mut self) {
        self.items.clear();
    }

    fn is_empty(&self) -> bool {
        self.items.is_empty()
    }
}

struct SharedQueues {
    steering: Mutex<PendingQueue>,
    follow_up: Mutex<PendingQueue>,
}

impl QueueSource for SharedQueues {
    fn drain_steering(&self) -> Vec<QueuedInput> {
        self.steering
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .drain()
    }

    fn drain_follow_up(&self) -> Vec<QueuedInput> {
        self.follow_up
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .drain()
    }

    fn discard_steering(&self) {
        self.steering
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }

    fn has_steering(&self) -> bool {
        !self
            .steering
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_empty()
    }

    fn has_follow_up(&self) -> bool {
        !self
            .follow_up
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_empty()
    }
}

struct SharedRunDriver {
    future: Arc<AsyncMutex<Option<BoxFuture<'static, ()>>>>,
    stream_waker: AtomicWaker,
    completed: AtomicBool,
    cancel: CancelToken,
}

impl SharedRunDriver {
    fn new(cancel: CancelToken) -> Self {
        Self {
            future: Arc::new(AsyncMutex::new(None)),
            stream_waker: AtomicWaker::new(),
            completed: AtomicBool::new(false),
            cancel,
        }
    }
}

struct WakeOnDrop<'a>(&'a AtomicWaker);

impl Drop for WakeOnDrop<'_> {
    fn drop(&mut self) {
        self.0.wake();
    }
}

async fn drive_shared_driver(driver: &SharedRunDriver) {
    let _wake = WakeOnDrop(&driver.stream_waker);
    let mut guard = driver.future.lock().await;
    if let Some(fut) = guard.as_mut() {
        fut.as_mut().await;
        *guard = None;
        driver.completed.store(true, Ordering::Release);
    }
}

struct ActiveRun {
    run_id: u64,
    cancel: CancelToken,
    idle_waiters: Vec<oneshot::Sender<()>>,
    shared_driver: Arc<SharedRunDriver>,
}

struct AgentInner {
    model: Model,
    system_prompt: String,
    system_prompt_updated: bool,
    tools: Vec<Arc<dyn AgentTool>>,
    tools_updated: bool,
    thinking_level: ThinkingLevel,
    fast: bool,
    tool_execution_mode: ToolExecutionMode,
    middlewares: Vec<Arc<dyn AgentMiddleware>>,
    convert_to_llm: Option<ConvertToLlmFn>,
    api_key: Option<String>,
    get_api_key: Option<ApiKeyResolver>,
    temperature: Option<f64>,
    max_tokens: Option<u32>,
    cache_retention: CacheRetention,
    session_id: Option<String>,
    headers: Vec<(String, Option<String>)>,
    metadata: Map<String, Value>,
    sampling_params: Map<String, Value>,
    max_tool_result_bytes: Option<usize>,
    rollback_first_turn_on_failure: bool,
    pause_before_queued_input: bool,

    messages: Vec<AgentMessage>,
    streaming_message: Option<AgentMessage>,
    pending_tool_calls: Vec<String>,
    error_message: Option<String>,
    last_pause_reason: Option<PauseReason>,
    paused_explicit_continuation: bool,
    active_run: Option<ActiveRun>,
    listeners: Vec<(SubscriptionId, EventListener)>,
}

impl AgentInner {
    fn snapshot_loop_config(&self) -> AgentLoopConfig {
        AgentLoopConfig {
            model: self.model.clone(),
            system_prompt: self.system_prompt.clone(),
            tools: self.tools.clone(),
            thinking_level: self.thinking_level,
            fast: self.fast,
            tool_execution_mode: self.tool_execution_mode,
            middlewares: self.middlewares.clone(),
            convert_to_llm: self.convert_to_llm.clone(),
            api_key: self.api_key.clone(),
            get_api_key: self.get_api_key.clone(),
            temperature: self.temperature,
            max_tokens: self.max_tokens,
            cache_retention: self.cache_retention,
            session_id: self.session_id.clone(),
            headers: self.headers.clone(),
            metadata: self.metadata.clone(),
            sampling_params: self.sampling_params.clone(),
            max_tool_result_bytes: self.max_tool_result_bytes,
            rollback_first_turn_on_failure: self.rollback_first_turn_on_failure,
            pause_before_queued_input: self.pause_before_queued_input,
            system_prompt_updated: self.system_prompt_updated,
            tools_updated: self.tools_updated,
        }
    }

    fn finish_run_locked(&mut self) -> Vec<oneshot::Sender<()>> {
        self.streaming_message = None;
        self.pending_tool_calls.clear();
        self.active_run
            .take()
            .map(|r| r.idle_waiters)
            .unwrap_or_default()
    }
}

struct RunGuardState {
    active_cleared: bool,
    pending_waiters: Vec<oneshot::Sender<()>>,
}

/// Ensures `active_run` is always cleared and waiters woken even if a run future is dropped early.
struct RunGuard {
    run_id: u64,
    inner: Arc<Mutex<AgentInner>>,
    queues: Arc<SharedQueues>,
    state: Arc<Mutex<RunGuardState>>,
}

impl RunGuard {
    fn new(run_id: u64, inner: Arc<Mutex<AgentInner>>, queues: Arc<SharedQueues>) -> Self {
        Self {
            run_id,
            inner,
            queues,
            state: Arc::new(Mutex::new(RunGuardState {
                active_cleared: false,
                pending_waiters: Vec::new(),
            })),
        }
    }

    fn clear_active_for_agent_end(
        run_id: u64,
        inner_lock: &Mutex<AgentInner>,
        state_lock: &Mutex<RunGuardState>,
        final_messages: &[AgentMessage],
        rolled_back: bool,
        pause_reason: Option<PauseReason>,
        paused_explicit_continuation: bool,
    ) {
        let waiters = {
            let mut inner = inner_lock.lock().unwrap_or_else(|e| e.into_inner());
            if rolled_back {
                inner.messages = final_messages.to_vec();
            }
            inner.last_pause_reason = pause_reason;
            inner.paused_explicit_continuation = paused_explicit_continuation;
            if inner
                .active_run
                .as_ref()
                .is_some_and(|active| active.run_id == run_id)
            {
                inner.finish_run_locked()
            } else {
                Vec::new()
            }
        };
        let mut state = state_lock.lock().unwrap_or_else(|e| e.into_inner());
        state.active_cleared = true;
        state.pending_waiters.extend(waiters);
    }

    fn settle(self) {
        self.finish_and_notify(false);
    }

    fn finish_and_notify(&self, from_drop: bool) {
        let already_cleared = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let prev = state.active_cleared;
            state.active_cleared = true;
            prev
        };

        let mut waiters = Vec::new();
        if !already_cleared {
            if from_drop {
                self.queues.discard_steering();
            }
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if inner
                .active_run
                .as_ref()
                .is_some_and(|active| active.run_id == self.run_id)
            {
                if from_drop && let Some(active) = &inner.active_run {
                    active.cancel.cancel();
                }
                waiters.extend(inner.finish_run_locked());
            }
        }

        {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            waiters.append(&mut state.pending_waiters);
        }

        for tx in waiters {
            let _ = tx.send(());
        }
    }
}

impl Drop for RunGuard {
    fn drop(&mut self) {
        self.finish_and_notify(true);
    }
}

/// Runtime-agnostic stream of [`AgentEvent`]s returned by [`Agent::prompt_stream`] and
/// [`Agent::continue_stream`].
pub struct AgentEventStream<'a> {
    rx: mpsc::UnboundedReceiver<AgentEvent>,
    driver: Arc<SharedRunDriver>,
    _marker: PhantomData<&'a Agent>,
}

impl Stream for AgentEventStream<'_> {
    type Item = AgentEvent;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        if let Poll::Ready(Some(event)) = Pin::new(&mut this.rx).poll_next(cx) {
            return Poll::Ready(Some(event));
        }

        if !this.driver.completed.load(Ordering::Acquire) {
            this.driver.stream_waker.register(cx.waker());
            let poll_res = {
                if let Some(mut guard) = this.driver.future.try_lock() {
                    if let Some(fut) = guard.as_mut() {
                        match fut.as_mut().poll(cx) {
                            Poll::Ready(()) => {
                                *guard = None;
                                this.driver.completed.store(true, Ordering::Release);
                                Some(Poll::Ready(()))
                            }
                            Poll::Pending => Some(Poll::Pending),
                        }
                    } else {
                        Some(Poll::Ready(()))
                    }
                } else {
                    None
                }
            };

            match poll_res {
                Some(Poll::Ready(())) => {
                    return match Pin::new(&mut this.rx).poll_next(cx) {
                        Poll::Ready(item) => Poll::Ready(item),
                        Poll::Pending => Poll::Ready(None),
                    };
                }
                Some(Poll::Pending) => {
                    if let Poll::Ready(Some(event)) = Pin::new(&mut this.rx).poll_next(cx) {
                        return Poll::Ready(Some(event));
                    }
                    return Poll::Pending;
                }
                None => {
                    if let Poll::Ready(Some(event)) = Pin::new(&mut this.rx).poll_next(cx) {
                        return Poll::Ready(Some(event));
                    }
                    if !this.driver.completed.load(Ordering::Acquire) {
                        return Poll::Pending;
                    }
                }
            }
        }

        Pin::new(&mut this.rx).poll_next(cx)
    }
}

impl Drop for AgentEventStream<'_> {
    fn drop(&mut self) {
        if self.driver.completed.load(Ordering::Acquire) {
            return;
        }
        if let Some(mut guard) = self.driver.future.try_lock() {
            let dropped_fut = guard.take();
            self.driver.completed.store(true, Ordering::Release);
            drop(guard);
            drop(dropped_fut);
        } else {
            self.driver.cancel.cancel();
        }
    }
}

struct SharedRunFuture<T> {
    driver: Arc<SharedRunDriver>,
    result: Arc<Mutex<Option<T>>>,
}

impl<T: Default> Future for SharedRunFuture<T> {
    type Output = T;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        if !this.driver.completed.load(Ordering::Acquire) {
            this.driver.stream_waker.register(cx.waker());
            if let Some(mut guard) = this.driver.future.try_lock() {
                if let Some(fut) = guard.as_mut() {
                    match fut.as_mut().poll(cx) {
                        Poll::Ready(()) => {
                            *guard = None;
                            this.driver.completed.store(true, Ordering::Release);
                        }
                        Poll::Pending => return Poll::Pending,
                    }
                } else {
                    this.driver.completed.store(true, Ordering::Release);
                }
            } else if !this.driver.completed.load(Ordering::Acquire) {
                return Poll::Pending;
            }
        }
        let val = this
            .result
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
            .unwrap_or_default();
        Poll::Ready(val)
    }
}

impl<T> Drop for SharedRunFuture<T> {
    fn drop(&mut self) {
        if self.driver.completed.load(Ordering::Acquire) {
            return;
        }
        if let Some(mut guard) = self.driver.future.try_lock() {
            let dropped_fut = guard.take();
            self.driver.completed.store(true, Ordering::Release);
            drop(guard);
            drop(dropped_fut);
        } else {
            self.driver.cancel.cancel();
        }
    }
}

/// Stateful, thread-safe, runtime-agnostic Agent orchestrating multi-turn LLM + tool execution.
pub struct Agent {
    provider: Arc<dyn StreamProvider>,
    inner: Arc<Mutex<AgentInner>>,
    queues: Arc<SharedQueues>,
    next_sub_id: AtomicU64,
    next_run_id: AtomicU64,
}

impl Agent {
    pub fn new(provider: Arc<dyn StreamProvider>, config: AgentConfig) -> Self {
        let queues = Arc::new(SharedQueues {
            steering: Mutex::new(PendingQueue::new(config.steering_mode)),
            follow_up: Mutex::new(PendingQueue::new(config.follow_up_mode)),
        });

        let inner = Arc::new(Mutex::new(AgentInner {
            model: config.model,
            system_prompt: config.system_prompt,
            system_prompt_updated: false,
            tools: config.tools,
            tools_updated: false,
            thinking_level: config.thinking_level,
            fast: config.fast,
            tool_execution_mode: config.tool_execution_mode,
            middlewares: config.middlewares,
            convert_to_llm: config.convert_to_llm,
            api_key: config.api_key,
            get_api_key: config.get_api_key,
            temperature: config.temperature,
            max_tokens: config.max_tokens,
            cache_retention: config.cache_retention,
            session_id: config.session_id,
            headers: config.headers,
            metadata: config.metadata,
            sampling_params: config.sampling_params,
            max_tool_result_bytes: config.max_tool_result_bytes,
            rollback_first_turn_on_failure: config.rollback_first_turn_on_failure,
            pause_before_queued_input: config.pause_before_queued_input,
            messages: config.initial_messages,
            streaming_message: None,
            pending_tool_calls: Vec::new(),
            error_message: None,
            last_pause_reason: None,
            paused_explicit_continuation: false,
            active_run: None,
            listeners: Vec::new(),
        }));

        Self {
            provider,
            inner,
            queues,
            next_sub_id: AtomicU64::new(1),
            next_run_id: AtomicU64::new(1),
        }
    }

    // ---- Observable State ----

    pub fn model(&self) -> Model {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .model
            .clone()
    }

    pub fn thinking_level(&self) -> ThinkingLevel {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .thinking_level
    }

    pub fn fast(&self) -> bool {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).fast
    }

    pub fn system_prompt(&self) -> String {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .system_prompt
            .clone()
    }

    pub fn tools(&self) -> Vec<Arc<dyn AgentTool>> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .tools
            .clone()
    }

    pub fn tool_definitions(&self) -> Vec<ToolDefinition> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .tools
            .iter()
            .map(|t| t.definition())
            .collect()
    }

    pub fn messages(&self) -> Vec<AgentMessage> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .messages
            .clone()
    }

    /// Return the number of messages currently held by the agent without cloning them.
    pub fn message_count(&self) -> usize {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .messages
            .len()
    }

    /// Return the transcript for display.
    pub fn visible_messages(&self) -> Vec<AgentMessage> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .messages
            .iter()
            .filter(|message| {
                !matches!(message, AgentMessage::Llm(Message::System(_))) && !message.is_meta()
            })
            .cloned()
            .collect()
    }

    pub fn is_running(&self) -> bool {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .active_run
            .is_some()
    }

    pub fn streaming_message(&self) -> Option<AgentMessage> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .streaming_message
            .clone()
    }

    /// Clone only the last message in the active transcript without cloning the full `Vec<AgentMessage>`.
    pub fn last_message(&self) -> Option<AgentMessage> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .messages
            .last()
            .cloned()
    }

    pub fn pending_tool_calls(&self) -> Vec<String> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pending_tool_calls
            .clone()
    }

    pub fn error_message(&self) -> Option<String> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .error_message
            .clone()
    }

    pub fn steering_mode(&self) -> QueueMode {
        self.queues
            .steering
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .mode
    }

    pub fn follow_up_mode(&self) -> QueueMode {
        self.queues
            .follow_up
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .mode
    }

    pub fn has_queued_steering(&self) -> bool {
        self.queues.has_steering()
    }

    pub fn has_queued_follow_up(&self) -> bool {
        self.queues.has_follow_up()
    }

    pub fn has_queued_messages(&self) -> bool {
        self.queues.has_pending()
    }

    /// Returns `true` if the most recent completed run paused cleanly (via middleware or queued
    /// input admission).
    pub fn last_run_paused(&self) -> bool {
        self.last_pause_reason().is_some()
    }

    /// Returns the specific reason the most recent completed run paused cleanly, if any.
    pub fn last_pause_reason(&self) -> Option<PauseReason> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .last_pause_reason
    }

    // ---- State Mutations (Guarded against Busy) ----

    fn with_idle_inner<R>(&self, f: impl FnOnce(&mut AgentInner) -> R) -> Result<R, AgentError> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.active_run.is_some() {
            return Err(AgentError::Busy);
        }
        Ok(f(&mut inner))
    }

    pub fn set_model(&self, model: Model) -> Result<(), AgentError> {
        self.with_idle_inner(|inner| {
            inner.model = model;
        })
    }

    pub fn set_thinking_level(&self, level: ThinkingLevel) -> Result<(), AgentError> {
        self.with_idle_inner(|inner| {
            inner.thinking_level = level;
        })
    }

    pub fn set_fast(&self, fast: bool) -> Result<(), AgentError> {
        self.with_idle_inner(|inner| {
            inner.fast = fast;
        })
    }

    pub fn set_api_key(&self, api_key: Option<String>) -> Result<(), AgentError> {
        self.with_idle_inner(|inner| {
            inner.api_key = api_key;
        })
    }

    pub fn set_system_prompt(&self, prompt: impl Into<String>) -> Result<(), AgentError> {
        let prompt = prompt.into();
        self.with_idle_inner(|inner| {
            inner.system_prompt = prompt;
            inner.system_prompt_updated = true;
        })
    }

    pub fn set_tools(&self, tools: Vec<Arc<dyn AgentTool>>) -> Result<(), AgentError> {
        self.with_idle_inner(|inner| {
            inner.tools = tools;
            inner.tools_updated = true;
        })
    }

    pub fn replace_messages(&self, messages: Vec<AgentMessage>) -> Result<(), AgentError> {
        self.with_idle_inner(|inner| {
            inner.messages = messages;
        })
    }

    pub fn reset(&self) -> Result<(), AgentError> {
        self.with_idle_inner(|inner| {
            inner.messages.clear();
            inner.streaming_message = None;
            inner.pending_tool_calls.clear();
            inner.error_message = None;
            inner.last_pause_reason = None;
            inner.paused_explicit_continuation = false;
        })?;
        self.clear_all_queues();
        Ok(())
    }

    pub fn add_middleware(&self, middleware: Arc<dyn AgentMiddleware>) -> Result<(), AgentError> {
        self.with_idle_inner(|inner| {
            inner.middlewares.push(middleware);
        })
    }

    pub fn set_tool_execution_mode(&self, mode: ToolExecutionMode) -> Result<(), AgentError> {
        self.with_idle_inner(|inner| {
            inner.tool_execution_mode = mode;
        })
    }

    pub fn set_pause_before_queued_input(&self, pause: bool) -> Result<(), AgentError> {
        self.with_idle_inner(|inner| {
            inner.pause_before_queued_input = pause;
        })
    }

    // ---- Steering & Follow-Up Queues (Always Thread-Safe) ----

    pub fn steer(&self, id: impl Into<String>, text: impl Into<String>) {
        self.enqueue_steer(QueuedInput::new(id, text));
    }

    pub fn steer_with_parts(&self, id: impl Into<String>, content: Vec<ContentPart>) {
        self.enqueue_steer(QueuedInput::from_parts(id, content));
    }

    pub fn steer_meta(&self, id: impl Into<String>, text: impl Into<String>) {
        self.enqueue_steer(QueuedInput::meta(id, text));
    }

    pub fn steer_meta_parts(&self, id: impl Into<String>, content: Vec<ContentPart>) {
        self.enqueue_steer(QueuedInput::meta_parts(id, content));
    }

    fn enqueue_steer(&self, input: QueuedInput) {
        self.queues
            .steering
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .enqueue(input);
    }

    pub fn follow_up(&self, id: impl Into<String>, text: impl Into<String>) {
        self.enqueue_follow_up(QueuedInput::new(id, text));
    }

    pub fn follow_up_with_parts(&self, id: impl Into<String>, content: Vec<ContentPart>) {
        self.enqueue_follow_up(QueuedInput::from_parts(id, content));
    }

    pub fn follow_up_meta(&self, id: impl Into<String>, text: impl Into<String>) {
        self.enqueue_follow_up(QueuedInput::meta(id, text));
    }

    pub fn follow_up_meta_parts(&self, id: impl Into<String>, content: Vec<ContentPart>) {
        self.enqueue_follow_up(QueuedInput::meta_parts(id, content));
    }

    fn enqueue_follow_up(&self, input: QueuedInput) {
        self.queues
            .follow_up
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .enqueue(input);
    }

    pub fn set_steering_mode(&self, mode: QueueMode) {
        self.queues
            .steering
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .mode = mode;
    }

    pub fn set_follow_up_mode(&self, mode: QueueMode) {
        self.queues
            .follow_up
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .mode = mode;
    }

    /// Clear all pending steering items and return their summaries in FIFO order.
    pub fn clear_steering_queue(&self) -> Vec<QueuedInputSummary> {
        self.queues
            .steering
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear_summaries(QueuedInputKind::Steering)
    }

    /// Drain all remaining unconsumed steering items in FIFO order as `(id, content)`.
    pub fn drain_steering(&self) -> Vec<(String, Vec<ContentPart>)> {
        self.queues
            .steering
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .items
            .drain(..)
            .map(|item| (item.id, item.content))
            .collect()
    }

    /// Drain the next batch of steering items according to the configured `steering_mode`
    /// (`QueueMode::OneAtATime` pops one; `QueueMode::All` drains all).
    pub fn drain_next_steering(&self) -> Vec<QueuedInput> {
        self.queues.drain_steering()
    }

    /// Drain the next batch of follow-up items according to the configured `follow_up_mode`
    /// (`QueueMode::OneAtATime` pops one; `QueueMode::All` drains all).
    pub fn drain_next_follow_up(&self) -> Vec<QueuedInput> {
        self.queues.drain_follow_up()
    }

    /// Clear all pending follow-up items and return their summaries in FIFO order.
    pub fn clear_follow_up_queue(&self) -> Vec<QueuedInputSummary> {
        self.queues
            .follow_up
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear_summaries(QueuedInputKind::FollowUp)
    }

    /// Clear both steering and follow-up queues and return all cleared summaries in FIFO order
    /// (steering items first, then follow-up items).
    pub fn clear_all_queues(&self) -> Vec<QueuedInputSummary> {
        let mut cleared = self.clear_steering_queue();
        cleared.extend(self.clear_follow_up_queue());
        cleared
    }

    /// Snapshot pending steering and follow-up inputs in FIFO order (steering first).
    pub fn pending_inputs(&self) -> Vec<QueuedInputSummary> {
        let mut out = Vec::new();
        {
            let steering = self
                .queues
                .steering
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            for item in &steering.items {
                out.push(QueuedInputSummary {
                    id: item.id.clone(),
                    kind: QueuedInputKind::Steering,
                    text: item.text.clone(),
                    is_meta: item.is_meta,
                });
            }
        }
        {
            let follow_up = self
                .queues
                .follow_up
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            for item in &follow_up.items {
                out.push(QueuedInputSummary {
                    id: item.id.clone(),
                    kind: QueuedInputKind::FollowUp,
                    text: item.text.clone(),
                    is_meta: item.is_meta,
                });
            }
        }
        out
    }

    /// Remove and return a pending steering or follow-up item by id.
    pub fn take_queued_input(&self, id: &str) -> Option<QueuedInput> {
        {
            let mut steering = self
                .queues
                .steering
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(pos) = steering.items.iter().position(|item| item.id == id) {
                return steering.items.remove(pos);
            }
        }
        {
            let mut follow_up = self
                .queues
                .follow_up
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(pos) = follow_up.items.iter().position(|item| item.id == id) {
                return follow_up.items.remove(pos);
            }
        }
        None
    }

    /// Remove a pending steering or follow-up item by id. Returns `true` if found and removed.
    pub fn remove_queued_input(&self, id: &str) -> bool {
        self.take_queued_input(id).is_some()
    }

    // ---- Event Subscription ----

    pub fn subscribe(
        &self,
        listener: impl Fn(&AgentEvent) + Send + Sync + 'static,
    ) -> SubscriptionId {
        let id = SubscriptionId(self.next_sub_id.fetch_add(1, Ordering::Relaxed));
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .listeners
            .push((id, Arc::new(listener)));
        id
    }

    pub fn subscribe_channel(&self) -> (SubscriptionId, mpsc::UnboundedReceiver<AgentEvent>) {
        let (tx, rx) = mpsc::unbounded();
        let id = self.subscribe(move |ev| {
            let _ = tx.unbounded_send(ev.clone());
        });
        (id, rx)
    }

    pub fn unsubscribe(&self, id: SubscriptionId) -> bool {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let before = inner.listeners.len();
        inner.listeners.retain(|(sub_id, _)| *sub_id != id);
        inner.listeners.len() != before
    }

    // ---- Run Control ----

    /// Cancel the active run immediately without awaiting teardown.
    pub fn abort_now(&self) {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(active) = &inner.active_run {
            active.cancel.cancel();
        }
    }

    /// Cancel the active run and wait until all in-flight tools finish, unread steering items are
    /// discarded, `AgentEnd` is emitted, and the active-run lock is released.
    pub async fn abort(&self) {
        let (rx, shared_driver) = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(active) = inner.active_run.as_mut() {
                active.cancel.cancel();
                let (tx, rx) = oneshot::channel();
                active.idle_waiters.push(tx);
                (Some(rx), Some(Arc::clone(&active.shared_driver)))
            } else {
                (None, None)
            }
        };
        if let Some(driver) = shared_driver {
            drive_shared_driver(&driver).await;
        }
        if let Some(rx) = rx {
            let _ = rx.await;
        }
    }

    /// Resolve once any active run has fully settled and released its lock.
    pub async fn wait_for_idle(&self) {
        let (rx, shared_driver) = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(active) = inner.active_run.as_mut() {
                let (tx, rx) = oneshot::channel();
                active.idle_waiters.push(tx);
                (Some(rx), Some(Arc::clone(&active.shared_driver)))
            } else {
                (None, None)
            }
        };
        if let Some(driver) = shared_driver {
            drive_shared_driver(&driver).await;
        }
        if let Some(rx) = rx {
            let _ = rx.await;
        }
    }

    /// Run a text prompt to completion, returning the messages generated during this run.
    pub async fn prompt(&self, text: impl Into<String>) -> Result<Vec<AgentMessage>, AgentError> {
        let msg = AgentMessage::Llm(Message::User(UserMessage::text(text, now_ms())));
        self.prompt_messages(vec![msg]).await
    }

    /// Run a multimodal user prompt to completion.
    pub async fn prompt_parts(
        &self,
        content: Vec<ContentPart>,
    ) -> Result<Vec<AgentMessage>, AgentError> {
        let msg = Message::User(UserMessage::parts(content, now_ms()));
        self.prompt_messages(vec![msg.into()]).await
    }

    pub async fn prompt_meta(
        &self,
        text: impl Into<String>,
    ) -> Result<Vec<AgentMessage>, AgentError> {
        let msg = Message::User(UserMessage::meta_text(text, now_ms()));
        self.prompt_messages(vec![msg.into()]).await
    }

    pub async fn prompt_meta_parts(
        &self,
        content: Vec<ContentPart>,
    ) -> Result<Vec<AgentMessage>, AgentError> {
        let msg = Message::User(UserMessage::meta_parts(content, now_ms()));
        self.prompt_messages(vec![msg.into()]).await
    }

    /// Run one or more custom/LLM messages as a prompt to completion.
    pub async fn prompt_messages(
        &self,
        messages: Vec<AgentMessage>,
    ) -> Result<Vec<AgentMessage>, AgentError> {
        if messages.is_empty() {
            return Err(AgentError::EmptyPrompt);
        }
        let (prepared, (driver, init_guard)) = self.begin_run(messages, false)?;
        Ok(self
            .spawn_non_streaming_driver(prepared, driver, init_guard)
            .await)
    }

    /// Run a text prompt as a [`Stream`] of [`AgentEvent`]s.
    pub fn prompt_stream(
        &self,
        text: impl Into<String>,
    ) -> Result<AgentEventStream<'_>, AgentError> {
        let msg = AgentMessage::Llm(Message::User(UserMessage::text(text, now_ms())));
        self.prompt_messages_stream(vec![msg])
    }

    pub fn prompt_meta_stream(
        &self,
        text: impl Into<String>,
    ) -> Result<AgentEventStream<'_>, AgentError> {
        let msg = Message::User(UserMessage::meta_text(text, now_ms()));
        self.prompt_messages_stream(vec![msg.into()])
    }

    /// Run one or more messages as a [`Stream`] of [`AgentEvent`]s.
    pub fn prompt_messages_stream(
        &self,
        messages: Vec<AgentMessage>,
    ) -> Result<AgentEventStream<'_>, AgentError> {
        if messages.is_empty() {
            return Err(AgentError::EmptyPrompt);
        }
        let (prepared, (driver, init_guard)) = self.begin_run(messages, false)?;
        Ok(self.spawn_stream_driver(prepared, driver, init_guard))
    }

    /// Continue from the current transcript without adding a new prompt.
    pub async fn continue_run(&self) -> Result<Vec<AgentMessage>, AgentError> {
        let (prepared, (driver, init_guard)) = self.begin_continue_run()?;
        Ok(self
            .spawn_non_streaming_driver(prepared, driver, init_guard)
            .await)
    }

    /// Continue from the current transcript as a [`Stream`] of [`AgentEvent`]s.
    pub fn continue_stream(&self) -> Result<AgentEventStream<'_>, AgentError> {
        let (prepared, (driver, init_guard)) = self.begin_continue_run()?;
        Ok(self.spawn_stream_driver(prepared, driver, init_guard))
    }

    fn begin_run(
        &self,
        prompts: Vec<AgentMessage>,
        skip_initial_steering: bool,
    ) -> Result<(PreparedRun, SharedDriverInit), AgentError> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.active_run.is_some() {
            return Err(AgentError::Busy);
        }

        let run_id = self.next_run_id.fetch_add(1, Ordering::Relaxed);
        let cancel = CancelToken::new();
        let driver = Arc::new(SharedRunDriver::new(cancel.clone()));
        let init_guard = Arc::clone(&driver.future)
            .try_lock_owned()
            .expect("fresh shared driver mutex");

        inner.active_run = Some(ActiveRun {
            run_id,
            cancel: cancel.clone(),
            idle_waiters: Vec::new(),
            shared_driver: Arc::clone(&driver),
        });
        inner.streaming_message = None;
        inner.pending_tool_calls.clear();
        inner.error_message = None;
        inner.last_pause_reason = None;
        inner.paused_explicit_continuation = false;

        let config = inner.snapshot_loop_config();
        let existing_messages = inner.messages.clone();
        drop(inner);

        Ok((
            PreparedRun {
                prompts,
                initial_steers: Vec::new(),
                existing_messages,
                config,
                cancel,
                skip_initial_steering,
                guard: RunGuard::new(run_id, Arc::clone(&self.inner), Arc::clone(&self.queues)),
            },
            (driver, init_guard),
        ))
    }

    fn begin_continue_run(&self) -> Result<(PreparedRun, SharedDriverInit), AgentError> {
        // Acquire active_run atomically under `inner` lock before touching queues.
        let (
            run_id,
            last_is_assistant,
            allow_explicit_continuation,
            config,
            existing_messages,
            cancel,
            driver,
            init_guard,
        ) = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if inner.active_run.is_some() {
                return Err(AgentError::Busy);
            }
            if inner.messages.is_empty()
                || inner
                    .messages
                    .iter()
                    .all(|m| matches!(m, AgentMessage::Llm(Message::System(_))))
            {
                return Err(AgentError::CannotContinue(
                    "no non-system messages in transcript".into(),
                ));
            }
            let last_is_assistant = matches!(
                inner.messages.last(),
                Some(AgentMessage::Llm(Message::Assistant(_)))
            );
            if !last_is_assistant {
                validate_continuable(&inner.messages)?;
            }

            let run_id = self.next_run_id.fetch_add(1, Ordering::Relaxed);
            let cancel = CancelToken::new();
            let driver = Arc::new(SharedRunDriver::new(cancel.clone()));
            let init_guard = Arc::clone(&driver.future)
                .try_lock_owned()
                .expect("fresh shared driver mutex");

            let allow_explicit_continuation = inner.paused_explicit_continuation;
            inner.active_run = Some(ActiveRun {
                run_id,
                cancel: cancel.clone(),
                idle_waiters: Vec::new(),
                shared_driver: Arc::clone(&driver),
            });
            inner.streaming_message = None;
            inner.pending_tool_calls.clear();
            inner.error_message = None;
            inner.last_pause_reason = None;
            inner.paused_explicit_continuation = false;

            (
                run_id,
                last_is_assistant,
                allow_explicit_continuation,
                inner.snapshot_loop_config(),
                inner.messages.clone(),
                cancel,
                driver,
                init_guard,
            )
        };

        let guard = RunGuard::new(run_id, Arc::clone(&self.inner), Arc::clone(&self.queues));

        if last_is_assistant {
            if !config.pause_before_queued_input {
                let queued_steers = self.queues.drain_steering();
                if !queued_steers.is_empty() {
                    return Ok((
                        PreparedRun {
                            prompts: Vec::new(),
                            initial_steers: queued_steers,
                            existing_messages,
                            config,
                            cancel,
                            skip_initial_steering: true,
                            guard,
                        },
                        (driver, init_guard),
                    ));
                }
                let queued_follow_ups = self.queues.drain_follow_up();
                if !queued_follow_ups.is_empty() {
                    let msgs = queued_follow_ups
                        .into_iter()
                        .map(QueuedInput::into_agent_message)
                        .collect();
                    return Ok((
                        PreparedRun {
                            prompts: msgs,
                            initial_steers: Vec::new(),
                            existing_messages,
                            config,
                            cancel,
                            skip_initial_steering: false,
                            guard,
                        },
                        (driver, init_guard),
                    ));
                }
            }
            if allow_explicit_continuation {
                return Ok((
                    PreparedRun {
                        prompts: Vec::new(),
                        initial_steers: Vec::new(),
                        existing_messages,
                        config,
                        cancel,
                        skip_initial_steering: false,
                        guard,
                    },
                    (driver, init_guard),
                ));
            }
            driver.completed.store(true, Ordering::Release);
            drop(init_guard);
            driver.stream_waker.wake();
            guard.settle();
            return Err(AgentError::CannotContinue(
                "cannot continue from message role: assistant".into(),
            ));
        }

        Ok((
            PreparedRun {
                prompts: Vec::new(),
                initial_steers: Vec::new(),
                existing_messages,
                config,
                cancel,
                skip_initial_steering: false,
                guard,
            },
            (driver, init_guard),
        ))
    }

    fn spawn_non_streaming_driver(
        &self,
        prepared: PreparedRun,
        driver: Arc<SharedRunDriver>,
        mut init_guard: OwnedMutexGuard<Option<BoxFuture<'static, ()>>>,
    ) -> SharedRunFuture<Vec<AgentMessage>> {
        let provider = Arc::clone(&self.provider);
        let inner = Arc::clone(&self.inner);
        let queues = Arc::clone(&self.queues);
        let result = Arc::new(Mutex::new(None));
        let result_slot = Arc::clone(&result);
        let fut: BoxFuture<'static, ()> = Box::pin(async move {
            let messages = drive_prepared_run(provider, inner, queues, prepared, None).await;
            *result_slot.lock().unwrap_or_else(|e| e.into_inner()) = Some(messages);
        });
        *init_guard = Some(fut);
        drop(init_guard);
        SharedRunFuture { driver, result }
    }

    fn spawn_stream_driver(
        &self,
        prepared: PreparedRun,
        driver: Arc<SharedRunDriver>,
        mut init_guard: OwnedMutexGuard<Option<BoxFuture<'static, ()>>>,
    ) -> AgentEventStream<'_> {
        let (tx, rx) = mpsc::unbounded();
        let provider = Arc::clone(&self.provider);
        let inner = Arc::clone(&self.inner);
        let queues = Arc::clone(&self.queues);
        let fut: BoxFuture<'static, ()> = Box::pin(async move {
            let _ = drive_prepared_run(provider, inner, queues, prepared, Some(tx)).await;
        });
        *init_guard = Some(fut);
        drop(init_guard);
        AgentEventStream {
            rx,
            driver,
            _marker: PhantomData,
        }
    }
}

type SharedDriverInit = (
    Arc<SharedRunDriver>,
    OwnedMutexGuard<Option<BoxFuture<'static, ()>>>,
);

async fn drive_prepared_run(
    provider: Arc<dyn StreamProvider>,
    inner: Arc<Mutex<AgentInner>>,
    queues: Arc<SharedQueues>,
    prepared: PreparedRun,
    stream_tx: Option<mpsc::UnboundedSender<AgentEvent>>,
) -> Vec<AgentMessage> {
    let inner_for_emit = Arc::clone(&inner);
    let emit: Arc<dyn Fn(AgentEvent) + Send + Sync> = Arc::new(move |event| {
        let listeners = {
            let mut inner = inner_for_emit.lock().unwrap_or_else(|e| e.into_inner());
            match &event {
                AgentEvent::MessageStart { message } => {
                    inner.streaming_message = Some(message.clone());
                }
                AgentEvent::MessageUpdate {
                    assistant_message_event,
                } => match assistant_message_event {
                    jimu_ai::AssistantMessageEvent::Start { partial } => {
                        inner.streaming_message =
                            Some(AgentMessage::Llm(Message::Assistant(partial.clone())));
                    }
                    jimu_ai::AssistantMessageEvent::Done { message, .. } => {
                        inner.streaming_message =
                            Some(AgentMessage::Llm(Message::Assistant(message.clone())));
                    }
                    jimu_ai::AssistantMessageEvent::Error { error, .. } => {
                        inner.streaming_message =
                            Some(AgentMessage::Llm(Message::Assistant(error.clone())));
                    }
                    other => {
                        if let Some(AgentMessage::Llm(Message::Assistant(partial))) =
                            inner.streaming_message.as_mut()
                        {
                            crate::loop_runner::apply_stream_event(partial, other);
                        }
                    }
                },
                AgentEvent::MessageEnd { message } => {
                    inner.streaming_message = None;
                    inner.messages.push(message.clone());
                }
                AgentEvent::ToolExecutionStart { tool_call_id, .. } => {
                    if !inner.pending_tool_calls.contains(tool_call_id) {
                        inner.pending_tool_calls.push(tool_call_id.clone());
                    }
                }
                AgentEvent::ToolExecutionEnd { tool_call_id, .. } => {
                    inner.pending_tool_calls.retain(|id| id != tool_call_id);
                }
                AgentEvent::TurnEnd { message, .. } => {
                    if let Some(err) = &message.error_message {
                        inner.error_message = Some(err.clone());
                    }
                }
                AgentEvent::AgentEnd { .. } => {
                    inner.streaming_message = None;
                    inner.pending_tool_calls.clear();
                }
                AgentEvent::AgentStart
                | AgentEvent::TurnStart
                | AgentEvent::RequestUsage { .. }
                | AgentEvent::ToolExecutionUpdate { .. }
                | AgentEvent::Steered { .. } => {}
            }
            inner
                .listeners
                .iter()
                .map(|(_, l)| Arc::clone(l))
                .collect::<Vec<_>>()
        };

        for listener in listeners {
            listener(&event);
        }
        if let Some(tx) = &stream_tx {
            let _ = tx.unbounded_send(event);
        }
    });

    let run_id = prepared.guard.run_id;
    let inner_for_sync = Arc::clone(&inner);
    let guard_state_for_sync = Arc::clone(&prepared.guard.state);
    let before_agent_end: crate::loop_runner::BeforeAgentEndHook = Box::new(
        move |final_messages, rolled_back, pause_reason, paused_explicit_continuation| {
            RunGuard::clear_active_for_agent_end(
                run_id,
                &inner_for_sync,
                &guard_state_for_sync,
                final_messages,
                rolled_back,
                pause_reason,
                paused_explicit_continuation,
            );
        },
    );

    let queues_dyn: Arc<dyn QueueSource> = queues as Arc<dyn QueueSource>;
    let outcome = agent_loop_with_queues(
        prepared.prompts,
        prepared.initial_steers,
        prepared.existing_messages,
        prepared.config,
        provider,
        queues_dyn,
        prepared.cancel,
        emit,
        prepared.skip_initial_steering,
        Some(before_agent_end),
    )
    .await;

    // Notify idle waiters right after `AgentEnd` listeners finish (active_run was already cleared
    // in `before_agent_end` so listeners never see `Busy`).
    prepared.guard.settle();
    outcome.new_messages
}

struct PreparedRun {
    prompts: Vec<AgentMessage>,
    initial_steers: Vec<QueuedInput>,
    existing_messages: Vec<AgentMessage>,
    config: AgentLoopConfig,
    cancel: CancelToken,
    skip_initial_steering: bool,
    guard: RunGuard,
}
