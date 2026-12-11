//! Lossless translation between native Jimu types (`KitEvent`, `AgentMessage`,
//! `ContextUsage`, `QueuedInputSummary`) and harness-agnostic `crate::harness` types.

use crate::harness::{
    ContextMeterSnapshot, HistoryMessage, NoticeLevel, QueuedItem, ToolOutput, TuiEvent,
    UsageStats, UserInput,
};
use jimu_agent::{AgentEvent, AgentMessage, AgentToolResult, QueuedInputKind, QueuedInputSummary};
use jimu_ai::{
    AssistantBlock, AssistantMessageEvent, ContentPart, ImageContent, Message, TextContent,
};
use jimu_kit::KitEvent;
use jimu_session::{ContextUsage, SessionEvent, SessionUsageSummary};
use serde_json::Value;
use std::collections::HashMap;

pub(crate) fn user_input_to_parts(input: UserInput) -> Vec<ContentPart> {
    let mut parts = Vec::new();
    if !input.text.is_empty() {
        parts.push(ContentPart::Text(TextContent::plain(input.text)));
    }
    for img in input.images {
        parts.push(ContentPart::Image(ImageContent {
            data: encode_base64(&img.data),
            mime_type: img.mime_type,
        }));
    }
    if parts.is_empty() {
        parts.push(ContentPart::Text(TextContent::plain("")));
    }
    parts
}

pub(crate) fn parts_to_user_input(parts: &[ContentPart]) -> UserInput {
    let mut text = String::new();
    let mut images = Vec::new();
    for part in parts {
        match part {
            ContentPart::Text(t) => {
                if !text.is_empty() && !t.text.is_empty() {
                    text.push('\n');
                }
                text.push_str(&t.text);
            }
            ContentPart::Image(img) => {
                if let Some(data) = decode_base64(&img.data) {
                    images.push(crate::harness::InputImage {
                        mime_type: img.mime_type.clone(),
                        data,
                        label: None,
                    });
                }
            }
        }
    }
    UserInput { text, images }
}

fn decode_base64(input: &str) -> Option<Vec<u8>> {
    fn val(b: u8) -> Option<u8> {
        match b {
            b'A'..=b'Z' => Some(b - b'A'),
            b'a'..=b'z' => Some(b - b'a' + 26),
            b'0'..=b'9' => Some(b - b'0' + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    }
    let bytes: Vec<u8> = input.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    if bytes.is_empty() {
        return Some(Vec::new());
    }
    if !bytes.len().is_multiple_of(4) {
        return None;
    }
    let mut out = Vec::with_capacity(bytes.len() / 4 * 3);
    let (chunks, _) = bytes.as_chunks::<4>();
    for chunk in chunks {
        let a = val(chunk[0])?;
        let b = val(chunk[1])?;
        out.push((a << 2) | (b >> 4));
        if chunk[2] != b'=' {
            let c = val(chunk[2])?;
            out.push((b << 4) | (c >> 2));
            if chunk[3] != b'=' {
                let d = val(chunk[3])?;
                out.push((c << 6) | d);
            }
        }
    }
    Some(out)
}

pub(crate) fn parts_to_text(parts: &[ContentPart]) -> String {
    parts
        .iter()
        .map(|part| match part {
            ContentPart::Text(t) => t.text.as_str(),
            ContentPart::Image(_) => "[image]",
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Format user message content parts for transcript display, preserving numbered `[Image #N]` chips.
pub(crate) fn user_parts_to_display(parts: &[ContentPart]) -> String {
    let mut image_count = 0usize;
    let mut texts = Vec::new();
    for part in parts {
        match part {
            ContentPart::Text(t) if !t.text.is_empty() => texts.push(t.text.as_str()),
            ContentPart::Text(_) => {}
            ContentPart::Image(_) => image_count += 1,
        }
    }
    crate::app::image_paste::format_user_display(&texts.join("\n"), image_count)
}

pub(crate) fn tool_result_to_output(result: AgentToolResult, is_error: bool) -> ToolOutput {
    ToolOutput {
        text: parts_to_text(&result.content),
        images: Vec::new(),
        structured: result.structured_content,
        details: result.details,
        is_error: result.is_error || is_error,
    }
}

pub(crate) fn delegated_tool_name(
    name: &str,
    args: Option<&Value>,
    details: Option<&Value>,
) -> Option<String> {
    if let Some(d) = details
        && let Some(inner) = d.get("delegated_tool").and_then(|v| v.get("name"))
        && let Some(s) = inner.as_str()
    {
        return Some(s.to_owned());
    }
    if name == "call_tool"
        && let Some(a) = args
        && let Some(s) = a.get("name").and_then(|v| v.as_str())
    {
        return Some(s.to_owned());
    }
    None
}

pub(crate) fn usage_summary_to_stats(summary: &SessionUsageSummary) -> UsageStats {
    let total_tokens = summary
        .total_input_tokens
        .saturating_add(summary.total_output_tokens)
        .saturating_add(summary.total_cache_read_input_tokens)
        .saturating_add(summary.total_cache_creation_input_tokens);
    UsageStats {
        input_tokens: summary.total_input_tokens,
        output_tokens: summary.total_output_tokens,
        cache_read_tokens: summary.total_cache_read_input_tokens,
        cache_write_tokens: summary.total_cache_creation_input_tokens,
        reasoning_tokens: None,
        total_tokens,
        cost_usd: summary.total_cost_usd,
    }
}

pub(crate) fn context_usage_to_snapshot(u: ContextUsage) -> ContextMeterSnapshot {
    ContextMeterSnapshot {
        tokens: u.tokens,
        estimated_tokens: u.estimated_tokens,
        context_window: u.context_window,
        percent: u.percent,
        compaction_threshold: u.compaction_threshold,
    }
}

pub(crate) fn queued_summary_to_item(q: QueuedInputSummary) -> QueuedItem {
    QueuedItem {
        id: q.id,
        is_steering: q.kind == QueuedInputKind::Steering,
        text: q.text,
    }
}

struct CompactToolResult {
    tool_call_id: String,
    tool_name: String,
    text: String,
    is_error: bool,
}

/// Streaming transcript restorer that strips heavyweight media payloads (e.g. multi-MB base64
/// images inside `ToolResult`) immediately as each message arrives so resuming huge sessions
/// never holds all raw messages in RAM at once.
#[derive(Default)]
pub(crate) struct HistoryRestorer {
    out: Vec<HistoryMessage>,
    /// Index into `out` for emitted `HistoryMessage::Tool` entries still awaiting their result.
    pending_calls: HashMap<String, usize>,
    /// Results that arrived before any matching tool call (orphan or out-of-order).
    early_results: HashMap<String, CompactToolResult>,
    early_order: Vec<String>,
}

impl HistoryRestorer {
    pub(crate) fn push(&mut self, msg: AgentMessage) {
        if msg.is_meta() {
            return;
        }
        match msg {
            AgentMessage::Llm(Message::User(u)) => {
                self.out.push(HistoryMessage::User {
                    text: user_parts_to_display(&u.content),
                    steered: u.steered,
                });
            }
            AgentMessage::Llm(Message::Assistant(a)) => {
                for block in a.content {
                    match block {
                        AssistantBlock::Thinking(t)
                            if !t.redacted && !t.thinking.trim().is_empty() =>
                        {
                            self.out.push(HistoryMessage::Assistant {
                                thinking: Some(t.thinking),
                                text: String::new(),
                                error: None,
                            });
                        }
                        AssistantBlock::Text(t) if !t.text.trim().is_empty() => {
                            self.out.push(HistoryMessage::Assistant {
                                thinking: None,
                                text: t.text,
                                error: None,
                            });
                        }
                        AssistantBlock::ToolCall(tc) => {
                            let args = Value::Object(tc.arguments);
                            if let Some(r) = self.early_results.remove(&tc.id) {
                                let effective_name =
                                    delegated_tool_name(&r.tool_name, Some(&args), None);
                                self.out.push(HistoryMessage::Tool {
                                    call_id: r.tool_call_id,
                                    name: r.tool_name,
                                    effective_name,
                                    args,
                                    output: ToolOutput {
                                        text: r.text,
                                        is_error: r.is_error,
                                        ..ToolOutput::default()
                                    },
                                });
                            } else {
                                let effective_name =
                                    delegated_tool_name(&tc.name, Some(&args), None);
                                let idx = self.out.len();
                                self.pending_calls.insert(tc.id.clone(), idx);
                                self.out.push(HistoryMessage::Tool {
                                    call_id: tc.id,
                                    name: tc.name,
                                    effective_name,
                                    args,
                                    output: ToolOutput::default(),
                                });
                            }
                        }
                        _ => {}
                    }
                }
                if let Some(err) = a.error_message {
                    self.out.push(HistoryMessage::Notice {
                        level: NoticeLevel::Error,
                        message: err,
                    });
                }
            }
            AgentMessage::Llm(Message::ToolResult(r)) => {
                // Immediately project to text/placeholders so raw base64 images drop on this line.
                let text = parts_to_text(&r.content);
                if let Some(idx) = self.pending_calls.remove(&r.tool_call_id)
                    && let Some(HistoryMessage::Tool {
                        name,
                        effective_name,
                        args,
                        output,
                        ..
                    }) = self.out.get_mut(idx)
                {
                    *effective_name = delegated_tool_name(&r.tool_name, Some(args), None);
                    *name = r.tool_name;
                    *output = ToolOutput {
                        text,
                        is_error: r.is_error,
                        ..ToolOutput::default()
                    };
                } else {
                    let id = r.tool_call_id.clone();
                    self.early_order.push(id.clone());
                    self.early_results.insert(
                        id,
                        CompactToolResult {
                            tool_call_id: r.tool_call_id,
                            tool_name: r.tool_name,
                            text,
                            is_error: r.is_error,
                        },
                    );
                }
            }
            AgentMessage::Custom { content, .. } => {
                self.out.push(HistoryMessage::Notice {
                    level: NoticeLevel::Info,
                    message: parts_to_text(&content),
                });
            }
            AgentMessage::Llm(Message::System(_)) => {}
        }
    }

    pub(crate) fn push_compaction(&mut self) {
        self.out.push(HistoryMessage::Notice {
            level: NoticeLevel::Success,
            message: "Conversation summarized".into(),
        });
    }

    pub(crate) fn finish(mut self) -> Vec<HistoryMessage> {
        for call_id in self.early_order {
            if let Some(r) = self.early_results.remove(&call_id) {
                let effective_name = delegated_tool_name(&r.tool_name, None, None);
                self.out.push(HistoryMessage::Tool {
                    call_id: r.tool_call_id,
                    name: r.tool_name,
                    effective_name,
                    args: Value::Null,
                    output: ToolOutput {
                        text: r.text,
                        is_error: r.is_error,
                        ..ToolOutput::default()
                    },
                });
            }
        }
        self.out
    }
}

use std::time::Instant;

/// Stateful per-stream translator that tracks steered IDs, assistant streaming deltas, and
/// per-request latency metrics (TTFT / API duration / generation duration).
#[derive(Default)]
pub(crate) struct KitEventTranslator {
    steered_id: Option<String>,
    seen_delta: bool,
    request_started_at: Option<Instant>,
    first_token_at: Option<Instant>,
}

impl KitEventTranslator {
    fn mark_first_token(&mut self, out: &mut Vec<TuiEvent>) {
        if self.first_token_at.is_some() {
            return;
        }
        let now = Instant::now();
        self.first_token_at = Some(now);
        if let Some(started) = self.request_started_at {
            let ttft_ms = now.duration_since(started).as_millis() as u64;
            out.push(TuiEvent::RequestFirstToken { ttft_ms });
        }
    }

    pub(crate) fn translate(&mut self, event: KitEvent, out: &mut Vec<TuiEvent>) {
        match event {
            KitEvent::Agent(AgentEvent::AgentStart) => {
                self.seen_delta = false;
                self.request_started_at = None;
                self.first_token_at = None;
                out.push(TuiEvent::TurnStarted);
            }
            KitEvent::Agent(AgentEvent::TurnStart) => {
                self.request_started_at = Some(Instant::now());
                self.first_token_at = None;
            }
            KitEvent::Agent(AgentEvent::AgentEnd { .. }) => {
                self.seen_delta = false;
                self.request_started_at = None;
                self.first_token_at = None;
                out.push(TuiEvent::TurnEnded);
            }
            KitEvent::Agent(AgentEvent::Steered { id, .. }) => {
                self.steered_id = Some(id);
            }
            KitEvent::Agent(AgentEvent::MessageStart { message }) => {
                if !message.is_meta()
                    && let AgentMessage::Llm(Message::Assistant(_)) = message
                {
                    self.seen_delta = false;
                    if self.request_started_at.is_none() {
                        self.request_started_at = Some(Instant::now());
                        self.first_token_at = None;
                    }
                }
            }
            KitEvent::Agent(AgentEvent::MessageUpdate {
                assistant_message_event,
                ..
            }) => match assistant_message_event {
                AssistantMessageEvent::TextDelta {
                    content_index,
                    delta,
                } => {
                    if !delta.is_empty() {
                        self.mark_first_token(out);
                    }
                    self.seen_delta = true;
                    out.push(TuiEvent::TextDelta {
                        block_index: content_index,
                        delta,
                    });
                }
                AssistantMessageEvent::ThinkingDelta {
                    content_index,
                    delta,
                } => {
                    if !delta.is_empty() {
                        self.mark_first_token(out);
                    }
                    self.seen_delta = true;
                    out.push(TuiEvent::ThinkingDelta {
                        block_index: content_index,
                        delta,
                    });
                }
                AssistantMessageEvent::ToolCallStart { .. }
                | AssistantMessageEvent::ToolCallDelta { .. } => {
                    self.mark_first_token(out);
                }
                _ => {}
            },
            KitEvent::Agent(AgentEvent::MessageEnd { message }) => {
                if message.is_meta() {
                    return;
                }
                match message {
                    AgentMessage::Llm(Message::User(u)) => {
                        let steered =
                            u.steered || (self.steered_id.is_some() && u.id == self.steered_id);
                        if self.steered_id.is_some() && u.id == self.steered_id {
                            self.steered_id = None;
                        }
                        out.push(TuiEvent::UserMessage {
                            id: u.id,
                            text: user_parts_to_display(&u.content),
                            steered,
                        });
                    }
                    AgentMessage::Llm(Message::Assistant(a)) => {
                        if !self.seen_delta {
                            for (idx, block) in a.content.iter().enumerate() {
                                match block {
                                    AssistantBlock::Text(t) if !t.text.trim().is_empty() => {
                                        out.push(TuiEvent::TextDelta {
                                            block_index: idx,
                                            delta: t.text.clone(),
                                        });
                                    }
                                    AssistantBlock::Thinking(t) => {
                                        if t.redacted {
                                            out.push(TuiEvent::ThinkingRedacted {
                                                block_index: idx,
                                            });
                                        } else if !t.thinking.trim().is_empty() {
                                            out.push(TuiEvent::ThinkingDelta {
                                                block_index: idx,
                                                delta: t.thinking.clone(),
                                            });
                                        }
                                    }
                                    AssistantBlock::ToolCall(_) => {}
                                    _ => {}
                                }
                            }
                        }
                        let started = self.request_started_at.take();
                        let first_token = self.first_token_at.take();
                        if let Some(started) = started
                            && a.stop_reason != jimu_ai::StopReason::Aborted
                        {
                            let now = Instant::now();
                            let api_duration_ms = now.duration_since(started).as_millis() as u64;
                            let ttft_ms = first_token
                                .map(|ft| ft.duration_since(started).as_millis() as u64)
                                .or_else(|| (a.usage.output > 0).then_some(api_duration_ms));
                            let generation_duration_ms = first_token
                                .map(|ft| now.duration_since(ft).as_millis() as u64)
                                .filter(|&ms| ms > 0)
                                .unwrap_or(api_duration_ms);
                            out.push(TuiEvent::RequestCompleted {
                                ttft_ms,
                                api_duration_ms,
                                generation_duration_ms,
                                output_tokens: a.usage.output,
                            });
                        }
                        self.seen_delta = false;
                        out.push(TuiEvent::AssistantMessageEnd {
                            error: a.error_message,
                        });
                    }
                    AgentMessage::Custom { content, .. } => {
                        out.push(TuiEvent::SessionNotice {
                            level: NoticeLevel::Info,
                            message: parts_to_text(&content),
                        });
                    }
                    _ => {}
                }
            }
            KitEvent::Agent(AgentEvent::ToolExecutionStart {
                tool_call_id,
                tool_name,
                args,
            }) => {
                let effective_name = delegated_tool_name(&tool_name, Some(&args), None);
                out.push(TuiEvent::ToolStart {
                    call_id: tool_call_id,
                    name: tool_name,
                    effective_name,
                    args,
                });
            }
            KitEvent::Agent(AgentEvent::ToolExecutionUpdate {
                tool_call_id,
                partial_result,
                ..
            }) => {
                out.push(TuiEvent::ToolUpdate {
                    call_id: tool_call_id,
                    output: tool_result_to_output(partial_result, false),
                });
            }
            KitEvent::Agent(AgentEvent::ToolExecutionEnd {
                tool_call_id,
                tool_name,
                result,
                is_error,
            }) => {
                let effective_name = delegated_tool_name(&tool_name, None, Some(&result.details));
                out.push(TuiEvent::ToolEnd {
                    call_id: tool_call_id,
                    name: tool_name,
                    effective_name,
                    output: tool_result_to_output(result, is_error),
                });
            }
            KitEvent::Session(SessionEvent::CompactionStart { .. }) => {
                out.push(TuiEvent::SessionNotice {
                    level: NoticeLevel::Info,
                    message: "Summarizing conversation…".into(),
                });
            }
            KitEvent::Session(SessionEvent::CompactionEnd { .. }) => {
                out.push(TuiEvent::SessionNotice {
                    level: NoticeLevel::Success,
                    message: "Conversation summarized".into(),
                });
            }
            KitEvent::Session(SessionEvent::Forked { .. }) => {
                out.push(TuiEvent::SessionNotice {
                    level: NoticeLevel::Info,
                    message: "Switched branch".into(),
                });
            }
            KitEvent::Error(err) => {
                out.push(TuiEvent::Error(err));
            }
            _ => {}
        }
    }
}

fn encode_base64(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = u32::from(chunk.get(1).copied().unwrap_or(0));
        let b2 = u32::from(chunk.get(2).copied().unwrap_or(0));
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((triple >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3f) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[((triple >> 6) & 0x3f) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(triple & 0x3f) as usize] as char
        } else {
            '='
        });
    }
    out
}
