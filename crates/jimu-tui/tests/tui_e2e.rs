#![cfg(not(target_os = "ios"))]

use crossterm::event::{
    Event, KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use futures_channel::mpsc;
use futures_executor::LocalPool;
use futures_util::task::LocalSpawnExt;
use jimu_tui::{
    app::{ScreenMode, TuiApp, TuiAppConfig, TuiInput},
    engine::theme::ThemeKind,
    harness::{
        BoxEventStream, BoxFuture, ChromeConfig, ContextMeterCap, ContextMeterSnapshot,
        HarnessCapabilities, InteractionRequest, ModelOption, ModelPickerCap, PlanDecision,
        QuestionOption, QuestionPrompt, SubagentStatus, SubagentUpdate, ToolOutput, TuiEvent,
        TuiHarness, UsageStats, UserInput,
    },
};
use ratatui::{
    backend::{Backend, ClearType, TestBackend, WindowSize},
    buffer::{Buffer, Cell},
    layout::{Position, Size},
};
use serde_json::json;
use std::cell::RefCell;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::{
    io::{self, Write},
    ops::Range,
};

fn buffer_text(buf: &Buffer) -> String {
    buf.content()
        .chunks(usize::from(buf.area.width.max(1)))
        .map(|row| {
            row.iter()
                .map(ratatui::buffer::Cell::symbol)
                .collect::<String>()
                .trim_end()
                .to_owned()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

struct StandaloneHarness {
    tx: Mutex<Option<mpsc::UnboundedSender<TuiEvent>>>,
    submitted: Mutex<Vec<String>>,
    selected_model: Mutex<String>,
}

impl StandaloneHarness {
    fn new() -> Self {
        Self {
            tx: Mutex::new(None),
            submitted: Mutex::new(Vec::new()),
            selected_model: Mutex::new("custom-1".into()),
        }
    }

    fn emit(&self, ev: TuiEvent) {
        if let Some(tx) = self.tx.lock().unwrap().as_ref() {
            let _ = tx.unbounded_send(ev);
        }
    }
}

impl ContextMeterCap for StandaloneHarness {
    fn context_usage(&self) -> Option<ContextMeterSnapshot> {
        Some(ContextMeterSnapshot {
            tokens: Some(32_000),
            estimated_tokens: 32_000,
            context_window: 100_000,
            percent: Some(32.0),
            compaction_threshold: Some(80_000),
        })
    }
}

impl ModelPickerCap for StandaloneHarness {
    fn current_model(&self) -> ModelOption {
        let id = self.selected_model.lock().unwrap().clone();
        ModelOption {
            id: id.clone(),
            name: id,
            provider: "custom".into(),
            supports_thinking: true,
        }
    }

    fn available_models(&self) -> Vec<ModelOption> {
        vec![
            ModelOption {
                id: "custom-1".into(),
                name: "custom-1".into(),
                provider: "custom".into(),
                supports_thinking: true,
            },
            ModelOption {
                id: "custom-2".into(),
                name: "custom-2".into(),
                provider: "custom".into(),
                supports_thinking: false,
            },
        ]
    }

    fn set_model(&self, model_id: &str) -> BoxFuture<'_, Result<(), String>> {
        let model_id = model_id.to_owned();
        Box::pin(async move {
            *self.selected_model.lock().unwrap() = model_id;
            Ok(())
        })
    }
}

impl TuiHarness for StandaloneHarness {
    fn submit(&self, input: UserInput) -> BoxFuture<'_, Result<(), String>> {
        let text = input.text;
        Box::pin(async move {
            self.submitted.lock().unwrap().push(text.clone());
            self.emit(TuiEvent::TurnStarted);
            self.emit(TuiEvent::UserMessage {
                id: None,
                text,
                steered: false,
            });
            self.emit(TuiEvent::ThinkingDelta {
                block_index: 0,
                delta: "planning table and edit".into(),
            });
            self.emit(TuiEvent::TextDelta {
                block_index: 1,
                delta: "| Col | Val |\n| --- | --- |\n| ok | 42 |\n\n```rust\nlet x = 1;\n```\n"
                    .into(),
            });
            self.emit(TuiEvent::AssistantMessageEnd { error: None });
            self.emit(TuiEvent::ToolStart {
                call_id: "c1".into(),
                name: "edit".into(),
                effective_name: None,
                args: json!({"path": "demo.rs", "oldText": "a = 1", "newText": "a = 2"}),
            });
            self.emit(TuiEvent::ToolEnd {
                call_id: "c1".into(),
                name: "edit".into(),
                effective_name: None,
                output: ToolOutput::text("edited"),
            });
            self.emit(TuiEvent::ToolStart {
                call_id: "c2".into(),
                name: "exec_command".into(),
                effective_name: None,
                args: json!({"command": "echo hi"}),
            });
            self.emit(TuiEvent::ToolEnd {
                call_id: "c2".into(),
                name: "exec_command".into(),
                effective_name: None,
                output: ToolOutput {
                    text: "\x1b[32mPASS\x1b[0m\n".into(),
                    structured: Some(json!({"output": "\x1b[32mPASS\x1b[0m\n", "exit_code": 0})),
                    ..ToolOutput::default()
                },
            });
            self.emit(TuiEvent::SubagentEvent(SubagentUpdate {
                id: "sub-1".into(),
                label: "reviewer".into(),
                task: "audit diff".into(),
                status: SubagentStatus::Completed {
                    summary: Some("clean".into()),
                },
                detail: None,
            }));
            self.emit(TuiEvent::UsageUpdate(UsageStats {
                input_tokens: 100,
                output_tokens: 40,
                total_tokens: 140,
                ..UsageStats::default()
            }));
            self.emit(TuiEvent::ContextUsageUpdate(ContextMeterSnapshot {
                tokens: Some(32_000),
                estimated_tokens: 32_000,
                context_window: 100_000,
                percent: Some(32.0),
                compaction_threshold: Some(80_000),
            }));
            Ok(())
        })
    }

    fn subscribe(&self) -> BoxEventStream {
        let (tx, rx) = mpsc::unbounded();
        *self.tx.lock().unwrap() = Some(tx);
        Box::pin(rx)
    }

    fn abort(&self) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }

    fn capabilities(&self) -> HarnessCapabilities<'_> {
        HarnessCapabilities {
            context_meter: Some(self),
            model_picker: Some(self),
            ..HarnessCapabilities::default()
        }
    }
}

static UI_TEST: Mutex<()> = Mutex::new(());

struct Frames {
    terminal: TestBackend,
    paint: Rc<RefCell<Buffer>>,
}

impl Backend for Frames {
    fn draw<'a, I>(&mut self, content: I) -> io::Result<()>
    where
        I: Iterator<Item = (u16, u16, &'a Cell)>,
    {
        self.terminal.draw(content)
    }

    fn append_lines(&mut self, n: u16) -> io::Result<()> {
        self.terminal.append_lines(n)
    }
    fn hide_cursor(&mut self) -> io::Result<()> {
        self.terminal.hide_cursor()
    }
    fn show_cursor(&mut self) -> io::Result<()> {
        self.terminal.show_cursor()
    }
    fn get_cursor_position(&mut self) -> io::Result<Position> {
        self.terminal.get_cursor_position()
    }
    fn set_cursor_position<P: Into<Position>>(&mut self, p: P) -> io::Result<()> {
        self.terminal.set_cursor_position(p)
    }
    fn clear(&mut self) -> io::Result<()> {
        self.terminal.clear()
    }
    fn clear_region(&mut self, kind: ClearType) -> io::Result<()> {
        self.terminal.clear_region(kind)
    }
    fn size(&self) -> io::Result<Size> {
        self.terminal.size()
    }
    fn window_size(&mut self) -> io::Result<WindowSize> {
        self.terminal.window_size()
    }
    fn scroll_region_up(&mut self, region: Range<u16>, n: u16) -> io::Result<()> {
        self.terminal.scroll_region_up(region, n)
    }
    fn scroll_region_down(&mut self, region: Range<u16>, n: u16) -> io::Result<()> {
        self.terminal.scroll_region_down(region, n)
    }

    fn flush(&mut self) -> io::Result<()> {
        *self.paint.borrow_mut() = self.terminal.buffer().clone();
        Ok(())
    }
}

#[derive(Clone, Default)]
struct StatusBytes(Rc<RefCell<Vec<u8>>>);

impl Write for StatusBytes {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.0.borrow_mut().extend_from_slice(data);
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

struct TestUi {
    pool: LocalPool,
    tx: mpsc::UnboundedSender<TuiInput>,
    frame: Rc<RefCell<Buffer>>,
    wire: StatusBytes,
}

impl TestUi {
    fn start(app: TuiApp) -> Self {
        let (tx, rx) = mpsc::unbounded();
        let wire = StatusBytes::default();
        let terminal = TestBackend::new(108, 41);
        let frame = Rc::new(RefCell::new(terminal.buffer().clone()));
        let mut ui = Self {
            pool: LocalPool::new(),
            tx,
            frame,
            wire,
        };
        let backend = Frames {
            terminal,
            paint: ui.frame.clone(),
        };
        let writer = ui.wire.clone();
        ui.pool
            .spawner()
            .spawn_local(async move {
                app.run_on_with_status(backend, rx, writer).await.unwrap();
            })
            .unwrap();
        ui.settle();
        ui
    }

    fn settle(&mut self) {
        self.pool.run_until_stalled();
    }

    fn send(&mut self, event: Event) {
        self.tx.unbounded_send(event.into()).unwrap();
        self.settle();
    }

    fn key(&mut self, code: KeyCode, modifiers: KeyModifiers) {
        self.send(Event::Key(KeyEvent::new(code, modifiers)));
    }

    fn enter(&mut self, text: &str) {
        self.send(Event::Paste(text.into()));
        self.key(KeyCode::Enter, KeyModifiers::NONE);
    }

    fn screen(&self) -> String {
        buffer_text(&self.frame.borrow())
    }

    fn find(&self, text: &str) -> Position {
        use unicode_width::UnicodeWidthStr;
        let screen = self.screen();
        for (row, line) in screen.lines().enumerate() {
            if let Some(index) = line.find(text) {
                return Position::new(line[..index].width() as u16, row as u16);
            }
        }
        panic!(
            "{text:?} missing from frame:
{screen}"
        );
    }

    fn mouse(&mut self, pos: Position, kind: MouseEventKind) {
        self.send(Event::Mouse(MouseEvent {
            kind,
            column: pos.x,
            row: pos.y,
            modifiers: KeyModifiers::NONE,
        }));
    }

    fn click(&mut self, pos: Position) {
        self.mouse(pos, MouseEventKind::Moved);
        self.mouse(pos, MouseEventKind::Down(MouseButton::Left));
        self.mouse(pos, MouseEventKind::Up(MouseButton::Left));
    }

    fn status(&self) -> Vec<String> {
        let bytes = self.wire.0.borrow();
        let wire = String::from_utf8_lossy(&bytes).replace("\x1b\x1b", "\x1b");
        wire.split("\x1b]7501;")
            .skip(1)
            .filter_map(|sequence| {
                sequence
                    .split_once("\x1b\\")
                    .map(|(status, _)| status.to_owned())
            })
            .collect()
    }

    fn resume_reports(&self) -> Vec<String> {
        let bytes = self.wire.0.borrow();
        let wire = String::from_utf8_lossy(&bytes);
        wire.split("\x1b]7577;")
            .skip(1)
            .filter_map(|sequence| {
                sequence
                    .split_once("\x1b\\")
                    .map(|(report, _)| report.to_owned())
            })
            .collect()
    }

    fn stop(&mut self) {
        self.tx.close_channel();
        self.pool.run();
    }
}

#[test]
fn standalone_harness_fullscreen_mouse_dual_screen_and_program_status_e2e() {
    let _terminal = UI_TEST
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let harness = Arc::new(StandaloneHarness::new());
    let copied = Arc::new(Mutex::new(Vec::new()));
    let clipboard = copied.clone();
    let cfg = TuiAppConfig {
        theme_kind: ThemeKind::Dark,
        directory: None,
        chrome: ChromeConfig {
            app_name: Some("Test Terminal".into()),
            app_version: Some("v-test".into()),
            footer_hint: Some("Test welcome footer".into()),
            ..Default::default()
        },
        clipboard: Some(Arc::new(move |text| {
            clipboard.lock().unwrap().push(text.to_owned());
            Ok(())
        })),
        ..Default::default()
    };
    assert_eq!(cfg.screen_mode, ScreenMode::Fullscreen);
    let app = TuiApp::new(harness.clone(), cfg);
    let controller = app.controller();
    let mut ui = TestUi::start(app);
    assert!(ui.screen().contains("Test Terminal"));
    assert!(ui.screen().contains("v-test"));
    assert!(ui.screen().contains("Test welcome footer"));
    assert!(ui.screen().contains("╭"));
    let theme = ui.find("/theme");
    let canvas = || Position::new(0, 0);
    let dark = ui.frame.borrow()[canvas()].bg;
    ui.mouse(theme, MouseEventKind::Moved);
    ui.click(theme);
    assert_eq!(
        jimu_tui::engine::theme::Theme::current_kind(),
        ThemeKind::Light
    );
    if dark != ratatui::style::Color::Reset {
        assert_ne!(ui.frame.borrow()[canvas()].bg, dark);
    }
    ui.enter("/theme dark");
    assert_eq!(
        jimu_tui::engine::theme::Theme::current_kind(),
        ThemeKind::Dark
    );
    assert_eq!(ui.frame.borrow()[canvas()].bg, dark);

    ui.send(Event::Paste("render dmo".into()));
    let mut pos = ui.find("dmo");
    pos.x += 1;
    ui.click(pos);
    ui.key(KeyCode::Char('e'), KeyModifiers::NONE);
    ui.key(KeyCode::Enter, KeyModifiers::NONE);
    assert_eq!(
        harness.submitted.lock().unwrap().as_slice(),
        ["render demo"]
    );
    let response = ui.screen();
    assert!(
        response.contains("demo.rs") && response.contains("32%"),
        "{response}"
    );
    let tool = ui.find("Run echo hi");
    ui.mouse(tool, MouseEventKind::Moved);
    ui.click(ui.find("↗"));
    assert!(ui.screen().contains("PASS"), "{}", ui.screen());
    ui.key(KeyCode::Esc, KeyModifiers::NONE);

    ui.click(ui.find("Run echo hi"));
    let output = ui.find("PASS");
    let end = Position::new(output.x + 3, output.y);
    ui.mouse(output, MouseEventKind::Down(MouseButton::Left));
    ui.mouse(end, MouseEventKind::Drag(MouseButton::Left));
    ui.mouse(end, MouseEventKind::Up(MouseButton::Left));
    assert_eq!(copied.lock().unwrap().as_slice(), ["PASS"]);
    ui.click(ui.find("PASS"));
    assert!(!ui.screen().contains("PASS"));
    ui.click(ui.find("Thought"));
    ui.click(ui.find("planning table and edit"));
    assert!(!ui.screen().contains("planning table and edit"));

    let start = ui.find("render demo");
    let end = Position::new(start.x + 11, start.y);
    ui.mouse(start, MouseEventKind::Down(MouseButton::Left));
    ui.mouse(end, MouseEventKind::Drag(MouseButton::Left));
    ui.mouse(end, MouseEventKind::Up(MouseButton::Left));
    let selections = copied.lock().unwrap();
    assert_eq!(selections.as_slice(), ["PASS", "render demo"]);
    drop(selections);
    assert!(ui.screen().contains("Copied"));

    let first_cell = ui.find("Col");
    let mut last_cell = ui.find("42");
    last_cell.x += 1;
    ui.mouse(first_cell, MouseEventKind::Down(MouseButton::Left));
    ui.mouse(last_cell, MouseEventKind::Drag(MouseButton::Left));
    ui.mouse(last_cell, MouseEventKind::Up(MouseButton::Left));
    let table = copied.lock().unwrap().last().cloned().unwrap();
    assert!(
        ["Col", "Val", "ok", "42"]
            .into_iter()
            .all(|cell| table.contains(cell)),
        "{table:?}"
    );

    let (reply, mut result) = futures_channel::oneshot::channel();
    controller.send_interaction(InteractionRequest::Select {
        title: "Select destination".into(),
        options: vec!["First target".into(), "Second target".into()],
        reply,
    });
    ui.settle();
    assert!(
        ui.status()
            .iter()
            .any(|status| status.starts_with("state=blocked:kind=question:app=TestTerminal"))
    );
    ui.click(ui.find("Second target"));
    assert_eq!(result.try_recv().unwrap(), Some(Some(1)));

    let (reply, mut result) = futures_channel::oneshot::channel();
    controller.send_interaction(InteractionRequest::AskQuestion {
        prompt: QuestionPrompt {
            title: "Pick target".into(),
            question: "Which mode?".into(),
            options: vec![QuestionOption {
                label: "Local".into(),
                description: None,
            }],
            multi_select: false,
            allow_freeform: false,
        },
        reply,
    });
    ui.settle();
    ui.click(ui.find("Local"));
    ui.click(ui.find("Submit"));
    assert_eq!(
        result
            .try_recv()
            .unwrap()
            .flatten()
            .unwrap()
            .selected_indices,
        [0]
    );

    let (reply, mut result) = futures_channel::oneshot::channel();
    controller.send_interaction(InteractionRequest::ApprovePlan {
        title: "Migration Plan".into(),
        markdown: "# Steps\n- Migrate engine".into(),
        reply,
    });
    ui.settle();
    ui.click(ui.find("Approve plan"));
    assert_eq!(result.try_recv().unwrap(), Some(PlanDecision::Approve));

    harness.emit(TuiEvent::TurnEnded);
    ui.settle();
    ui.enter("/copy");
    assert!(
        copied
            .lock()
            .unwrap()
            .last()
            .is_some_and(|text| text.contains("Col") && text.contains("42")),
        "expected /copy to copy the last assistant response"
    );
    ui.send(Event::Paste("draft to clear".into()));
    assert!(ui.screen().contains("draft to clear"));
    ui.key(KeyCode::Char('c'), KeyModifiers::CONTROL);
    assert!(!ui.screen().contains("draft to clear"));
    ui.key(KeyCode::Char('c'), KeyModifiers::CONTROL);
    assert!(ui.screen().contains("Press Ctrl+C again to exit"));
    harness.emit(TuiEvent::TurnStarted);
    harness.emit(TuiEvent::AssistantMessageEnd {
        error: Some("Test turn failed".into()),
    });
    harness.emit(TuiEvent::TurnEnded);
    ui.settle();
    ui.stop();

    let statuses = ui.status();
    let states = statuses
        .iter()
        .map(|status| status.split(':').next().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(states.first(), Some(&"state=idle"));
    assert!(
        states
            .windows(3)
            .any(|states| states == ["state=working", "state=blocked", "state=working"]),
        "{statuses:?}"
    );
    assert_eq!(
        &states[states.len() - 4..],
        ["state=done", "state=working", "state=error", "state=clear"]
    );
    assert!(
        statuses
            .iter()
            .any(|status| status == "state=error:app=TestTerminal:msg=VGVzdCB0dXJuIGZhaWxlZA==")
    );
    assert!(
        statuses
            .iter()
            .any(|status| status.contains("state=working:app=TestTerminal:msg=ZXhlY19jb21tYW5k")),
        "{statuses:?}"
    );

    let mut silent = TestUi::start(TuiApp::new(
        Arc::new(StandaloneHarness::new()),
        TuiAppConfig {
            chrome: ChromeConfig {
                osc7501_enabled: false,
                ..Default::default()
            },
            labels: jimu_tui::app::Labels([("Switch theme".into(), "Cambiar tema".into())].into()),
            ..Default::default()
        },
    ));
    assert!(silent.screen().contains("Cambiar tema"));
    silent.stop();
    assert!(silent.status().is_empty());
}

#[cfg(feature = "jimu")]
#[test]
fn jimu_native_harness_approval_context_queue_and_wakeup_e2e() {
    let _terminal = UI_TEST
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    use jimu_agent::{AgentToolResult, ClosureTool};
    use jimu_ai::{
        ApiKind, AssistantBlock, AssistantMessage, AssistantMessageEvent as Ev, Model, StopReason,
        TextContent, ToolCall, ToolDefinition, Usage,
    };
    use jimu_kit::{BackgroundNotification, KitSession, KitSessionConfig, KitToolSpec};
    use jimu_testkit::FauxProvider;
    use jimu_tui::jimu::{JimuApprovalMiddleware, JimuHarness, JimuInteractionSink};
    use std::sync::atomic::{AtomicUsize, Ordering};

    let executions = Arc::new(AtomicUsize::new(0));
    let exec_counter = executions.clone();
    let write_tool = Arc::new(ClosureTool::new(
        ToolDefinition {
            name: "write".into(),
            description: "write file".into(),
            parameters: json!({"type": "object", "properties": {"path": {"type": "string"}}}),
        },
        move |_id, _args, _cancel, _update| {
            let counter = exec_counter.clone();
            Box::pin(async move {
                counter.fetch_add(1, Ordering::SeqCst);
                Ok(AgentToolResult::text("written ok"))
            })
        },
    ));

    let mk_done = |blocks: Vec<AssistantBlock>, stop: StopReason| Ev::Done {
        reason: stop,
        message: AssistantMessage {
            content: blocks,
            api: ApiKind::OpenaiResponses,
            provider: "mock".into(),
            model: "mock-model".into(),
            endpoint: None,
            response_id: None,
            thinking_level: None,
            usage: Usage {
                input: 400,
                output: 50,
                cache_read: 100,
                cache_write: 0,
                reasoning: None,
                total_tokens: 550,
                cost_total: 0.0,
                ..Usage::default()
            },
            stop_reason: stop,
            error_message: None,
            diagnostics: Vec::new(),
            duration_ms: None,
            timestamp: 1,
        },
    };

    let mut args = serde_json::Map::new();
    args.insert("path".into(), json!("secret.txt"));
    let call = ToolCall {
        id: "call-1".into(),
        name: "write".into(),
        arguments: args.clone(),
        item_id: None,
        thought_signature: None,
        namespace: None,
        arguments_error: None,
    };
    let call2 = ToolCall {
        id: "call-2".into(),
        ..call.clone()
    };

    let provider = Arc::new(FauxProvider::new());
    for turn in [
        // Turn 1: requests write (will be denied), then acknowledges denial.
        vec![mk_done(
            vec![AssistantBlock::ToolCall(call)],
            StopReason::ToolUse,
        )],
        vec![
            Ev::TextDelta {
                content_index: 0,
                delta: "denied noted".into(),
            },
            mk_done(
                vec![AssistantBlock::Text(TextContent::plain("denied noted"))],
                StopReason::Stop,
            ),
        ],
        // Turn 2: requests write (will be allowed), then confirms.
        vec![mk_done(
            vec![AssistantBlock::ToolCall(call2)],
            StopReason::ToolUse,
        )],
        vec![
            Ev::TextDelta {
                content_index: 0,
                delta: "saved!".into(),
            },
            mk_done(
                vec![AssistantBlock::Text(TextContent::plain("saved!"))],
                StopReason::Stop,
            ),
        ],
        // Turn 3 (background wakeup): responds to monitor event.
        vec![
            Ev::TextDelta {
                content_index: 0,
                delta: "background handled".into(),
            },
            mk_done(
                vec![AssistantBlock::Text(TextContent::plain(
                    "background handled",
                ))],
                StopReason::Stop,
            ),
        ],
        // Turn 4 (branched after double-Esc rewind): responds on alternate branch.
        vec![
            Ev::TextDelta {
                content_index: 0,
                delta: "alt branch reply".into(),
            },
            mk_done(
                vec![AssistantBlock::Text(TextContent::plain("alt branch reply"))],
                StopReason::Stop,
            ),
        ],
    ] {
        provider.enqueue_events(turn);
    }

    let mut model = Model::new("mock-model", "mock", ApiKind::OpenaiResponses, "");
    model.context_window = 10_000;

    let sink = JimuInteractionSink::new();
    let approval = JimuApprovalMiddleware::new(sink.clone(), |ctx| ctx.tool_call.name == "write");

    let mut kit_cfg = KitSessionConfig::new(model);
    kit_cfg.skill_discovery.include_user_skills = false;
    kit_cfg.tools.push(KitToolSpec::resident(write_tool));
    kit_cfg.middlewares.push(Arc::new(approval));

    let session = Arc::new(KitSession::new(provider, kit_cfg).unwrap());
    // Append a hidden meta message to prove it never leaks into the TUI transcript.
    session.append_meta("TOP_SECRET_SYSTEM_REMINDER");
    let harness = Arc::new(JimuHarness::with_interaction_sink(session.clone(), sink));
    let app = TuiApp::new(
        harness,
        TuiAppConfig {
            theme_kind: ThemeKind::Dark,
            directory: None,
            ..TuiAppConfig::default()
        },
    );
    let mut ui = TestUi::start(app);

    ui.enter("write once");
    assert!(ui.screen().contains("Tool approval"));
    assert!(ui.screen().contains("secret.txt"));
    assert!(
        ui.status()
            .iter()
            .any(|status| status.starts_with("state=blocked:kind=permission"))
    );
    ui.click(ui.find("Deny"));
    assert_eq!(executions.load(Ordering::SeqCst), 0);

    ui.enter("write again");
    ui.click(ui.find("Allow"));
    assert_eq!(executions.load(Ordering::SeqCst), 1);

    session.background_sender().send(BackgroundNotification {
        source_id: "mon-1".into(),
        kind: "monitor".into(),
        summary: "build green".into(),
        xml_payload: "<monitor_event>build green</monitor_event>".into(),
        timestamp_ms: 2,
    });
    ui.settle();
    let screen = ui.screen();
    assert!(!screen.contains("TOP_SECRET_SYSTEM_REMINDER"));
    assert!(screen.contains("denied noted"), "{screen}");
    assert!(screen.contains("saved!"), "{screen}");
    assert!(screen.contains("background handled"), "{screen}");

    // Double-Esc opens the Rewind panel; selecting "write again" rewinds before it,
    // refills the composer with "write again", and submitting creates a second branch.
    ui.key(KeyCode::Esc, KeyModifiers::NONE);
    ui.key(KeyCode::Esc, KeyModifiers::NONE);
    assert!(
        ui.screen().contains("Rewind conversation"),
        "{}",
        ui.screen()
    );
    ui.click(ui.find("[you] write again"));
    assert!(ui.screen().contains("write again"), "{}", ui.screen());
    assert!(!ui.screen().contains("saved!"), "{}", ui.screen());
    ui.send(Event::Paste(" v2".into()));
    ui.key(KeyCode::Enter, KeyModifiers::NONE);
    assert!(ui.screen().contains("alt branch reply"), "{}", ui.screen());

    // Now the session has two branches: /tree renders the indented tree view.
    ui.enter("/tree");
    let tree_screen = ui.screen();
    assert!(
        tree_screen.contains("Session tree")
            && (tree_screen.contains("├─") || tree_screen.contains("└─")),
        "{tree_screen}"
    );
    ui.key(KeyCode::Esc, KeyModifiers::NONE);

    let context = session.context_usage().expect("native context usage");
    let used = context.tokens.unwrap_or(context.estimated_tokens);
    let pct = ((used as f64 / f64::from(context.context_window)) * 100.0)
        .round()
        .clamp(0.0, 999.0) as u64;
    assert!(ui.screen().contains(&format!("{pct}%")), "{}", ui.screen());
    ui.stop();
    assert_eq!(ui.status().last().map(String::as_str), Some("state=clear"));
}

#[cfg(feature = "jimu")]
#[test]
fn slash_paths_skills_and_highlight_e2e() {
    let _terminal = UI_TEST
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    struct TempDirGuard(std::path::PathBuf);
    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let ws_path = std::env::temp_dir().join(format!("jimu-tui-slash-e2e-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&ws_path);
    let _ws_guard = TempDirGuard(ws_path.clone());
    let skill_dir = ws_path.join(".agents/skills/review");
    std::fs::create_dir_all(&skill_dir).unwrap();
    std::fs::write(
        skill_dir.join("SKILL.md"),
        "---\nname: review\ndescription: Review a target file\n---\nReview target: $ARGUMENTS\n",
    )
    .unwrap();

    type CapturedTurn = (String, Vec<String>);
    let submitted = Arc::new(Mutex::new(Vec::<CapturedTurn>::new()));
    let submitted_clone = Arc::clone(&submitted);

    struct CaptureProvider(Arc<Mutex<Vec<CapturedTurn>>>);
    impl jimu_ai::StreamProvider for CaptureProvider {
        fn stream(
            &self,
            model: &jimu_ai::Model,
            context: &jimu_ai::TranscriptContext,
            _options: jimu_ai::SimpleStreamOptions,
        ) -> jimu_ai::AssistantEventStream {
            let text_of = |u: &jimu_ai::UserMessage| {
                u.content
                    .iter()
                    .filter_map(|p| match p {
                        jimu_ai::ContentPart::Text(t) => Some(t.text.as_str()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("\n")
            };
            let last_user = context
                .messages
                .iter()
                .rev()
                .find_map(|m| match m {
                    jimu_ai::Message::User(u) if !u.is_meta => Some(text_of(u)),
                    _ => None,
                })
                .unwrap_or_default();
            let meta_msgs = context
                .messages
                .iter()
                .filter_map(|m| match m {
                    jimu_ai::Message::User(u) if u.is_meta => Some(text_of(u)),
                    _ => None,
                })
                .collect();
            self.0.lock().unwrap().push((last_user, meta_msgs));
            let msg = jimu_ai::AssistantMessage {
                content: vec![jimu_ai::AssistantBlock::Text(jimu_ai::TextContent::plain(
                    "ack",
                ))],
                api: model.api.clone(),
                provider: model.provider.clone(),
                model: model.id.clone(),
                endpoint: None,
                response_id: None,
                thinking_level: None,
                usage: jimu_ai::Usage::default(),
                stop_reason: jimu_ai::StopReason::Stop,
                error_message: None,
                diagnostics: Vec::new(),
                timestamp: 1,
                duration_ms: None,
            };
            Box::pin(futures_util::stream::iter([
                jimu_ai::AssistantMessageEvent::Start {
                    partial: msg.clone(),
                },
                jimu_ai::AssistantMessageEvent::Done {
                    reason: jimu_ai::StopReason::Stop,
                    message: msg,
                },
            ]))
        }
    }

    let model_a = jimu_ai::Model::new(
        "alpha-pro",
        "magpie",
        jimu_ai::ApiKind::OpenaiCompletions,
        "http://127.0.0.1:1/v1",
    );
    let model_b = jimu_ai::Model::new(
        "beta-coder",
        "magpie",
        jimu_ai::ApiKind::OpenaiCompletions,
        "http://127.0.0.1:1/v1",
    );
    let mut kit = jimu_kit::KitSessionConfig::new(model_a.clone());
    kit.cwd = Some(ws_path.to_string_lossy().into_owned());
    kit.skill_discovery = jimu_kit::SkillDiscoveryConfig {
        cwd: Some(ws_path.clone()),
        include_user_skills: false,
        ..Default::default()
    };
    let session = Arc::new(
        jimu_kit::KitSession::new(Arc::new(CaptureProvider(submitted_clone)), kit).unwrap(),
    );
    let saved_model = Arc::new(Mutex::new(None::<String>));
    let saved_effort = Arc::new(Mutex::new(None::<jimu_ai::ThinkingLevel>));
    let saved_model_cb = Arc::clone(&saved_model);
    let saved_effort_cb = Arc::clone(&saved_effort);
    let harness = Arc::new(
        jimu_tui::jimu::JimuHarness::new(Arc::clone(&session))
            .with_models(vec![model_a, model_b])
            .with_on_model_change(Arc::new(move |m| {
                *saved_model_cb.lock().unwrap() = Some(format!("{}/{}", m.provider, m.id));
            }))
            .with_on_thinking_change(Arc::new(move |lvl| {
                *saved_effort_cb.lock().unwrap() = Some(lvl);
            })),
    );
    let app = TuiApp::new(
        harness,
        TuiAppConfig {
            theme_kind: ThemeKind::Dark,
            directory: Some(ws_path.clone()),
            ..TuiAppConfig::default()
        },
    );
    let mut ui = TestUi::start(app);

    // 1. Leading space + pasted absolute path passes through (never Unknown command).
    ui.enter(" /Users/example/demo.png");
    // 2. Column-0 pasted absolute path and existing `/tmp` pass through too.
    ui.enter("/Users/example/demo.png");
    ui.enter("/tmp");
    assert!(
        !ui.screen().contains("Unknown command"),
        "paths should never trigger Unknown command: {}",
        ui.screen()
    );

    // 3. Genuine typo triggers Unknown command with edit-distance suggestion.
    ui.enter("/compcat");
    let screen = ui.screen();
    assert!(
        screen.contains("Unknown command") && screen.contains("Did you mean /compact?"),
        "expected typo suggestion: {screen}"
    );

    // 4. Typing `/review` highlights the slash token in the composer with `accent_skill`.
    for ch in "/review".chars() {
        ui.key(KeyCode::Char(ch), KeyModifiers::NONE);
    }
    let pos = ui.find("/review");
    let accent = jimu_tui::engine::theme::Theme::dark().accent_skill;
    assert_eq!(
        ui.frame.borrow()[pos].fg,
        accent,
        "expected /review token to be highlighted with accent_skill"
    );

    // 5. Submitting `/review src/main.rs` passes the raw user text through while `jimu-kit`
    // expands SKILL.md with `$ARGUMENTS` in a hidden `is_meta = true` message for the model.
    ui.send(Event::Paste(" src/main.rs".into()));
    ui.key(KeyCode::Enter, KeyModifiers::NONE);

    let sent = submitted.lock().unwrap();
    assert_eq!(sent.len(), 4, "sent={sent:?}");
    assert_eq!(sent[0].0, " /Users/example/demo.png");
    assert_eq!(sent[1].0, "/Users/example/demo.png");
    assert_eq!(sent[2].0, "/tmp");
    assert_eq!(
        sent[3].0, "/review src/main.rs",
        "non-meta user message should preserve raw invocation"
    );
    assert!(
        sent[3].1.iter().any(|meta| {
            meta.contains("<skill name=\"review\"") && meta.contains("Review target: src/main.rs")
        }),
        "expected expanded skill body in hidden meta message: {:?}",
        sent[3].1
    );
    assert!(
        ui.screen().contains("/review src/main.rs"),
        "expected raw /review invocation in transcript: {}",
        ui.screen()
    );
    assert!(
        !ui.screen().contains("Review target: src/main.rs"),
        "expanded SKILL.md body should not flood the user bubble"
    );
    let restored = jimu_tui::jimu::JimuHarness::new(Arc::clone(&session)).initial_history();
    assert!(
        restored.iter().any(|h| matches!(
            h,
            jimu_tui::harness::HistoryMessage::User { text, .. } if text == "/review src/main.rs"
        )),
        "replayed history must keep raw /review invocation: {restored:?}"
    );
    assert!(
        !restored.iter().any(|h| matches!(
            h,
            jimu_tui::harness::HistoryMessage::User { text, .. } if text.contains("Review target:")
        )),
        "replayed history must never leak expanded SKILL.md body: {restored:?}"
    );

    // 6. Inline argument autocomplete works for `/model ` and `/effort `.
    for ch in "/model beta".chars() {
        ui.key(KeyCode::Char(ch), KeyModifiers::NONE);
    }
    assert!(
        ui.screen().contains("magpie/beta-coder"),
        "expected inline model completion: {}",
        ui.screen()
    );
    ui.key(KeyCode::Char('c'), KeyModifiers::CONTROL);
    for ch in "/effort hi".chars() {
        ui.key(KeyCode::Char(ch), KeyModifiers::NONE);
    }
    assert!(
        ui.screen().contains("high"),
        "expected inline effort completion: {}",
        ui.screen()
    );
    ui.key(KeyCode::Char('c'), KeyModifiers::CONTROL);

    // 7. Combined Model + Effort modal: Down selects beta-coder, Right steps effort from off -> medium,
    // Enter applies both and fires persistence callbacks.
    ui.enter("/model");
    let modal_screen = ui.screen();
    assert!(
        modal_screen.contains("alpha-pro")
            && modal_screen.contains("beta-coder")
            && modal_screen.contains("Effort")
            && modal_screen.contains("medium"),
        "expected combined model + effort slider modal: {modal_screen}"
    );
    ui.key(KeyCode::Down, KeyModifiers::NONE);
    ui.key(KeyCode::Right, KeyModifiers::NONE);
    ui.key(KeyCode::Right, KeyModifiers::NONE);
    ui.key(KeyCode::Enter, KeyModifiers::NONE);

    assert_eq!(session.model().id, "beta-coder");
    assert_eq!(session.thinking_level(), jimu_ai::ThinkingLevel::Medium);
    assert_eq!(
        saved_model.lock().unwrap().as_deref(),
        Some("magpie/beta-coder")
    );
    assert_eq!(
        *saved_effort.lock().unwrap(),
        Some(jimu_ai::ThinkingLevel::Medium)
    );
    ui.stop();
}

#[cfg(feature = "jimu")]
#[test]
fn branched_session_tree_stays_compact_and_focuses_active_leaf_e2e() {
    use jimu_ai::{
        ApiKind, AssistantBlock, AssistantMessage, AssistantMessageEvent as Ev, Model, StopReason,
        TextContent, Usage,
    };
    use jimu_kit::{KitSession, KitSessionConfig};
    use jimu_testkit::FauxProvider;
    use jimu_tui::{
        app::{ScreenMode, TuiApp, TuiAppConfig},
        engine::theme::ThemeKind,
        harness::{RewindCap, RewindFilter, TuiHarness},
        jimu::JimuHarness,
    };
    use std::sync::Arc;

    let provider = Arc::new(FauxProvider::new());
    let mk_reply = |text: &str| {
        let msg = AssistantMessage {
            content: vec![AssistantBlock::Text(TextContent::plain(text))],
            api: ApiKind::OpenaiResponses,
            provider: "mock".into(),
            model: "mock-model".into(),
            endpoint: None,
            response_id: None,
            thinking_level: None,
            usage: Usage::default(),
            stop_reason: StopReason::Stop,
            error_message: None,
            diagnostics: Vec::new(),
            duration_ms: None,
            timestamp: 1,
        };
        vec![
            Ev::TextDelta {
                content_index: 0,
                delta: text.into(),
            },
            Ev::Done {
                reason: StopReason::Stop,
                message: msg,
            },
        ]
    };
    for reply in [
        "reply-1",
        "reply-2",
        "branch-old-reply",
        "branch-new-1",
        "branch-new-2",
    ] {
        provider.enqueue_events(mk_reply(reply));
    }

    let model = Model::new("mock-model", "mock", ApiKind::OpenaiResponses, "");
    let mut cfg = KitSessionConfig::new(model);
    cfg.skill_discovery.include_user_skills = false;
    let session = Arc::new(KitSession::new(provider, cfg).expect("session"));
    let harness = Arc::new(JimuHarness::new(Arc::clone(&session)));

    let app = TuiApp::new(
        harness.clone(),
        TuiAppConfig {
            screen_mode: ScreenMode::Fullscreen,
            theme_kind: ThemeKind::Dark,
            directory: None,
            ..Default::default()
        },
    );
    let mut ui = TestUi::start(app);

    // Build 3 linear turns, then rewind to turn 3 ("branch-old") and create a 2-turn active branch.
    ui.enter("turn-1");
    ui.enter("turn-2");
    ui.enter("branch-old");
    assert!(ui.screen().contains("branch-old-reply"), "{}", ui.screen());

    // Double-Esc opens linear rewind; click "branch-old" to fork from reply-2.
    ui.key(KeyCode::Esc, KeyModifiers::NONE);
    ui.key(KeyCode::Esc, KeyModifiers::NONE);
    assert!(
        ui.screen().contains("Rewind conversation"),
        "{}",
        ui.screen()
    );
    ui.click(ui.find("[you] branch-old"));
    // Replace composer draft with new active branch turns.
    ui.key(KeyCode::Char('c'), KeyModifiers::CONTROL);
    ui.enter("branch-new-turn1");
    assert!(ui.screen().contains("branch-new-1"), "{}", ui.screen());
    ui.enter("branch-new-turn2");
    assert!(ui.screen().contains("branch-new-2"), "{}", ui.screen());

    // Default rewind list shows user messages only with compact tree layout:
    // shared trunk stays at column 0, active branch sorts first, and active user leaf gets `●`.
    let user_points = harness.list_rewind_points();
    let user_projected: Vec<(&str, &str, bool, bool)> = user_points
        .iter()
        .map(|p| {
            (
                p.tree_prefix.as_str(),
                p.label.as_str(),
                p.is_active_branch,
                p.is_current_leaf,
            )
        })
        .collect();
    assert_eq!(
        user_projected,
        vec![
            ("", "turn-1", true, false),
            ("", "turn-2", true, false),
            ("├─ ", "branch-new-turn1", true, false),
            ("│  ", "branch-new-turn2", true, true),
            ("└─ ", "branch-old", false, false),
        ]
    );

    // Default `/tree` hides AI replies and focuses the active user leaf (`branch-new-turn2`).
    ui.enter("/tree");
    let user_tree_screen = ui.screen();
    assert!(
        user_tree_screen.contains("Session tree")
            && user_tree_screen.contains("├─ • [you] branch-new-turn1")
            && user_tree_screen.contains("│  ● [you] branch-new-turn2")
            && user_tree_screen.contains("└─   [you] branch-old")
            && !user_tree_screen.contains("[ai]"),
        "{user_tree_screen}"
    );
    ui.key(KeyCode::Esc, KeyModifiers::NONE);

    // Full mode (`RewindFilter::All` / `/tree all`) expands AI replies (and tool calls).
    let all_points = harness.list_rewind_points_filtered(RewindFilter::All);
    let all_projected: Vec<(&str, &str, bool, bool)> = all_points
        .iter()
        .map(|p| {
            (
                p.tree_prefix.as_str(),
                p.label.as_str(),
                p.is_active_branch,
                p.is_current_leaf,
            )
        })
        .collect();
    assert_eq!(
        all_projected,
        vec![
            ("", "turn-1", true, false),
            ("", "reply-1", true, false),
            ("", "turn-2", true, false),
            ("", "reply-2", true, false),
            ("├─ ", "branch-new-turn1", true, false),
            ("│  ", "branch-new-1", true, false),
            ("│  ", "branch-new-turn2", true, false),
            ("│  ", "branch-new-2", true, true),
            ("└─ ", "branch-old", false, false),
            ("   ", "branch-old-reply", false, false),
        ]
    );

    // Open `/tree all` and verify full visual layout + default selection lands on the AI leaf.
    ui.enter("/tree all");
    let tree_screen = ui.screen();
    assert!(
        tree_screen.contains("Session tree")
            && tree_screen.contains("├─ • [you] branch-new-turn1")
            && tree_screen.contains("│  ● [ai] branch-new-2")
            && tree_screen.contains("└─   [you] branch-old"),
        "{tree_screen}"
    );
    // Pressing Enter immediately keeps the current leaf (`branch-new-2`) active.
    let leaf_before = session.leaf_id();
    ui.key(KeyCode::Enter, KeyModifiers::NONE);
    assert_eq!(session.leaf_id(), leaf_before);
    assert!(harness.capabilities().rewind.is_some());
    ui.stop();
}

#[cfg(feature = "jimu")]
#[test]
fn new_session_while_turn_running_resets_tui_to_idle_e2e() {
    use jimu_ai::{
        ApiKind, AssistantBlock, AssistantEventStream, AssistantMessage,
        AssistantMessageEvent as Ev, Model, SimpleStreamOptions, StopReason, StreamProvider,
        TextContent, TranscriptContext, Usage,
    };
    use jimu_kit::{KitSession, KitSessionConfig};
    use jimu_tui::{
        app::{ScreenMode, TuiApp, TuiAppConfig},
        engine::theme::ThemeKind,
        harness::{BoxFuture, SessionOption},
        jimu::{JimuHarness, JimuSessionController},
    };
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    struct BlockingFirstProvider {
        calls: AtomicUsize,
    }

    impl StreamProvider for BlockingFirstProvider {
        fn stream(
            &self,
            _model: &Model,
            _context: &TranscriptContext,
            options: SimpleStreamOptions,
        ) -> AssistantEventStream {
            let call = self.calls.fetch_add(1, Ordering::SeqCst);
            let cancel = options.cancel;
            if call == 0 {
                let s = futures_util::stream::unfold(Some(cancel), |state| async move {
                    let cancel = state?;
                    cancel.cancelled().await;
                    let msg = AssistantMessage {
                        content: Vec::new(),
                        api: ApiKind::OpenaiResponses,
                        provider: "mock".into(),
                        model: "mock-model".into(),
                        endpoint: None,
                        response_id: None,
                        thinking_level: None,
                        usage: Usage::default(),
                        stop_reason: StopReason::Aborted,
                        error_message: Some("aborted".into()),
                        diagnostics: Vec::new(),
                        duration_ms: None,
                        timestamp: 1,
                    };
                    Some((
                        Ev::Error {
                            reason: StopReason::Aborted,
                            error: msg,
                        },
                        None,
                    ))
                });
                Box::pin(s)
            } else {
                let msg = AssistantMessage {
                    content: vec![AssistantBlock::Text(TextContent::plain("fresh-reply"))],
                    api: ApiKind::OpenaiResponses,
                    provider: "mock".into(),
                    model: "mock-model".into(),
                    endpoint: None,
                    response_id: None,
                    thinking_level: None,
                    usage: Usage::default(),
                    stop_reason: StopReason::Stop,
                    error_message: None,
                    diagnostics: Vec::new(),
                    duration_ms: None,
                    timestamp: 2,
                };
                Box::pin(futures_util::stream::iter(vec![
                    Ev::TextDelta {
                        content_index: 0,
                        delta: "fresh-reply".into(),
                    },
                    Ev::Done {
                        reason: StopReason::Stop,
                        message: msg,
                    },
                ]))
            }
        }
    }

    struct SwapController {
        provider: Arc<BlockingFirstProvider>,
        current_id: Mutex<String>,
    }

    impl JimuSessionController for SwapController {
        fn current_session_id(&self) -> Option<String> {
            Some(self.current_id.lock().unwrap().clone())
        }

        fn list_sessions(&self) -> BoxFuture<'_, Result<Vec<SessionOption>, String>> {
            Box::pin(async { Ok(Vec::new()) })
        }

        fn open_session(&self, _id: &str) -> BoxFuture<'_, Result<Arc<KitSession>, String>> {
            Box::pin(async { Err("unused".into()) })
        }

        fn create_session(&self) -> BoxFuture<'_, Result<Arc<KitSession>, String>> {
            let provider = Arc::clone(&self.provider);
            Box::pin(async move {
                let model = Model::new("mock-model", "mock", ApiKind::OpenaiResponses, "");
                let mut cfg = KitSessionConfig::new(model);
                cfg.skill_discovery.include_user_skills = false;
                let next = Arc::new(KitSession::new(provider, cfg).map_err(|e| e.to_string())?);
                *self.current_id.lock().unwrap() = next.session_id();
                Ok(next)
            })
        }
    }

    let provider = Arc::new(BlockingFirstProvider {
        calls: AtomicUsize::new(0),
    });
    let model = Model::new("mock-model", "mock", ApiKind::OpenaiResponses, "");
    let mut cfg = KitSessionConfig::new(model);
    cfg.skill_discovery.include_user_skills = false;
    let session = Arc::new(KitSession::new(provider.clone(), cfg).expect("session"));
    let controller = Arc::new(SwapController {
        provider: Arc::clone(&provider),
        current_id: Mutex::new(session.session_id()),
    });
    let harness = Arc::new(JimuHarness::new(session).with_session_controller(controller));

    let app = TuiApp::new(
        harness,
        TuiAppConfig {
            screen_mode: ScreenMode::Fullscreen,
            theme_kind: ThemeKind::Dark,
            directory: None,
            ..Default::default()
        },
    );
    let mut ui = TestUi::start(app);

    // Submit Turn 1 — stays in flight (Working) waiting on BlockingFirstProvider.
    ui.enter("old-turn");
    assert_eq!(provider.calls.load(Ordering::SeqCst), 1);

    // Run `/new` while Turn 1 is running: must abort old turn, replace session, and reset to idle.
    ui.enter("/new");

    // First input on the new session must immediately start a foreground turn (NOT queue as `#1`).
    ui.enter("fresh-turn");
    let screen = ui.screen();
    assert_eq!(
        provider.calls.load(Ordering::SeqCst),
        2,
        "new session's first input must fire immediately as foreground turn; screen:\n{screen}"
    );
    assert!(
        screen.contains("fresh-reply"),
        "expected fresh-reply on screen:\n{screen}"
    );
    ui.stop();
}

#[cfg(feature = "clipboard-image")]
#[test]
fn image_path_paste_creates_chip_and_preserves_placeholder_in_transcript_e2e() {
    let _terminal = UI_TEST
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);

    struct ImageCaptureHarness {
        tx: Mutex<Option<mpsc::UnboundedSender<TuiEvent>>>,
        received: Mutex<Vec<UserInput>>,
    }

    impl TuiHarness for ImageCaptureHarness {
        fn submit(&self, input: UserInput) -> BoxFuture<'_, Result<(), String>> {
            Box::pin(async move {
                let text = input.text.clone();
                self.received.lock().unwrap().push(input);
                if let Some(tx) = self.tx.lock().unwrap().as_ref() {
                    let _ = tx.unbounded_send(TuiEvent::TurnStarted);
                    let _ = tx.unbounded_send(TuiEvent::UserMessage {
                        id: None,
                        text,
                        steered: false,
                    });
                    let _ = tx.unbounded_send(TuiEvent::TextDelta {
                        block_index: 0,
                        delta: "got image".into(),
                    });
                    let _ = tx.unbounded_send(TuiEvent::AssistantMessageEnd { error: None });
                    let _ = tx.unbounded_send(TuiEvent::TurnEnded);
                }
                Ok(())
            })
        }

        fn subscribe(&self) -> BoxEventStream {
            let (tx, rx) = mpsc::unbounded();
            *self.tx.lock().unwrap() = Some(tx);
            Box::pin(rx)
        }

        fn abort(&self) -> BoxFuture<'_, ()> {
            Box::pin(async {})
        }
    }

    let tmp = std::env::temp_dir().join(format!("jimu-tui-img-paste-{} dir", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();
    let png_path = tmp.join("sample shot.png");
    let img = image::RgbaImage::from_pixel(16, 16, image::Rgba([40, 120, 220, 255]));
    img.save(&png_path).unwrap();

    let harness = Arc::new(ImageCaptureHarness {
        tx: Mutex::new(None),
        received: Mutex::new(Vec::new()),
    });
    let app = TuiApp::new(
        harness.clone(),
        TuiAppConfig {
            screen_mode: ScreenMode::Fullscreen,
            theme_kind: ThemeKind::Dark,
            directory: Some(tmp.clone()),
            ..Default::default()
        },
    );
    let mut ui = TestUi::start(app);

    // 1. Pasting a quoted local image path inserts an atomic `[Image #1]` chip into the prompt.
    let quoted = format!("'{}'", png_path.display());
    ui.send(Event::Paste(quoted));
    assert!(
        ui.screen().contains("Image #1"),
        "prompt must show [Image #1] chip after path paste:\n{}",
        ui.screen()
    );

    // 2. Append user text and submit: model receives clean text + image bytes, while transcript keeps `[Image #1]`.
    ui.send(Event::Paste("inspect button".into()));
    ui.key(KeyCode::Enter, KeyModifiers::NONE);
    {
        let received = harness.received.lock().unwrap();
        assert_eq!(received.len(), 1);
        assert_eq!(received[0].text.trim(), "inspect button");
        assert!(!received[0].text.contains("[Image #1]"));
        assert_eq!(received[0].images.len(), 1);
        assert_eq!(received[0].images[0].mime_type, "image/png");
    }
    let screen = ui.screen();
    assert!(
        screen.contains("[Image #1]") && screen.contains("inspect button"),
        "transcript bubble must keep [Image #1] alongside user text:\n{screen}"
    );

    // 3. Image-only submission via `file://` URI keeps `[Image #1]` in the transcript (no blank bubble).
    let file_uri = url::Url::from_file_path(&png_path).unwrap().to_string();
    ui.send(Event::Paste(file_uri));
    ui.key(KeyCode::Enter, KeyModifiers::NONE);
    {
        let received = harness.received.lock().unwrap();
        assert_eq!(received.len(), 2);
        assert!(received[1].text.trim().is_empty());
        assert_eq!(received[1].images.len(), 1);
    }
    assert!(
        ui.screen().contains("[Image #1]"),
        "image-only message must still display [Image #1] in transcript:\n{}",
        ui.screen()
    );

    ui.stop();
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn default_chrome_hides_header_and_supports_custom_status_and_above_prompt_e2e() {
    use jimu_tui::harness::{
        ChromeSlots, ChromeState, PermissionModeCap, PermissionModeOption, SessionOption,
        SessionPickerCap,
    };
    use ratatui::style::Style;
    use ratatui::text::{Line, Span};

    let _terminal = UI_TEST
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);

    struct StatusHarness {
        tx: Mutex<Option<mpsc::UnboundedSender<TuiEvent>>>,
        effort: Mutex<String>,
        perm: Mutex<String>,
    }

    impl ContextMeterCap for StatusHarness {
        fn context_usage(&self) -> Option<ContextMeterSnapshot> {
            Some(ContextMeterSnapshot {
                tokens: Some(23_000),
                estimated_tokens: 23_000,
                context_window: 300_000,
                percent: Some(7.6),
                compaction_threshold: Some(240_000),
            })
        }
    }

    impl ModelPickerCap for StatusHarness {
        fn current_model(&self) -> ModelOption {
            ModelOption {
                id: "opus-4".into(),
                name: "opus-4".into(),
                provider: "mock".into(),
                supports_thinking: true,
            }
        }
        fn available_models(&self) -> Vec<ModelOption> {
            vec![self.current_model()]
        }
        fn set_model(&self, _: &str) -> BoxFuture<'_, Result<(), String>> {
            Box::pin(async { Ok(()) })
        }
        fn thinking_levels(&self) -> Vec<String> {
            vec!["low".into(), "high".into()]
        }
        fn current_thinking_level(&self) -> Option<String> {
            Some(self.effort.lock().unwrap().clone())
        }
        fn set_thinking_level(&self, level: &str) -> BoxFuture<'_, Result<(), String>> {
            let level = level.to_owned();
            Box::pin(async move {
                *self.effort.lock().unwrap() = level;
                Ok(())
            })
        }
        fn fast_mode(&self) -> bool {
            true
        }
    }

    impl PermissionModeCap for StatusHarness {
        fn current_mode(&self) -> String {
            self.perm.lock().unwrap().clone()
        }
        fn available_modes(&self) -> Vec<PermissionModeOption> {
            vec![PermissionModeOption {
                id: "bypassPermissions".into(),
                description: "Bypass".into(),
            }]
        }
        fn set_mode(&self, mode: &str) -> Result<(), String> {
            *self.perm.lock().unwrap() = mode.to_owned();
            Ok(())
        }
    }

    impl SessionPickerCap for StatusHarness {
        fn current_session_id(&self) -> Option<String> {
            Some("sess-42".into())
        }
        fn list_sessions(&self) -> BoxFuture<'_, Result<Vec<SessionOption>, String>> {
            Box::pin(async { Ok(Vec::new()) })
        }
        fn switch_session(&self, _: &str) -> BoxFuture<'_, Result<(), String>> {
            Box::pin(async { Ok(()) })
        }
        fn new_session(&self) -> BoxFuture<'_, Result<(), String>> {
            Box::pin(async { Ok(()) })
        }
    }

    impl TuiHarness for StatusHarness {
        fn submit(&self, input: UserInput) -> BoxFuture<'_, Result<(), String>> {
            Box::pin(async move {
                if let Some(tx) = self.tx.lock().unwrap().as_ref() {
                    let _ = tx.unbounded_send(TuiEvent::TurnStarted);
                    let _ = tx.unbounded_send(TuiEvent::UserMessage {
                        id: None,
                        text: input.text,
                        steered: false,
                    });
                    let _ = tx.unbounded_send(TuiEvent::TextDelta {
                        block_index: 0,
                        delta: "ack".into(),
                    });
                    let _ = tx.unbounded_send(TuiEvent::AssistantMessageEnd { error: None });
                    let _ = tx.unbounded_send(TuiEvent::TurnEnded);
                }
                Ok(())
            })
        }
        fn subscribe(&self) -> BoxEventStream {
            let (tx, rx) = mpsc::unbounded();
            *self.tx.lock().unwrap() = Some(tx);
            Box::pin(rx)
        }
        fn abort(&self) -> BoxFuture<'_, ()> {
            Box::pin(async {})
        }
        fn capabilities(&self) -> HarnessCapabilities<'_> {
            HarnessCapabilities {
                context_meter: Some(self),
                model_picker: Some(self),
                permission_mode: Some(self),
                session_picker: Some(self),
                ..Default::default()
            }
        }
    }

    // Part 1: default ChromeConfig hides top header and renders restrained bottom status line.
    let harness = Arc::new(StatusHarness {
        tx: Mutex::new(None),
        effort: Mutex::new("high".into()),
        perm: Mutex::new("bypassPermissions".into()),
    });
    assert!(!ChromeConfig::default().show_header);
    let app = TuiApp::new(
        harness.clone(),
        TuiAppConfig {
            screen_mode: ScreenMode::Fullscreen,
            theme_kind: ThemeKind::Dark,
            directory: Some(std::path::PathBuf::from("/tmp/demo-project")),
            chrome: ChromeConfig {
                app_name: Some("HiddenTitle".into()),
                ..Default::default()
            },
            ..Default::default()
        },
    );
    let mut ui = TestUi::start(app);
    ui.enter("hello");
    ui.enter("/effort low");
    let screen = ui.screen();
    let lines: Vec<&str> = screen.lines().collect();
    let top_row = lines.first().copied().unwrap_or_default();
    assert!(
        !top_row.contains("HiddenTitle") && !top_row.contains("Theme"),
        "default show_header=false must not paint legacy top bar:\n{screen}"
    );
    assert!(
        !screen.contains("Effort: low"),
        "switching effort must not clutter transcript with Effort notice:\n{screen}"
    );
    let bottom_row = lines.last().copied().unwrap_or_default();
    assert!(
        bottom_row.contains("opus-4 low")
            && bottom_row.contains("fast")
            && bottom_row.contains("demo-project")
            && bottom_row.contains("8%")
            && bottom_row.contains("● yolo")
            && !bottom_row.contains("bypassPermissions"),
        "default bottom status bar missing expected items: {bottom_row:?}\nfull:\n{screen}"
    );
    assert!(
        !bottom_row.contains('·'),
        "status bar must never join items with middle dot `·`: {bottom_row:?}"
    );
    ui.stop();

    // Part 2: custom ChromeSlots overrides `status_line`, adds `above_prompt`, and inspects extended `ChromeState`.
    struct CustomSlots;
    impl ChromeSlots for CustomSlots {
        fn above_prompt(&self, state: &ChromeState<'_>) -> Vec<Line<'static>> {
            vec![Line::from(format!(
                "ABOVE_BAR sess={} perm={}",
                state.session_id.unwrap_or("-"),
                state.permission_mode.unwrap_or("-")
            ))]
        }
        fn status_line(&self, state: &ChromeState<'_>) -> Option<Vec<Line<'static>>> {
            Some(vec![Line::from(Span::styled(
                format!(
                    "CUSTOM_STATUS effort={} fast={}",
                    state.effort.unwrap_or("-"),
                    state.fast_mode
                ),
                Style::default().fg(state.theme.text_primary),
            ))])
        }
    }

    let app2 = TuiApp::new(
        harness,
        TuiAppConfig {
            screen_mode: ScreenMode::Fullscreen,
            theme_kind: ThemeKind::Dark,
            directory: Some(std::path::PathBuf::from("/tmp/demo-project")),
            chrome: ChromeConfig {
                slots: Arc::new(CustomSlots),
                ..Default::default()
            },
            ..Default::default()
        },
    );
    let mut ui2 = TestUi::start(app2);
    ui2.enter("hi");
    let screen2 = ui2.screen();
    assert!(
        screen2.contains("ABOVE_BAR sess=sess-42 perm=bypassPermissions"),
        "above_prompt slot did not render:\n{screen2}"
    );
    assert!(
        screen2.contains("CUSTOM_STATUS effort=low fast=true"),
        "custom status_line did not override default:\n{screen2}"
    );
    assert!(
        !screen2.contains("23K/300K (8%)"),
        "default status_line should be replaced when custom returns Some:\n{screen2}"
    );
    ui2.stop();
}

#[test]
fn theme_overrides_and_component_decoration_hooks_e2e() {
    use jimu_tui::{
        engine::theme::{Theme, ThemeOverrides, cache as theme_cache},
        harness::{ChromeSlots, SurfaceDecoration, ToolRowView},
    };
    use ratatui::{
        style::{Color, Style},
        text::{Line, Span},
    };
    use std::collections::BTreeMap;

    let _terminal = UI_TEST
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);

    struct ModSlots;
    impl ChromeSlots for ModSlots {
        fn decorate_user_message(
            &self,
            _text: &str,
            _image_count: usize,
            _width: u16,
            _theme: &Theme,
        ) -> Option<SurfaceDecoration> {
            Some(SurfaceDecoration {
                prefix_lines: vec![Line::from(Span::styled(
                    "┌─ USER_MOD_TOP",
                    Style::default().fg(Color::Cyan),
                ))],
                suffix_lines: vec![Line::from("└─ USER_MOD_BOT")],
                left_border: Some(Color::Cyan),
                replace: None,
            })
        }

        fn decorate_tool_row(
            &self,
            row: &ToolRowView<'_>,
            _theme: &Theme,
        ) -> Option<SurfaceDecoration> {
            Some(SurfaceDecoration {
                prefix_lines: vec![Line::from(format!("TOOL_DECO {}", row.name))],
                suffix_lines: Vec::new(),
                left_border: Some(Color::Magenta),
                replace: None,
            })
        }
    }

    // 1. Verify `Theme::with_overrides` parses `#rrggbb`, `#rgb`, and ANSI color names accurately.
    let mut colors = BTreeMap::new();
    colors.insert("bg_base".into(), "#102030".into());
    colors.insert("accent_primary".into(), "#f0a".into());
    colors.insert("accent_error".into(), "bright_red".into());
    let custom_ov = ThemeOverrides {
        base: Some("dark".into()),
        colors,
    };
    let derived = Theme::dark().with_overrides(&custom_ov);
    assert_eq!(
        derived.accent_error,
        jimu_tui::engine::theme::quantize(Color::LightRed)
    );
    assert_eq!(
        derived.bg_base,
        jimu_tui::engine::theme::quantize(Color::Rgb(0x10, 0x20, 0x30))
    );
    assert_eq!(
        derived.accent_user,
        jimu_tui::engine::theme::quantize(Color::Rgb(0xff, 0x00, 0xaa))
    );

    // 2. Inject custom theme + component decoration hooks into live TuiApp and test `/theme <custom>` + `SetThemeOverrides`.
    let mut custom_themes = BTreeMap::new();
    custom_themes.insert("oceanic".into(), custom_ov);
    let harness = Arc::new(StandaloneHarness::new());
    let app = TuiApp::new(
        harness,
        TuiAppConfig {
            screen_mode: ScreenMode::Fullscreen,
            theme_kind: ThemeKind::Dark,
            custom_themes,
            chrome: ChromeConfig {
                slots: Arc::new(ModSlots),
                ..Default::default()
            },
            ..Default::default()
        },
    );
    let ctrl = app.controller();
    let mut ui = TestUi::start(app);

    ui.enter("/theme oceanic");
    assert_eq!(
        Theme::current().bg_base,
        jimu_tui::engine::theme::quantize(Color::Rgb(0x10, 0x20, 0x30))
    );

    // Live override via TuiController
    let mut live_colors = BTreeMap::new();
    live_colors.insert("accent_success".into(), "cyan".into());
    ctrl.set_theme_overrides(Some(ThemeOverrides {
        base: Some("dark".into()),
        colors: live_colors,
    }));
    ui.enter("decorated prompt");
    assert_eq!(
        Theme::current().accent_success,
        jimu_tui::engine::theme::quantize(Color::Cyan)
    );

    let screen = ui.screen();
    assert!(
        screen.contains("┌─ USER_MOD_TOP")
            && screen.contains("decorated prompt")
            && screen.contains("└─ USER_MOD_BOT"),
        "user decoration must wrap without losing native text:\n{screen}"
    );
    assert!(
        screen.contains("TOOL_DECO edit") && screen.contains("demo.rs"),
        "tool decoration must wrap without losing native tool row:\n{screen}"
    );

    // Clean up global overrides so other tests stay isolated.
    ctrl.set_theme_overrides(None);
    ui.stop();
    theme_cache::set_overrides(None);
}

#[test]
fn review_regressions_theme_chrome_tool_name_and_images_e2e() {
    use jimu_tui::{
        engine::theme::{Theme, ThemeOverrides, cache as theme_cache, parse_color},
        harness::{
            ChromeSlots, ChromeState, SurfaceDecoration, ToolRowView, render_default_status_line,
        },
    };
    use ratatui::{style::Color, text::Line};
    use std::collections::BTreeMap;

    let _terminal = UI_TEST
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);

    // 1. Non-ASCII hex color specs must never panic on char boundary slicing.
    assert_eq!(parse_color("#中"), None);
    assert_eq!(parse_color("#中文"), None);
    assert_eq!(parse_color("#12g"), None);
    assert_eq!(parse_color("#f0a"), Some(Color::Rgb(0xff, 0x00, 0xaa)));

    // 2. `base: auto` preserves the resolved light/dark base theme; `base: terminal` keeps Reset
    // backgrounds while applying explicit color overrides.
    let auto_ov = ThemeOverrides {
        base: Some("auto".into()),
        colors: BTreeMap::from([("accent_user".into(), "#112233".into())]),
    };
    let light_auto = Theme::light().with_overrides(&auto_ov);
    assert_eq!(
        light_auto.bg_base,
        jimu_tui::engine::theme::quantize(Theme::light().bg_base)
    );
    assert_eq!(
        light_auto.accent_user,
        jimu_tui::engine::theme::quantize(Color::Rgb(0x11, 0x22, 0x33))
    );

    let term_ov = ThemeOverrides {
        base: Some("terminal".into()),
        colors: BTreeMap::from([("accent_user".into(), "#ff5500".into())]),
    };
    theme_cache::set(ThemeKind::Terminal);
    theme_cache::set_overrides(Some(term_ov));
    let term_current = Theme::current();
    assert_eq!(term_current.bg_base, Color::Reset);
    assert_eq!(
        term_current.accent_user,
        jimu_tui::engine::theme::quantize(Color::Rgb(0xff, 0x55, 0x00))
    );
    theme_cache::set_overrides(None);
    theme_cache::set(ThemeKind::Dark);

    // 3. Theme layering, ReplaceCustomThemes, header deduplication, default status line helper,
    // and real `ToolRowView.name` (`write` instead of the Edit block's `edit` default).
    struct ToolAndHeaderHarness {
        tx: Mutex<Option<mpsc::UnboundedSender<TuiEvent>>>,
    }
    impl TuiHarness for ToolAndHeaderHarness {
        fn submit(&self, input: UserInput) -> BoxFuture<'_, Result<(), String>> {
            Box::pin(async move {
                if let Some(tx) = self.tx.lock().unwrap().as_ref() {
                    let _ = tx.unbounded_send(TuiEvent::TurnStarted);
                    let _ = tx.unbounded_send(TuiEvent::UserMessage {
                        id: None,
                        text: input.text,
                        steered: false,
                    });
                    let _ = tx.unbounded_send(TuiEvent::ToolStart {
                        call_id: "wr1".into(),
                        name: "write".into(),
                        effective_name: None,
                        args: json!({"path": "new.rs", "content": "fn main() {}"}),
                    });
                    let _ = tx.unbounded_send(TuiEvent::ToolEnd {
                        call_id: "wr1".into(),
                        name: "write".into(),
                        effective_name: None,
                        output: ToolOutput {
                            text: "written".into(),
                            ..Default::default()
                        },
                    });
                    let _ = tx.unbounded_send(TuiEvent::TurnEnded);
                }
                Ok(())
            })
        }
        fn subscribe(&self) -> BoxEventStream {
            let (tx, rx) = mpsc::unbounded();
            *self.tx.lock().unwrap() = Some(tx);
            Box::pin(rx)
        }
        fn abort(&self) -> BoxFuture<'_, ()> {
            Box::pin(async {})
        }
    }

    struct InspectSlots;
    impl ChromeSlots for InspectSlots {
        fn header(&self, _state: &ChromeState<'_>) -> Vec<Line<'static>> {
            vec![Line::from("CUSTOM_HDR_ONLY")]
        }
        fn status_line(&self, state: &ChromeState<'_>) -> Option<Vec<Line<'static>>> {
            Some(vec![
                render_default_status_line(state),
                Line::from("TAG_OK"),
            ])
        }
        fn decorate_tool_row(
            &self,
            row: &ToolRowView<'_>,
            _theme: &Theme,
        ) -> Option<SurfaceDecoration> {
            Some(SurfaceDecoration {
                prefix_lines: vec![Line::from(format!("REAL_TOOL={}", row.name))],
                ..Default::default()
            })
        }
    }

    let mut custom_themes = BTreeMap::new();
    custom_themes.insert(
        "ocean".into(),
        ThemeOverrides {
            base: Some("dark".into()),
            colors: BTreeMap::from([
                ("bg_base".into(), "#081828".into()),
                ("accent_user".into(), "#104060".into()),
            ]),
        },
    );
    let harness = Arc::new(ToolAndHeaderHarness {
        tx: Mutex::new(None),
    });
    let app = TuiApp::new(
        harness,
        TuiAppConfig {
            screen_mode: ScreenMode::Fullscreen,
            theme_kind: ThemeKind::Dark,
            directory: Some(std::path::PathBuf::from("/tmp/status-dir")),
            custom_themes,
            chrome: ChromeConfig {
                show_header: true,
                app_name: Some("BUILTIN_HDR_HIDDEN".into()),
                slots: Arc::new(InspectSlots),
                ..Default::default()
            },
            ..Default::default()
        },
    );
    let ctrl = app.controller();
    let mut ui = TestUi::start(app);

    // Select custom theme, apply overlay, then switch built-in theme: overlay colors survive.
    ui.enter("/theme ocean");
    ctrl.set_theme_overrides(Some(ThemeOverrides {
        base: None,
        colors: BTreeMap::from([("accent_user".into(), "#ff00ff".into())]),
    }));
    ctrl.request_redraw();
    ui.enter("run tools");
    assert_eq!(
        Theme::current().bg_base,
        jimu_tui::engine::theme::quantize(Color::Rgb(0x08, 0x18, 0x28))
    );
    assert_eq!(
        Theme::current().accent_user,
        jimu_tui::engine::theme::quantize(Color::Rgb(0xff, 0x00, 0xff))
    );

    // ReplaceCustomThemes updates active custom theme; removing it falls back cleanly to default.
    ctrl.replace_custom_themes(BTreeMap::from([(
        "ocean".into(),
        ThemeOverrides {
            base: Some("dark".into()),
            colors: BTreeMap::from([("bg_base".into(), "#122436".into())]),
        },
    )]));
    ui.key(KeyCode::Null, KeyModifiers::NONE);
    assert_eq!(
        Theme::current().bg_base,
        jimu_tui::engine::theme::quantize(Color::Rgb(0x12, 0x24, 0x36))
    );
    assert_eq!(
        Theme::current().accent_user,
        jimu_tui::engine::theme::quantize(Color::Rgb(0xff, 0x00, 0xff))
    );

    ctrl.replace_custom_themes(BTreeMap::new());
    ui.key(KeyCode::Null, KeyModifiers::NONE);
    assert_eq!(
        Theme::current().bg_base,
        jimu_tui::engine::theme::quantize(Theme::dark().bg_base)
    );
    assert_eq!(
        Theme::current().accent_user,
        jimu_tui::engine::theme::quantize(Color::Rgb(0xff, 0x00, 0xff))
    );

    // Switching built-in `/theme light` keeps overlay colors intact.
    ui.enter("/theme light");
    assert_eq!(
        Theme::current().bg_base,
        jimu_tui::engine::theme::quantize(Theme::light().bg_base)
    );
    assert_eq!(
        Theme::current().accent_user,
        jimu_tui::engine::theme::quantize(Color::Rgb(0xff, 0x00, 0xff))
    );

    ctrl.invalidate_history_layout();
    ui.key(KeyCode::Null, KeyModifiers::NONE);
    let screen = ui.screen();
    assert!(
        screen.contains("CUSTOM_HDR_ONLY") && !screen.contains("BUILTIN_HDR_HIDDEN"),
        "custom header must suppress duplicate built-in header:\n{screen}"
    );
    assert!(
        screen.contains("status-dir") && screen.contains("TAG_OK"),
        "render_default_status_line must preserve native dir alongside custom tag:\n{screen}"
    );
    assert!(
        screen.contains("REAL_TOOL=write"),
        "ToolRowView.name must expose real tool names rather than 'edit':\n{screen}"
    );

    ctrl.set_theme_overrides(None);
    ui.stop();
    theme_cache::set_overrides(None);
    theme_cache::set(ThemeKind::Dark);
}

#[cfg(feature = "clipboard-image")]
#[test]
fn image_retry_relative_cwd_multiline_dedup_and_batch_cap_e2e() {
    use std::sync::atomic::{AtomicBool, Ordering};

    let _terminal = UI_TEST
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);

    struct RetryAndEchoHarness {
        tx: Mutex<Option<mpsc::UnboundedSender<TuiEvent>>>,
        fail_next: AtomicBool,
        received: Mutex<Vec<UserInput>>,
    }

    impl TuiHarness for RetryAndEchoHarness {
        fn submit(&self, input: UserInput) -> BoxFuture<'_, Result<(), String>> {
            Box::pin(async move {
                if self.fail_next.swap(false, Ordering::SeqCst) {
                    return Err("transient network error".into());
                }
                let echo = if input.images.is_empty() {
                    input.text.clone()
                } else {
                    let chips = (1..=input.images.len())
                        .map(|n| format!("[Image #{n}]"))
                        .collect::<Vec<_>>()
                        .join(" ");
                    if input.text.trim().is_empty() {
                        chips
                    } else {
                        format!("{chips} {}", input.text.trim())
                    }
                };
                self.received.lock().unwrap().push(input);
                if let Some(tx) = self.tx.lock().unwrap().as_ref() {
                    let _ = tx.unbounded_send(TuiEvent::TurnStarted);
                    let _ = tx.unbounded_send(TuiEvent::UserMessage {
                        id: None,
                        text: echo,
                        steered: false,
                    });
                    let _ = tx.unbounded_send(TuiEvent::TextDelta {
                        block_index: 0,
                        delta: "ok".into(),
                    });
                    let _ = tx.unbounded_send(TuiEvent::AssistantMessageEnd { error: None });
                    let _ = tx.unbounded_send(TuiEvent::TurnEnded);
                }
                Ok(())
            })
        }
        fn subscribe(&self) -> BoxEventStream {
            let (tx, rx) = mpsc::unbounded();
            *self.tx.lock().unwrap() = Some(tx);
            Box::pin(rx)
        }
        fn abort(&self) -> BoxFuture<'_, ()> {
            Box::pin(async {})
        }
    }

    let tmp = std::env::temp_dir().join(format!("jimu-tui-img-reg-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();
    let img = image::RgbaImage::from_pixel(16, 16, image::Rgba([20, 180, 90, 255]));
    for i in 1..=12 {
        img.save(tmp.join(format!("p{i}.png"))).unwrap();
    }
    std::fs::write(tmp.join("corrupt.png"), b"not a valid png").unwrap();

    let harness = Arc::new(RetryAndEchoHarness {
        tx: Mutex::new(None),
        fail_next: AtomicBool::new(true),
        received: Mutex::new(Vec::new()),
    });
    let app = TuiApp::new(
        harness.clone(),
        TuiAppConfig {
            screen_mode: ScreenMode::Fullscreen,
            theme_kind: ThemeKind::Dark,
            directory: Some(tmp.clone()),
            ..Default::default()
        },
    );
    let mut ui = TestUi::start(app);

    // 1. Relative path `./p1.png` resolves against TUI `directory` (`-C`), fails once, and retries
    // without leaking `[Image #1]` into the text sent to the model.
    ui.send(Event::Paste("./p1.png".into()));
    ui.send(Event::Paste("retry body".into()));
    ui.key(KeyCode::Enter, KeyModifiers::NONE);
    assert!(harness.received.lock().unwrap().is_empty());
    // Retry immediately by pressing Enter on the restored draft.
    ui.key(KeyCode::Enter, KeyModifiers::NONE);
    {
        let rec = harness.received.lock().unwrap();
        assert_eq!(rec.len(), 1);
        assert_eq!(rec[0].text, "retry body");
        assert!(!rec[0].text.contains("[Image #1]"));
        assert_eq!(rec[0].images.len(), 1);
    }

    // 2. Multiline message with trailing image deduplicates cleanly (only 1 bubble, not 2).
    ui.send(Event::Paste("line_alpha\nline_beta\n".into()));
    ui.send(Event::Paste("./p2.png".into()));
    ui.key(KeyCode::Enter, KeyModifiers::NONE);
    let screen = ui.screen();
    assert_eq!(
        screen.matches("line_alpha").count(),
        1,
        "multiline + trailing image must not create duplicate bubbles:\n{screen}"
    );

    // 3. Batch with a corrupt image still inserts the valid images around it, and exceeding
    // IMAGE_CAP truncates to remaining capacity with a clear toast.
    ui.send(Event::Paste("./p1.png ./corrupt.png ./p2.png".into()));
    ui.key(KeyCode::Enter, KeyModifiers::NONE);
    {
        let rec = harness.received.lock().unwrap();
        assert_eq!(rec.len(), 3);
        assert_eq!(
            rec[2].images.len(),
            2,
            "corrupt file must not drop valid siblings"
        );
    }

    let twelve = (1..=12)
        .map(|i| format!("./p{i}.png"))
        .collect::<Vec<_>>()
        .join(" ");
    ui.send(Event::Paste(twelve));
    assert!(
        ui.screen().contains("Image limit reached"),
        "over-cap multi-image paste must display limit toast:\n{}",
        ui.screen()
    );
    ui.key(KeyCode::Enter, KeyModifiers::NONE);
    {
        let rec = harness.received.lock().unwrap();
        assert_eq!(rec.len(), 4);
        assert_eq!(
            rec[3].images.len(),
            jimu_tui::ui::views::prompt_widget::PromptWidget::IMAGE_CAP
        );
    }

    ui.stop();
    let _ = std::fs::remove_dir_all(&tmp);

    // 4. History restore with literal `[Image #1]` text alongside real image attachments must still
    // display the real `[Image #1]` `[Image #2]` chips (never hide real attachments).
    #[cfg(feature = "jimu")]
    {
        use jimu_ai::{
            ApiKind, AssistantBlock, AssistantMessage, AssistantMessageEvent as Ev, ContentPart,
            ImageContent, Model, StopReason, TextContent, Usage,
        };
        let provider = Arc::new(jimu_testkit::FauxProvider::new());
        provider.enqueue_events(vec![Ev::Done {
            reason: StopReason::Stop,
            message: AssistantMessage {
                content: vec![AssistantBlock::Text(TextContent::plain("seen"))],
                api: ApiKind::OpenaiResponses,
                provider: "mock".into(),
                model: "mock-model".into(),
                endpoint: None,
                response_id: None,
                thinking_level: None,
                usage: Usage::default(),
                stop_reason: StopReason::Stop,
                error_message: None,
                diagnostics: Vec::new(),
                duration_ms: None,
                timestamp: 1,
            },
        }]);
        let model = Model::new("mock-model", "mock", ApiKind::OpenaiResponses, "");
        let mut cfg = jimu_kit::KitSessionConfig::new(model);
        cfg.skill_discovery.include_user_skills = false;
        let session = Arc::new(jimu_kit::KitSession::new(provider, cfg).expect("session"));
        let jimu_harness = jimu_tui::jimu::JimuHarness::new(Arc::clone(&session));
        futures_executor::block_on(session.prompt_parts(vec![
            ContentPart::Text(TextContent::plain("compare with [Image #1] literal")),
            ContentPart::Image(ImageContent {
                data: "AAAA".into(),
                mime_type: "image/png".into(),
            }),
            ContentPart::Image(ImageContent {
                data: "BBBB".into(),
                mime_type: "image/png".into(),
            }),
        ]))
        .expect("prompt_parts");
        let history = jimu_harness.initial_history();
        match &history[0] {
            jimu_tui::harness::HistoryMessage::User { text, .. } => {
                assert_eq!(
                    text,
                    "[Image #1] [Image #2] compare with [Image #1] literal"
                );
            }
            other => panic!("expected User history message, got {other:?}"),
        }
    }
}

struct ComposerHarness {
    tx: Mutex<Option<mpsc::UnboundedSender<TuiEvent>>>,
    submitted: Mutex<Vec<String>>,
    follow_ups: Mutex<Vec<String>>,
    queue: Mutex<Vec<jimu_tui::harness::QueuedItem>>,
    shell_commands: Mutex<Vec<String>>,
}

impl ComposerHarness {
    fn new() -> Self {
        Self {
            tx: Mutex::new(None),
            submitted: Mutex::new(Vec::new()),
            follow_ups: Mutex::new(Vec::new()),
            queue: Mutex::new(Vec::new()),
            shell_commands: Mutex::new(Vec::new()),
        }
    }

    fn emit(&self, ev: TuiEvent) {
        if let Some(tx) = self.tx.lock().unwrap().as_ref() {
            let _ = tx.unbounded_send(ev);
        }
    }
}

impl jimu_tui::harness::QueueCap for ComposerHarness {
    fn pending_inputs(&self) -> Vec<jimu_tui::harness::QueuedItem> {
        self.queue.lock().unwrap().clone()
    }

    fn remove_queued(&self, id: &str) -> bool {
        let mut q = self.queue.lock().unwrap();
        let before = q.len();
        q.retain(|item| item.id != id);
        q.len() != before
    }
}

impl jimu_tui::harness::ShellCap for ComposerHarness {
    fn run_shell(
        &self,
        command: String,
        _cancel: Arc<std::sync::atomic::AtomicBool>,
    ) -> BoxFuture<'_, Result<jimu_tui::harness::ShellCommandResult, String>> {
        self.shell_commands.lock().unwrap().push(command.clone());
        Box::pin(async move {
            Ok(jimu_tui::harness::ShellCommandResult {
                command: command.clone(),
                output: format!("ran:{command}"),
                exit_code: Some(0),
                interrupted: false,
            })
        })
    }
}

impl TuiHarness for ComposerHarness {
    fn submit(&self, input: UserInput) -> BoxFuture<'_, Result<(), String>> {
        let text = input.text;
        Box::pin(async move {
            self.submitted.lock().unwrap().push(text.clone());
            self.emit(TuiEvent::TurnStarted);
            self.emit(TuiEvent::UserMessage {
                id: None,
                text,
                steered: false,
            });
            self.emit(TuiEvent::TurnEnded);
            Ok(())
        })
    }

    fn follow_up(&self, input: UserInput) -> BoxFuture<'_, Result<(), String>> {
        let text = input.text;
        Box::pin(async move {
            self.follow_ups.lock().unwrap().push(text.clone());
            let mut q = self.queue.lock().unwrap();
            let id = format!("q-{}", q.len() + 1);
            q.push(jimu_tui::harness::QueuedItem {
                id,
                is_steering: false,
                text,
            });
            let snap = q.clone();
            drop(q);
            self.emit(TuiEvent::QueueChanged(snap));
            Ok(())
        })
    }

    fn subscribe(&self) -> BoxEventStream {
        let (tx, rx) = mpsc::unbounded();
        *self.tx.lock().unwrap() = Some(tx);
        Box::pin(rx)
    }

    fn abort(&self) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }

    fn capabilities(&self) -> HarnessCapabilities<'_> {
        HarnessCapabilities {
            queue: Some(self),
            shell: Some(self),
            ..Default::default()
        }
    }
}

#[test]
fn composer_multiline_history_stash_undo_chips_and_editor_e2e() {
    let _guard = UI_TEST.lock().unwrap_or_else(|e| e.into_inner());
    let tmp = std::env::temp_dir().join(format!("jimu-tui-composer-e2e-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();
    let history_path = tmp.join("history.jsonl");

    // 1. Multiline input (Alt+Enter, Shift+Enter, Ctrl+J) + Alt+M multiline mode + Ctrl+C undo + Ctrl+S stash + Ctrl+G editor + paste chip expand + direct slash Enter.
    let harness = Arc::new(ComposerHarness::new());
    let editor_seen = Arc::new(Mutex::new(Vec::<String>::new()));
    let editor_seen_cb = Arc::clone(&editor_seen);
    let mut cfg = TuiAppConfig {
        directory: Some(tmp.clone()),
        prompt_history_path: Some(history_path.clone()),
        external_editor: Some(Arc::new(move |draft, _| {
            editor_seen_cb.lock().unwrap().push(draft.to_owned());
            Ok(format!("{draft}\nedited-by-ext"))
        })),
        ..TuiAppConfig::default()
    };
    cfg.chrome.show_header = false;
    let mut ui = TestUi::start(TuiApp::new(harness.clone(), cfg));

    // Alt+Enter, Shift+Enter, Ctrl+J all insert newlines instead of submitting.
    ui.send(Event::Paste("line1".into()));
    ui.key(KeyCode::Enter, KeyModifiers::ALT);
    ui.send(Event::Paste("line2".into()));
    ui.key(KeyCode::Enter, KeyModifiers::SHIFT);
    ui.send(Event::Paste("line3".into()));
    ui.key(KeyCode::Char('j'), KeyModifiers::CONTROL);
    ui.send(Event::Paste("line4".into()));
    assert!(
        harness.submitted.lock().unwrap().is_empty(),
        "newline chords must not submit early"
    );
    ui.key(KeyCode::Enter, KeyModifiers::NONE);
    assert_eq!(
        harness.submitted.lock().unwrap().as_slice(),
        &["line1\nline2\nline3\nline4"]
    );

    // Multiline mode (Alt+M): bare Enter inserts newline, Alt+Enter submits.
    ui.key(KeyCode::Char('m'), KeyModifiers::ALT);
    assert!(ui.screen().contains("multiline"));
    ui.send(Event::Paste("multiA".into()));
    ui.key(KeyCode::Enter, KeyModifiers::NONE);
    ui.send(Event::Paste("multiB".into()));
    assert_eq!(harness.submitted.lock().unwrap().len(), 1);
    ui.key(KeyCode::Enter, KeyModifiers::ALT);
    assert_eq!(harness.submitted.lock().unwrap()[1], "multiA\nmultiB");
    // Toggle multiline off via slash completion one-step Enter (`/multi` -> `/multiline`).
    for ch in "/multi".chars() {
        ui.key(KeyCode::Char(ch), KeyModifiers::NONE);
    }
    ui.key(KeyCode::Enter, KeyModifiers::NONE);
    assert!(ui.screen().contains("Multiline mode off"));

    // Ctrl+C clears draft undoably; Ctrl+Z restores it.
    ui.send(Event::Paste("keep-me".into()));
    ui.key(KeyCode::Char('c'), KeyModifiers::CONTROL);
    assert!(!ui.screen().contains("keep-me"));
    ui.key(KeyCode::Char('z'), KeyModifiers::CONTROL);
    assert!(ui.screen().contains("keep-me"));

    // Ctrl+S stashes draft, immediate Ctrl+Z restores; re-stash auto-restores after next send.
    ui.key(KeyCode::Char('s'), KeyModifiers::CONTROL);
    assert!(ui.screen().contains("stashed"));
    ui.key(KeyCode::Char('z'), KeyModifiers::CONTROL);
    assert!(ui.screen().contains("keep-me"));
    ui.key(KeyCode::Char('s'), KeyModifiers::CONTROL);
    ui.enter("quick-question");
    assert_eq!(
        harness.submitted.lock().unwrap().last().unwrap(),
        "quick-question"
    );
    assert!(
        ui.screen().contains("keep-me"),
        "stashed draft must auto-restore after sending another prompt:\n{}",
        ui.screen()
    );

    // Ctrl+G invokes external editor and replaces composer text.
    ui.key(KeyCode::Char('g'), KeyModifiers::CONTROL);
    assert_eq!(editor_seen.lock().unwrap().as_slice(), &["keep-me"]);
    ui.key(KeyCode::Enter, KeyModifiers::NONE);
    assert_eq!(
        harness.submitted.lock().unwrap().last().unwrap(),
        "keep-me\nedited-by-ext"
    );

    // Long paste creates [Pasted: 5 lines] chip; cursor left + Enter expands inline.
    ui.send(Event::Paste("p1\np2\np3\np4\np5".into()));
    assert!(ui.screen().contains("[Pasted: 5 lines]"));
    ui.key(KeyCode::Left, KeyModifiers::NONE);
    ui.key(KeyCode::Enter, KeyModifiers::NONE);
    assert!(
        !ui.screen().contains("[Pasted: 5 lines]") && ui.screen().contains("p1"),
        "Enter on paste chip must expand it inline:\n{}",
        ui.screen()
    );
    ui.key(KeyCode::Char('c'), KeyModifiers::CONTROL);
    ui.stop();

    // 2. Cross-session persisted history + newest-first Up/Down recall preserving draft.
    let harness2 = Arc::new(ComposerHarness::new());
    let cfg2 = TuiAppConfig {
        directory: Some(tmp.clone()),
        prompt_history_path: Some(history_path.clone()),
        ..TuiAppConfig::default()
    };
    let mut ui2 = TestUi::start(TuiApp::new(harness2.clone(), cfg2));
    ui2.send(Event::Paste("unsent-draft".into()));
    ui2.key(KeyCode::Up, KeyModifiers::NONE);
    assert!(
        ui2.screen().contains("keep-me"),
        "first Up must recall newest persisted entry:\n{}",
        ui2.screen()
    );
    ui2.key(KeyCode::Up, KeyModifiers::NONE);
    assert!(
        ui2.screen().contains("quick-question"),
        "second Up must step to previous persisted entry:\n{}",
        ui2.screen()
    );
    ui2.key(KeyCode::Down, KeyModifiers::NONE);
    ui2.key(KeyCode::Down, KeyModifiers::NONE);
    assert!(
        ui2.screen().contains("unsent-draft"),
        "Down past newest must restore stashed unsent draft:\n{}",
        ui2.screen()
    );
    ui2.stop();
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn composer_bash_mode_and_queue_recall_e2e() {
    let _guard = UI_TEST.lock().unwrap_or_else(|e| e.into_inner());
    let harness = Arc::new(ComposerHarness::new());
    let mut ui = TestUi::start(TuiApp::new(harness.clone(), TuiAppConfig::default()));

    // Clicking anywhere on the page refocuses the prompt; `!` enters bash mode, Backspace exits.
    ui.key(KeyCode::Down, KeyModifiers::NONE);
    ui.click(Position::new(2, 2));
    ui.key(KeyCode::Char('!'), KeyModifiers::NONE);
    assert!(
        ui.screen().contains("! Run shell command..."),
        "expected bash prompt after clicking page:\n{}",
        ui.screen()
    );
    ui.key(KeyCode::Backspace, KeyModifiers::NONE);
    assert!(!ui.screen().contains("Run shell command..."));

    // Run a `!` shell command and verify ShellCap received it and transcript shows output expanded.
    ui.key(KeyCode::Char('!'), KeyModifiers::NONE);
    ui.enter("echo hi");
    assert_eq!(
        harness.shell_commands.lock().unwrap().as_slice(),
        &["echo hi"]
    );
    assert!(
        ui.screen().contains("ran:echo hi"),
        "bash output should render expanded in transcript:\n{}",
        ui.screen()
    );

    // Recalling `!echo hi` via Up restores bash mode without duplicating `!`, and re-running works.
    ui.key(KeyCode::Char('!'), KeyModifiers::NONE);
    ui.key(KeyCode::Up, KeyModifiers::NONE);
    ui.key(KeyCode::Enter, KeyModifiers::NONE);
    assert_eq!(
        harness.shell_commands.lock().unwrap().as_slice(),
        &["echo hi", "echo hi"]
    );

    // Typing while in Transcript focus automatically refocuses the prompt and inserts characters.
    ui.key(KeyCode::Up, KeyModifiers::CONTROL);
    ui.key(KeyCode::Char('h'), KeyModifiers::NONE);
    ui.key(KeyCode::Char('i'), KeyModifiers::NONE);
    assert!(
        ui.screen().contains("hi"),
        "typing while focused on transcript must refocus prompt:\n{}",
        ui.screen()
    );
    ui.key(KeyCode::Char('c'), KeyModifiers::CONTROL);

    // Queue follow-up + Up focuses queue + `e` pulls queued item back into composer + empty Enter sends top queued.
    harness.emit(TuiEvent::TurnStarted);
    ui.settle();
    ui.send(Event::Paste("queued-one".into()));
    ui.key(KeyCode::Enter, KeyModifiers::CONTROL);
    ui.send(Event::Paste("queued-two".into()));
    ui.key(KeyCode::Enter, KeyModifiers::CONTROL);
    assert_eq!(harness.follow_ups.lock().unwrap().len(), 2);

    // Up on empty prompt focuses queue; `e` pulls the latest queued row into composer for editing.
    ui.key(KeyCode::Up, KeyModifiers::NONE);
    ui.key(KeyCode::Char('e'), KeyModifiers::NONE);
    assert!(
        ui.screen().contains("queued-two"),
        "editing queued row should populate composer:\n{}",
        ui.screen()
    );
    // Clear draft, then bare Enter on empty prompt sends the remaining top queued item immediately.
    ui.key(KeyCode::Char('c'), KeyModifiers::CONTROL);
    harness.emit(TuiEvent::TurnEnded);
    ui.settle();
    ui.key(KeyCode::Enter, KeyModifiers::NONE);
    assert_eq!(
        harness.submitted.lock().unwrap().as_slice(),
        &["queued-one"]
    );
    ui.stop();
}

#[test]
fn rex_and_unknown_terminal_capabilities_e2e() {
    let _guard = UI_TEST.lock().unwrap_or_else(|e| e.into_inner());
    use jimu_tui::engine::terminal::{
        TerminalName, build_terminal_context_from_env,
        image::{
            GraphicsProtocol, parse_graphics_protocol_override, parse_unknown_capability_reply,
            protocol_for_brand,
        },
    };
    use std::collections::HashMap;

    // Rex is recognized via TERM_PROGRAM=rex and REX_SESSION fallback, enabling both KKP and Kitty graphics.
    let rex_env = HashMap::from([
        ("TERM_PROGRAM".into(), "rex".into()),
        ("TERM_PROGRAM_VERSION".into(), "0.1.0-preview.21".into()),
    ]);
    let rex_ctx = build_terminal_context_from_env(&rex_env);
    assert_eq!(rex_ctx.brand, TerminalName::Rex);
    assert_eq!(rex_ctx.kitty_skip_reason(), None);
    assert!(!rex_ctx.shift_enter_unavailable());
    assert_eq!(
        protocol_for_brand(rex_ctx.brand, false),
        GraphicsProtocol::Kitty
    );

    let rex_fallback_env = HashMap::from([("REX_SESSION".into(), "session:test".into())]);
    assert_eq!(
        build_terminal_context_from_env(&rex_fallback_env).brand,
        TerminalName::Rex
    );
    // Explicit TERM_PROGRAM=rex must win over inherited IDE env vars (e.g. launching Rex from VS Code).
    let rex_with_ide_env = HashMap::from([
        ("TERM_PROGRAM".into(), "rex".into()),
        (
            "VSCODE_GIT_ASKPASS_MAIN".into(),
            "/Applications/Visual Studio Code.app/askpass".into(),
        ),
    ]);
    assert_eq!(
        build_terminal_context_from_env(&rex_with_ide_env).brand,
        TerminalName::Rex
    );
    assert_eq!(
        jimu_tui::engine::input::terminal::build_terminal_context_from_env(&rex_with_ide_env).brand,
        jimu_tui::engine::input::terminal::TerminalName::Rex
    );
    // GNU Screen inside Rex must disable direct Kitty graphics emission.
    let rex_screen_env = HashMap::from([
        ("REX_SESSION".into(), "session:test".into()),
        ("STY".into(), "12345.pts-0.host".into()),
    ]);
    assert_eq!(
        build_terminal_context_from_env(&rex_screen_env).graphics_protocol_skip_reason(),
        Some("screen")
    );
    assert_eq!(
        jimu_tui::engine::input::terminal::build_terminal_context_from_env(&rex_screen_env)
            .graphics_protocol_skip_reason(),
        Some("screen")
    );
    #[cfg(feature = "inline-image")]
    assert_eq!(
        jimu_tui::engine::render::image_overlay::image::protocol_for_brand(
            TerminalName::Rex,
            false
        ),
        jimu_tui::engine::render::image_overlay::image::GraphicsProtocol::Kitty
    );

    // Unclassified terminals (including under cmux) qualify for single-round-trip KKP + Kitty graphics probing.
    let unknown_ctx = build_terminal_context_from_env(&HashMap::new());
    assert_eq!(unknown_ctx.brand, TerminalName::Unknown);
    assert!(unknown_ctx.should_probe_unknown_capabilities());
    let cmux_unknown_ctx = build_terminal_context_from_env(&HashMap::from([(
        "CMUX_SOCKET_PATH".into(),
        "/tmp/cmux.sock".into(),
    )]));
    assert_eq!(cmux_unknown_ctx.brand, TerminalName::Unknown);
    assert!(cmux_unknown_ctx.should_probe_unknown_capabilities());

    // Prompt without an overlay_area (used on the welcome screen) must not emit `a=d` and delete the welcome logo.
    #[cfg(feature = "inline-image")]
    {
        use jimu_tui::engine::theme::Theme;
        use jimu_tui::harness::WelcomeBrandLogo;
        use jimu_tui::ui::views::{
            prompt_widget::PromptWidget,
            welcome::{
                WelcomeConfig, WelcomeDockMeta, WelcomePromptFocus, WelcomeRenderParams,
                render_welcome,
            },
        };
        use ratatui::buffer::Buffer;
        use ratatui::layout::Rect;
        use std::sync::Arc;

        // Minimal 1x1 PNG
        const PNG_1X1: &[u8] = &[
            0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48,
            0x44, 0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00,
            0x00, 0x1f, 0x15, 0xc4, 0x89, 0x00, 0x00, 0x00, 0x0a, 0x49, 0x44, 0x41, 0x54, 0x78,
            0x9c, 0x63, 0x00, 0x01, 0x00, 0x00, 0x05, 0x00, 0x01, 0x0d, 0x0a, 0x2d, 0xb4, 0x00,
            0x00, 0x00, 0x00, 0x49, 0x45, 0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
        ];
        jimu_tui::engine::terminal::image::set_probed_kitty_graphics(true);
        let area = Rect::new(0, 0, 90, 30);
        let mut buf = Buffer::empty(area);
        let mut composer = PromptWidget::new();
        let brand_logo = WelcomeBrandLogo {
            inline_png: Some(Arc::from(PNG_1X1)),
            inline_size: Some((140, 100)),
            pixel_art: None,
        };
        let cfg = WelcomeConfig {
            title: "jimu",
            version: "0.1.0",
            brand_logo: Some(&brand_logo),
            ..WelcomeConfig::default()
        };
        let params = WelcomeRenderParams {
            config: &cfg,
            cwd: std::path::Path::new("/tmp"),
            prompt_info: Default::default(),
            dock_meta: WelcomeDockMeta::default(),
            prompt_focus: WelcomePromptFocus::Focused,
            prompt_prefix_override: None,
            prompt_accent_override: None,
            compact: false,
            selected: None,
            mouse_pos: None,
            allow_inline_image: true,
            inline_logo_owner_id: jimu_tui::engine::render::image_overlay::overlay::next_owner_id(),
            error: None,
        };
        let rendered = render_welcome(area, &mut buf, &Theme::dark(), &params, &mut composer);
        let escapes = rendered
            .post_flush_escapes
            .expect("welcome inline logo should emit post-flush escapes");
        let raw = escapes.as_str();
        let transmit_pos = raw
            .find("a=T,f=100")
            .expect("welcome logo must transmit PNG via Kitty graphics");
        assert!(
            !raw[transmit_pos..].contains("a=d,"),
            "welcome prompt must not delete the freshly painted logo in the same frame: {raw:?}"
        );
        jimu_tui::engine::terminal::image::set_probed_kitty_graphics(false);
    }

    let supported = parse_unknown_capability_reply(b"\x1b[?0u\x1b_Gi=31;OK\x1b\\\x1b[?62;22c");
    assert!(supported.kitty_keyboard);
    assert!(supported.kitty_graphics);

    let unsupported = parse_unknown_capability_reply(b"\x1b[?62;22c");
    assert!(!unsupported.kitty_keyboard);
    assert!(!unsupported.kitty_graphics);

    // Explicit env override supports forcing Kitty / iTerm2 or disabling graphics.
    assert_eq!(
        parse_graphics_protocol_override("kitty"),
        Some(GraphicsProtocol::Kitty)
    );
    assert_eq!(
        parse_graphics_protocol_override("1"),
        Some(GraphicsProtocol::Kitty)
    );
    assert_eq!(
        parse_graphics_protocol_override("iTerm2"),
        Some(GraphicsProtocol::ITerm2)
    );
    assert_eq!(
        parse_graphics_protocol_override("none"),
        Some(GraphicsProtocol::None)
    );
    assert_eq!(parse_graphics_protocol_override("auto"), None);
}

#[test]
fn osc7577_spec_vectors_and_tui_resume_lifecycle_e2e() {
    use jimu_tui::engine::terminal::osc7577::{
        ProgramResumeCommand, ProgramResumeError, ProgramResumeReporter, encode_clear,
        encode_report, resolve_executable_arg0,
    };
    use std::ffi::OsStr;
    use std::path::Path;

    let _terminal = UI_TEST
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);

    // 1. Official OSC 7577 (rev 0.5) test vectors — byte-for-byte wire & MAC match.
    let token = "dummy-token-replace-me";
    let nvim = ProgramResumeCommand::new(vec![
        "nvim".into(),
        "-S".into(),
        "/home/user/.local/state/nvim/sessions/8f2c1d.vim".into(),
    ]);
    assert_eq!(
        encode_report(74877, 1_795_543_200, &nvim, token).unwrap(),
        "\x1b]7577;pid=74877:time=1795543200:argv=bnZpbQ==,LVM=,L2hvbWUvdXNlci8ubG9jYWwvc3RhdGUvbnZpbS9zZXNzaW9ucy84ZjJjMWQudmlt:mac=9dbb99bfb856749a87563839d7ce9062818d78cf25909db93f309e0cd3b1909b\x1b\\"
    );
    assert_eq!(
        encode_clear(74877, 1_795_543_200, token).unwrap(),
        "\x1b]7577;pid=74877:time=1795543200:clear=1:mac=c30603369f98fef581a4098be889175b0c74f0641e49f8b25f4326cb38f97c93\x1b\\"
    );
    let lazygit =
        ProgramResumeCommand::new(vec!["lazygit".into()]).with_cwd("/home/user/src/project");
    assert_eq!(
        encode_report(74877, 1_795_543_200, &lazygit, token).unwrap(),
        "\x1b]7577;pid=74877:time=1795543200:argv=bGF6eWdpdA==:cwd=L2hvbWUvdXNlci9zcmMvcHJvamVjdA==:mac=35cb909805c380336efd3689a125acc774a9dec8422a1d21492ebec06ca758e1\x1b\\"
    );
    let wrapper =
        ProgramResumeCommand::new(vec!["resume-wrap".into(), "ssh".into(), "devbox".into()]);
    assert_eq!(
        encode_report(90412, 1_795_543_200, &wrapper, token).unwrap(),
        "\x1b]7577;pid=90412:time=1795543200:argv=cmVzdW1lLXdyYXA=,c3No,ZGV2Ym94:mac=e76149d0ba54a83570ffab0583867dacdfa23928ba9d18604f0badea88b62b65\x1b\\"
    );

    // 2. Strict validation & arg0 resolution (no relative paths, no leading '-', no control chars).
    assert_eq!(
        encode_report(
            1,
            1,
            &ProgramResumeCommand::new(vec!["./run.sh".into()]),
            token
        ),
        Err(ProgramResumeError::InvalidExecutable)
    );
    assert_eq!(
        encode_report(
            1,
            1,
            &ProgramResumeCommand::new(vec!["-flag".into()]),
            token
        ),
        Err(ProgramResumeError::InvalidExecutable)
    );
    assert_eq!(
        encode_report(
            1,
            1,
            &ProgramResumeCommand::new(vec!["jimu".into(), "bad\narg".into()]),
            token
        ),
        Err(ProgramResumeError::ControlCharacterInArgv)
    );
    assert_eq!(
        encode_report(
            1,
            1,
            &ProgramResumeCommand::new(vec!["jimu".into()]).with_cwd("relative/dir"),
            token
        ),
        Err(ProgramResumeError::InvalidCwd)
    );
    assert_eq!(
        resolve_executable_arg0(
            Some(OsStr::new("jimu")),
            Some(Path::new("/usr/local/bin/jimu"))
        ),
        Some("jimu".into())
    );
    assert_eq!(
        resolve_executable_arg0(
            Some(OsStr::new("./target/debug/jimu")),
            Some(Path::new("/abs/target/debug/jimu"))
        ),
        Some("/abs/target/debug/jimu".into())
    );

    // Secret token must never leak via Debug formatting, and oversized updates emit clear first.
    let mut reporter = ProgramResumeReporter::from_token(true, Some(token.into())).with_pid(74877);
    assert!(!format!("{reporter:?}").contains(token));
    let mut raw = Vec::new();
    reporter
        .report_at(&mut raw, Some(&lazygit), 1_795_543_200, false)
        .unwrap();
    let oversized = ProgramResumeCommand::new(vec!["jimu".into(), "x".repeat(2200)]);
    reporter
        .report_at(&mut raw, Some(&oversized), 1_795_543_201, false)
        .unwrap();
    let raw_str = String::from_utf8(raw).unwrap();
    let clear_pos = raw_str
        .find(":clear=1:")
        .expect("oversized update must send clear first");
    let large_pos = raw_str
        .rfind(":argv=")
        .expect("oversized update still emits report after clear");
    assert!(clear_pos < large_pos);

    // 3. Full TUI lifecycle: startup report -> session switch update -> user /exit sends clear=1.
    let active_session = Arc::new(Mutex::new("/tmp/sessions/s1.jsonl".to_owned()));
    let provider = {
        let active = Arc::clone(&active_session);
        Arc::new(move || {
            let path = active.lock().unwrap().clone();
            Some(
                ProgramResumeCommand::new(vec!["jimu".into(), "--session".into(), path])
                    .with_cwd("/tmp/work"),
            )
        })
    };
    let app = TuiApp::new(
        Arc::new(StandaloneHarness::new()),
        TuiAppConfig {
            directory: None,
            resume_command: Some(provider.clone()),
            osc7577_token: Some(token.into()),
            ..Default::default()
        },
    );
    let controller = app.controller();
    let mut ui = TestUi::start(app);
    let reports = ui.resume_reports();
    assert_eq!(
        reports.len(),
        1,
        "expected initial OSC 7577 report: {reports:?}"
    );
    assert!(reports[0].contains(":argv=") && reports[0].contains(":cwd="));
    assert!(
        !reports[0].contains(token),
        "token must never appear on wire"
    );

    // Switching active session and refreshing emits a new report; repeating without change dedupes.
    *active_session.lock().unwrap() = "/tmp/sessions/s2.jsonl".into();
    controller.refresh_resume();
    ui.settle();
    controller.refresh_resume();
    ui.settle();
    let reports = ui.resume_reports();
    assert_eq!(
        reports.len(),
        2,
        "expected deduplicated session-switch report: {reports:?}"
    );
    assert_ne!(reports[0], reports[1]);

    // User-initiated quit (/exit) MUST send clear=1.
    controller.quit();
    ui.pool.run();
    let reports = ui.resume_reports();
    assert_eq!(
        reports.len(),
        3,
        "expected clear=1 on explicit user quit: {reports:?}"
    );
    assert!(reports[2].contains(":clear=1:"));

    // 4. Terminal termination (SIGHUP/SIGTERM via controller.terminate()) MUST NOT send clear=1.
    let app_term = TuiApp::new(
        Arc::new(StandaloneHarness::new()),
        TuiAppConfig {
            directory: None,
            resume_command: Some(provider.clone()),
            osc7577_token: Some(token.into()),
            ..Default::default()
        },
    );
    let term_ctrl = app_term.controller();
    let mut ui_term = TestUi::start(app_term);
    term_ctrl.terminate();
    ui_term.pool.run();
    let term_reports = ui_term.resume_reports();
    assert_eq!(
        term_reports.len(),
        1,
        "terminate() must preserve resume record: {term_reports:?}"
    );
    assert!(!term_reports[0].contains(":clear=1:"));

    // 5. Terminal loss (input stream EOF) MUST NOT send clear=1.
    let app_eof = TuiApp::new(
        Arc::new(StandaloneHarness::new()),
        TuiAppConfig {
            directory: None,
            resume_command: Some(provider),
            osc7577_token: Some(token.into()),
            ..Default::default()
        },
    );
    let mut ui_eof = TestUi::start(app_eof);
    ui_eof.stop();
    let eof_reports = ui_eof.resume_reports();
    assert_eq!(
        eof_reports.len(),
        1,
        "terminal EOF must preserve resume record: {eof_reports:?}"
    );
    assert!(!eof_reports[0].contains(":clear=1:"));
}

#[test]
fn scrollback_timestamps_do_not_take_body_columns_on_narrow_screens() {
    use chrono::{Local, TimeZone};
    use jimu_tui::ui::scrollback::{
        AgentMessageBlock, RenderBlock, ScratchBuffer, ScrollbackEntry, ScrollbackPane,
        ScrollbackState, UserPromptBlock,
    };
    use ratatui::layout::Rect;

    let _ui = UI_TEST.lock().unwrap();
    let mut state = ScrollbackState::new();
    for (block, minute) in [
        (
            RenderBlock::UserPrompt(UserPromptBlock::new("能帮我看看窄屏下的时间位置吗？")),
            41,
        ),
        (
            RenderBlock::AgentMessage(AgentMessageBlock::new(
                "正文可以使用完整宽度，不再为时间戳腾出一列。\n\n| 项目 | 结果 |\n|---|---|\n| 表格 | 不会被时间戳挤窄 |",
            )),
            43,
        ),
    ] {
        let mut entry = ScrollbackEntry::new(block);
        entry.created_at = Local.with_ymd_and_hms(2026, 11, 29, 14, minute, 0).single();
        state.push(entry);
    }
    for width in [42, 100, 42] {
        let area = Rect::new(0, 0, width, 20);
        let mut buf = Buffer::empty(area);
        let frame =
            ScrollbackPane::new().render(area, &mut buf, &mut state, &mut ScratchBuffer::new());
        let screen = buffer_text(&buf);
        let row = |text: &str| {
            screen
                .lines()
                .position(|line| line.replace(' ', "").contains(&text.replace(' ', "")))
                .unwrap_or_else(|| panic!("missing {text:?}:\n{screen}"))
        };
        let second_time = row("2:43 PM");
        if width == 42 {
            assert!(!screen.contains("2:41 PM"));
            assert!(row("能帮我") < row("正文可以"));
            assert!(row("不会被") < second_time);
        } else {
            assert_eq!(row("能帮我"), row("2:41 PM"));
            assert_eq!(row("正文可以"), second_time);
        }
        for block in &frame.output.selection_model.visible_blocks {
            assert_eq!(
                block.content_width + if width == 42 { 0 } else { 10 },
                block.content_area.width
            );
        }
    }
}

#[test]
fn whitespace_only_text_deltas_and_leading_blank_lines_do_not_leave_ghost_gaps() {
    let _ui = UI_TEST.lock().unwrap();

    struct BlankDeltaHarness {
        tx: Mutex<Option<mpsc::UnboundedSender<TuiEvent>>>,
    }

    impl TuiHarness for BlankDeltaHarness {
        fn submit(&self, input: UserInput) -> BoxFuture<'_, Result<(), String>> {
            Box::pin(async move {
                if let Some(tx) = self.tx.lock().unwrap().as_ref() {
                    let _ = tx.unbounded_send(TuiEvent::TurnStarted);
                    let _ = tx.unbounded_send(TuiEvent::UserMessage {
                        id: None,
                        text: input.text,
                        steered: false,
                    });
                    // Turn 1: thinking + whitespace-only text delta + tool call.
                    let _ = tx.unbounded_send(TuiEvent::ThinkingDelta {
                        block_index: 0,
                        delta: "Inspecting panes".into(),
                    });
                    let _ = tx.unbounded_send(TuiEvent::TextDelta {
                        block_index: 1,
                        delta: "\n\n".into(),
                    });
                    let _ = tx.unbounded_send(TuiEvent::ToolStart {
                        call_id: "c1".into(),
                        name: "exec_command".into(),
                        effective_name: None,
                        args: json!({"command": "echo hi"}),
                    });
                    let _ = tx.unbounded_send(TuiEvent::ToolEnd {
                        call_id: "c1".into(),
                        name: "exec_command".into(),
                        effective_name: None,
                        output: ToolOutput::text("hi"),
                    });
                    let _ = tx.unbounded_send(TuiEvent::AssistantMessageEnd { error: None });
                    // Turn 2: thinking + text starting & ending with blank lines.
                    let _ = tx.unbounded_send(TuiEvent::ThinkingDelta {
                        block_index: 0,
                        delta: "Formatting reply".into(),
                    });
                    let _ = tx.unbounded_send(TuiEvent::TextDelta {
                        block_index: 1,
                        delta: "\n\nRefining Session Query\n\nBody text\n\n".into(),
                    });
                    let _ = tx.unbounded_send(TuiEvent::AssistantMessageEnd { error: None });
                    let _ = tx.unbounded_send(TuiEvent::TurnEnded);
                }
                Ok(())
            })
        }

        fn subscribe(&self) -> BoxEventStream {
            let (tx, rx) = mpsc::unbounded();
            *self.tx.lock().unwrap() = Some(tx);
            Box::pin(rx)
        }

        fn abort(&self) -> BoxFuture<'_, ()> {
            Box::pin(async {})
        }
    }

    let harness = Arc::new(BlankDeltaHarness {
        tx: Mutex::new(None),
    });
    let app = TuiApp::new(
        harness,
        TuiAppConfig {
            screen_mode: ScreenMode::Fullscreen,
            theme_kind: ThemeKind::Dark,
            ..Default::default()
        },
    );
    let mut ui = TestUi::start(app);
    ui.enter("check panes");
    let screen = ui.screen();

    let lines: Vec<&str> = screen.lines().collect();
    let row = |needle: &str| {
        lines
            .iter()
            .position(|line| line.contains(needle))
            .unwrap_or_else(|| panic!("missing {needle:?} in:\n{screen}"))
    };
    let thought_row = row("Thought");
    let run_row = row("Run echo hi");
    let heading_row = row("Refining Session Query");

    // No ghost AgentMessage block or blank gap between collapsed Thought and Run.
    assert_eq!(
        run_row,
        thought_row + 1,
        "expected Thought and Run to stack without blank gap:\n{screen}"
    );
    // Timestamp on the heading's own first row (not floating on an empty line above it).
    assert!(
        lines[heading_row].contains("AM") || lines[heading_row].contains("PM"),
        "expected timestamp aligned on first text row:\n{screen}"
    );
    // Only two timestamps total (user prompt + real assistant reply; none from ghost blank text).
    let ts_rows = lines
        .iter()
        .filter(|line| line.contains(" AM") || line.contains(" PM"))
        .count();
    assert_eq!(ts_rows, 2, "unexpected ghost timestamp:\n{screen}");
}

#[cfg(feature = "jimu")]
#[test]
fn double_steer_idle_race_abort_usage_and_metadata_e2e() {
    use futures_channel::oneshot;
    use futures_util::StreamExt;
    use jimu_tui::harness::{ShellCap, TuiHarness, UserInput};
    use jimu_tui::jimu::JimuHarness;
    use std::sync::atomic::AtomicBool;

    let release_first = Arc::new(Mutex::new(None::<oneshot::Sender<()>>));
    let release_first_cb = Arc::clone(&release_first);
    let seen_prompts = Arc::new(Mutex::new(Vec::<String>::new()));
    let seen_prompts_cb = Arc::clone(&seen_prompts);
    let call_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let call_count_cb = Arc::clone(&call_count);

    struct GatedUsageProvider {
        release_first: Arc<Mutex<Option<oneshot::Sender<()>>>>,
        seen: Arc<Mutex<Vec<String>>>,
        calls: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl jimu_ai::StreamProvider for GatedUsageProvider {
        fn stream(
            &self,
            model: &jimu_ai::Model,
            context: &jimu_ai::TranscriptContext,
            _options: jimu_ai::SimpleStreamOptions,
        ) -> jimu_ai::AssistantEventStream {
            let last_user = context
                .messages
                .iter()
                .rev()
                .find_map(|m| match m {
                    jimu_ai::Message::User(u) if !u.is_meta => Some(
                        u.content
                            .iter()
                            .filter_map(|p| match p {
                                jimu_ai::ContentPart::Text(t) => Some(t.text.as_str()),
                                _ => None,
                            })
                            .collect::<Vec<_>>()
                            .join("\n"),
                    ),
                    _ => None,
                })
                .unwrap_or_default();
            self.seen.lock().unwrap().push(last_user.clone());
            let idx = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let usage = jimu_ai::Usage {
                input: 100,
                output: 25,
                total_tokens: 125,
                cost_total: 0.01,
                ..Default::default()
            };
            let msg = jimu_ai::AssistantMessage {
                content: vec![jimu_ai::AssistantBlock::Text(jimu_ai::TextContent::plain(
                    format!("reply:{last_user}"),
                ))],
                api: model.api.clone(),
                provider: model.provider.clone(),
                model: model.id.clone(),
                endpoint: None,
                response_id: None,
                thinking_level: None,
                usage,
                stop_reason: jimu_ai::StopReason::Stop,
                error_message: None,
                diagnostics: Vec::new(),
                timestamp: (idx as u64) + 1,
                duration_ms: None,
            };
            if idx == 0 {
                let (tx, rx) = oneshot::channel();
                *self.release_first.lock().unwrap() = Some(tx);
                Box::pin(futures_util::stream::unfold(
                    (Some(rx), Some(msg)),
                    |(mut rx_opt, mut msg_opt)| async move {
                        if let Some(rx) = rx_opt.take() {
                            let _ = rx.await;
                            let partial = msg_opt.clone().unwrap();
                            return Some((
                                jimu_ai::AssistantMessageEvent::Start { partial },
                                (None, msg_opt),
                            ));
                        }
                        let done = msg_opt.take()?;
                        Some((
                            jimu_ai::AssistantMessageEvent::Done {
                                reason: jimu_ai::StopReason::Stop,
                                message: done,
                            },
                            (None, None),
                        ))
                    },
                ))
            } else {
                Box::pin(futures_util::stream::iter([
                    jimu_ai::AssistantMessageEvent::Start {
                        partial: msg.clone(),
                    },
                    jimu_ai::AssistantMessageEvent::Done {
                        reason: jimu_ai::StopReason::Stop,
                        message: msg,
                    },
                ]))
            }
        }
    }

    let mut model = jimu_ai::Model::new(
        "single-model-id",
        "demo",
        jimu_ai::ApiKind::OpenaiCompletions,
        "http://127.0.0.1:1/v1",
    );
    model.name = "Single Display Model".into();
    let mut cfg = jimu_kit::KitSessionConfig::new(model.clone());
    cfg.thinking_level = jimu_ai::ThinkingLevel::High;
    cfg.fast = true;
    let session = Arc::new(
        jimu_kit::KitSession::new(
            Arc::new(GatedUsageProvider {
                release_first: release_first_cb,
                seen: seen_prompts_cb,
                calls: call_count_cb,
            }),
            cfg,
        )
        .unwrap(),
    );

    let branch_resolver_called = Arc::new(AtomicBool::new(false));
    let branch_flag = Arc::clone(&branch_resolver_called);
    let fallback_model = model.clone();
    let harness = Arc::new(
        JimuHarness::new(Arc::clone(&session))
            .with_branch_model_resolver(Arc::new(move |_| {
                branch_flag.store(true, std::sync::atomic::Ordering::SeqCst);
                Some(fallback_model.clone())
            }))
            .with_shell_env_provider(Arc::new(|| {
                (
                    vec![
                        ("JIMU_TEST_INJECTED".into(), "ok_env".into()),
                        ("OSC7577_TOKEN".into(), "must_be_stripped".into()),
                    ],
                    vec!["JIMU_TEST_REMOVED".into()],
                )
            })),
    );

    // 1. Single-model harness exposes metadata without ModelPickerCap.
    assert!(harness.capabilities().model_picker.is_none());
    let meta = harness.session_metadata();
    assert_eq!(meta.model_name.as_deref(), Some("Single Display Model"));
    assert_eq!(meta.effort.as_deref(), Some("high"));
    assert!(meta.fast_mode);
    assert!(meta.session_id.is_some());

    // 2. Shell env provider applies set_vars, removes removed_vars, and strips OSC7577_TOKEN.
    let shell_res = futures_executor::block_on(harness.run_shell(
        "printf '%s|%s' \"$JIMU_TEST_INJECTED\" \"${OSC7577_TOKEN:-none}\"".into(),
        Arc::new(AtomicBool::new(false)),
    ))
    .unwrap();
    assert_eq!(shell_res.output, "ok_env|none");

    // 3. Double steering during active turn + idle-race steering both execute in FIFO order.
    let mut stream = harness.subscribe();
    let mut last_usage = UsageStats::default();
    futures_executor::block_on(async {
        harness.submit(UserInput::text("turn-0")).await.unwrap();
        // Pump until turn-0 starts and gates on `release_first`.
        while release_first.lock().unwrap().is_none() {
            if let Some(TuiEvent::UsageUpdate(u)) = stream.next().await {
                last_usage = u;
            }
        }
        // Enqueue two steering messages while turn-0 is active.
        harness.steer(UserInput::text("steer-1")).await.unwrap();
        harness.steer(UserInput::text("steer-2")).await.unwrap();
        // Release turn-0; both steers must drain in strict FIFO order without getting stuck.
        release_first
            .lock()
            .unwrap()
            .take()
            .unwrap()
            .send(())
            .unwrap();
        loop {
            match stream.next().await {
                Some(TuiEvent::TurnEnded)
                    if seen_prompts.lock().unwrap().len() >= 3
                        && session.pending_inputs().is_empty() =>
                {
                    break;
                }
                Some(TuiEvent::UsageUpdate(u)) => last_usage = u,
                Some(_) => {}
                None => panic!("stream ended early"),
            }
        }
        // Enqueue two steers while idle (simulating turn-end race window): WakeQueue +
        // run_queued_turn_stream must automatically drain both in strict FIFO order!
        harness
            .steer(UserInput::text("idle-steer-1"))
            .await
            .unwrap();
        harness
            .steer(UserInput::text("idle-steer-2"))
            .await
            .unwrap();
        loop {
            match stream.next().await {
                Some(TuiEvent::TurnEnded)
                    if seen_prompts.lock().unwrap().len() >= 5
                        && session.pending_inputs().is_empty() =>
                {
                    break;
                }
                Some(TuiEvent::UsageUpdate(u)) => last_usage = u,
                Some(_) => {}
                None => panic!("stream ended early on idle steers"),
            }
        }
        // Abort clears queued items and preserves cumulative session usage.
        harness.abort().await;
        assert!(session.pending_inputs().is_empty());
    });

    assert_eq!(
        *seen_prompts.lock().unwrap(),
        vec![
            "turn-0",
            "steer-1",
            "steer-2",
            "idle-steer-1",
            "idle-steer-2"
        ],
        "all turns and consecutive steers must execute in strict FIFO order"
    );
    assert_eq!(
        last_usage.input_tokens, 500,
        "UsageUpdate must accumulate across all 5 turns (not reset to single-request usage)"
    );
    assert_eq!(last_usage.output_tokens, 125);
    assert_eq!(harness.initial_usage().input_tokens, 500);
}

#[test]
fn queue_edit_preserves_images_and_busy_enter_does_not_reorder_e2e() {
    use jimu_tui::harness::{
        HarnessCapabilities, InputImage, QueueCap, QueuedItem, TuiHarness, UserInput,
    };

    struct ImageQueueHarness {
        tx: Mutex<Option<mpsc::UnboundedSender<TuiEvent>>>,
        items: Mutex<Vec<(QueuedItem, UserInput)>>,
        steers: Mutex<Vec<UserInput>>,
    }

    impl ImageQueueHarness {
        fn snapshot(&self) -> Vec<QueuedItem> {
            self.items
                .lock()
                .unwrap()
                .iter()
                .map(|(q, _)| q.clone())
                .collect()
        }
        fn emit(&self, ev: TuiEvent) {
            if let Some(tx) = self.tx.lock().unwrap().as_ref() {
                let _ = tx.unbounded_send(ev);
            }
        }
    }

    impl QueueCap for ImageQueueHarness {
        fn pending_inputs(&self) -> Vec<QueuedItem> {
            self.snapshot()
        }
        fn remove_queued(&self, id: &str) -> bool {
            let mut items = self.items.lock().unwrap();
            let before = items.len();
            items.retain(|(q, _)| q.id != id);
            items.len() != before
        }
        fn take_queued(&self, id: &str) -> Option<UserInput> {
            let mut items = self.items.lock().unwrap();
            let pos = items.iter().position(|(q, _)| q.id == id)?;
            Some(items.remove(pos).1)
        }
    }

    impl TuiHarness for ImageQueueHarness {
        fn submit(&self, _input: UserInput) -> BoxFuture<'_, Result<(), String>> {
            Box::pin(async { Ok(()) })
        }
        fn subscribe(&self) -> BoxEventStream {
            let (tx, rx) = mpsc::unbounded();
            *self.tx.lock().unwrap() = Some(tx);
            Box::pin(rx)
        }
        fn abort(&self) -> BoxFuture<'_, ()> {
            Box::pin(async {})
        }
        fn steer(&self, input: UserInput) -> BoxFuture<'_, Result<(), String>> {
            self.steers.lock().unwrap().push(input);
            Box::pin(async { Ok(()) })
        }
        fn capabilities(&self) -> HarnessCapabilities<'_> {
            HarnessCapabilities {
                queue: Some(self),
                ..Default::default()
            }
        }
    }

    let first_input = UserInput {
        text: "check screenshot".into(),
        images: vec![InputImage {
            mime_type: "image/png".into(),
            data: vec![1, 2, 3, 4],
            label: None,
        }],
    };
    let harness = Arc::new(ImageQueueHarness {
        tx: Mutex::new(None),
        items: Mutex::new(vec![
            (
                QueuedItem {
                    id: "q1".into(),
                    is_steering: true,
                    text: "check screenshot".into(),
                },
                first_input,
            ),
            (
                QueuedItem {
                    id: "q2".into(),
                    is_steering: true,
                    text: "second item".into(),
                },
                UserInput::text("second item"),
            ),
        ]),
        steers: Mutex::new(Vec::new()),
    });

    let app = TuiApp::new(
        Arc::clone(&harness) as Arc<dyn TuiHarness>,
        TuiAppConfig {
            screen_mode: ScreenMode::Fullscreen,
            theme_kind: ThemeKind::Dark,
            ..Default::default()
        },
    );
    let mut ui = TestUi::start(app);
    // Enter running state with 2 queued items.
    harness.emit(TuiEvent::TurnStarted);
    harness.emit(TuiEvent::QueueChanged(harness.snapshot()));
    ui.settle();

    // Pressing Enter on empty composer while running MUST NOT take q1 and re-steer it to the back.
    ui.key(KeyCode::Enter, KeyModifiers::NONE);
    assert!(
        harness.steers.lock().unwrap().is_empty(),
        "busy Enter must not reorder queued steering item"
    );
    assert_eq!(harness.snapshot().len(), 2);
    assert_eq!(harness.snapshot()[0].id, "q1");

    // Focus queue pane (Up on empty composer) and press Enter to edit q1: must restore BOTH text and [Image #1]!
    ui.key(KeyCode::Up, KeyModifiers::NONE);
    ui.key(KeyCode::Enter, KeyModifiers::NONE);
    let screen = ui.screen();
    assert!(
        screen.contains("Image #1") && screen.contains("check screenshot"),
        "editing queued item with image must restore both image chip and text:\n{screen}"
    );
    assert_eq!(harness.snapshot().len(), 1);
    assert_eq!(harness.snapshot()[0].id, "q2");
}

#[cfg(feature = "jimu")]
#[test]
fn history_replay_steered_order_interrupted_tool_and_search_cards_e2e() {
    use jimu_tui::harness::{ContextMeterSnapshot, HistoryMessage, TuiHarness};
    use jimu_tui::jimu::JimuHarness;

    let model = jimu_ai::Model::new(
        "demo-model",
        "demo",
        jimu_ai::ApiKind::OpenaiCompletions,
        "http://127.0.0.1:1/v1",
    );
    let session_dir = std::env::temp_dir().join(format!("jimu-tui-replay-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&session_dir);
    std::fs::create_dir_all(&session_dir).unwrap();
    let jsonl = session_dir.join("session.jsonl");
    let store = Arc::new(jimu_session::JsonlSessionStore::new(&jsonl));
    let mut mgr = jimu_session::SessionManager::open(
        store.clone(),
        jimu_session::SessionConfig::new("", Vec::new()),
    )
    .unwrap();

    let mut steered_user = jimu_ai::UserMessage::text("mid-turn steer", 1);
    steered_user.steered = true;
    mgr.append_message(jimu_agent::AgentMessage::Llm(jimu_ai::Message::User(
        steered_user,
    )))
    .unwrap();

    let grep_args: serde_json::Map<String, serde_json::Value> =
        serde_json::from_value(json!({"pattern": "needle", "path": "src"})).unwrap();
    let find_args: serde_json::Map<String, serde_json::Value> =
        serde_json::from_value(json!({"pattern": "*.rs", "path": "src"})).unwrap();
    let read_args: serde_json::Map<String, serde_json::Value> =
        serde_json::from_value(json!({"path": "src/interrupted.rs"})).unwrap();

    mgr.append_message(jimu_agent::AgentMessage::Llm(jimu_ai::Message::Assistant(
        jimu_ai::AssistantMessage {
            content: vec![
                jimu_ai::AssistantBlock::Thinking(jimu_ai::ThinkingContent {
                    thinking: "first thought".into(),
                    thinking_signature: None,
                    redacted: false,
                }),
                jimu_ai::AssistantBlock::Text(jimu_ai::TextContent::plain("before tools")),
                jimu_ai::AssistantBlock::ToolCall(jimu_ai::ToolCall {
                    id: "c_grep".into(),
                    name: "grep".into(),
                    arguments: grep_args,
                    thought_signature: None,
                    item_id: None,
                    namespace: None,
                    arguments_error: None,
                }),
                jimu_ai::AssistantBlock::ToolCall(jimu_ai::ToolCall {
                    id: "c_find".into(),
                    name: "find".into(),
                    arguments: find_args,
                    thought_signature: None,
                    item_id: None,
                    namespace: None,
                    arguments_error: None,
                }),
                jimu_ai::AssistantBlock::ToolCall(jimu_ai::ToolCall {
                    id: "c_interrupted".into(),
                    name: "read".into(),
                    arguments: read_args,
                    thought_signature: None,
                    item_id: None,
                    namespace: None,
                    arguments_error: None,
                }),
            ],
            api: model.api.clone(),
            provider: model.provider.clone(),
            model: model.id.clone(),
            endpoint: None,
            response_id: None,
            thinking_level: None,
            usage: jimu_ai::Usage::default(),
            stop_reason: jimu_ai::StopReason::ToolUse,
            error_message: None,
            diagnostics: Vec::new(),
            timestamp: 2,
            duration_ms: None,
        },
    )))
    .unwrap();
    mgr.append_message(jimu_agent::AgentMessage::Llm(jimu_ai::Message::ToolResult(
        jimu_ai::ToolResultMessage {
            tool_call_id: "c_grep".into(),
            tool_name: "grep".into(),
            content: vec![jimu_ai::ContentPart::Text(jimu_ai::TextContent::plain(
                "src/lib.rs:12:needle",
            ))],
            is_error: false,
            timestamp: 3,
        },
    )))
    .unwrap();
    mgr.append_message(jimu_agent::AgentMessage::Llm(jimu_ai::Message::ToolResult(
        jimu_ai::ToolResultMessage {
            tool_call_id: "c_find".into(),
            tool_name: "find".into(),
            content: vec![jimu_ai::ContentPart::Text(jimu_ai::TextContent::plain(
                "src/lib.rs",
            ))],
            is_error: false,
            timestamp: 4,
        },
    )))
    .unwrap();
    // Intentionally omit ToolResult for `c_interrupted` to simulate an aborted turn.

    struct DummyProvider;
    impl jimu_ai::StreamProvider for DummyProvider {
        fn stream(
            &self,
            _model: &jimu_ai::Model,
            _context: &jimu_ai::TranscriptContext,
            _options: jimu_ai::SimpleStreamOptions,
        ) -> jimu_ai::AssistantEventStream {
            Box::pin(futures_util::stream::empty())
        }
    }

    let mut cfg = jimu_kit::KitSessionConfig::new(model);
    cfg.store = Some(store);
    let session = Arc::new(jimu_kit::KitSession::new(Arc::new(DummyProvider), cfg).unwrap());
    let harness = Arc::new(JimuHarness::new(session));

    let history = harness.initial_history();
    assert_eq!(history.len(), 6, "history={history:?}");
    assert!(matches!(
        &history[0],
        HistoryMessage::User { text, steered: true } if text == "mid-turn steer"
    ));
    assert!(matches!(
        &history[1],
        HistoryMessage::Assistant { thinking: Some(t), text, .. } if t == "first thought" && text.is_empty()
    ));
    assert!(matches!(
        &history[2],
        HistoryMessage::Assistant { thinking: None, text, .. } if text == "before tools"
    ));
    assert!(matches!(&history[3], HistoryMessage::Tool { name, .. } if name == "grep"));
    assert!(matches!(&history[4], HistoryMessage::Tool { name, .. } if name == "find"));
    assert!(matches!(
        &history[5],
        HistoryMessage::Tool { call_id, name, .. } if call_id == "c_interrupted" && name == "read"
    ));

    // Render restored history into TuiApp and confirm dedicated Search cards + no fake 0ms duration.
    let app = TuiApp::new(
        harness,
        TuiAppConfig {
            screen_mode: ScreenMode::Fullscreen,
            theme_kind: ThemeKind::Dark,
            ..Default::default()
        },
    );
    let mut ui = TestUi::start(app);
    let screen = ui.screen();
    assert!(
        screen.contains("Searched 2 patterns, Read 1 file"),
        "grep + find + interrupted read should group under VerbGroupKind::Search + File:\n{screen}"
    );
    assert!(
        screen.contains("demo-model"),
        "single-model harness without ModelPickerCap must populate model in status bar:\n{screen}"
    );
    assert!(
        !screen.contains("(0ms)"),
        "replayed history tools must never display fake 0ms elapsed time:\n{screen}"
    );
    // Expand folded verb group (Ctrl+O) to inspect individual Search cards + interrupted Read card.
    ui.key(KeyCode::Char('o'), KeyModifiers::CONTROL);
    let expanded = ui.screen();
    assert!(
        expanded.contains("Search \"needle\" in src (1 match)")
            && expanded.contains("Search *.rs in src (1 file)")
            && expanded.contains("Read 1 file"),
        "expanded replay must show dedicated Search cards and interrupted Read call:\n{expanded}"
    );
    assert!(
        !expanded.contains("(0ms)"),
        "expanded replayed tools must never display fake 0ms elapsed time:\n{expanded}"
    );

    // Unified ContextMeterSnapshot::used_percent helper.
    let snap = ContextMeterSnapshot {
        tokens: Some(50_000),
        estimated_tokens: 10_000,
        context_window: 200_000,
        percent: None,
        compaction_threshold: None,
    };
    assert!((snap.used_percent() - 25.0).abs() < 1e-6);
    let snap_override = ContextMeterSnapshot {
        percent: Some(42.5),
        ..snap
    };
    assert!((snap_override.used_percent() - 42.5).abs() < 1e-6);

    let _ = std::fs::remove_dir_all(&session_dir);
}

#[test]
fn question_mark_help_trigger_respects_leading_space_and_dismiss_cache_e2e() {
    let harness = Arc::new(ComposerHarness::new());
    let app = TuiApp::new(
        harness.clone(),
        TuiAppConfig {
            screen_mode: ScreenMode::Fullscreen,
            theme_kind: ThemeKind::Dark,
            ..Default::default()
        },
    );
    let mut ui = TestUi::start(app);

    // 1. Leading space + `?` must insert literal `" ?"` instead of opening Keyboard Shortcuts.
    ui.key(KeyCode::Char(' '), KeyModifiers::NONE);
    ui.key(KeyCode::Char('?'), KeyModifiers::SHIFT);
    let after_space_q = ui.screen();
    assert!(
        !after_space_q.contains("Keyboard Shortcuts"),
        "leading space + `?` must not open help:\n{after_space_q}"
    );
    ui.key(KeyCode::Enter, KeyModifiers::NONE);
    assert_eq!(*harness.submitted.lock().unwrap(), vec![" ?"]);

    // 2. `?` on strictly empty prompt opens Keyboard Shortcuts; dismissing it caches suppression
    //    so pressing `?` next types literal `?` (and subsequent `?` continues typing normally).
    ui.key(KeyCode::Char('?'), KeyModifiers::SHIFT);
    assert!(
        ui.screen().contains("Keyboard Shortcuts"),
        "bare `?` on empty prompt should open help:\n{}",
        ui.screen()
    );
    ui.key(KeyCode::Esc, KeyModifiers::NONE);
    assert!(
        !ui.screen().contains("Keyboard Shortcuts"),
        "Esc should close help:\n{}",
        ui.screen()
    );
    ui.key(KeyCode::Char('?'), KeyModifiers::SHIFT);
    ui.key(KeyCode::Char('?'), KeyModifiers::SHIFT);
    assert!(
        !ui.screen().contains("Keyboard Shortcuts"),
        "`?` immediately after closing help must type literally:\n{}",
        ui.screen()
    );
    ui.key(KeyCode::Enter, KeyModifiers::NONE);
    assert_eq!(*harness.submitted.lock().unwrap(), vec![" ?", "??"]);

    // 3. After submitting, `?` on the next fresh empty prompt opens Keyboard Shortcuts again.
    ui.key(KeyCode::Char('?'), KeyModifiers::SHIFT);
    assert!(
        ui.screen().contains("Keyboard Shortcuts"),
        "`?` should trigger help again on a fresh empty prompt:\n{}",
        ui.screen()
    );
    ui.key(KeyCode::Esc, KeyModifiers::NONE);

    // 4. In `!` bash mode, `?` types literally without opening Keyboard Shortcuts.
    ui.key(KeyCode::Char('!'), KeyModifiers::SHIFT);
    ui.key(KeyCode::Char('?'), KeyModifiers::SHIFT);
    assert!(
        !ui.screen().contains("Keyboard Shortcuts"),
        "`?` in bash mode must not open help:\n{}",
        ui.screen()
    );
    ui.key(KeyCode::Enter, KeyModifiers::NONE);
    assert_eq!(*harness.shell_commands.lock().unwrap(), vec!["?"]);
    ui.stop();
}

#[test]
fn file_links_underline_only_with_platform_modifier() {
    let dir = std::env::temp_dir().join(format!("jimu-tui-link-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    let file_path = dir.join("demo.rs");
    std::fs::write(&file_path, "fn main() {}\n").unwrap();
    let file_url = url::Url::from_file_path(&file_path).unwrap().to_string();

    let harness = Arc::new(ComposerHarness::new());
    let app = TuiApp::new(
        harness.clone(),
        TuiAppConfig {
            directory: Some(dir.clone()),
            screen_mode: ScreenMode::Fullscreen,
            theme_kind: ThemeKind::Dark,
            ..Default::default()
        },
    );
    let mut ui = TestUi::start(app);

    harness.emit(TuiEvent::TurnStarted);
    harness.emit(TuiEvent::TextDelta {
        block_index: 0,
        delta: format!("See [demo.rs]({file_url}) for details."),
    });
    harness.emit(TuiEvent::AssistantMessageEnd { error: None });
    harness.emit(TuiEvent::TurnEnded);
    ui.settle();

    // Locate "demo.rs" in the rendered frame buffer.
    let link_pos = ui.find("demo.rs");

    // 1. Default render & plain hover: file link is NOT underlined.
    ui.mouse(link_pos, MouseEventKind::Moved);
    assert!(
        !ui.frame.borrow()[(link_pos.x, link_pos.y)]
            .style()
            .add_modifier
            .contains(ratatui::style::Modifier::UNDERLINED),
        "file link must not be underlined without platform modifier"
    );

    // 2. Hover while holding platform modifier (Cmd on macOS, Ctrl elsewhere): underlined.
    #[cfg(target_os = "macos")]
    let link_mod = KeyModifiers::SUPER;
    #[cfg(not(target_os = "macos"))]
    let link_mod = KeyModifiers::CONTROL;

    ui.send(Event::Mouse(MouseEvent {
        kind: MouseEventKind::Moved,
        column: link_pos.x,
        row: link_pos.y,
        modifiers: link_mod,
    }));
    assert!(
        ui.frame.borrow()[(link_pos.x, link_pos.y)]
            .style()
            .add_modifier
            .contains(ratatui::style::Modifier::UNDERLINED),
        "file link must show underline when hovering with platform modifier"
    );

    // 3. Releasing modifier removes underline again.
    ui.mouse(link_pos, MouseEventKind::Moved);
    assert!(
        !ui.frame.borrow()[(link_pos.x, link_pos.y)]
            .style()
            .add_modifier
            .contains(ratatui::style::Modifier::UNDERLINED),
        "file link underline must clear once platform modifier is released"
    );

    ui.stop();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn split_sgr_mouse_bytes_do_not_abort_running_turn_or_leak_into_composer() {
    use jimu_tui::engine::input::{
        ESCAPE_TIMEOUT, SEQUENCE_TIMEOUT, TerminalInput, TerminalInputParser,
    };
    use jimu_tui::engine::theme::system_appearance::SystemAppearance;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    struct AbortCountingHarness {
        tx: Mutex<Option<mpsc::UnboundedSender<TuiEvent>>>,
        aborts: AtomicUsize,
    }
    impl AbortCountingHarness {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                tx: Mutex::new(None),
                aborts: AtomicUsize::new(0),
            })
        }
        fn push(&self, event: TuiEvent) {
            self.tx
                .lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .unbounded_send(event)
                .unwrap();
        }
    }
    impl TuiHarness for AbortCountingHarness {
        fn submit(&self, _input: UserInput) -> BoxFuture<'_, Result<(), String>> {
            Box::pin(async { Ok(()) })
        }
        fn subscribe(&self) -> BoxEventStream {
            let (tx, rx) = mpsc::unbounded();
            *self.tx.lock().unwrap() = Some(tx);
            Box::pin(rx)
        }
        fn abort(&self) -> BoxFuture<'_, ()> {
            self.aborts.fetch_add(1, Ordering::SeqCst);
            Box::pin(async {})
        }
    }

    let _guard = UI_TEST.lock().unwrap_or_else(|e| e.into_inner());
    let harness = AbortCountingHarness::new();
    let mut ui = TestUi::start(TuiApp::new(
        harness.clone(),
        TuiAppConfig {
            screen_mode: ScreenMode::Fullscreen,
            ..TuiAppConfig::default()
        },
    ));

    // Start an in-flight turn.
    ui.enter("mark issues resolved");
    harness.push(TuiEvent::TurnStarted);
    harness.push(TuiEvent::TextDelta {
        block_index: 0,
        delta: "working...".into(),
    });
    ui.settle();

    // Feed split SGR mouse motion sequences, split focus report, DECRPM, XTVERSION DCS,
    // and split OSC 11 background reply — mirroring real PTY chunk boundaries on `\x1b`.
    let mut parser = TerminalInputParser::new();
    let t0 = Instant::now();
    let chunks: &[(&[u8], u64)] = &[
        (b"\x1b", 0),
        (b"[<35;66;46M", 4),
        (b"\x1b", 8),
        (b"[<35;55;14M", 12),
        (b"\x1b", 16),
        (b"[I", 19),
        (b"\x1b[?2026;2$y", 22),
        (b"\x1bP>|Ghostty 1.1\x1b\\", 25),
        (b"\x1b", 28),
        (b"]11;rgb:1a1a/1b1b/2626\x07", 32),
        // Truncated SGR mouse that never finishes must be discarded on sequence timeout.
        (b"\x1b[<35;10", 36),
    ];

    let mut saw_dark_bg = false;
    let mut saw_mouse_moves = 0usize;
    for &(bytes, offset_ms) in chunks {
        parser.push(bytes, t0 + Duration::from_millis(offset_ms));
        while let Some(item) = parser.pop() {
            match item {
                TerminalInput::Event(ev) => {
                    if matches!(
                        ev,
                        Event::Mouse(crossterm::event::MouseEvent {
                            kind: MouseEventKind::Moved,
                            ..
                        })
                    ) {
                        saw_mouse_moves += 1;
                    }
                    ui.send(ev);
                }
                TerminalInput::BackgroundColor(SystemAppearance::Dark) => saw_dark_bg = true,
                TerminalInput::BackgroundColor(_) => {}
            }
        }
    }
    parser.flush_expired(t0 + Duration::from_millis(36) + SEQUENCE_TIMEOUT);
    while let Some(item) = parser.pop() {
        if let TerminalInput::Event(ev) = item {
            ui.send(ev);
        }
    }

    assert_eq!(
        saw_mouse_moves, 2,
        "both split SGR mouse reports must decode"
    );
    assert!(saw_dark_bg, "split OSC 11 reply must decode as Dark");
    assert_eq!(
        harness.aborts.load(Ordering::SeqCst),
        0,
        "split mouse ESC bytes must never abort an in-flight turn"
    );
    let screen = ui.screen();
    assert!(
        !screen.contains("[<35;") && !screen.contains("Ghostty") && !screen.contains("rgb:"),
        "no raw escape fragments may leak into composer:\n{screen}"
    );

    // Now verify a genuine standalone Esc (held past ESCAPE_TIMEOUT) DOES abort the turn.
    let t_esc = t0 + Duration::from_secs(1);
    parser.push(b"\x1b", t_esc);
    assert!(
        parser.pop().is_none(),
        "lone ESC must wait for disambiguation window"
    );
    parser.flush_expired(t_esc + ESCAPE_TIMEOUT);
    let esc_item = parser.pop().expect("lone ESC must emit after timeout");
    assert_eq!(
        esc_item,
        TerminalInput::Event(Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)))
    );
    if let TerminalInput::Event(ev) = esc_item {
        ui.send(ev);
    }
    assert_eq!(
        harness.aborts.load(Ordering::SeqCst),
        1,
        "genuine Esc after timeout must abort the active turn"
    );

    ui.stop();
}

#[test]
fn byte_parser_handles_double_esc_mouse_utf8_x10_kitty_and_bracketed_paste() {
    use jimu_tui::engine::input::{SEQUENCE_TIMEOUT, TerminalInput, TerminalInputParser};
    use std::time::{Duration, Instant};

    let mut parser = TerminalInputParser::new();
    let t0 = Instant::now();

    // 1. Real Esc press immediately followed by an SGR mouse report (`\x1b\x1b[<35;66;46M`):
    //    must emit Esc AND the complete mouse move without corrupting the second ESC.
    parser.push(b"\x1b\x1b[<35;66;46M", t0);
    assert_eq!(
        parser.pop(),
        Some(TerminalInput::Event(Event::Key(KeyEvent::new(
            KeyCode::Esc,
            KeyModifiers::NONE
        ))))
    );
    assert_eq!(
        parser.pop(),
        Some(TerminalInput::Event(Event::Mouse(
            crossterm::event::MouseEvent {
                kind: MouseEventKind::Moved,
                column: 65,
                row: 45,
                modifiers: KeyModifiers::NONE,
            }
        )))
    );
    assert_eq!(parser.pop(), None);

    // 2. UTF-8 1005 X10 mouse coordinate > 95 (`col = 160` -> 160+33=193 -> 0xC3 0x81, `row = 20` -> 53):
    parser.push(b"\x1b[M\x20\xc3\x81\x35", t0 + Duration::from_millis(10));
    assert_eq!(
        parser.pop(),
        Some(TerminalInput::Event(Event::Mouse(
            crossterm::event::MouseEvent {
                kind: MouseEventKind::Down(crossterm::event::MouseButton::Left),
                column: 160,
                row: 20,
                modifiers: KeyModifiers::NONE,
            }
        )))
    );

    // 3. Kitty keyboard protocol `Shift+Enter` (`\x1b[13;2u`) + split bracketed paste.
    parser.push(b"\x1b[13;2u", t0 + Duration::from_millis(20));
    assert_eq!(
        parser.pop(),
        Some(TerminalInput::Event(Event::Key(KeyEvent::new(
            KeyCode::Enter,
            KeyModifiers::SHIFT
        ))))
    );

    parser.push(b"\x1b[200~hello ", t0 + Duration::from_millis(30));
    assert_eq!(parser.pop(), None);
    // Bracketed paste must not expire prematurely on SEQUENCE_TIMEOUT.
    parser.flush_expired(t0 + Duration::from_secs(5));
    parser.push(b"world\x1b[201~", t0 + Duration::from_secs(6));
    assert_eq!(
        parser.pop(),
        Some(TerminalInput::Event(Event::Paste("hello world".into())))
    );

    // 4. Lone `Alt+]` (`\x1b]` with no OSC body) flushes as Alt+] after SEQUENCE_TIMEOUT.
    let t_alt = t0 + Duration::from_secs(10);
    parser.push(b"\x1b]", t_alt);
    assert_eq!(parser.pop(), None);
    parser.flush_expired(t_alt + SEQUENCE_TIMEOUT);
    assert_eq!(
        parser.pop(),
        Some(TerminalInput::Event(Event::Key(KeyEvent::new(
            KeyCode::Char(']'),
            KeyModifiers::ALT
        ))))
    );
}

#[test]
fn graphics_capabilities_merrow_and_scrollback_inline_media_e2e() {
    use jimu_tui::engine::terminal::{
        TerminalName,
        image::{
            GraphicsCapabilities, GraphicsProtocol, graphics_capabilities_for, protocol_for_brand,
        },
    };

    let _terminal = UI_TEST
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());

    // 1. Unified GraphicsCapabilities is the single source of truth for protocol, static overlays, and scrollback inline media.
    assert_eq!(
        protocol_for_brand(TerminalName::Iterm2, false),
        GraphicsProtocol::ITerm2
    );
    // iTerm2 honestly reports ITerm2; static_overlay + main_screen_inline require TERM_FEATURES `F` or SSH, alt-screen scrollback_inline stays false.
    assert_eq!(
        graphics_capabilities_for(
            None,
            TerminalName::Iterm2,
            false,
            false,
            None,
            false,
            false,
            false
        ),
        GraphicsCapabilities {
            protocol: GraphicsProtocol::ITerm2,
            static_overlay: false,
            scrollback_inline: false,
            main_screen_inline: false,
        }
    );
    assert_eq!(
        graphics_capabilities_for(
            None,
            TerminalName::Iterm2,
            false,
            false,
            Some("T3F"),
            false,
            false,
            false,
        ),
        GraphicsCapabilities {
            protocol: GraphicsProtocol::ITerm2,
            static_overlay: true,
            scrollback_inline: false,
            main_screen_inline: true,
        }
    );
    assert_eq!(
        graphics_capabilities_for(
            None,
            TerminalName::Iterm2,
            false,
            false,
            None,
            true,
            false,
            false
        ),
        GraphicsCapabilities {
            protocol: GraphicsProtocol::ITerm2,
            static_overlay: true,
            scrollback_inline: false,
            main_screen_inline: true,
        }
    );
    // Warp supports static overlays and main-screen inline commits, but not alt-screen scrollback placement.
    assert_eq!(
        graphics_capabilities_for(
            None,
            TerminalName::WarpTerminal,
            false,
            false,
            None,
            false,
            false,
            false,
        ),
        GraphicsCapabilities {
            protocol: GraphicsProtocol::Kitty,
            static_overlay: true,
            scrollback_inline: false,
            main_screen_inline: true,
        }
    );
    // Kitty / Ghostty / WezTerm / Rex / Herdr / probed-Kitty enable scrollback_inline + main_screen_inline unless forced off or skipped.
    for brand in [
        TerminalName::Kitty,
        TerminalName::Ghostty,
        TerminalName::WezTerm,
        TerminalName::Rex,
        TerminalName::Herdr,
    ] {
        assert_eq!(
            graphics_capabilities_for(None, brand, false, false, None, false, false, false),
            GraphicsCapabilities {
                protocol: GraphicsProtocol::Kitty,
                static_overlay: true,
                scrollback_inline: true,
                main_screen_inline: true,
            }
        );
        assert!(
            !graphics_capabilities_for(None, brand, false, false, None, false, false, true)
                .scrollback_inline
        );
        assert!(
            !graphics_capabilities_for(None, brand, false, false, None, false, false, true)
                .main_screen_inline
        );
        assert_eq!(
            graphics_capabilities_for(None, brand, false, true, None, false, false, false),
            GraphicsCapabilities::default()
        );
    }
    assert_eq!(
        graphics_capabilities_for(
            None,
            TerminalName::Unknown,
            false,
            false,
            None,
            false,
            true,
            false
        ),
        GraphicsCapabilities {
            protocol: GraphicsProtocol::Kitty,
            static_overlay: true,
            scrollback_inline: true,
            main_screen_inline: true,
        }
    );
    assert_eq!(
        graphics_capabilities_for(
            Some(GraphicsProtocol::Kitty),
            TerminalName::AppleTerminal,
            false,
            true,
            None,
            false,
            false,
            false,
        ),
        GraphicsCapabilities {
            protocol: GraphicsProtocol::Kitty,
            static_overlay: true,
            scrollback_inline: true,
            main_screen_inline: true,
        }
    );

    // 1b. Herdr precedence over leaked outer-terminal markers + Orca ORCA_IMAGE_PROTOCOL=kitty double check.
    {
        use jimu_tui::engine::terminal::{
            build_terminal_context_from_env, image::graphics_capabilities_for_context,
        };
        use std::collections::HashMap;
        let mut herdr_env = HashMap::new();
        herdr_env.insert("HERDR_ENV".to_string(), "1".to_string());
        herdr_env.insert("ITERM_SESSION_ID".to_string(), "w0t0p0:leaked".to_string());
        let herdr_ctx = build_terminal_context_from_env(&herdr_env);
        assert_eq!(herdr_ctx.brand, TerminalName::Herdr);
        assert_eq!(
            graphics_capabilities_for_context(&herdr_ctx, None, false, false, false),
            GraphicsCapabilities {
                protocol: GraphicsProtocol::Kitty,
                static_overlay: true,
                scrollback_inline: true,
                main_screen_inline: true,
            }
        );

        let mut orca_legacy_env = HashMap::new();
        orca_legacy_env.insert("TERM_PROGRAM".to_string(), "orca".to_string());
        let orca_legacy_ctx = build_terminal_context_from_env(&orca_legacy_env);
        assert_eq!(orca_legacy_ctx.brand, TerminalName::Orca);
        assert_eq!(
            graphics_capabilities_for_context(&orca_legacy_ctx, None, false, false, false),
            GraphicsCapabilities::default()
        );

        let mut orca_kitty_env = orca_legacy_env;
        orca_kitty_env.insert("ORCA_IMAGE_PROTOCOL".to_string(), "kitty".to_string());
        let orca_kitty_ctx = build_terminal_context_from_env(&orca_kitty_env);
        assert_eq!(
            graphics_capabilities_for_context(&orca_kitty_ctx, None, false, false, false),
            GraphicsCapabilities {
                protocol: GraphicsProtocol::Kitty,
                static_overlay: true,
                scrollback_inline: true,
                main_screen_inline: true,
            }
        );
    }

    // 1c. Distortion-minimizing cell fitting + floor/ceil vertical crop preserving bottom edge pixels.
    {
        use jimu_tui::engine::terminal::image::{
            crop_source_y_range, fit_image_to_cells_with_aspect,
        };
        // ideal_rows = 10 * 0.5 * 29 / 100 = 1.45 -> distortion(2)=1.379 < distortion(1)=1.45, so pick 2 rows.
        assert_eq!(
            fit_image_to_cells_with_aspect(100, 29, 10, 20, 0.5),
            (10, 2)
        );
        // 101px across 3 rows: last row [2..3) must reach 101 without dropping bottom 1-2px.
        let (src_y, src_h) = crop_source_y_range(101, 3, 2, 1);
        assert_eq!(src_y, 67);
        assert_eq!(src_y + src_h, 101);
    }

    // 2. Pure-Rust MerrowEngine renders valid PNG bytes and Markdown renders merrow Unicode art + clean fallback.
    #[cfg(feature = "mermaid")]
    {
        use jimu_tui::engine::markdown::{MarkdownStyle, StreamingMarkdownRenderer};
        use jimu_tui::engine::mermaid::{
            MermaidTheme, MerrowEngine, RenderLimits, RenderParams, render_checked,
        };

        let src = "graph LR\n  A[Client] --> B[Server]\n";
        let engine = MerrowEngine::new();
        let rendered = render_checked(
            &engine,
            src,
            &RenderParams {
                theme: MermaidTheme::Dark,
                ..RenderParams::default()
            },
            &RenderLimits::default(),
        )
        .expect("MerrowEngine should render flowchart PNG");
        assert!(rendered.png.starts_with(b"\x89PNG\r\n\x1a\n"));
        assert!(rendered.width_px > 0 && rendered.height_px > 0);

        // Text-only terminal path (inline overlay off): merrow renders Unicode box-drawing art + framed fallback.
        jimu_tui::engine::terminal::image::set_inline_overlay_force_off(true);
        let mut md = StreamingMarkdownRenderer::new(MarkdownStyle::default(), true);
        md.push_and_render(
            "```mermaid\ngraph LR\n  A[Client] --> B[Server]\n```\n",
            None,
        );
        let view = md.view();
        let plain: String = view
            .lines
            .iter()
            .map(|l| {
                l.spans
                    .iter()
                    .map(|s| s.content.as_ref())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(plain.contains("Client") && plain.contains("Server"));
        assert!(
            plain.contains('┌') || plain.contains('╭') || plain.contains('─'),
            "expected merrow Unicode box drawing, got:\n{plain}"
        );

        let mut fallback_md = StreamingMarkdownRenderer::new(MarkdownStyle::default(), true);
        fallback_md.push_and_render("```mermaid\nunknownDiagramType\n  foo -> bar\n```\n", None);
        let fallback_view = fallback_md.view();
        let fallback_plain: String = fallback_view
            .lines
            .iter()
            .map(|l| {
                l.spans
                    .iter()
                    .map(|s| s.content.as_ref())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            fallback_plain.contains("mermaid: unknownDiagramType"),
            "unsupported diagrams must fall back to framed source box, got:\n{fallback_plain}"
        );
        jimu_tui::engine::terminal::image::set_inline_overlay_force_off(false);
    }

    // 3. ScrollbackPane emits inline_media PNG placement for Mermaid immediately once a streaming
    //    fence closes (no Unicode flash, no waiting for finish(), natural height > 24 for tall graphs),
    //    and falls back to Unicode art when inline overlay is forced off.
    #[cfg(all(feature = "mermaid", feature = "inline-image"))]
    {
        use jimu_tui::engine::terminal::image::{
            place_inline_image, set_inline_overlay_force_off, set_probed_kitty_graphics,
        };
        use jimu_tui::ui::scrollback::{
            AgentMessageBlock, RenderBlock, ScratchBuffer, ScrollbackEntry, ScrollbackPane,
            ScrollbackState,
        };
        use ratatui::buffer::Buffer;
        use ratatui::layout::Rect;

        set_probed_kitty_graphics(true);
        set_inline_overlay_force_off(false);

        let area = Rect::new(2, 0, 100, 40);
        let mut buf = Buffer::empty(Rect::new(0, 0, 102, 40));
        let mut scratch = ScratchBuffer::default();
        let mut state = ScrollbackState::new();
        let mut streaming_block = AgentMessageBlock::streaming();
        streaming_block.push_chunk(
            "```mermaid\nflowchart TD\n  N1[Step 1] --> N2[Step 2]\n  N2 --> N3[Step 3]\n  N3 --> N4[Step 4]\n  N4 --> N5[Step 5]\n  N5 --> N6[Step 6]\n  N6 --> N7[Step 7]\n  N7 --> N8[Step 8]\n```\nMore text streaming...",
        );
        state.push(ScrollbackEntry::new(RenderBlock::AgentMessage(
            streaming_block,
        )));

        let frame = ScrollbackPane::new().render(area, &mut buf, &mut state, &mut scratch);
        if jimu_tui::engine::terminal::image::graphics_capabilities().scrollback_inline {
            let png_placement = frame
                .output
                .inline_media
                .iter()
                .find(|p| p.info.inline_png.is_some())
                .expect("closed streaming Mermaid fence should emit an inline PNG immediately");
            assert!(
                png_placement
                    .info
                    .inline_png
                    .as_deref()
                    .is_some_and(|b| b.starts_with(b"\x89PNG\r\n\x1a\n"))
            );
            assert!(
                png_placement.full_rows > 24,
                "tall 8-layer flowchart must keep natural readable height (> 24 rows), got {}",
                png_placement.full_rows
            );
            assert!(png_placement.info.max_cols.is_some());
            let esc = place_inline_image(
                &[],
                png_placement.info.width,
                png_placement.info.height,
                png_placement.screen_rect,
                png_placement.full_rows,
                png_placement.top_crop_rows,
                100,
                1,
                png_placement.info.max_cols,
                false,
            )
            .expect("Kitty placement escape");
            // Left-aligned with area.x (1-based column = area.x + 1), using placement ID p=1.
            let expected_pos = format!(
                "\x1b[{};{}H",
                png_placement.screen_rect.y + 1,
                png_placement.screen_rect.x + 1
            );
            assert!(
                esc.starts_with(&expected_pos),
                "expected left-aligned placement {expected_pos:?}, got {esc:?}"
            );
            assert!(
                esc.contains("a=p,i=100,p=1,"),
                "expected decoupled a=p placement, got {esc:?}"
            );

            // Width-independent PNG cache: narrowing/widening keeps the exact same cache_key
            // so terminal resize only re-emits ~60-byte `a=p` without re-rasterizing or re-uploading.
            let wide_area = Rect::new(2, 0, 140, 40);
            let mut wide_buf = Buffer::empty(Rect::new(0, 0, 142, 40));
            let wide_frame =
                ScrollbackPane::new().render(wide_area, &mut wide_buf, &mut state, &mut scratch);
            let wide_placement = wide_frame
                .output
                .inline_media
                .iter()
                .find(|p| p.info.inline_png.is_some())
                .expect("wide frame should reuse the same cached Mermaid PNG");
            assert_eq!(
                png_placement.info.cache_key, wide_placement.info.cache_key,
                "Mermaid PNG cache key must be independent of terminal width"
            );

            // Alt-screen ScrollbackMediaState: dirty-row repaint (WezTerm/Orca cell-overwrite defense),
            // resize placement-only reset (keeps uploaded PNGs), full-clear invalidation, and 3D VRAM budget.
            use jimu_tui::app::screen::ScrollbackMediaState;
            use jimu_tui::ui::scrollback::media::InlineMediaInfo;
            use jimu_tui::ui::scrollback::render::InlineMediaPlacement;
            use std::path::PathBuf;
            use std::sync::Arc;

            let mut media_mgr = ScrollbackMediaState::default();
            let png_bytes = Arc::clone(png_placement.info.inline_png.as_ref().unwrap());
            let make_placement = |cache_id: u64, y: u16, w: u32, h: u32| InlineMediaPlacement {
                info: InlineMediaInfo {
                    path: PathBuf::new(),
                    width: w,
                    height: h,
                    is_video: false,
                    alt_text: "mermaid".to_string(),
                    inline_png: Some(Arc::clone(&png_bytes)),
                    cache_key: Some(cache_id),
                    max_cols: Some(40),
                },
                screen_rect: Rect::new(2, y, 40, 6),
                full_rows: 6,
                top_crop_rows: 0,
                filepath_screen_rect: None,
                open_button_screen_rect: None,
                has_button_row: false,
            };

            let p1 = make_placement(1001, 4, 400, 200);
            let first = media_mgr
                .reconcile(std::slice::from_ref(&p1), &[])
                .expect("initial paint should upload + place");
            assert!(first.contains("a=t,") && first.contains("a=p,"));
            // Unchanged frame with no intersecting dirty rows emits nothing.
            assert!(
                media_mgr
                    .reconcile(std::slice::from_ref(&p1), &[0, 1, 15])
                    .is_none()
            );
            // Dirty row intersecting [4..10) repaints ~60-byte `a=p` without re-uploading `a=t`.
            let repainted = media_mgr
                .reconcile(std::slice::from_ref(&p1), &[6])
                .expect("dirty row intersecting image must re-emit placement");
            assert!(!repainted.contains("a=t,") && repainted.contains("a=p,"));
            // In-screen resize drops placements (`a=d,d=a`) while keeping uploaded image in RAM.
            let resize_clear = media_mgr
                .clear_placements_for_resize()
                .expect("resize should clear active placements");
            assert!(resize_clear.contains("a=d,d=a"));
            let after_resize = media_mgr
                .reconcile(std::slice::from_ref(&p1), &[])
                .expect("post-resize paint should reuse uploaded image");
            assert!(!after_resize.contains("a=t,") && after_resize.contains("a=p,"));
            // Full screen clear invalidates transmitted cache so next frame re-transmits (`a=t`).
            media_mgr.invalidate_transmitted();
            let after_clear = media_mgr
                .reconcile(std::slice::from_ref(&p1), &[])
                .expect("post-clear paint must re-transmit");
            assert!(after_clear.contains("a=t,") && after_clear.contains("a=p,"));
            // Decoded RGBA budget (> 64 MiB off-screen) immediately evicts oldest off-screen image with `d=I`.
            let huge_a = make_placement(2001, 2, 4096, 4096); // 64 MiB RGBA
            let huge_b = make_placement(2002, 2, 4096, 4096); // +64 MiB RGBA = 128 MiB off-screen
            let _ = media_mgr.reconcile(std::slice::from_ref(&huge_a), &[]);
            let _ = media_mgr.reconcile(std::slice::from_ref(&huge_b), &[]);
            let evict_esc = media_mgr
                .reconcile(&[], &[])
                .expect("exceeding 64 MiB decoded off-screen budget must evict with d=I");
            assert!(
                evict_esc.contains("a=d,d=I,"),
                "expected d=I VRAM eviction, got {evict_esc:?}"
            );
            assert!(media_mgr.transmitted_count() <= 2);

            // Main-screen (Inline) commit emits InlineMediaRow and `emit_image_to_scrollback` pre-clears rows.
            use jimu_tui::engine::inline::{TerminalLike, emit_image_to_scrollback};
            use jimu_tui::engine::terminal::image::{
                GraphicsProtocol as GP, render_native_scrollback_image,
            };
            let mut commit_state = ScrollbackState::new();
            commit_state.push(ScrollbackEntry::new(RenderBlock::AgentMessage(
                AgentMessageBlock::new("```mermaid\ngraph LR\n  A[Start] --> B[End]\n```\n"),
            )));
            let mut committed_media_rows = 0usize;
            commit_state
                .commit_inline(
                    80,
                    0,
                    false,
                    true,
                    |_| ratatui::text::Line::default(),
                    |_, rows| {
                        committed_media_rows += rows.iter().filter(|r| r.media.is_some()).count();
                        Ok::<(), std::io::Error>(())
                    },
                )
                .expect("commit_inline should succeed");
            assert!(
                committed_media_rows >= 1,
                "main-screen commit_inline should attach InlineMediaRow for Mermaid diagrams"
            );

            struct SinkTerm {
                out: Vec<u8>,
                viewport: Rect,
                size: ratatui::layout::Size,
            }
            impl TerminalLike for SinkTerm {
                type Writer = Vec<u8>;
                fn size(&self) -> std::io::Result<ratatui::layout::Size> {
                    Ok(self.size)
                }
                fn viewport_area(&self) -> Rect {
                    self.viewport
                }
                fn set_viewport_area(&mut self, area: Rect) {
                    self.viewport = area;
                }
                fn clear(&mut self) -> std::io::Result<()> {
                    Ok(())
                }
                fn reset_back_buffer(&mut self) {}
                fn writer_mut(&mut self) -> &mut Self::Writer {
                    &mut self.out
                }
            }
            let kitty_inline = render_native_scrollback_image(GP::Kitty, &png_bytes, 30, 4)
                .expect("Kitty native scrollback escape");
            assert!(kitty_inline.contains("a=T,f=100,t=d,q=2,C=1,c=30,r=4"));
            let iterm_inline = render_native_scrollback_image(GP::ITerm2, &png_bytes, 30, 4)
                .expect("iTerm2 native scrollback escape");
            assert!(iterm_inline.contains("\x1b]1337;File=inline=1;width=30cells;height=4cells"));
            let mut sink = SinkTerm {
                out: Vec::new(),
                viewport: Rect::new(0, 7, 80, 3),
                size: ratatui::layout::Size::new(80, 10),
            };
            emit_image_to_scrollback(&mut sink, &kitty_inline, 4).expect("emit image");
            let emitted = String::from_utf8_lossy(&sink.out);
            assert!(emitted.contains("\x1b[3A\r") && emitted.contains("\x1b[3B"));
            assert!(emitted.contains(&kitty_inline));
        }

        // Single-flight deduplication + last_image fallback on transient raster failures.
        {
            use jimu_tui::engine::mermaid::{MermaidError, RenderedDiagram};
            use jimu_tui::ui::scrollback::blocks::mermaid_content::render_inline_mermaid_png_with_for_test;
            use std::sync::{
                Arc,
                atomic::{AtomicUsize, Ordering},
                mpsc,
            };

            let dedup_src = "graph LR\n  DedupA --> DedupB\n";
            let calls = Arc::new(AtomicUsize::new(0));
            let (started_tx, started_rx) = mpsc::channel();
            let (release_tx, release_rx) = mpsc::channel();

            let calls_t1 = Arc::clone(&calls);
            let t1 = std::thread::spawn(move || {
                render_inline_mermaid_png_with_for_test(dedup_src, true, |_, _| {
                    calls_t1.fetch_add(1, Ordering::SeqCst);
                    let _ = started_tx.send(());
                    let _ = release_rx.recv();
                    Ok(RenderedDiagram {
                        png: vec![0x89, b'P', b'N', b'G'],
                        width_px: 320,
                        height_px: 160,
                        columns: 32,
                        rows: 8,
                    })
                })
            });

            // Wait until t1 is actively inside the single-flight rasterization.
            started_rx.recv().expect("t1 should start rendering");

            let (t2_ready_tx, t2_ready_rx) = mpsc::channel();
            let calls_t2 = Arc::clone(&calls);
            let t2 = std::thread::spawn(move || {
                let _ = t2_ready_tx.send(());
                render_inline_mermaid_png_with_for_test(dedup_src, true, |_, _| {
                    calls_t2.fetch_add(1, Ordering::SeqCst);
                    Ok(RenderedDiagram {
                        png: vec![0x89, b'P', b'N', b'G'],
                        width_px: 320,
                        height_px: 160,
                        columns: 32,
                        rows: 8,
                    })
                })
            });
            t2_ready_rx.recv().expect("t2 launched");
            std::thread::yield_now();
            let _ = release_tx.send(());

            let res_1 = t1.join().expect("t1 join");
            let res_2 = t2.join().expect("t2 join");
            assert!(res_1.is_some());
            assert_eq!(res_1, res_2);
            assert_eq!(
                calls.load(Ordering::SeqCst),
                1,
                "same key must only rasterize once"
            );

            // Transient failure on the other theme must fall back to last_image instead of returning None.
            let fallback = render_inline_mermaid_png_with_for_test(dedup_src, false, |_, _| {
                Err(MermaidError::Rasterize("transient fault".to_string()))
            });
            assert!(
                fallback.is_some(),
                "transient failure must preserve last_image fallback instead of flashing ASCII art"
            );
        }

        // Forcing scrollback inline overlay off must suppress inline PNG placements cleanly.
        set_inline_overlay_force_off(true);
        let mut fallback_state = ScrollbackState::new();
        fallback_state.push(ScrollbackEntry::new(RenderBlock::AgentMessage(
            AgentMessageBlock::new("```mermaid\ngraph LR\n  A[Alpha] --> B[Beta]\n```\n"),
        )));
        let fallback_frame =
            ScrollbackPane::new().render(area, &mut buf, &mut fallback_state, &mut scratch);
        assert!(
            fallback_frame
                .output
                .inline_media
                .iter()
                .all(|p| p.info.inline_png.is_none()),
            "inline PNG placements must be suppressed when inline overlay is forced off"
        );

        set_inline_overlay_force_off(false);
        set_probed_kitty_graphics(false);
    }
}

#[test]
fn inline_html_tags_stay_inline_without_code_block_background_e2e() {
    use jimu_tui::ui::scrollback::AgentMessageBlock;
    use ratatui::style::Modifier;

    let _terminal = UI_TEST
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());

    // Inline HTML/XML tags in prose must stay inline without code-block background shading or
    // forced line breaks, while `<br>` keeps breaking lines and ancestor formatting is preserved.
    let block = AgentMessageBlock::new(
        "Prefix text <command>run</command> suffix\n\n\
         **bold <span>tag</span> end**\n\n\
         Before<br>After",
    );
    let output = block.content().output(120);
    let plain_lines: Vec<String> = output
        .lines
        .iter()
        .map(|l| {
            l.content
                .spans
                .iter()
                .map(|s| s.content.as_ref())
                .collect::<String>()
        })
        .collect();

    assert_eq!(
        plain_lines,
        vec![
            "Prefix text <command>run</command> suffix",
            "",
            "bold <span>tag</span> end",
            "",
            "Before",
            "After",
        ]
    );
    for (idx, line) in output.lines.iter().enumerate() {
        assert!(
            line.background.is_none(),
            "line {idx} ({:?}) unexpectedly inherited a code-block background: {:?}",
            plain_lines[idx],
            line.background
        );
        assert!(
            line.content.spans.iter().all(|s| s.style.bg.is_none()),
            "line {idx} ({:?}) unexpectedly painted a span background",
            plain_lines[idx]
        );
    }
    let bold_line = &output.lines[2].content;
    assert!(
        bold_line
            .spans
            .iter()
            .filter(|s| !s.content.is_empty())
            .all(|s| s.style.add_modifier.contains(Modifier::BOLD)),
        "inline HTML inside **bold** must preserve bold styling: {:?}",
        bold_line.spans
    );
}

#[cfg(feature = "jimu")]
#[test]
fn resumed_compacted_session_shows_full_branch_history_e2e() {
    use jimu_tui::harness::{HistoryMessage, NoticeLevel, TuiHarness};
    use jimu_tui::jimu::JimuHarness;

    let model = jimu_ai::Model::new(
        "demo-model",
        "demo",
        jimu_ai::ApiKind::OpenaiCompletions,
        "http://127.0.0.1:1/v1",
    );
    let session_dir =
        std::env::temp_dir().join(format!("jimu-tui-compact-resume-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&session_dir);
    std::fs::create_dir_all(&session_dir).unwrap();
    let jsonl = session_dir.join("session.jsonl");
    let store = Arc::new(jimu_session::JsonlSessionStore::new(&jsonl));
    let mut mgr = jimu_session::SessionManager::open(
        store.clone(),
        jimu_session::SessionConfig::new("", Vec::new()),
    )
    .unwrap();

    let assistant_msg = |text: &str, ts: u64| {
        jimu_agent::AgentMessage::Llm(jimu_ai::Message::Assistant(jimu_ai::AssistantMessage {
            content: vec![jimu_ai::AssistantBlock::Text(jimu_ai::TextContent::plain(
                text,
            ))],
            api: model.api.clone(),
            provider: model.provider.clone(),
            model: model.id.clone(),
            endpoint: None,
            response_id: None,
            thinking_level: None,
            usage: jimu_ai::Usage::default(),
            stop_reason: jimu_ai::StopReason::Stop,
            error_message: None,
            diagnostics: Vec::new(),
            timestamp: ts,
            duration_ms: None,
        }))
    };

    mgr.append_message(jimu_agent::AgentMessage::Llm(jimu_ai::Message::User(
        jimu_ai::UserMessage::text("before compaction prompt", 1),
    )))
    .unwrap();
    mgr.append_message(assistant_msg("before compaction reply", 2))
        .unwrap();
    let kept = mgr
        .append_message(jimu_agent::AgentMessage::Llm(jimu_ai::Message::User(
            jimu_ai::UserMessage::text("kept tail prompt", 3),
        )))
        .unwrap();
    mgr.append_message(assistant_msg("kept tail reply", 4))
        .unwrap();
    mgr.commit_compaction(
        jimu_session::CompactionOutput {
            summary: "Summary of earlier turns".into(),
            first_kept_entry_id: kept.id,
            usage: None,
            details: Default::default(),
        },
        12_000,
    )
    .unwrap();
    mgr.append_message(jimu_agent::AgentMessage::Llm(jimu_ai::Message::User(
        jimu_ai::UserMessage::text("after compaction prompt", 5),
    )))
    .unwrap();
    mgr.append_message(assistant_msg("after compaction reply", 6))
        .unwrap();
    drop(mgr);

    struct DummyProvider;
    impl jimu_ai::StreamProvider for DummyProvider {
        fn stream(
            &self,
            _model: &jimu_ai::Model,
            _context: &jimu_ai::TranscriptContext,
            _options: jimu_ai::SimpleStreamOptions,
        ) -> jimu_ai::AssistantEventStream {
            Box::pin(futures_util::stream::empty())
        }
    }

    // Reopen from disk to simulate closing and resuming after compaction.
    let mut cfg = jimu_kit::KitSessionConfig::new(model);
    cfg.store = Some(Arc::new(jimu_session::JsonlSessionStore::new(&jsonl)));
    let session = Arc::new(jimu_kit::KitSession::new(Arc::new(DummyProvider), cfg).unwrap());

    // LLM active window must still exclude pre-compaction turns.
    let active_users: Vec<String> = session
        .visible_messages()
        .into_iter()
        .filter_map(|m| match m {
            jimu_agent::AgentMessage::Llm(jimu_ai::Message::User(u)) => Some(
                u.content
                    .into_iter()
                    .filter_map(|p| match p {
                        jimu_ai::ContentPart::Text(t) => Some(t.text),
                        _ => None,
                    })
                    .collect::<String>(),
            ),
            _ => None,
        })
        .collect();
    assert_eq!(
        active_users,
        vec!["kept tail prompt", "after compaction prompt"]
    );

    // TUI initial history must restore the entire active branch plus the compaction notice in order.
    let harness = Arc::new(JimuHarness::new(session));
    let history = harness.initial_history();
    assert_eq!(history.len(), 7, "history={history:?}");
    assert!(matches!(
        &history[0],
        HistoryMessage::User { text, .. } if text == "before compaction prompt"
    ));
    assert!(matches!(
        &history[1],
        HistoryMessage::Assistant { text, .. } if text == "before compaction reply"
    ));
    assert!(matches!(
        &history[2],
        HistoryMessage::User { text, .. } if text == "kept tail prompt"
    ));
    assert!(matches!(
        &history[3],
        HistoryMessage::Assistant { text, .. } if text == "kept tail reply"
    ));
    assert!(matches!(
        &history[4],
        HistoryMessage::Notice {
            level: NoticeLevel::Success,
            message
        } if message == "Conversation summarized"
    ));
    assert!(matches!(
        &history[5],
        HistoryMessage::User { text, .. } if text == "after compaction prompt"
    ));
    assert!(matches!(
        &history[6],
        HistoryMessage::Assistant { text, .. } if text == "after compaction reply"
    ));

    let _ = std::fs::remove_dir_all(&session_dir);
}

#[test]
fn prompt_cmd_a_and_modifier_selection_backspace_delete_e2e() {
    use crossterm::event::ModifierKeyCode;

    let _guard = UI_TEST.lock().unwrap_or_else(|e| e.into_inner());
    let harness = Arc::new(ComposerHarness::new());
    let mut ui = TestUi::start(TuiApp::new(harness.clone(), TuiAppConfig::default()));

    // Type text, press Cmd+A (SUPER+a) regardless of terminal brand, send a bare modifier event,
    // then press Backspace to delete the entire prompt text.
    for ch in "select all demo".chars() {
        ui.key(KeyCode::Char(ch), KeyModifiers::NONE);
    }
    assert!(ui.screen().contains("select all demo"));
    ui.key(KeyCode::Char('a'), KeyModifiers::SUPER);
    ui.key(
        KeyCode::Modifier(ModifierKeyCode::LeftSuper),
        KeyModifiers::SUPER,
    );
    ui.key(KeyCode::Backspace, KeyModifiers::NONE);
    assert!(
        !ui.screen().contains("select all demo"),
        "Cmd+A + Backspace must delete all prompt text:\n{}",
        ui.screen()
    );

    // Shift+Left selection must survive a bare Shift modifier key and delete the selected tail on Backspace.
    for ch in "hello world".chars() {
        ui.key(KeyCode::Char(ch), KeyModifiers::NONE);
    }
    for _ in 0..5 {
        ui.key(KeyCode::Left, KeyModifiers::SHIFT);
    }
    ui.key(
        KeyCode::Modifier(ModifierKeyCode::LeftShift),
        KeyModifiers::SHIFT,
    );
    ui.key(KeyCode::Backspace, KeyModifiers::NONE);
    ui.key(KeyCode::Enter, KeyModifiers::NONE);
    assert_eq!(harness.submitted.lock().unwrap().as_slice(), &["hello "]);

    ui.stop();
}

#[test]
fn ctrl_b_backgrounds_foreground_shell_and_falls_through_when_idle_e2e() {
    use jimu_tui::harness::{BackgroundTask, TasksCap};
    use std::sync::atomic::{AtomicBool, Ordering};

    let _terminal = UI_TEST
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);

    struct BgTasksHarness {
        inner: StandaloneHarness,
        fg_running: AtomicBool,
    }

    impl TasksCap for BgTasksHarness {
        fn list_tasks(&self) -> Vec<BackgroundTask> {
            let fg = self.fg_running.load(Ordering::SeqCst);
            vec![BackgroundTask {
                id: "proc:1".into(),
                kind: if fg {
                    "shell".into()
                } else {
                    "shell-bg".into()
                },
                title: "shell #1".into(),
                command: "sleep 300".into(),
            }]
        }

        fn kill_task(&self, _id: &str) -> bool {
            false
        }

        fn background_foreground(&self) -> Vec<String> {
            if self.fg_running.swap(false, Ordering::SeqCst) {
                vec!["proc:1".into()]
            } else {
                Vec::new()
            }
        }
    }

    impl TuiHarness for BgTasksHarness {
        fn submit(&self, input: UserInput) -> BoxFuture<'_, Result<(), String>> {
            let text = input.text;
            Box::pin(async move {
                self.inner.submitted.lock().unwrap().push(text.clone());
                self.inner.emit(TuiEvent::TurnStarted);
                self.inner.emit(TuiEvent::UserMessage {
                    id: None,
                    text,
                    steered: false,
                });
                self.inner.emit(TuiEvent::TurnEnded);
                Ok(())
            })
        }
        fn steer(&self, input: UserInput) -> BoxFuture<'_, Result<(), String>> {
            self.inner.steer(input)
        }
        fn abort(&self) -> BoxFuture<'_, ()> {
            self.inner.abort()
        }
        fn subscribe(&self) -> BoxEventStream {
            self.inner.subscribe()
        }
        fn capabilities(&self) -> HarnessCapabilities<'_> {
            HarnessCapabilities {
                tasks: Some(self),
                ..Default::default()
            }
        }
    }

    let harness = Arc::new(BgTasksHarness {
        inner: StandaloneHarness::new(),
        fg_running: AtomicBool::new(true),
    });
    let app = TuiApp::new(
        harness.clone(),
        TuiAppConfig {
            theme_kind: ThemeKind::Dark,
            directory: None,
            ..TuiAppConfig::default()
        },
    );
    let mut ui = TestUi::start(app);

    // Trigger transcript view so the running tasks strip renders above the prompt.
    ui.enter("hi");
    assert!(
        ui.screen().contains("ctrl+b background"),
        "foreground shell must show ctrl+b hint:\n{}",
        ui.screen()
    );

    // Ctrl+B moves the foreground shell to background and clears the hint.
    ui.key(KeyCode::Char('b'), KeyModifiers::CONTROL);
    assert!(!harness.fg_running.load(Ordering::SeqCst));
    assert!(
        !ui.screen().contains("ctrl+b background"),
        "hint must disappear once backgrounded:\n{}",
        ui.screen()
    );

    // With no foreground shell left, Ctrl+B falls through to normal editor cursor-left.
    for ch in "ab".chars() {
        ui.key(KeyCode::Char(ch), KeyModifiers::NONE);
    }
    ui.key(KeyCode::Char('b'), KeyModifiers::CONTROL);
    ui.key(KeyCode::Char('X'), KeyModifiers::NONE);
    ui.key(KeyCode::Enter, KeyModifiers::NONE);
    assert_eq!(
        harness.inner.submitted.lock().unwrap().as_slice(),
        &["hi", "aXb"]
    );

    ui.stop();
}
