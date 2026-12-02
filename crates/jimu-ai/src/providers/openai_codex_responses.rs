//! OpenAI Codex (ChatGPT Subscription) Responses API (`POST {base_url}/codex/responses`) streaming adapter.
//! Reuses `openai_responses` request building, message/tool conversion, and SSE stream processing.

use crate::oauth::{CODEX_DEFAULT_BASE_URL, extract_account_id};
use crate::providers::openai_responses::{
    ResponsesProfile, build_request_body_with_profile, stream_with_profile,
};
use crate::usage::{clamp_prompt_cache_key, has_header};
use crate::{AssistantEventStream, HttpTransport, Model, SimpleStreamOptions, TranscriptContext};
use serde_json::Value;
use std::sync::Arc;

const CODEX_RESPONSES_PROFILE: ResponsesProfile = ResponsesProfile {
    protocol: "openai-codex-responses",
    label: "OpenAI Codex Responses",
    default_instructions: Some("You are a helpful assistant."),
    send_max_output_tokens: false,
    send_prompt_cache_retention: false,
};

/// Resolve `{base_url}/codex/responses` without duplicating `/codex` or `/responses`.
pub fn resolve_codex_responses_url(base_url: &str) -> String {
    let raw = if base_url.trim().is_empty() {
        CODEX_DEFAULT_BASE_URL
    } else {
        base_url.trim()
    };
    let trimmed = raw.trim_end_matches('/');
    if trimmed.ends_with("/codex/responses") {
        trimmed.to_string()
    } else if trimmed.ends_with("/codex") {
        format!("{trimmed}/responses")
    } else {
        format!("{trimmed}/codex/responses")
    }
}

pub fn build_request_body(
    model: &Model,
    context: &TranscriptContext,
    options: &SimpleStreamOptions,
) -> Value {
    build_request_body_with_profile(model, context, options, &CODEX_RESPONSES_PROFILE)
}

pub fn stream(
    transport: Arc<dyn HttpTransport>,
    model: Model,
    context: TranscriptContext,
    options: SimpleStreamOptions,
) -> AssistantEventStream {
    let mut extra_headers = vec![
        ("OpenAI-Beta".into(), "responses=experimental".into()),
        ("originator".into(), "jimu".into()),
    ];

    if let Some(session_id) = options.session_id.as_deref()
        && !session_id.is_empty()
    {
        extra_headers.push(("session_id".into(), clamp_prompt_cache_key(session_id)));
    }

    if let Some(api_key) = options.api_key.as_deref()
        && !api_key.is_empty()
        && !has_header(&model.headers, "chatgpt-account-id")
        && let Some(account_id) = extract_account_id(api_key)
    {
        extra_headers.push(("chatgpt-account-id".into(), account_id));
    }

    let url = resolve_codex_responses_url(&model.base_url);
    stream_with_profile(
        transport,
        model,
        context,
        options,
        CODEX_RESPONSES_PROFILE,
        url,
        extra_headers,
    )
}
