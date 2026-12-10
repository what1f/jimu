# Jimu 仓库维护规范

Jimu 是面向全端嵌入（Rust / Swift / ACP / JSONL RPC / CLI）的超轻量、模块化、无头（Headless）Agent 运行时引擎。本文件是仓库的工程宪法：只定义定位、品味、分层边界、不可违背的运行时不变量与交付门禁。

---

## 1. 文档分层与单一真源（SSOT）

**严禁把同一条实现细节复制粘贴到多份文档，严禁往 `AGENTS.md` 或 `docs/architecture.md` 追加 PR 补丁流水账。** 每类信息只允许有一处真源：

| 文档 | 唯一职责 | 何时更新 |
| :--- | :--- | :--- |
| `AGENTS.md` | 工程宪法：定位、品味、分层与包依赖红线、核心不变量、门禁与提交规约 | 仅当架构边界、Crate 拓扑、核心不变量或门禁变更时 |
| `docs/architecture.md` | 架构哲学、三层边界、包拓扑与核心机制设计思路（不写调参和 CLI 用法） | 仅当分层拓扑或核心机制设计变更时 |
| `docs/guide-{rust,swift,tui}.md` | 面向嵌入方开发者的 SDK / Crate 接入指南（选包、示例、扩展钩子、平台边界） | 仅当对应语言公开 API 或平台边界变更时 |
| `docs/guide-{acp,rpc}.md` | 面向集成方的协议契约（编辑器配置 / JSONL 命令、事件与双向审批协议） | 仅当 ACP / RPC 协议契约变更时 |
| `apps/jimu/docs/*.md` | `jimu` CLI 最终用户的唯一产品手册（参数、配置、快捷键、模型、Hooks、排障日志） | CLI 行为、参数、配置项或排障日志变更时 |
| `README.md` | 项目定位名片、文档导航与构建命令 | 顶层定位、文档导航或构建方式变更时 |

> 内部调参（超时、字节上限、防抖窗口）、单点 Bug Fix 与上游兼容细节由代码注释与 commit message 承载，不进入架构宪法文档。

---

## 2. 工程定位、品味与单链路铁律

1. **只做单会话无头内核，不越界做多 Agent 宿主**：
   - **归 Jimu 管的**：多模型流式协议、回合循环、会话树与保前缀压缩、单源内置工作区工具、Skills 发现与增量同步、延迟工具网关、可选标准宿主组件（Provider 路由、MCP 托管、声明式 Hooks / Command Tools、统一权限审批）、会话级后台事件唤醒。
   - **归上层产品宿主（如 Dora / Meerkat）管的**：跨会话持久化 Cron 调度、多 Agent 派生协作（Workers）、产品级 UI 弹窗（审批卡片、提问卡片）、系统通知与宿主原生工具（日历、窗口控制等）。
2. **三层单链路，严禁交互层分叉（硬红线）**：
   - **L1 纯单会话内核（`crates/jimu-{schema,ai,agent,session,codemode,tools,kit}`）**：无配置格式绑定、无品牌目录依赖，提供单会话状态机与全部原子能力。
   - **L2 可选标准宿主层（`crates/jimu-host`）**：将跨模式、跨产品通用的运行时能力（`ProviderStore`、`McpHub`、`HookRuntime`、`CommandTools`、`UnifiedApprovalMiddleware`、`HostSession`、会话扫描与侧车元数据）沉淀为库级可选模块，**全项可配置/可关闭**，供 TUI / ACP / RPC / Print 以及 Rust / Swift 宿主直接复用，避免接入方重复造轮子。
   - **L3 极薄交互与语言绑定层（`apps/jimu/src/modes/{tui,acp,rpc,print}`、`crates/jimu-ffi`、`swift/JimuKit`）**：只负责协议翻译、UI 渲染与实现极薄的 `ApprovalBroker` / 事件转发。
   - **架构禁令**：
     - **严禁**在 `apps/jimu/src/modes/*` 中直接 `impl AgentMiddleware`（工具与服务端工具审批必须走 `jimu-host` 唯一审批管线）；
     - **严禁**在任何 mode 中定义第二套 `PermissionMode` 枚举或独立的工具权限分类；
     - **严禁**在单个 mode 中私自实现跨端通用的会话能力（如重命名、热重载、生命周期 Hook 触发、后台唤醒）；底层通用能力必须内核/宿主单源实现，并同步透出到全端（Rust SDK、FFI/Swift、TUI、ACP、RPC）。
3. **内置工具单源实现 + 按需裁剪**：
   - 标准内置工作区工具只在 `jimu-tools`（Rust）实现一份；Rust 侧靠 Cargo Features 裁剪，Swift `.xcframework` 靠独立 C 构造入口配合链接器 `-dead_strip` 自动剔除未引用工具及其重型依赖。
4. **纯库中立 + 「默认值优先、全项可配」**：
   - 任何库级包（`crates/*`、`swift/Sources/JimuKit`）**严禁**硬编码 `.jimu`、`~/.jimu` 等特定产品目录；库层默认只识别跨生态公共标准（`.agents/skills`、`~/.agents`、`AGENTS.override.md`、`AGENTS.md`），产品目录与策略（回溯边界、上限、去重、开关）一律通过配置注入。
5. **双轨网络栈**：
   - CLI / Linux / Windows / 服务端使用 `jimu-http`（`reqwest` + `rustls` + 系统根证书，零 OpenSSL 动态依赖）。
   - macOS / iOS 原生 SDK（`jimu-ffi` + `JimuKit`）**严禁**引入 `jimu-http` / `reqwest` / `rustls`，统一经 `HttpTransport` 桥接系统无痕 `URLSession`。`jimu-host` 内所有联网能力同样只依赖 `HttpTransport` 抽象，确保可无缝接入苹果端。
6. **未发布阶段：零兼容、零迁移、零死代码**：
   - 接口或格式不合理时直接改为最干净的终态并彻底删除旧代码，严禁保留兼容垫片或旧字段 fallback。

---

## 3. Workspace 包依赖单向红线与平台限制

每个 Crate 必须独立可用，严禁反向依赖或跨层耦合：

| 层级 | Crate | 职责边界 | 硬性依赖与平台红线 |
| :---: | :--- | :--- | :--- |
| L1 | `jimu-schema` | JSON Schema 构建、三遍参数纠偏、内置 NFA `pattern` 校验 | **仅** `serde`、`serde_json`（禁 `regex`、`thiserror`） |
| L1 | `jimu-ai` | 多模型流式线协议、跨模型 Handoff、OAuth PKCE、`HttpTransport` 抽象 | 零 `tokio`、零 `reqwest`、零 TLS；兼容 iOS / Wasm |
| L1 | `jimu-http` | 基于 `reqwest` + `rustls` + 系统根证书的 `HttpTransport` 实现 | 仅独立 Rust 宿主与 `apps/jimu` 引用；**禁入 `jimu-ffi`** |
| L1 | `jimu-agent` | 纯内存回合循环、并发/串行工具调度、`steer`/`follow_up`/`abort`、Middleware | 零 `tokio`、零磁盘与子进程调用 |
| L1 | `jimu-codemode` | 受限 QuickJS（禁 JIT 满足 iOS App Store 合规）工具编排沙盒 | 零网络、零文件系统，强制内存上限与超时 |
| L1 | `jimu-session` | 追加式会话树（内存 / JSONL）、`fork`、具名 `<system-reminder>` 去重、保前缀压缩 | 仅依赖 `jimu-agent` |
| L1* | `jimu-durable` | **Experimental**：单机 SQLite WAL 事务级可恢复内核（面向后台常驻/无人值守长任务） | 独立事务执行模型，不反向侵入轻量内存内核 |
| L1 | `jimu-tools` | 模块化内置工作区工具箱 + Schema 覆盖 + 唯一 `PermissionMode` / 权限分类 | 子进程工具须用 `#[cfg(not(target_os = "ios"))]` 隔离，保证 `aarch64-apple-ios` 可编译 |
| L1 | `jimu-kit` | 单会话无头组装（`KitSession`、Skills 与增量 Diff、BM25 延迟网关、MCP Client、后台唤醒收件箱） | 关 `stdio` 时零 `tokio`；`watch` 仅非 Wasm / 非 iOS 引入 `notify` |
| L2 | `jimu-host` | 可选标准宿主层（`HostSession`、唯一审批+Hook 管线、`ProviderStore`、`McpHub`、`HookRuntime`、`CommandTools`、会话扫描） | 零品牌目录硬编码；联网只走 `HttpTransport`（**禁引 `jimu-http`/`jimu-tui`**）；子进程能力须隔离 iOS |
| L3 | `jimu-tui` | 框架中立双屏终端 UI（默认零 `jimu-*` 依赖；可选 `jimu` feature 直连 `KitSession`） | 重型媒体能力按 feature 可选；隔离 iOS；**禁入 `jimu-ffi`**；`apps/jimu` 仅通过可选 `tui` feature 引入 |
| L3 | `jimu-ffi` | C-ABI 静态库桥接层（薄包装 `KitSession`、内置工具、OAuth 与按需 `jimu-host` 能力） | **严禁**引入 `jimu-http` / `reqwest` / `rustls` / `jimu-tui` |
| L3 | `apps/jimu` | 统一 CLI 入口（参数解析、`~/.jimu` 品牌目录与项目信任、内嵌用户手册、TUI/ACP/RPC/Print 极薄适配器） | RPC/ACP 的 `stdout` 仅输出协议 JSON；`--no-default-features` 保持零 `jimu-tui` 依赖 |

---

## 4. 核心运行时不变量（铁律）

任何改动涉及提示词、协议、工具、会话或终端渲染，必须守住以下五条不变量：

1. **Prompt Cache 前缀绝对稳定**：
   - 会话建立后，基础系统指令与顶层常驻 `tools` 列表（含参数属性顺序与服务端 `server_tools` 快照）整场字节级恒定；动态工具增减一律走延迟网关（`tool_search` / `call_tool` / `exec`）。
   - 动态上下文走具名去重尾部追加 `<system-reminder>`；显式 Skill 引用统一在 `jimu-kit` 内核以 `is_meta = true` 隐藏消息展开，**严禁前端改写 `UserMessage` 原文**；Skills 中途增删仅尾部追加增量 Diff。
   - 自动压缩仅在模型请求前（Pre-Turn / Mid-Turn）触发，不做回合结束后空转压缩；摘要请求优先复用父前缀命中缓存，失败须有连续熔断保护。
2. **多协议与跨模型无损切换**：
   - 跨模型/端点 Handoff、私有推理签名降级与 Token 估算均以 `jimu-ai` 为单一真源；相邻 `user` 消息在需要交替角色的协议层自动合并；服务端工具原生结果按同源 `(provider, api, id, endpoint)` 回放。
   - 严禁往助手正文 `text` 拼接系统截断提示（截断一律通过 `StopReason::Length` 表达）。
   - 协议请求头与会话亲和字段不得破坏 Prompt Cache 前缀，且不泄露凭据或污染协议 `stdout`。
3. **进程、网络与取消安全**：
   - Unix 非 PTY 子进程必须独立进程组（`setsid` / 回退 `setpgid`）脱离 `/dev/tty`，并剥离 `OSC7577_TOKEN`；超时、取消或会话关闭时对负进程组 `SIGKILL` 回收，零孤儿进程。
   - `abort()` 必须推进底层收尾并清理未消费 `steer` 队列，即使外部不再轮询事件流，下一次调用也不得误报 `Busy`。
   - `web_fetch` 逐跳校验重定向与地址范围，拦截内网与链路本地地址；文件写入遇软链接时写入真实目标；Swift `URLSession` 必须无痕（`ephemeral`、`urlCache = nil`）。
4. **低内存稳态与零放大热路径**：
   - 落盘会话按字节偏移索引并自动驱逐冷/静息态消息体，元数据查询零克隆、按需水合；`MessageUpdate` 仅传增量 `delta`；线协议适配器在网络 `.await` 前释放请求副本；TUI 语法高亮与滚屏缓存有界且空闲可回收。
5. **交互首屏零阻塞**：
   - CLI / TUI / ACP 首屏与已选模型首轮请求不得阻塞等待远程模型目录或终端异步探测回包，候选目录在后台异步刷新且不静默替换当前已选模型。

---

## 5. 测试、代码风格与提交门禁

- **永久禁止单元测试**：严禁在任何 `src/` 文件中出现 `#[cfg(test)]`（合入前必检 `! rg -n "#\[cfg\(test\)\]" crates/*/src apps/*/src`）。
- **只写极简核心业务 E2E**：统一放在 `crates/*/tests/*_e2e.rs`、`apps/*/tests/*_e2e.rs` 或 `swift/Tests/`；每个核心能力 1~3 条端到端主干用例，测试零时间依赖（严禁 `sleep` 轮询或硬编码耗时阈值）。
- **零告警门禁**：
  - `cargo fmt --all --check`
  - `cargo clippy --workspace --all-targets --all-features -- -D warnings`
  - `cargo test --workspace --all-features`
  - 改动 `jimu-ffi` 或 `swift/` 时必跑：`./swift/scripts/build-xcframework.sh --all-platforms --zip` 与 `swift test --package-path swift`。
- **Git 与发版卫生**：
  - 版本号以根 `Cargo.toml` 的 `[workspace.package].version` 为单一真源；严禁提交密钥、`.env`、`target/`、`.build/` 或 `*.xcframework`。
  - 严禁 `git add .` / `git add -A`，必须按明确路径提交：`git commit -m "..." -- <paths>`；Commit 信息禁止写 `Closes #N` / `Fixes #N`；未经明确指示严禁 `git push`。
