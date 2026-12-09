# Jimu Rust 接入指南

本文说明如何在 Rust 项目（如桌面守护进程、服务端、CLI 或多 Agent 宿主如 Meerkat）中按需嵌入 Jimu。

---

## 1. 按场景选对接入层

Jimu 各 Crate 严格解耦，不要引入不需要的上层包：

| 你的使用场景 | 推荐引入的包 | 说明 |
| :--- | :--- | :--- |
| **只需要统一调各家大模型流式 API** | `jimu-ai` + `jimu-http` | 统一 OpenAI Responses / Codex / Completions / Anthropic / Gemini 流式事件与计费，无会话状态 |
| **自己管存储与多 Agent 调度（如 Meerkat）** | `jimu-kit` + `jimu-tools` + `jimu-http` | **最常用推荐组合**：开箱具备会话树、自动压缩、可扩展 Skills、BM25 延迟工具网关、MCP 与内置工作区工具 |
| **嵌入交互式终端** | `jimu-tui` + `jimu-kit` | Inline 主屏与 Fullscreen 副屏共用原生会话、工具卡片和审批 |
| **完全自建上下文管线，只要纯内存回合循环** | `jimu-agent` + `jimu-ai` | 纯内存状态机 + 并发工具执行 + `steer` 插话 + Middleware 切面 |
| **没有外部调度器，单进程需防崩溃重复执行工具** | 在上面基础上加 `jimu-durable` | 内嵌 SQLite WAL 事务级 Checkpoint、会话租约隔离与工具幂等恢复 |

---

## 2. 最小可运行示例（`KitSession` + 内置工具箱）

在 `Cargo.toml` 中按需开启所需工具特性（未开启的特性连同其依赖不会参与编译）：

```toml
[dependencies]
jimu-ai = { path = "../jimu/crates/jimu-ai" }
jimu-http = { path = "../jimu/crates/jimu-http" }
jimu-kit = { path = "../jimu/crates/jimu-kit" }
jimu-tools = { path = "../jimu/crates/jimu-tools", default-features = false, features = ["fs", "patch", "search", "shell", "monitor", "sleep", "web-fetch"] }
```

独立 Rust 宿主调用 `ReqwestTransport::new()` 时创建客户端；`apps/jimu` 则把同样的构造延迟到该会话首次发 HTTP 请求。`ReqwestTransport::new()` 使用默认代理发现。要指定代理，调用 `ReqwestTransport::with_proxy_config(proxy)`。参数 `jimu_http::ProxyConfig` 有四个可选字符串字段：`http_proxy`、`https_proxy`、`all_proxy`、`no_proxy`。传入 `ProxyConfig::default()` 会关闭该传输的自动代理。

进程内嵌入时用布尔字段 `KitSessionConfig.fast` 设置初始快速模式，或在空闲时调用 `KitSession::set_fast(bool)`。`--fast <on|off>` 是 `jimu` 的命令行参数。

OpenAI Responses / Codex Responses 的网络阶段通过 tracing 目标 `jimu::model_network` 发出。Rust 进程内宿主可自行订阅；库不初始化 subscriber 或创建日志文件。

创建带持久化、内置工具与流式输出的会话：

```rust
use futures_util::StreamExt;
use jimu_ai::{ApiKind, Client, Model, ThinkingLevel};
use jimu_http::ReqwestTransport;
use jimu_kit::{KitEvent, KitSession, KitSessionConfig, KitToolSpec};
use jimu_session::JsonlSessionStore;
use jimu_tools::{BuiltinToolKind, BuiltinToolSet, WorkspaceTools, WorkspaceToolsConfig};
use std::sync::Arc;

pub async fn run_example(workspace: &std::path::Path, api_key: String) -> Result<(), Box<dyn std::error::Error>> {
    // 1. 初始化网络传输（Linux/Windows/macOS 自动加载系统根证书）
    let transport = Arc::new(ReqwestTransport::new()?);
    let provider = Arc::new(Client::new(transport.clone()));

    // 2. 选择并构建内置工作区工具
    let tools_cfg = WorkspaceToolsConfig::new(workspace)
        .with_enabled_tools([
            BuiltinToolKind::Read,
            BuiltinToolKind::Write,
            BuiltinToolKind::Edit,
            BuiltinToolKind::Find,
            BuiltinToolKind::Grep,
            BuiltinToolKind::ExecCommand,
        ]);
    let builtin_tools = WorkspaceTools::build(tools_cfg);

    // 3. 配置模型与会话（JSONL 追加式落盘）
    let model = Model::new("deepseek-flash", "deepseek", ApiKind::OpenaiCompletions, "https://api.deepseek.com/v1");
    let store = Arc::new(JsonlSessionStore::open(workspace.join(".jimu/session.jsonl"))?);

    let mut cfg = KitSessionConfig::new(model)
        .with_system_prompt("You are a concise engineering assistant.")
        .with_store(store)
        .with_codemode(true);
    cfg.thinking_level = ThinkingLevel::Medium;
    cfg.api_key = Some(api_key);
    for tool in builtin_tools {
        cfg = cfg.with_resident_tool(tool);
    }

    let session = KitSession::new(provider, cfg)?;

    // 4. 发起对话并消费实时事件流
    // 注意：AgentEvent::MessageUpdate 仅携带增量 `delta`（不按 token 克隆整条消息）；
    // 完整消息在 `MessageEnd` 或回合结束后的 `session.entries_since(...)` / `active_branch_since(...)` 中获取。
    let mut stream = session.prompt_stream("查找项目里的所有 Cargo.toml 并总结工作区结构")?;
    while let Some(event) = stream.next().await {
        if let KitEvent::Agent(agent_ev) = event {
            println!("{agent_ev:?}");
        }
    }
    Ok(())
}
```

> **冷会话按需分页提示**：使用 `JsonlSessionStore` 时，`SessionManager` / `KitSession` 会在压缩及回合落稳后自动驱逐冷/已落盘消息体，通过字节偏移按需水合。高频只读查询优先使用零克隆接口（`has_messages()`、`entry_count()`、`usage_summary()`、`context_usage()`、`entries_since(id)`、`active_branch_since(id)`），避免不必要的全量 `entries()` 读盘。会话显示名可通过 `session.set_session_name("...")` 与 `session.session_name()` 读写（追加 `session_info` 条目，不影响 Prompt Cache）。

---

## 3. 定制内置工具（改名 / 改描述 / 裁剪参数）与注册自定义工具

`WebFetchTool` 默认限制为公网访问。符合公网域名规则的名称可解析到 `198.18.0.0/15` TUN Fake-IP，直接输入该网段的地址仍会被拦截。宿主可用 `private_origin` 判断目标是否需要审批，获批后用 `with_private_origin` 为指定来源开放本地访问。所有请求都拦截 IPv4 和 IPv6 链路本地地址。本地主机名解析到 IPv6 链路本地地址时会剔除这些地址。至少要有一个可用地址，才能继续访问。

`read` 与 `web_fetch` 返回图片前均会做完整解码与结构校验（拒绝截断或损坏的 PNG/JPEG/GIF/WebP 毒化会话历史），并按 `ImageProcessConfig`（默认最大边 `2000px`、编码前体积上限 `3.5 MB`，支持通过 `WorkspaceToolsConfig::with_image` / `WebFetchConfig::with_image` 覆盖或关闭自动缩放）自动缩放；`read` 对超大文本文件采用流式按行读取（不受 16 MiB 整文件上限限制），`grep` 支持可选 `hidden` 参数。

自定义 `HttpTransport` 要消费 `x-no-redirect` 和 `x-resolve-addrs` 控制头，原样返回重定向响应，并确保连接遵守已校验的地址策略。这两个控制头只在工具与传输层之间传递。

### 3.1 覆盖内置工具的描述或隐藏参数
做具体产品时，往往需要针对产品场景改写内置工具提示词、改工具名，或屏蔽某些可选参数并注入固定默认值：

```rust
use jimu_tools::{BuiltinToolKind, DescriptionOverride, ToolDefinitionOverride, WorkspaceToolsConfig};
use serde_json::{Map, json};

let tools_cfg = WorkspaceToolsConfig::new(workspace).with_tool_override(
    BuiltinToolKind::Grep,
    ToolDefinitionOverride {
        rename: Some("search_code".into()),
        description: Some(DescriptionOverride::Append(
            "Prefer fixed_strings=true for exact symbol lookups.".into(),
        )),
        hidden_parameters: vec!["context_lines".into()],
        default_arguments: Map::from_iter([("context_lines".into(), json!(2))]),
        ..Default::default()
    },
);
```

### 3.2 用闭包快速编写宿主自定义工具
```rust
use jimu_agent::{AgentToolResult, ClosureTool};
use jimu_schema::{obj_schema, str_schema, with_description};

let custom_tool = Arc::new(ClosureTool::parallel(
    "get_ticket",
    "Fetch issue details by ticket ID.",
    obj_schema([("id", with_description(str_schema(), "Ticket ID"), true)]),
    |_call_id, args, _cancel, _on_update| Box::pin(async move {
        let id = args["id"].as_str().ok_or("missing id")?;
        Ok(AgentToolResult::text(format!("Ticket {id}: status=open")))
    }),
));
```

---

## 4. 前后台交互终端、`Monitor` 与后台事件唤醒

当启用 `exec_command` / `write_stdin`、`monitor` 和 `sleep` 时，推荐将 `jimu-tools` 的后台事件回调接到 `KitSession` 的后台唤醒收件箱：

1. **短命令与长驻进程合一（`exec_command` + `write_stdin`）**：
   - 默认 `tty=false` 时子进程 `stdin` 接 `/dev/null`（遇读输入即刻 EOF 防假卡死），仅 `tty=true` 分配 PTY 并允许通过 `write_stdin` 发送输入；
   - 命令在 `yield_time_ms`（默认 60s）内退出时直接返回完整结果；
   - 前台命令超过 `yield_time_ms` 未结束时被动转入会话后台池并返回 `session_id`（默认硬超时 300s），退出时不推送 `ShellExited` 回调（仅唤醒正在进行的 `sleep`），模型按需用 `write_stdin` 轮询或 `kill: true` 结束整个进程组；
   - 仅当模型显式传 `background: true`（无默认硬超时）且退出结果尚未被 `write_stdin` 消费时，才在退出时通过 `ShellExited` 附带未读输出唤醒会话（`kill: true` 主动终止不触发唤醒）。
   - `ProcessSessionManager` 与 `MonitorManager` 在 Drop 或调 `shutdown()` 时自动向所有活跃负进程组发送 `SIGKILL`，确保零孤儿进程残留。
2. **事件驱动监听（`monitor`）与自动唤醒**：
   - `monitor` 在后台监听进程 `stdout`（200ms 窗口合并多行，1 分钟超 200 行自动熔断防刷屏，完整输出落盘 `.log`）。
   - 事件推入 `KitSession` 收件箱后：若当前正在执行 `sleep`，立即提前唤醒；若会话空闲，订阅 `subscribe_background_wakeups()` 的宿主直接调用 `session.run_background_turn()` 将合并后的所有事件一次性开一轮后台回复；若正在回复用户消息，则自动排队等当前轮结束。

---

## 5. 可配置 `AGENTS.md` 规则发现、Skills 与动态工具加载

### 5.1 配置多层级 `AGENTS.md` 规则与 Skill 目录策略
Jimu 作为无头引擎**绝不在库层写死任何特定品牌目录（如 `.jimu`）**：默认只识别跨生态中立目录（`.agents/skills`、`~/.agents`），所有回溯边界、候选文件名、自定义目录与字节上限均支持「默认值优先 + 全项覆盖」：

```rust
use jimu_kit::{
    InstructionDiscoveryConfig, SkillDiscoveryConfig, SkillEnableRule, SkillSelector, WalkBoundary,
};

// 1. AGENTS.md 规则加载（默认停在 .git 根、32 KiB 封顶、完全相同正文自动去重防重复）
let instruction_cfg = InstructionDiscoveryConfig {
    cwd: Some(workspace.to_path_buf()),
    walk_boundary: WalkBoundary::ProjectRoot,   // 可选 ProjectRoot | FilesystemRoot | CurrentDirOnly
    user_dirs: vec!["~/.my-app".into()],        // 宿主自定义全局目录（库层默认为空）
    max_bytes: Some(32 * 1024),                 // 传 None 则不限制字节上限
    deduplicate_identical_content: true,        // 多份内容完全一致的 AGENTS.md 自动跳过不重复加载
    ..Default::default()
};

// 2. Skills 目录发现（共用同一套 WalkBoundary）
let skill_cfg = SkillDiscoveryConfig {
    cwd: Some(workspace.to_path_buf()),
    walk_boundary: WalkBoundary::ProjectRoot,
    project_skill_dirs: vec![".my-app/skills".into(), ".pi/skills".into()],
    include_agents_skills: true,                // 扫描项目与全局 .agents/skills
    include_user_skills: true,                  // 测试隔离时设为 false
    rules: vec![SkillEnableRule {
        selector: SkillSelector::ByName("legacy-helper".into()),
        enabled: false,
    }],
    ..Default::default()
};
```

- **保前缀缓存 + 自动热加载 + 压缩防遗忘**：`AGENTS.md` 通过具名上下文块注入，首轮进入缓存前缀，触发自动压缩（Pre-Turn / Mid-Turn 每次发请求前按 `cw - (min(max_output, 20k) + 13k)` 阈值触发，遇超窗报错自动反应式压缩重试，不做 Post-Turn 空转压缩）后原样保留不会丢失；`Skills` 默认在每轮 `prompt` 前自动重扫（可通过 `with_auto_reload_skills(false)` 关闭），增删、移动或软链重定向时只在末尾追加 `# Skills changed` 增量，原地修改正文静默不刷屏；桌面端如需在空闲时实时刷新 UI（如 `/` 命令列表），可调用 `let _watcher = session.watch_skills(|catalog| { ... })?;`（基于 `watch` feature，自动监听尚不存在的祖先目录与防环软链，Drop 即停止）。

### 5.2 延迟加载海量工具与 MCP
- 固定高频工具用 `KitToolSpec::resident(tool)`；
- 低频或 MCP 工具用 `KitToolSpec::deferred(tool)`（或设置 `auto_defer_threshold_bytes` 超阈值自动转延迟）；
- 模型通过 `tool_search`（BM25 分词打分）按需查 Schema、用 `call_tool` 执行（返回结果的 `details.delegated_tool` 原生携带真实工具名与参数，UI 可直接渲染真实工具卡片），顶层 `tools` 列表整场会话一字不变。

### 5.3 注入仅模型可见的隐藏上下文（`is_meta`）
当宿主需要追加系统提醒、外部事件唤醒或运行中协议纠偏（模型可见、聊天 UI 不可见）时，按注入时机直接调用对应接口，无需手拼或正则过滤：

```rust
// 1. 轮前排队伴随注入（随下一次用户提问一起发出）
session.set_context("git_status", "branch: main");      // 同名同值自动去重（保缓存）
session.append_context("Detected external file edit."); // 一次性 <system-reminder>
session.append_meta("<custom-hint>...</custom-hint>");  // 一次性无额外包装的隐藏 UserMessage

// 2. 无用户发言，直接用隐藏消息触发一轮推理（如定时心跳、外部事件触发）
let _ = session.prompt_meta("Check pending background notifications.").await?;

// 3. 运行中动态注入隐藏纠偏 / 提醒（不触发 UI 的 Steered 用户气泡事件）
session.steer_meta("protocol-fix", "<system-reminder>Finish tool calls before replying.</system-reminder>");
session.follow_up_meta("post-check", "Verify formatting before finishing.");

// 4. UI 渲染过滤：messages() 保留完整消息（含 user.is_meta == true），visible_messages() 仅返回用户可见对话
let chat_history = session.visible_messages();
```
- `jimu-durable` 同样提供事务级 `engine.set_context(...)`、`engine.append_meta(...)` 与 `engine.submit_meta(...)`。

---

## 6. 拦截切面（权限审批与输出密钥脱敏）

不要为了加审批或打码去重写工具实现，直接挂载 `AgentMiddleware`（工具与回合级）和 `jimu_kit::SessionLifecycleHook`（输入与压缩级）：
- `AgentMiddleware::before_tool_call`：拦截敏感工具（如 `exec_command` / `write` / `edit`）弹出用户确认，拒绝时设 `block: true` 返回原因，也可通过 `args_override` 改写参数。
- `AgentMiddleware::after_tool_call`：统一扫描工具输出文本，对注入过的 API Key / 凭证做打码脱敏，或将超长输出落盘截断。
- `SessionLifecycleHook`（通过 `KitSessionConfig::with_lifecycle_hook` 注册）：覆盖 `before_prompt`（前台输入拦截或注入隐藏上下文）、`before_compaction`（拦截压缩或追加摘要指令）与 `after_compaction`（压缩后回注上下文）。

---


## 7. Rust 原生终端入口

将现有 `KitSession` 包装为 `JimuHarness` 交给 `TuiApp`（需启用 `jimu-tui` 的 `jimu` feature；不启用时 `jimu-tui` 零 `jimu-*` 依赖，可直接对接其他自定义 Harness）：

```rust
use jimu_kit::KitSession;
use jimu_tui::{
    app::{TuiApp, TuiAppConfig},
    jimu::JimuHarness,
};
use std::{io, sync::Arc};

async fn run_terminal(session: Arc<KitSession>) -> io::Result<()> {
    let harness = Arc::new(JimuHarness::new(session));
    TuiApp::new(harness, TuiAppConfig::default()).run().await
}
```

按需勾选 Feature、自定义 Harness 接入、6 套明暗主题、审批弹窗与工具卡片定制见 [Rust 终端界面](guide-tui.md)。

## 服务端工具与订阅模型

`Model.server_tools` 接受 `Vec<serde_json::Map<String, Value>>`。每个对象直接对应目标 API 文档中的一个 `tools[]` 元素。例如 Gemini 的代码执行声明为 `{"codeExecution":{}}`。OpenAI Responses、Codex、Chat Completions、Anthropic Messages 和 Gemini 共用这个入口。上游决定支持的工具、字段和模型组合。配置在创建会话时设置。

```rust
model.server_tools.push(serde_json::from_value(serde_json::json!({
    "type": "code_interpreter", "container": { "type": "auto" }
}))?);
```

通过 `AssistantBlock::Provider(block)` 读取结果原文，通过 `TextContent.annotations` 读取正文引用。Agent 自动处理 Anthropic 暂停续轮。使用托管 MCP 并需要审批时，实现 `AgentMiddleware::approve_server_tool`，返回 `Some(true)` 或 `Some(false)`。所有中间件均返回 `None` 时拒绝。

使用 `jimu_ai::oauth::fetch_codex_models` 获取当前订阅的模型、上下文窗口、推理档位、可见性和优先级。这是目录 GET 请求。嵌入式宿主自行决定缓存位置和刷新时间。
