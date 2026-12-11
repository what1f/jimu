# Jimu Rust SDK 接入指南

本文说明如何在 Rust 宿主（桌面守护进程、服务端、CLI 或多 Agent 宿主如 Meerkat）中按需嵌入 Jimu。

---

## 1. 按场景选对接入层

Jimu 各 Crate 严格单向解耦，按需引入，不拉无用上层依赖：

| 使用场景 | 推荐引入的包 | 说明 |
| :--- | :--- | :--- |
| **仅统一调用多服务商流式 API** | `jimu-ai` + `jimu-http` | 统一 OpenAI Responses / Codex / Completions / Anthropic / Gemini 流式协议与 OAuth，无会话状态 |
| **纯内存回合循环（完全自建存储）** | `jimu-agent` + `jimu-ai` | 回合状态机、并发工具调度、`steer`/`follow_up`/`abort` 与 Middleware |
| **单会话内核 + 内置工具（最轻量推荐）** | `jimu-kit` + `jimu-tools` + `jimu-http` | 会话树、保前缀压缩、Skills 增量 Diff、BM25 延迟网关、MCP Client 与内置工具箱 |
| **需要开箱即用的宿主能力（Provider 路由 / MCP Hub / Hooks / 审批）** | 在上层基础上加 `jimu-host` | 全项可选开关、零品牌目录硬编码，直接复用与 `jimu` CLI 同源的宿主编排链路 |
| **嵌入交互式终端 UI** | `jimu-tui`（`features = ["jimu"]`） | 双屏终端框架原生直连 `KitSession`，见 [guide-tui.md](guide-tui.md) |
| **Experimental：常驻守护进程事务级崩溃恢复** | `jimu-durable` | SQLite WAL 事务 Checkpoint、租约隔离与挂起唤醒（独立实验内核） |

---

## 2. 最小可运行示例（`KitSession` + 内置工具）

在 `Cargo.toml` 中按需勾选 `jimu-tools` 特性（未选工具连同依赖不会参与编译）：

```toml
[dependencies]
jimu-ai = { path = "../jimu/crates/jimu-ai" }
jimu-http = { path = "../jimu/crates/jimu-http" }
jimu-kit = { path = "../jimu/crates/jimu-kit" }
jimu-tools = { path = "../jimu/crates/jimu-tools", default-features = false, features = ["fs", "patch", "search", "shell", "monitor", "sleep", "web-fetch"] }
```

```rust
use futures_util::StreamExt;
use jimu_ai::{ApiKind, Client, Model, ThinkingLevel};
use jimu_http::ReqwestTransport;
use jimu_kit::{KitEvent, KitSession, KitSessionConfig};
use jimu_session::JsonlSessionStore;
use jimu_tools::{BuiltinToolKind, WorkspaceTools, WorkspaceToolsConfig};
use std::sync::Arc;

pub async fn run_example(workspace: &std::path::Path, api_key: String) -> Result<(), Box<dyn std::error::Error>> {
    // 默认继承系统根证书与代理；如需显式指定或关闭代理，使用 ReqwestTransport::with_proxy_config(ProxyConfig)
    let transport = Arc::new(ReqwestTransport::new()?);
    let provider = Arc::new(Client::new(transport));

    let builtin_tools = WorkspaceTools::build(
        WorkspaceToolsConfig::new(workspace).with_enabled_tools([
            BuiltinToolKind::Read,
            BuiltinToolKind::Write,
            BuiltinToolKind::Edit,
            BuiltinToolKind::Find,
            BuiltinToolKind::Grep,
            BuiltinToolKind::ExecCommand,
        ]),
    );

    let model = Model::new("deepseek-flash", "deepseek", ApiKind::OpenaiCompletions, "https://api.deepseek.com/v1");
    let store = Arc::new(JsonlSessionStore::open(workspace.join(".my-app/session.jsonl"))?);

    let mut cfg = KitSessionConfig::new(model)
        .with_system_prompt("You are a concise engineering assistant.")
        .with_store(store)
        .with_codemode(true);
    cfg.thinking_level = ThinkingLevel::High;
    cfg.api_key = Some(api_key);
    for tool in builtin_tools {
        cfg = cfg.with_resident_tool(tool);
    }

    let session = KitSession::new(provider, cfg)?;
    let mut stream = session.prompt_stream("查找项目里的所有 Cargo.toml 并总结工作区结构")?;
    while let Some(event) = stream.next().await {
        if let KitEvent::Agent(agent_ev) = event {
            println!("{agent_ev:?}");
        }
    }
    Ok(())
}
```

**常用运行时提示**：
- **零克隆只读查询**：落盘会话在回合落稳和压缩后自动驱逐冷消息体，查询状态优先用 `has_messages()`、`entry_count()`、`usage_summary()`、`context_usage()`、`entries_since(id)`、`active_branch_since(id)`；会话显示名用 `set_session_name(...)` / `session_name()`。
- **Fast 模式与诊断**：初始化设 `KitSessionConfig.fast`，空闲切换调 `KitSession::set_fast(bool)`；网络阶段诊断通过 `tracing` 目标 `jimu::model_network` 发射，库层不自动建文件或初始化 subscriber。

---

## 3. 定制内置工具与注册自定义工具

### 3.1 覆盖内置工具定义（改名 / 改描述 / 隐藏参数）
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
> 若实现自定义 `HttpTransport` 供 `WebFetchTool` 使用，须尊重 `x-no-redirect` 与 `x-resolve-addrs` 控制头并原样返回重定向响应，以保证逐跳 SSRF 校验生效；需要授权指定本地来源时可通过 `private_origin` / `with_private_origin` 控制。

### 3.2 用闭包编写宿主自定义工具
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

## 4. `AGENTS.md` 发现、Skills、延迟工具与隐藏上下文

### 4.1 中立可配的指令与 Skills 发现
库层零品牌目录硬编码，所有策略均「默认值优先 + 全项可覆盖」：

```rust
use jimu_kit::{
    InstructionDiscoveryConfig, SkillDiscoveryConfig, SkillEnableRule, SkillSelector, WalkBoundary,
};

let instruction_cfg = InstructionDiscoveryConfig {
    cwd: Some(workspace.to_path_buf()),
    walk_boundary: WalkBoundary::ProjectRoot, // ProjectRoot | FilesystemRoot | CurrentDirOnly
    user_dirs: vec!["~/.my-app".into()],
    max_bytes: Some(32 * 1024),               // None 表示不限
    deduplicate_identical_content: true,
    ..Default::default()
};

let skill_cfg = SkillDiscoveryConfig {
    cwd: Some(workspace.to_path_buf()),
    walk_boundary: WalkBoundary::ProjectRoot,
    project_skill_dirs: vec![".my-app/skills".into()],
    include_agents_skills: true,
    include_user_skills: true,
    rules: vec![SkillEnableRule {
        selector: SkillSelector::ByName("legacy-helper".into()),
        enabled: false,
    }],
    ..Default::default()
};
```
- Skills 默认每轮对话前自动重扫（可用 `with_auto_reload_skills(false)` 关闭），桌面端可调用 `session.watch_skills(|catalog| { ... })`（`watch` feature）实时监听。
- 固定高频工具用 `KitToolSpec::resident(tool)`，低频或 MCP 工具用 `KitToolSpec::deferred(tool)`（或配 `auto_defer_threshold_bytes` 自动转延迟），由 `tool_search` / `call_tool` 按需加载。

### 4.2 仅模型可见的隐藏上下文（`is_meta`）
```rust
// 轮前伴随注入
session.set_context("git_status", "branch: main");      // 同名同值去重
session.append_context("Detected external file edit."); // 一次性 <system-reminder>
session.append_meta("<custom-hint>...</custom-hint>");  // 无包装隐藏消息

// 无用户发言直接触发隐藏轮次 / 运行中隐藏插话（不触发 UI Steered 气泡）
let _ = session.prompt_meta("Check pending background notifications.").await?;
session.steer_meta("protocol-fix", "<system-reminder>Finish tool calls first.</system-reminder>");
session.follow_up_meta("post-check", "Verify formatting before finishing.");

// UI 过滤展示
let chat_history = session.visible_messages();
```

### 4.3 后台事件唤醒
启用 `monitor` / `sleep` 时，将 `MonitorManager` 的后台事件回调接入 `KitSession` 唤醒收件箱，并订阅 `session.subscribe_background_wakeups()`：多步工具回合进行中到达的事件会在当前回合下一轮推理前直接吸收；会话空闲时调用 `session.run_background_turn()` 将合批事件作为新一轮推理处理；若正在 `sleep` 会自动提前打断。`exec_command` 始终为纯 Pull（`write_stdin` 拉取，不触发后台唤醒回合）。关闭会话时调用 `ProcessSessionManager::shutdown()` / `MonitorManager::shutdown()` 回收所有子进程组。

---

## 5. 拦截切面、原生服务端工具与可选 `jimu-host`

### 5.1 底层切面（`AgentMiddleware` + `SessionLifecycleHook`）
不要为了审批或输出脱敏去重写工具，直接挂载切面：
- `AgentMiddleware::before_tool_call`：审批确认、拒绝（`block: true`）或 `args_override` 改参；
- `AgentMiddleware::after_tool_call`：统一输出脱敏或截断；
- `AgentMiddleware::approve_server_tool`：决定服务商远程 MCP 审批（全部中间件返回 `None` 时默认拒绝）；
- `SessionLifecycleHook`：覆盖 `before_prompt`、`before_compaction`、`after_compaction`。

### 5.2 可选标准宿主层（`jimu-host`）
若你的 Rust 宿主不想自己重造多服务商路由、多 MCP 托管、声明式 Hooks、一次性 Command Tools 或统一 4 档权限审批，直接引入 `jimu-host` 并按需开启所需模块（未配置的模块默认关闭、零额外开销），同时保持全端同源行为。

### 5.3 原生服务端工具与 Codex 目录
- `Model.server_tools` 接受 `Vec<serde_json::Map<String, Value>>`（直接填上游原生 `tools[]` 对象，在会话创建时快照锁定）；原生结果保存在 `AssistantBlock::Provider(block)`，引用在 `TextContent.annotations`。
- 订阅模型目录通过 `jimu_ai::oauth::fetch_codex_models` 查询，缓存路径与刷新时机由宿主自行控制。
