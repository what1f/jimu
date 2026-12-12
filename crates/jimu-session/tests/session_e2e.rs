//! End-to-end tests for `jimu-session`: JSONL persistence + reopen + fork branching,
//! deduplicated `<system-reminder>` context blocks, base64 image token exclusion, threshold math,
//! and prefix-cache-preserving auto-compaction with folding & context restoration.

use futures_executor::block_on;
use jimu_agent::AgentMessage;
use jimu_ai::{
    ApiKind, AssistantBlock, AssistantMessage, AssistantMessageEvent, BoxFuture, Client,
    ContentPart, ImageContent, Message, Model, ModelCost, SimpleStreamOptions, StopReason,
    StreamProvider, TextContent, ThinkingContent, ThinkingLevel, ToolCall, ToolDefinition,
    ToolResultMessage, Usage, UserMessage,
};
use jimu_schema::{obj_schema, str_schema};
use jimu_session::{
    CompactionConfig, CompactionInput, CompactionOutput, CompactionStrategy,
    DEFAULT_LARGE_WINDOW_SOFT_THRESHOLD_TOKENS, IMAGE_INPUT_TOKEN_ESTIMATE, JsonlSessionStore,
    SessionConfig, SessionEntryPayload, SessionError, SessionEvent, SessionManager,
    compaction_threshold, effective_compaction_threshold, effective_reserve_tokens,
    estimate_context_tokens, should_compact,
};
use jimu_testkit::{FauxProvider, FauxTransport, assert_prompt_prefix_identical};
use std::sync::{Arc, Mutex};
use tempfile::tempdir;

fn test_model(context_window: u32, max_output_tokens: u32) -> Model {
    Model {
        id: "gpt-5.4".into(),
        name: "GPT-5.4".into(),
        provider: "openai".into(),
        api: ApiKind::OpenaiResponses,
        base_url: "https://api.openai.com/v1".into(),
        context_window,
        max_output_tokens,
        supports_images: true,
        supports_reasoning: true,
        cost: ModelCost::default(),
        headers: Vec::new(),
        server_tools: Vec::new(),
        compat: None,
    }
}

fn resident_tools() -> Vec<ToolDefinition> {
    vec![ToolDefinition {
        name: "read_file".into(),
        description: "Read a file".into(),
        parameters: obj_schema([("path", str_schema(), true)]),
    }]
}

fn openai_sse_text(id: &str, text: &str, input_tokens: u64, cached_tokens: u64) -> Vec<String> {
    let text_json = serde_json::to_string(text).unwrap();
    vec![
        format!(
            "data: {{\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{{\"type\":\"message\",\"id\":\"msg_{id}\"}}}}\n\n"
        ),
        format!(
            "data: {{\"type\":\"response.output_text.delta\",\"output_index\":0,\"delta\":{text_json}}}\n\n"
        ),
        format!(
            "data: {{\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{{\"type\":\"message\",\"id\":\"msg_{id}\",\"content\":[{{\"type\":\"output_text\",\"text\":{text_json}}}]}}}}\n\n"
        ),
        format!(
            "data: {{\"type\":\"response.completed\",\"response\":{{\"id\":\"resp_{id}\",\"status\":\"completed\",\"usage\":{{\"input_tokens\":{input_tokens},\"output_tokens\":40,\"total_tokens\":{},\"input_tokens_details\":{{\"cached_tokens\":{cached_tokens}}}}}}}}}\n\n",
            input_tokens + 40
        ),
    ]
}

#[test]
fn jsonl_persistence_reopen_fork_and_context_deduplication() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("session.jsonl");
    let store = Arc::new(JsonlSessionStore::new(&path));

    let events = Arc::new(Mutex::new(Vec::<SessionEvent>::new()));
    let events_sink = Arc::clone(&events);

    let mut mgr = SessionManager::open(
        store,
        SessionConfig::new("Base system instructions.", resident_tools()).with_cwd("/tmp/work"),
    )
    .unwrap();
    mgr.subscribe(move |ev| events_sink.lock().unwrap().push(ev.clone()));

    // First set_context queues; flushing emits ContextBlock + ContextAppended.
    assert!(mgr.set_context("env", "os=macos"));
    let flushed1 = mgr.flush_pending_context().unwrap();
    assert_eq!(flushed1.len(), 1);

    // Repeating exact same (name, value) is a strict NO-OP (preserves prompt cache).
    assert!(!mgr.set_context("env", "os=macos"));
    assert!(mgr.flush_pending_context().unwrap().is_empty());

    // Changing value emits a new <system-reminder>.
    assert!(mgr.set_context("env", "os=linux"));
    mgr.append_context("ephemeral note");
    let flushed2 = mgr.flush_pending_context().unwrap();
    assert_eq!(flushed2.len(), 2);

    // Append turns and branch with fork().
    let u1 = mgr
        .append_message(AgentMessage::Llm(Message::User(UserMessage::text(
            "Turn 1", 10,
        ))))
        .unwrap();
    let a1 = mgr
        .append_message(AgentMessage::Llm(Message::Assistant(AssistantMessage {
            content: vec![AssistantBlock::Text(TextContent::plain("Reply 1"))],
            api: ApiKind::OpenaiResponses,
            provider: "openai".into(),
            model: "gpt-5.4".into(),
            endpoint: None,
            response_id: None,
            thinking_level: None,
            usage: Usage::default(),
            stop_reason: StopReason::Stop,
            error_message: None,
            diagnostics: Vec::new(),
            timestamp: 11,
            duration_ms: None,
        })))
        .unwrap();
    mgr.append_message(AgentMessage::Llm(Message::User(UserMessage::text(
        "Branch A user",
        12,
    ))))
    .unwrap();
    mgr.append_model_change("anthropic", "claude-sonnet-4-6")
        .unwrap();
    mgr.append_thinking_change(ThinkingLevel::High, true)
        .unwrap();

    // Fork back to a1 without deleting Branch A.
    mgr.fork(&a1.id).unwrap();
    let u2_b = mgr
        .append_message(AgentMessage::Llm(Message::User(UserMessage::text(
            "Branch B user",
            20,
        ))))
        .unwrap();
    assert_eq!(u2_b.parent_id.as_deref(), Some(a1.id.as_str()));
    assert!(u1.parent_id.is_some());

    // Strict LF-delimited JSONL (no CRLF).
    let raw = std::fs::read_to_string(&path).unwrap();
    assert!(
        !raw.contains('\r'),
        "JSONL file must be strict LF-delimited"
    );
    assert!(raw.ends_with('\n'));

    // Reopen from disk and verify tree + reconstructed context.
    let reopened = SessionManager::open(
        Arc::new(JsonlSessionStore::new(&path)),
        SessionConfig::new("IGNORED_ON_REOPEN", vec![]),
    )
    .unwrap();
    assert_eq!(reopened.leaf_id(), Some(u2_b.id.as_str()));

    let tree = reopened.tree();
    assert_eq!(tree.len(), 1);
    // Walk down to a1 in tree and verify it has 2 sibling children (Branch A and Branch B).
    fn find_children_count(nodes: &[jimu_session::SessionTreeNode], id: &str) -> Option<usize> {
        for n in nodes {
            if n.entry.id == id {
                return Some(n.children.len());
            }
            if let Some(found) = find_children_count(&n.children, id) {
                return Some(found);
            }
        }
        None
    }
    assert_eq!(find_children_count(&tree, &a1.id), Some(2));

    let recon = reopened.reconstruct_context();
    assert_eq!(recon.system_prompt, "Base system instructions.");
    assert_eq!(recon.tools, resident_tools());
    assert!(matches!(
        recon.messages[0],
        AgentMessage::Llm(Message::System(_))
    ));

    let rendered_texts: Vec<String> = recon
        .messages
        .iter()
        .filter_map(|m| match m {
            AgentMessage::Llm(Message::User(u)) => match &u.content[0] {
                ContentPart::Text(t) => Some(t.text.clone()),
                _ => None,
            },
            _ => None,
        })
        .collect();
    assert!(
        rendered_texts
            .iter()
            .any(|t| t == "<system-reminder name=\"env\">\nos=linux\n</system-reminder>")
    );
    assert!(rendered_texts.iter().any(|t| t == "Branch B user"));
    assert!(!rendered_texts.iter().any(|t| t == "Branch A user"));

    let ctx_events = events
        .lock()
        .unwrap()
        .iter()
        .filter(|e| matches!(e, SessionEvent::ContextAppended { .. }))
        .count();
    assert_eq!(ctx_events, 3);
}

#[test]
fn base64_image_exclusion_and_compaction_threshold_math() {
    // 200k window with huge 128k max_output_tokens reserves 20k summary + 13k buffer = 33k -> 167k.
    let huge_out_model = test_model(200_000, 128_000);
    let default_cfg = CompactionConfig::default();
    assert_eq!(
        effective_reserve_tokens(&huge_out_model, &default_cfg),
        33_000
    );
    assert_eq!(compaction_threshold(200_000, 33_000), 167_000);
    assert!(!should_compact(166_999, &huge_out_model, &default_cfg));
    assert!(should_compact(167_000, &huge_out_model, &default_cfg));

    // 400k window stays on hard ceiling (`400k - 33k = 367k`).
    let four_hundred_k = test_model(400_000, 128_000);
    assert_eq!(
        effective_compaction_threshold(&four_hundred_k, &default_cfg),
        367_000
    );

    // 1M window defaults to the 367k large-window soft ceiling; `Some(0)` disables the soft ceiling.
    let one_m_model = test_model(1_000_000, 128_000);
    assert_eq!(effective_reserve_tokens(&one_m_model, &default_cfg), 33_000);
    assert_eq!(
        effective_compaction_threshold(&one_m_model, &default_cfg),
        DEFAULT_LARGE_WINDOW_SOFT_THRESHOLD_TOKENS
    );
    assert!(!should_compact(366_999, &one_m_model, &default_cfg));
    assert!(should_compact(367_000, &one_m_model, &default_cfg));

    let full_1m_cfg = CompactionConfig {
        threshold_tokens: Some(0),
        ..Default::default()
    };
    assert_eq!(
        effective_compaction_threshold(&one_m_model, &full_1m_cfg),
        967_000
    );
    assert!(!should_compact(966_999, &one_m_model, &full_1m_cfg));
    assert!(should_compact(967_000, &one_m_model, &full_1m_cfg));

    // Explicit reserve_tokens override is honored verbatim.
    let explicit_cfg = CompactionConfig {
        compaction_reserve_tokens: Some(25_000),
        ..Default::default()
    };
    assert_eq!(
        effective_reserve_tokens(&huge_out_model, &explicit_cfg),
        25_000
    );
    assert!(!should_compact(174_999, &huge_out_model, &explicit_cfg));
    assert!(should_compact(175_000, &huge_out_model, &explicit_cfg));

    // Tiny window falls back to context_window / 2.
    let tiny_model = test_model(10_000, 16_384);
    assert_eq!(compaction_threshold(10_000, 33_000), 5_000);
    assert!(!should_compact(4_999, &tiny_model, &default_cfg));
    assert!(should_compact(5_000, &tiny_model, &default_cfg));

    // 2MB base64 screenshot must count as fixed 1,200 tokens, NOT 500,000 tokens.
    let two_mb_base64 = "A".repeat(2 * 1024 * 1024);
    let messages = vec![AgentMessage::Llm(Message::User(UserMessage {
        is_meta: false,
        steered: false,
        id: None,
        content: vec![
            ContentPart::Text(TextContent::plain("Analyze this screenshot")),
            ContentPart::Image(ImageContent {
                data: two_mb_base64,
                mime_type: "image/png".into(),
            }),
        ],
        timestamp: 1,
    }))];

    let est = estimate_context_tokens(&messages);
    assert_eq!(est.total_tokens, IMAGE_INPUT_TOKEN_ESTIMATE + 6);
    assert!(!should_compact(
        est.total_tokens,
        &huge_out_model,
        &default_cfg
    ));
}

#[test]
fn auto_compaction_preserves_prompt_prefix_folds_repeated_and_restores_context() {
    block_on(async {
        let transport = Arc::new(FauxTransport::new());
        let client = Client::new(transport.clone());

        // Context window 1000, reserve 200 -> threshold 800, summary cap min(120, 1000) = 120 chars.
        let model = test_model(1_000, 4_096);
        let compaction_cfg = CompactionConfig {
            enabled: true,
            compaction_reserve_tokens: Some(200),
            keep_recent_tokens: 0,
            max_summary_chars: 120,
            ..CompactionConfig::default()
        };

        let mut mgr = SessionManager::in_memory(
            SessionConfig::new("You are a disciplined assistant.", resident_tools())
                .with_compaction(compaction_cfg),
        )
        .unwrap();

        let recorded_events = Arc::new(Mutex::new(Vec::<SessionEvent>::new()));
        let sink = Arc::clone(&recorded_events);
        mgr.subscribe(move |ev| sink.lock().unwrap().push(ev.clone()));

        assert!(mgr.set_context("skills", "<available_skills>deploy</available_skills>"));
        assert!(mgr.set_context("env", "cwd=/repo"));
        mgr.flush_pending_context().unwrap();

        mgr.append_message(AgentMessage::Llm(Message::User(UserMessage::text(
            "Start migration work",
            100,
        ))))
        .unwrap();

        // Turn 1 call through real Client -> reports 850 input tokens (exceeding threshold 800).
        transport.enqueue_sse(openai_sse_text("t1", "Step 1 complete.", 850, 200));
        let turn1_ctx = mgr.reconstruct_context().to_transcript_context();
        let a1 = client
            .complete(&model, &turn1_ctx, SimpleStreamOptions::default())
            .await;
        mgr.append_message(AgentMessage::Llm(Message::Assistant(a1)))
            .unwrap();

        // Auto-compaction #1: must send exact Turn 1 prefix + assistant + summarization prompt.
        let long_summary_1 = format!("Summary V1: {}", "x".repeat(200));
        transport.enqueue_sse(openai_sse_text("c1", &long_summary_1, 900, 850));
        let comp1 = mgr
            .auto_compact_if_needed(&client, &model, SimpleStreamOptions::default())
            .await
            .unwrap()
            .expect("compaction #1 must trigger");

        // Summary must be capped to <= 120 chars.
        assert!(comp1.summary.len() <= 120);
        assert!(comp1.summary.starts_with("Summary V1:"));

        // Wire-level prompt cache prefix check between Turn 1 and Compaction #1!
        let reqs = transport.requests();
        assert_eq!(reqs.len(), 2);
        assert_prompt_prefix_identical(&reqs[0], &reqs[1]);

        // Named context blocks ("skills", "env") MUST be automatically queued for restoration.
        assert!(mgr.has_pending_context());
        let restored_entries = mgr.flush_pending_context().unwrap();
        assert_eq!(restored_entries.len(), 2);
        let restored_names: Vec<String> = restored_entries
            .iter()
            .filter_map(|e| match &e.payload {
                SessionEntryPayload::ContextBlock { name, .. } => Some(name.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(
            restored_names,
            vec!["skills".to_string(), "env".to_string()]
        );

        // Turn 2 after compaction #1 -> triggers Compaction #2 to verify folding (no stacking).
        mgr.append_message(AgentMessage::Llm(Message::User(UserMessage::text(
            "Now finish step 2",
            200,
        ))))
        .unwrap();
        transport.enqueue_sse(openai_sse_text("t2", "Step 2 complete.", 860, 400));
        let turn2_ctx = mgr.reconstruct_context().to_transcript_context();
        let a2 = client
            .complete(&model, &turn2_ctx, SimpleStreamOptions::default())
            .await;
        mgr.append_message(AgentMessage::Llm(Message::Assistant(a2)))
            .unwrap();

        transport.enqueue_sse(openai_sse_text("c2", "Folded Summary V2", 920, 860));
        let comp2 = mgr
            .auto_compact_if_needed(&client, &model, SimpleStreamOptions::default())
            .await
            .unwrap()
            .expect("compaction #2 must trigger");
        assert_eq!(comp2.summary, "Folded Summary V2");

        // Reconstructed context MUST keep SystemBaseline at index 0 and ONLY the latest summary.
        let final_recon = mgr.reconstruct_context();
        assert_eq!(
            final_recon.system_prompt,
            "You are a disciplined assistant."
        );
        assert_eq!(final_recon.tools, resident_tools());
        assert!(matches!(
            final_recon.messages[0],
            AgentMessage::Llm(Message::System(_))
        ));
        let summary_msgs: Vec<String> = final_recon
            .messages
            .iter()
            .filter_map(|m| match m {
                AgentMessage::Llm(Message::User(u)) => match &u.content[0] {
                    ContentPart::Text(t) if t.text.contains("<compaction-summary>") => {
                        Some(t.text.clone())
                    }
                    _ => None,
                },
                _ => None,
            })
            .collect();
        assert_eq!(
            summary_msgs.len(),
            1,
            "repeated compactions must fold, never stack"
        );
        assert!(summary_msgs[0].contains("Folded Summary V2"));
        assert!(!summary_msgs[0].contains("Summary V1"));

        // Verify CompactionStart and CompactionEnd events emitted for both compactions.
        {
            let evs = recorded_events.lock().unwrap();
            assert_eq!(
                evs.iter()
                    .filter(|e| matches!(e, SessionEvent::CompactionStart { .. }))
                    .count(),
                2
            );
            assert_eq!(
                evs.iter()
                    .filter(|e| matches!(e, SessionEvent::CompactionEnd { .. }))
                    .count(),
                2
            );
        }

        // Verify custom CompactionStrategy injection overrides compaction completely.
        struct CustomStrategy;
        impl CompactionStrategy for CustomStrategy {
            fn compact<'a>(
                &'a self,
                _provider: &'a dyn StreamProvider,
                input: CompactionInput,
            ) -> BoxFuture<'a, Result<CompactionOutput, SessionError>> {
                Box::pin(async move {
                    Ok(CompactionOutput {
                        summary: format!(
                            "custom-injected(prev={})",
                            input.previous_summary.is_some()
                        ),
                        first_kept_entry_id: String::new(),
                        usage: None,
                        details: input.details,
                    })
                })
            }
        }

        mgr.set_compaction_strategy(Arc::new(CustomStrategy));
        mgr.append_message(AgentMessage::Llm(Message::User(UserMessage::text(
            "Trigger custom strategy",
            300,
        ))))
        .unwrap();
        let custom_res = mgr
            .compact(&client, &model, SimpleStreamOptions::default())
            .await
            .unwrap()
            .expect("custom compaction should succeed");
        assert_eq!(custom_res.summary, "custom-injected(prev=true)");
    });
}

#[test]
fn review_regressions_baseline_update_flush_retry_output_tokens_and_oversized_turn() {
    use jimu_session::{MemorySessionStore, SessionEntry, SessionHeader, SessionStore};
    use std::sync::atomic::{AtomicUsize, Ordering};

    // 1. (#8) Latest SystemBaseline wins on reconstruct_context & reopen while keeping history.
    let dir = tempdir().unwrap();
    let path = dir.path().join("baseline.jsonl");
    let mut mgr = SessionManager::open(
        Arc::new(JsonlSessionStore::new(&path)),
        SessionConfig::new("System Prompt A", resident_tools()),
    )
    .unwrap();
    mgr.append_message(AgentMessage::Llm(Message::User(UserMessage::text(
        "Hello before update",
        10,
    ))))
    .unwrap();
    let mut updated_tools = resident_tools();
    updated_tools.push(ToolDefinition {
        name: "extra_tool".into(),
        description: "Extra tool".into(),
        parameters: obj_schema(Vec::<(&str, jimu_schema::Schema, bool)>::new()),
    });
    mgr.append_system_baseline("System Prompt B", updated_tools.clone())
        .unwrap();

    let recon = mgr.reconstruct_context();
    assert_eq!(recon.system_prompt, "System Prompt B");
    assert_eq!(recon.tools, updated_tools);
    assert_eq!(recon.messages.len(), 2);
    match &recon.messages[0] {
        AgentMessage::Llm(Message::System(sys)) => {
            assert_eq!(sys.content, "System Prompt B");
            assert_eq!(sys.tools_added, updated_tools);
        }
        other => panic!("expected System message at index 0, got {other:?}"),
    }

    let reopened = SessionManager::open(
        Arc::new(JsonlSessionStore::new(&path)),
        SessionConfig::new("IGNORED", vec![]),
    )
    .unwrap();
    let reopened_recon = reopened.reconstruct_context();
    assert_eq!(reopened_recon.system_prompt, "System Prompt B");
    assert_eq!(reopened_recon.tools, updated_tools);

    // 2. (#19) Transient store error during flush_pending_context preserves unwritten items for retry.
    struct FlakyAppendStore {
        inner: MemorySessionStore,
        fail_on_call: AtomicUsize,
        append_calls: AtomicUsize,
    }
    impl SessionStore for FlakyAppendStore {
        fn load(&self) -> Result<(Option<SessionHeader>, Vec<SessionEntry>), SessionError> {
            self.inner.load()
        }
        fn write_header(&self, header: &SessionHeader) -> Result<(), SessionError> {
            self.inner.write_header(header)
        }
        fn append_entry(&self, entry: &SessionEntry) -> Result<(), SessionError> {
            let n = self.append_calls.fetch_add(1, Ordering::SeqCst) + 1;
            if n == self.fail_on_call.load(Ordering::SeqCst) {
                return Err(SessionError::Io(std::io::Error::other(
                    "simulated transient disk failure",
                )));
            }
            self.inner.append_entry(entry)
        }
    }

    // Call 1 = SystemBaseline, Call 2 = named "k1" (succeeds), Call 3 = named "k2" (fails once).
    let flaky_store = Arc::new(FlakyAppendStore {
        inner: MemorySessionStore::new(),
        fail_on_call: AtomicUsize::new(3),
        append_calls: AtomicUsize::new(0),
    });
    let mut flaky_mgr =
        SessionManager::open(flaky_store, SessionConfig::new("Base", vec![])).unwrap();
    assert!(flaky_mgr.set_context("k1", "v1"));
    assert!(flaky_mgr.set_context("k2", "v2"));
    flaky_mgr.append_context("ephemeral-1");
    assert!(flaky_mgr.flush_pending_context().is_err());
    assert!(
        flaky_mgr.has_pending_context(),
        "unwritten named and ephemeral context blocks must stay pending after error"
    );

    let retry_appended = flaky_mgr.flush_pending_context().unwrap();
    assert_eq!(
        retry_appended.len(),
        2,
        "only k2 and ephemeral-1 should flush on retry"
    );
    assert!(!flaky_mgr.has_pending_context());
    let ctx_names: Vec<String> = flaky_mgr
        .entries()
        .iter()
        .filter_map(|e| match &e.payload {
            SessionEntryPayload::ContextBlock { name, .. } => Some(name.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(ctx_names, vec!["k1", "k2", "context"]);

    // 3. (#20) estimate_context_tokens includes the latest assistant message's output tokens.
    let large_assistant_with_usage = AgentMessage::Llm(Message::Assistant(AssistantMessage {
        content: vec![AssistantBlock::Text(TextContent::plain("short"))],
        api: ApiKind::OpenaiResponses,
        provider: "openai".into(),
        model: "gpt-5.4".into(),
        endpoint: None,
        response_id: None,
        thinking_level: None,
        usage: Usage {
            input: 7_000,
            output: 10_000,
            cache_read: 0,
            cache_write: 0,
            total_tokens: 17_000,
            ..Usage::default()
        },
        stop_reason: StopReason::Stop,
        error_message: None,
        diagnostics: Vec::new(),
        timestamp: 1,
        duration_ms: None,
    }));
    let est = estimate_context_tokens(&[large_assistant_with_usage]);
    assert_eq!(est.reported_tokens, 7_000);
    assert_eq!(est.trailing_tokens, 10_000);
    assert_eq!(est.total_tokens, 17_000);

    // Fallback to local char estimate when usage.output == 0.
    let large_assistant_no_out = AgentMessage::Llm(Message::Assistant(AssistantMessage {
        content: vec![AssistantBlock::Text(TextContent::plain("a".repeat(40_000)))],
        api: ApiKind::OpenaiResponses,
        provider: "openai".into(),
        model: "gpt-5.4".into(),
        endpoint: None,
        response_id: None,
        thinking_level: None,
        usage: Usage {
            input: 7_000,
            output: 0,
            cache_read: 0,
            cache_write: 0,
            total_tokens: 7_000,
            ..Usage::default()
        },
        stop_reason: StopReason::Stop,
        error_message: None,
        diagnostics: Vec::new(),
        timestamp: 2,
        duration_ms: None,
    }));
    let est_fallback = estimate_context_tokens(&[large_assistant_no_out]);
    assert_eq!(est_fallback.total_tokens, 17_000);

    // 4. (#21) Oversized latest turn exceeding keep_recent_tokens must NOT be kept verbatim.
    let mut oversized_mgr = SessionManager::in_memory(
        SessionConfig::new("Base", vec![]).with_compaction(CompactionConfig {
            enabled: true,
            compaction_reserve_tokens: Some(200),
            keep_recent_tokens: 20,
            max_summary_chars: 1_000,
            ..CompactionConfig::default()
        }),
    )
    .unwrap();
    oversized_mgr
        .append_message(AgentMessage::Llm(Message::User(UserMessage::text(
            "Turn 1", 1,
        ))))
        .unwrap();
    oversized_mgr
        .append_message(AgentMessage::Llm(Message::Assistant(AssistantMessage {
            content: vec![AssistantBlock::Text(TextContent::plain("Ok 1"))],
            api: ApiKind::OpenaiResponses,
            provider: "openai".into(),
            model: "gpt-5.4".into(),
            endpoint: None,
            response_id: None,
            thinking_level: None,
            usage: Usage::default(),
            stop_reason: StopReason::Stop,
            error_message: None,
            diagnostics: Vec::new(),
            timestamp: 2,
            duration_ms: None,
        })))
        .unwrap();
    oversized_mgr
        .append_message(AgentMessage::Llm(Message::User(UserMessage::text(
            "x".repeat(40_000),
            3,
        ))))
        .unwrap();
    oversized_mgr
        .append_message(AgentMessage::Llm(Message::Assistant(AssistantMessage {
            content: vec![AssistantBlock::Text(TextContent::plain("y".repeat(40_000)))],
            api: ApiKind::OpenaiResponses,
            provider: "openai".into(),
            model: "gpt-5.4".into(),
            endpoint: None,
            response_id: None,
            thinking_level: None,
            usage: Usage::default(),
            stop_reason: StopReason::Stop,
            error_message: None,
            diagnostics: Vec::new(),
            timestamp: 4,
            duration_ms: None,
        })))
        .unwrap();

    let model = test_model(100_000, 4_096);
    let prepared = oversized_mgr
        .prepare_compaction(&model, SimpleStreamOptions::default())
        .expect("compaction should be prepared");
    assert!(
        prepared.input.first_kept_entry_id.is_empty(),
        "oversized last turn exceeding keep_recent_tokens must be compacted, got kept id: {}",
        prepared.input.first_kept_entry_id
    );
}

#[test]
fn review_batch2_named_context_dedup_and_ephemeral_ordering() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("batch2.jsonl");
    let store = Arc::new(JsonlSessionStore::new(&path));
    let mut mgr = SessionManager::open(store.clone(), SessionConfig::new("Base", vec![])).unwrap();

    // Persistent set_context("context", ...) must deduplicate across flush, reopen, and fork.
    assert!(mgr.set_context("context", "persistent-v1"));
    mgr.append_meta("meta-A");
    mgr.append_named_context("note", "ctx-B");
    mgr.append_meta("meta-C");

    let flushed = mgr.flush_pending_context().unwrap();
    assert_eq!(flushed.len(), 4);
    assert!(matches!(
        &flushed[0].payload,
        SessionEntryPayload::ContextBlock { name, text, ephemeral: false }
            if name == "context" && text == "persistent-v1"
    ));
    let user_text = |u: &UserMessage| -> String {
        u.content
            .iter()
            .filter_map(|p| match p {
                jimu_ai::ContentPart::Text(t) => Some(t.text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("")
    };
    assert!(matches!(
        &flushed[1].payload,
        SessionEntryPayload::Message { message: AgentMessage::Llm(Message::User(u)) }
            if u.is_meta && user_text(u) == "meta-A"
    ));
    assert!(matches!(
        &flushed[2].payload,
        SessionEntryPayload::ContextBlock { name, text, ephemeral: true }
            if name == "note" && text == "ctx-B"
    ));
    assert!(matches!(
        &flushed[3].payload,
        SessionEntryPayload::Message { message: AgentMessage::Llm(Message::User(u)) }
            if u.is_meta && user_text(u) == "meta-C"
    ));

    // Reopen: persistent "context" must be recognized as already active and deduplicated.
    let mut reopened = SessionManager::open(store, SessionConfig::new("Base", vec![])).unwrap();
    assert!(
        !reopened.set_context("context", "persistent-v1"),
        "reopened persistent 'context' must deduplicate"
    );
    assert!(reopened.set_context("context", "persistent-v2"));
    let second = reopened.flush_pending_context().unwrap();
    assert_eq!(second.len(), 1);
    reopened.fork(&flushed[0].id).unwrap();
    assert!(
        !reopened.set_context("context", "persistent-v1"),
        "forked branch with persistent 'context' must deduplicate"
    );
}

#[test]
fn model_metadata_full_roundtrip_merge_server_tools_and_branch_usage_summary() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("meta-usage.jsonl");
    let store = Arc::new(JsonlSessionStore::new(&path));

    let mut initial_model = Model::new(
        "claude-sonnet-4-6",
        "anthropic",
        ApiKind::AnthropicMessages,
        "https://api.anthropic.com",
    );
    initial_model.name = "Claude Sonnet 4.6".into();
    initial_model.context_window = 200_000;
    initial_model.max_output_tokens = 16_000;
    initial_model.supports_images = true;
    initial_model.supports_reasoning = true;
    initial_model.cost = jimu_ai::ModelCost {
        input: 3.0,
        output: 15.0,
        cache_read: 0.3,
        cache_write: 3.75,
    };
    initial_model.compat = Some(jimu_ai::ModelCompat {
        max_tokens_field: None,
        anthropic_thinking: Some(jimu_ai::AnthropicThinkingMode::Adaptive),
        ..jimu_ai::ModelCompat::default()
    });
    initial_model.server_tools.push(
        serde_json::json!({"type": "web_search_20250305", "name": "web_search"})
            .as_object()
            .unwrap()
            .clone(),
    );
    initial_model.headers = vec![("x-secret".into(), "must-not-persist".into())];

    let mut cfg = SessionConfig::new("Base system", vec![]);
    cfg.initial_model = Some(jimu_session::SessionModelMetadata::from_model(
        &initial_model,
    ));

    let mut mgr = SessionManager::open(store.clone(), cfg).unwrap();

    // 1. Estimate tokens with `model.server_tools` counted before first provider usage.
    let without_server_est = mgr.estimate_tokens();
    let with_server_est = mgr.estimate_tokens_for_model(&initial_model);
    assert!(with_server_est.total_tokens > without_server_est.total_tokens);

    // 2. Branch A turn on initial_model (100 in / 20 out).
    let u1 = mgr
        .append_message(AgentMessage::Llm(Message::User(UserMessage::text("hi", 1))))
        .unwrap();
    let a_leaf = mgr
        .append_message(AgentMessage::Llm(Message::Assistant(AssistantMessage {
            content: vec![AssistantBlock::Text(TextContent::plain("reply A"))],
            api: ApiKind::AnthropicMessages,
            provider: "anthropic".into(),
            model: "claude-sonnet-4-6".into(),
            endpoint: Some(jimu_ai::endpoint_hash("https://api.anthropic.com")),
            response_id: None,
            thinking_level: None,
            usage: Usage {
                input: 100,
                output: 20,
                cache_read: 10,
                cache_write: 5,
                total_tokens: 135,
                cost_total: 0.01,
                ..Usage::default()
            },
            stop_reason: StopReason::Stop,
            error_message: None,
            diagnostics: Vec::new(),
            timestamp: 2,
            duration_ms: None,
        })))
        .unwrap();

    // Fork at u1 into Branch B, switch model, append assistant turn + compaction usage.
    mgr.fork(&u1.id).unwrap();
    let mut model_b = Model::new(
        "gpt-5.4",
        "openai",
        ApiKind::OpenaiResponses,
        "https://proxy.example.com/v1",
    );
    model_b.context_window = 128_000;
    model_b.max_output_tokens = 8_192;
    mgr.append_model_metadata(jimu_session::SessionModelMetadata::from_model(&model_b))
        .unwrap();
    mgr.append_message(AgentMessage::Llm(Message::Assistant(AssistantMessage {
        content: vec![AssistantBlock::Text(TextContent::plain("reply B"))],
        api: ApiKind::OpenaiResponses,
        provider: "openai".into(),
        model: "gpt-5.4".into(),
        endpoint: Some(jimu_ai::endpoint_hash("https://proxy.example.com/v1")),
        response_id: None,
        thinking_level: None,
        usage: Usage {
            input: 500,
            output: 80,
            cache_read: 50,
            cache_write: 0,
            total_tokens: 630,
            cost_total: 0.05,
            ..Usage::default()
        },
        stop_reason: StopReason::Stop,
        error_message: None,
        diagnostics: Vec::new(),
        timestamp: 3,
        duration_ms: None,
    })))
    .unwrap();
    mgr.commit_compaction(
        CompactionOutput {
            summary: "summary B".into(),
            first_kept_entry_id: String::new(),
            usage: Some(Usage {
                input: 40,
                output: 10,
                total_tokens: 50,
                cost_total: 0.002,
                ..Usage::default()
            }),
            details: Default::default(),
        },
        630,
    )
    .unwrap();

    // Fork back to Branch A and verify branch-isolated `last_*` + `active_model` vs tree-wide totals.
    mgr.fork(&a_leaf.id).unwrap();
    let usage = mgr.usage_summary();
    assert_eq!(usage.active_model.as_deref(), Some("claude-sonnet-4-6"));
    assert_eq!(usage.last_input_tokens, 100);
    assert_eq!(usage.last_output_tokens, 20);
    assert_eq!(usage.last_cache_read_input_tokens, 10);
    assert_eq!(usage.last_cache_creation_input_tokens, 5);
    assert_eq!(usage.total_input_tokens, 100 + 500 + 40);
    assert_eq!(usage.total_output_tokens, 20 + 80 + 10);
    assert_eq!(usage.by_model.len(), 2);
    let b_bucket = usage
        .by_model
        .iter()
        .find(|m| m.model_id == "gpt-5.4")
        .unwrap();
    assert_eq!(b_bucket.input_tokens, 540);
    assert_eq!(b_bucket.output_tokens, 90);

    // 3. Reopen from JSONL and verify full metadata roundtrip + `merge_with_configured`.
    let mut reopened =
        SessionManager::open(store.clone(), SessionConfig::new("Base system", vec![])).unwrap();
    let meta = reopened.header().initial_model.as_ref().unwrap();
    assert_eq!(meta.name.as_deref(), Some("Claude Sonnet 4.6"));
    assert_eq!(meta.cost.as_ref(), Some(&initial_model.cost));
    assert_eq!(meta.compat, initial_model.compat);
    assert_eq!(meta.server_tools, initial_model.server_tools);

    // Same origin configured model preserves host headers while applying session overrides.
    let mut configured_same = initial_model.clone();
    configured_same.context_window = 100_000;
    configured_same.headers = vec![("x-auth".into(), "live-token".into())];
    let merged_same = meta.merge_with_configured(&configured_same);
    assert_eq!(merged_same.headers, configured_same.headers);
    assert_eq!(merged_same.context_window, 200_000);
    assert_eq!(merged_same.name, "Claude Sonnet 4.6");
    assert_eq!(merged_same.server_tools, initial_model.server_tools);

    // Different origin configured model must NOT leak headers or server_tools, and keeps
    // configured.name when session stored no custom name.
    let mut configured_other = Model::new(
        "gpt-5.4",
        "openai",
        ApiKind::OpenaiResponses,
        "https://api.openai.com/v1",
    );
    configured_other.name = "GPT-5.4 Official".into();
    configured_other.headers = vec![("authorization".into(), "Bearer secret".into())];
    configured_other.server_tools.push(
        serde_json::json!({"type": "web_search"})
            .as_object()
            .unwrap()
            .clone(),
    );
    let b_meta = jimu_session::SessionModelMetadata::from_model(&model_b);
    let merged_other = b_meta.merge_with_configured(&configured_other);
    assert_eq!(merged_other.base_url, "https://proxy.example.com/v1");
    assert!(merged_other.headers.is_empty());
    assert!(merged_other.server_tools.is_empty());
    assert_eq!(merged_other.name, "GPT-5.4 Official");

    // Session display name persists as `session_info`, survives reopen, and stays invisible to LLM.
    assert_eq!(reopened.session_name(), None);
    assert!(reopened.set_session_name("   ").is_err());
    reopened.set_session_name("  Refactor   auth  ").unwrap();
    assert_eq!(reopened.session_name(), Some("Refactor auth"));
    let messages_before = reopened.reconstruct_context().messages.len();
    let reopened_again =
        SessionManager::open(store, SessionConfig::new("Base system", vec![])).unwrap();
    assert_eq!(reopened_again.session_name(), Some("Refactor auth"));
    assert_eq!(
        reopened_again.reconstruct_context().messages.len(),
        messages_before
    );
}

fn assistant_event(
    content: Vec<AssistantBlock>,
    stop_reason: StopReason,
    error_message: Option<&str>,
) -> Vec<AssistantMessageEvent> {
    let msg = AssistantMessage {
        content,
        api: ApiKind::OpenaiResponses,
        provider: "openai".into(),
        model: "gpt-5.4".into(),
        endpoint: None,
        response_id: None,
        thinking_level: None,
        usage: Usage::default(),
        stop_reason,
        error_message: error_message.map(str::to_owned),
        diagnostics: Vec::new(),
        timestamp: 0,
        duration_ms: None,
    };
    match stop_reason {
        StopReason::Error | StopReason::Aborted => vec![AssistantMessageEvent::Error {
            reason: stop_reason,
            error: msg,
        }],
        _ => vec![AssistantMessageEvent::Done {
            reason: stop_reason,
            message: msg,
        }],
    }
}

#[test]
fn compaction_v2_assistant_cut_ledger_user_prompts_and_resilient_fallbacks() {
    block_on(async {
        let dir = tempdir().unwrap();
        let jsonl_path = dir.path().join("compaction-v2.jsonl");
        let store = Arc::new(JsonlSessionStore::new(&jsonl_path));
        let model = test_model(200_000, 16_384);

        let mut mgr = SessionManager::open(
            store,
            SessionConfig::new("System base", resident_tools()).with_compaction(CompactionConfig {
                keep_recent_tokens: 45,
                ..CompactionConfig::default()
            }),
        )
        .unwrap();

        // Single-turn long tool chain: 1 User + 3 Assistant(Thinking+ToolCall) + ToolResult steps.
        mgr.append_message(AgentMessage::Llm(Message::User(UserMessage::text(
            "Fix auth timeout bug and NEVER touch database migrations",
            1,
        ))))
        .unwrap();

        let make_tool_call = |id: &str, name: &str, path: &str, thinking: &str, ts: u64| {
            let mut args = serde_json::Map::new();
            args.insert("path".into(), serde_json::json!(path));
            AgentMessage::Llm(Message::Assistant(AssistantMessage {
                content: vec![
                    AssistantBlock::Thinking(ThinkingContent {
                        thinking: thinking.into(),
                        thinking_signature: None,
                        redacted: false,
                    }),
                    AssistantBlock::ToolCall(ToolCall {
                        id: id.into(),
                        name: name.into(),
                        arguments: args,
                        item_id: None,
                        thought_signature: None,
                        namespace: None,
                        arguments_error: None,
                    }),
                ],
                api: ApiKind::OpenaiResponses,
                provider: "openai".into(),
                model: "gpt-5.4".into(),
                endpoint: None,
                response_id: None,
                thinking_level: None,
                usage: Usage::default(),
                stop_reason: StopReason::ToolUse,
                error_message: None,
                diagnostics: Vec::new(),
                timestamp: ts,
                duration_ms: None,
            }))
        };
        let make_tool_result = |id: &str, name: &str, body: &str, ts: u64| {
            AgentMessage::Llm(Message::ToolResult(ToolResultMessage {
                tool_call_id: id.into(),
                tool_name: name.into(),
                content: vec![ContentPart::Text(TextContent::plain(body))],
                is_error: false,
                timestamp: ts,
            }))
        };

        mgr.append_message(make_tool_call(
            "tc_1",
            "read",
            "src/auth.rs",
            "stale thinking 1",
            2,
        ))
        .unwrap();
        mgr.append_message(make_tool_result("tc_1", "read", &"x".repeat(260), 3))
            .unwrap();
        mgr.append_message(make_tool_call(
            "tc_2",
            "edit",
            "src/auth.rs",
            "stale thinking 2",
            4,
        ))
        .unwrap();
        mgr.append_message(make_tool_result("tc_2", "edit", &"y".repeat(260), 5))
            .unwrap();
        let kept_asst = mgr
            .append_message(make_tool_call(
                "tc_3",
                "read",
                "src/session.rs",
                "kept-tail-thinking-should-be-stripped",
                6,
            ))
            .unwrap();
        mgr.append_message(make_tool_result("tc_3", "read", "ok", 7))
            .unwrap();

        // 1. Primary path with `<analysis>` scratchpad stripped + Assistant split cut + file ledger.
        let provider = FauxProvider::new();
        provider.enqueue_events(assistant_event(
            vec![AssistantBlock::Text(TextContent::plain(
                "<analysis>scratchpad thoughts</analysis>\n<summary>\n## Goal\nFix auth timeout\n</summary>",
            ))],
            StopReason::Stop,
            None,
        ));
        let res1 = mgr
            .compact(&provider, &model, SimpleStreamOptions::default())
            .await
            .unwrap()
            .expect("first compaction should commit");

        assert_eq!(res1.first_kept_entry_id, kept_asst.id);
        assert!(!res1.summary.contains("scratchpad thoughts"));
        assert!(res1.summary.contains("Fix auth timeout"));
        // `src/auth.rs` was read then edited -> appears only in `modified_files` (mutually exclusive).
        assert_eq!(res1.details.modified_files, vec!["src/auth.rs"]);
        assert!(res1.details.read_files.is_empty());
        assert_eq!(
            res1.details.user_messages,
            vec!["Fix auth timeout bug and NEVER touch database migrations"]
        );
        assert_eq!(
            res1.details.transcript_path.as_deref(),
            Some(jsonl_path.to_string_lossy().as_ref())
        );

        let recon = mgr.reconstruct_context();
        let summary_text = match &recon.messages[1] {
            AgentMessage::Llm(Message::User(u)) => match &u.content[0] {
                ContentPart::Text(t) => t.text.clone(),
                _ => panic!("expected summary text"),
            },
            _ => panic!("expected compaction summary message"),
        };
        assert!(summary_text.contains("<user-messages>"));
        assert!(summary_text.contains("<modified-files>\nsrc/auth.rs\n</modified-files>"));
        assert!(summary_text.contains(&jsonl_path.to_string_lossy().to_string()));
        assert!(
            summary_text.contains("most recent verbatim turns retained from before compaction")
        );
        // Stale thinking block in the retained Assistant tail is stripped.
        match &recon.messages[2] {
            AgentMessage::Llm(Message::Assistant(a)) => {
                assert!(
                    a.content
                        .iter()
                        .all(|b| !matches!(b, AssistantBlock::Thinking(_)))
                );
            }
            other => panic!("expected retained Assistant tail at index 2, got {other:?}"),
        }

        // 2. Fallback A (`StopReason::Length`) -> concise retry succeeds on same cached prefix;
        //    also verifies second compaction accumulates previous ledger + previous kept tail.
        mgr.append_message(AgentMessage::Llm(Message::User(UserMessage::text(
            "Also redact passwords from logs",
            8,
        ))))
        .unwrap();
        mgr.append_message(make_tool_call("tc_4", "write", "src/log.rs", "t4", 9))
            .unwrap();
        mgr.append_message(make_tool_result("tc_4", "write", &"z".repeat(260), 10))
            .unwrap();

        let provider2 = FauxProvider::new();
        provider2.enqueue_events(assistant_event(
            vec![AssistantBlock::Text(TextContent::plain(
                "<analysis>too long...",
            ))],
            StopReason::Length,
            None,
        ));
        provider2.enqueue_events(assistant_event(
            vec![AssistantBlock::Text(TextContent::plain(
                "<summary>Concise retry summary</summary>",
            ))],
            StopReason::Stop,
            None,
        ));
        let res2 = mgr
            .compact(&provider2, &model, SimpleStreamOptions::default())
            .await
            .unwrap()
            .expect("second compaction should recover from Length");
        assert_eq!(res2.summary, "Concise retry summary");
        assert_eq!(provider2.recorded_calls().len(), 2);
        // Ledger accumulates `src/auth.rs` from compaction #1 and `src/session.rs` from kept tail #1.
        assert!(res2.details.modified_files.contains(&"src/auth.rs".into()));
        assert!(res2.details.read_files.contains(&"src/session.rs".into()));
        assert_eq!(res2.details.user_messages.len(), 2);

        // 3. Fallback B (misbehaved tool call on primary) -> no-tools serialized fallback succeeds.
        mgr.append_message(AgentMessage::Llm(Message::User(UserMessage::text(
            "Check metrics",
            11,
        ))))
        .unwrap();
        let provider3 = FauxProvider::new();
        provider3.enqueue_events(assistant_event(
            vec![AssistantBlock::ToolCall(ToolCall {
                id: "bad_tc".into(),
                name: "read".into(),
                arguments: serde_json::Map::new(),
                item_id: None,
                thought_signature: None,
                namespace: None,
                arguments_error: None,
            })],
            StopReason::ToolUse,
            None,
        ));
        provider3.enqueue_events(assistant_event(
            vec![AssistantBlock::Text(TextContent::plain(
                "Serialized no-tools summary",
            ))],
            StopReason::Stop,
            None,
        ));
        let res3 = mgr
            .compact(&provider3, &model, SimpleStreamOptions::default())
            .await
            .unwrap()
            .expect("compaction should recover from misbehaved tool call");
        assert_eq!(res3.summary, "Serialized no-tools summary");
        let calls3 = provider3.recorded_calls();
        assert_eq!(calls3.len(), 2);
        // Second attempt stripped all tool definitions.
        match &calls3[1].context.messages[0] {
            Message::System(sys) => assert!(sys.tools_added.is_empty()),
            other => panic!("expected leading system message, got {other:?}"),
        }

        // 4. Fallback C (Reactive Overflow with image) -> strips image, drops early turns,
        //    sets `partial_history_skipped = true`.
        mgr.append_message(AgentMessage::Llm(Message::User(UserMessage {
            is_meta: false,
            steered: false,
            id: None,
            content: vec![
                ContentPart::Text(TextContent::plain("Inspect screenshot")),
                ContentPart::Image(ImageContent {
                    data: "AAAA".into(),
                    mime_type: "image/png".into(),
                }),
            ],
            timestamp: 12,
        })))
        .unwrap();
        let provider4 = FauxProvider::new();
        provider4.enqueue_events(assistant_event(
            vec![],
            StopReason::Error,
            Some("prompt is too long: maximum context length exceeded"),
        ));
        provider4.enqueue_events(assistant_event(
            vec![AssistantBlock::Text(TextContent::plain(
                "Overflow recovered summary",
            ))],
            StopReason::Stop,
            None,
        ));
        let res4 = mgr
            .compact(&provider4, &model, SimpleStreamOptions::default())
            .await
            .unwrap()
            .expect("compaction should recover from overflow");
        assert_eq!(res4.summary, "Overflow recovered summary");
        assert!(res4.details.partial_history_skipped);
        let retry_ctx_debug = format!("{:?}", provider4.recorded_calls()[1].context);
        assert!(retry_ctx_debug.contains("image omitted for compaction"));
    });
}
