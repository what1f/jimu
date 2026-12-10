# Rust 终端界面（`jimu-tui`）嵌入指南

`jimu-tui` 是一个**框架中立、按需勾选 Feature 编译**的桌面终端 UI crate（提供 Inline / Fullscreen 双屏渲染、多主题与自适应明暗、流式 Markdown/表格/LaTeX、多行原子芯片输入器、Diff 视图与终端状态协议）。**默认零 `jimu-*` 依赖**，既可接入任意自定义 Agent Harness，也可通过 `features = ["jimu"]` 原生直连 `KitSession`。

> 如果你只是直接使用 `jimu` CLI 的快捷键、Slash 命令、主题、自定义 `status_line`、Hooks 或配置文件，请直接查阅唯一的 CLI 用户手册：[apps/jimu/docs/index.md](../apps/jimu/docs/index.md)（含 [usage.md](../apps/jimu/docs/usage.md) 与 [customization.md](../apps/jimu/docs/customization.md)）。

---

## 1. 按需勾选 Feature

```toml
# 场景 A：接入自定义 Agent Harness（零 jimu-* 依赖）
jimu-tui = { path = "crates/jimu-tui" }

# 场景 B：原生直连 Jimu（KitSession + 审批 + 树形回溯 + 后台进程）
jimu-tui = { path = "crates/jimu-tui", features = ["jimu"] }

# 场景 C：按需开启媒体能力
jimu-tui = { path = "crates/jimu-tui", features = ["jimu", "clipboard-image", "inline-image", "mermaid"] }
```

| Feature | 默认 | 说明 |
| :--- | :---: | :--- |
| `syntax` | ✓ | 纯 Rust `syntect` + `two-face` 语法高亮（共享单份语法集、有界编译缓存与空闲自动回收） |
| `system-appearance` | ✓ | 首帧后异步 OSC 11 与系统明暗外观监听 |
| `history-search` | ✓ | `Ctrl+R` 历史输入模糊搜索 |
| `scrolling-regions` | ✓ | DECSTBM 滚动区域优化 |
| `jimu` | — | 开启 `jimu_tui::jimu` 原生适配器（直连 `KitSession` / `ProcessSessionManager` / `MonitorManager`） |
| `clipboard-image` | — | 剪贴板图片校验、缩放与 `[Image #N]` 芯片 |
| `inline-image` | — | Kitty / iTerm2 终端内联图片渲染 |
| `mermaid` | — | 可插拔 `MermaidEngine` trait 与超时隔离 |

---

## 2. 原生接入 `KitSession`（`features = ["jimu"]`）

```rust
use jimu_ai::StreamProvider;
use jimu_kit::{KitSession, KitSessionConfig};
use jimu_tui::{
    app::{TuiApp, TuiAppConfig},
    engine::theme::ThemeKind,
    jimu::{JimuApprovalMiddleware, JimuHarness, JimuInteractionSink},
};
use std::sync::Arc;

async fn run_jimu_tui(
    provider: Arc<dyn StreamProvider>,
    mut kit: KitSessionConfig,
) -> Result<(), Box<dyn std::error::Error>> {
    let sink = JimuInteractionSink::new();
    let approval = JimuApprovalMiddleware::new(sink.clone(), |ctx| {
        matches!(ctx.tool_call.name.as_str(), "write" | "edit")
    });
    kit.middlewares.push(Arc::new(approval));

    let session = Arc::new(KitSession::new(provider, kit)?);
    let harness = Arc::new(JimuHarness::with_interaction_sink(session, sink));

    let config = TuiAppConfig {
        theme_kind: ThemeKind::Auto,
        ..Default::default()
    };
    TuiApp::new(harness, config).run().await?;
    Ok(())
}
```

`JimuHarness` 可按需挂接扩展能力（默认已接通上下文进度条、树形回溯、手动压缩、Skills 与后台事件唤醒）：
- `.with_models(...)`：解锁 `/model` 与 `/effort`；
- `.with_permission_mode(...)`：解锁 `/permissions` 与 `Shift+Tab`；
- `.with_mcp(...)`：解锁 `/mcp`；
- `.with_session_controller(...)` / `.with_branch_model_resolver(...)`：解锁 `/resume`、`/new` 与分支模型元数据还原；
- `.with_rewind_filter(...)`：设置 `/rewind` / `/tree` 默认展示范围（`UserOnly` / `All`）；
- `.with_shell_cwd(...)` / `.with_shell_env_provider(...)`：开启 `!` 本地快捷 Shell（独立进程组运行并剥离 `OSC7577_TOKEN`）；
- `.with_process_manager(...)` / `.with_monitor_manager(...)`：展示活跃后台进程条并支持点击终止。

---

## 3. 接入自定义 Agent Harness（零 `jimu-*` 依赖）

实现 `jimu_tui::harness::TuiHarness` 的 3 个核心方法（`submit` / `subscribe` / `abort`）即可复用全部 UI 能力；高阶能力通过 `capabilities()` 按需返回 `Option<&dyn ...>` 点亮（未实现自动隐藏）：
- `ContextMeterCap`、`ModelPickerCap`、`PermissionModeCap`、`SessionPickerCap`、`RewindCap`、`TasksCap`、`ShellCap`、`SkillsCap`、`McpCap`、`CompactionCap`、`QueueCap`。

交互弹窗通过 `TuiEvent::Interaction(InteractionRequest::...)` 或 `app.controller()` 发起，内置 `ApproveTool`、`AskQuestion`、`ApprovePlan`、`Select`。

---

## 4. 宿主扩展点与终端协议

- **主题定制**：内置 6 套明暗主题 + `Auto`，支持通过 `TuiAppConfig.custom_themes` / `theme_overrides`（`ThemeOverrides`）或 `TuiController` 注入外部自定义主题。
- **工具卡片与 `ChromeSlots`**：
  - `config.tool_renderers.register(name, ...)` 覆盖任意工具渲染卡片；
  - `config.chrome.slots`（`ChromeSlots`）定制 `welcome` / `header` / `above_prompt` / `footer` / `status_line` / `status_flags` / `spinner_override`，以及 `decorate_user_message` / `decorate_tool_row`（返回 `SurfaceDecoration` 支持前后缀包裹、左侧色条或整块替换）；
  - `config.chrome.welcome_logo` 传入内联图片与字符降级像素画；
  - `config.slash_commands` 注入或覆盖自定义斜杠命令；
  - `config.prompt_history_path` / `external_editor` 由宿主注入历史持久化路径（库层零品牌目录硬编码）与外置编辑器。
- **终端集成协议**：
  - **OSC 7501**（程序状态协议）：默认开启，可通过 `ChromeConfig::app_name` 与 `osc7501_enabled` 配置；
  - **OSC 7577**（重启恢复协议）：检测到宿主终端注入的 `OSC7577_TOKEN` 自动启用，通过 `TuiAppConfig::resume_command` 上报恢复命令并在主动退出时清理，所有子进程自动剥离 `OSC7577_TOKEN`。
