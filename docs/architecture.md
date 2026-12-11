# Jimu 架构与设计边界

> **定位**：用 Rust 编写的超轻量、模块化、Prompt Cache 友好的无头（Headless）Agent 运行时引擎。底层提供纯无头单会话内核与单源可裁剪工具箱，中层提供全项可选的标准宿主组装件，上层以极薄适配器原生驱动 **Rust SDK、Swift 6 SDK（`JimuKit`）、TUI、ACP 与 JSONL RPC**。

---

## 1. 核心设计哲学

### 1.1 微内核 + 单源工具箱 + 可选标准宿主层
传统 Agent 框架往往陷入两个极端：要么内核极简、工具匮乏，导致每个上层产品都要重写检索/终端/MCP/审批/Provider 路由；要么把 CLI 配置、界面逻辑和引擎揉成一团，无法嵌入桌面 App 或移动端。

Jimu 用三层清晰切分解决这个矛盾：
- **L1 核心极度纯粹**：`jimu-schema`、`jimu-ai`、`jimu-agent`、`jimu-session`、`jimu-kit` 零网络库绑定、零品牌目录硬编码，可在桌面、服务端、iOS 甚至边缘沙盒中直接嵌入。
- **内置工具单源可裁剪**：工业级工作区工具（`fs`、`patch`、`search`、`shell`、`monitor`、`sleep`、`web-fetch`）只在 `jimu-tools` 实现一份。Rust 靠 Cargo Features 裁剪，预编译苹果 SDK（`.xcframework`）靠独立 C 构造入口配合链接器 `-dead_strip` 剔除未用工具的重型依赖，终结多语言重复造轮子。
- **L2 通用宿主能力做成库级可选项**：`ProviderStore`、`McpHub`、`HookRuntime`、`CommandTools`、统一权限审批管线与 `HostSession` 不锁死在 CLI 二进制里，而是抽成中立的 `jimu-host` 库（全项可开关、默认不绑具体品牌目录），让 TUI / ACP / RPC 与外部宿主（Dora、Meerkat 等）共享同一套底层链路，需要就开、不需要就关。

### 1.2 单会话引擎 vs 多 Agent 产品宿主的边界
Jimu 严格守住**单会话运行时**边界，不与上层产品宿主抢全局调度权：

```mermaid
flowchart TB
    subgraph Product["产品宿主层（Dora / Meerkat / 业务 App）"]
        Sched["跨会话调度：持久化 Cron · 多 Agent 派生协作（Workers）· 外部 Webhook"]
        UI["产品交互与原生集成：审批弹窗 · 选择题卡片 · 系统通知 · 日历/窗口等平台工具"]
    end

    subgraph Jimu["Jimu 单会话运行时"]
        L2["L2 可选标准宿主层（jimu-host）：HostSession · 统一审批+Hook 管线 · ProviderStore · McpHub · CommandTools"]
        L1["L1 纯无头内核（jimu-kit + jimu-tools + jimu-session + jimu-agent + jimu-ai）"]
    end

    Product -->|"按需启用 L2 模块，或直接对接 L1 挂自定义 Middleware/工具"| L2
    L2 --> L1
```

### 1.3 两种内核执行模型的分工
- **实时轻量内核（`jimu-agent` + `jimu-session`，主力稳定）**：纯内存回合循环 + 追加式 JSONL 会话树，零事务开销、极低延迟，面向本地 CLI / TUI / ACP / 桌面端与移动端交互会话。
- **事务级可恢复内核（`jimu-durable`，Experimental）**：对标 Pi Durable 的设计定位，基于单机 SQLite WAL 实现“先提交再可见（Commit-before-visible）”、租约隔离、幂等提交、挂起/信号唤醒与崩溃续跑，面向后台常驻守护进程与无人值守长任务（待服务端/守护进程场景正式接入时再与 `jimu-kit` / `jimu-host` 扩展生态对齐）。

---

## 2. 三层架构与 Workspace 包拓扑

**单链路原则**：底层能力只在 L1 / L2 实现一份；L3 各个交互入口（TUI / ACP / RPC / Print / FFI）只能做协议翻译、UI 渲染与极薄的 `ApprovalBroker` 转发，**禁止在交互层重写审批状态机、权限枚举、Hook 编排或会话生命周期**。

```mermaid
flowchart TD
    subgraph L3["L3 极薄交互与语言绑定层"]
        Swift["swift/JimuKit (Swift 6 Actor SDK)"]
        FFI["jimu-ffi (C-ABI 静态库，零 reqwest/rustls)"]
        TUI["jimu-tui (框架中立双屏 TUI + 可选 jimu feature)"]
        CLI["apps/jimu (统一 CLI · modes/{tui,acp,rpc,print} 极薄适配器)"]
    end

    subgraph L2["L2 可选标准宿主组装层（全项可开关、零品牌目录硬编码）"]
        Host["jimu-host (HostSession · UnifiedApprovalMiddleware · ProviderStore · McpHub · HookRuntime · CommandTools)"]
        HTTP["jimu-http (reqwest + rustls + 系统根证书)"]
    end

    subgraph L1["L1 纯无头单会话内核"]
        Kit["jimu-kit (KitSession · Skills Diff · BM25 延迟网关 · MCP Client · Wakeup Inbox)"]
        Tools["jimu-tools (单源可裁剪工具箱 · Schema 覆盖 · 唯一 PermissionMode)"]
        CodeMode["jimu-codemode (受限 QuickJS 沙盒)"]
        Session["jimu-session (会话树 · Fork · 去重上下文 · 保前缀压缩)"]
        Durable["jimu-durable (Experimental · SQLite WAL 事务恢复内核)"]
        Agent["jimu-agent (Turn Loop · 并发调度 · Steer · Middleware)"]
        AI["jimu-ai (多服务商流式协议 · 跨模型 Handoff · OAuth · HttpTransport)"]
        Schema["jimu-schema (Schema 构建 · 参数纠偏 · NFA 校验)"]
    end

    Swift --> FFI
    FFI --> Kit
    FFI --> Tools
    FFI -.->|"可选，经 HttpTransport"| Host
    TUI -.->|"可选 jimu feature"| Kit
    CLI --> Host
    CLI --> HTTP
    CLI -.->|"可选 tui feature"| TUI

    Host --> Kit
    Host --> Tools
    Kit --> Session
    Kit --> CodeMode
    Durable --> Session
    Tools --> Agent
    CodeMode --> Schema
    HTTP --> AI

    Session --> Agent
    Agent --> AI
    AI --> Schema
```

> `jimu-tui` 默认零 `jimu-*` 依赖，内部按 `engine`（渲染/输入原语）→ `harness`（`TuiHarness` 契约）→ `ui`（视图）→ `app`（事件循环与终端协议）分层；启用 `jimu` feature 后原生直连 `KitSession`，与 iOS / `jimu-ffi` 完全隔离。

---

## 3. 五大核心架构机制

### 3.1 双轨网络传输与安全边界
- **双轨 `HttpTransport`**：桌面 CLI / Linux / Windows / 服务端注入 `jimu-http`（纯 Rust `reqwest` + `rustls` + 系统根证书），单文件零 OpenSSL 动态依赖；macOS / iOS 通过 `jimu-ffi` 桥接系统原生无痕 `URLSession`，天然继承系统代理、VPN 分流与 iOS 网络权限，省去双份 TLS 体积。
- **网页访问安全边界**：`web_fetch` 逐跳校验目标与重定向地址，默认仅放行公网地址（兼容域名解析到 TUN Fake-IP），始终拦截链路本地地址，本地来源需经宿主显式授权。
- **身份与可观测性**：所有模型请求在 `jimu-ai` 统一出口注入客户端身份与会话亲和头（供上游与网关维持稳定缓存路由，不进入 Prompt 前缀）；传输与协议层仅发射结构化 tracing 事件，是否落盘由上层宿主决定且绝不记录正文或凭据。

### 3.2 Prompt Cache 绝对前缀保护
所有动态能力围绕「已发送前缀字节恒定」设计：
1. **常驻与延迟严格分池**：顶层常驻 `tools` 与原生 `server_tools` 快照在会话建立时锁定顺序；外部 MCP、Command Tools 或超预算工具进入 `DeferredToolRegistry`，由常驻的 `tool_search`（BM25 检索）按需拉取定义，经 `call_tool` 执行或在 `exec`（受限 QuickJS 沙盒）中批量编排。
2. **中立发现与 Skills 增量 Diff**：库层只内置跨生态中立目录，所有自定义路径、向上回溯边界与体积上限均开放宿主覆盖。完整 `<available_skills>` 仅在首轮与压缩后发送；每轮自动热加载与桌面端目录监听若发现增删或软链变更，只在对话末尾追加增量 Diff，原地修改正文静默不刷屏。
3. **请求前保前缀自动压缩**：自动压缩只在每次模型采样前（Pre-Turn / Mid-Turn）触发，不做回合结束后的空转压缩；摘要请求优先原样复用上一轮完整前缀最大化命中缓存，遇上游超窗时自动反应式压缩重试并带连续失败熔断保护。

### 3.3 事件驱动的终端与后台唤醒模型
告别高耗时、耗 Token 的盲目轮询：
- **统一前后台终端（`exec_command` + `write_stdin`）**：默认非 TTY 封闭 `stdin` 防卡死，仅交互场景按需开 PTY；短命令直接同步返回，超长输出保头尾并落盘完整日志；无论超 `yield_time_ms` 被动转后台还是显式 `background=true`，均为纯 Pull 读取（通过 `write_stdin` 拉取/停止，退出仅刷新状态并唤醒 `sleep`，不推送新回合；需要异步推送唤醒的统一走 `monitor`）。所有非 PTY 子进程独立成进程组，取消或关闭时整组强杀回收。
- **事件监听与可打断休眠（`monitor` + `sleep` + Wakeup Inbox）**：`monitor` 在后台防抖合批推送输出并具备防刷屏熔断；事件进入会话唤醒收件箱后，若 Agent 正在 `sleep` 则立刻打断，空闲时由统一宿主唤醒新回合（或交由外部宿主调度器接管）。

### 3.4 统一扩展、审批与隐藏上下文模型
宿主无需修改或复制内核代码即可完成产品化定制：
- **工具定义与执行切面**：挂载内置工具时可通过 `ToolDefinitionOverride` 改名、改描述或隐藏参数注入默认值；执行期通过 `AgentMiddleware`（工具调用、远程服务端工具审批、回合收尾）与 `SessionLifecycleHook`（输入提交、压缩前后）完成拦截、改参、脱敏与上下文回注。
- **统一审批与声明式扩展（`jimu-host`）**：单一 `PermissionMode` 分类与 `UnifiedApprovalMiddleware` 串联声明式 `HookRuntime`（Claude Code 协议兼容）与 `ApprovalBroker` trait——TUI 弹窗、ACP `request_permission`、RPC `approval_request` 只是 `ApprovalBroker` 的不同投影；`CommandTools` 通过延迟网关挂入一次性外部命令工具，免去重型嵌入式脚本运行时。
- **通用隐藏上下文原语（`is_meta`）**：`UserMessage` 原生携带 `is_meta` 标记（上游请求视为标准 `user` 消息、不泄露额外字段），统一承载系统提醒、Skill 展开、后台唤醒、压缩摘要与运行中隐藏插话，天然与 UI 可见对话隔离。
- **原生服务端工具（`server_tools`）**：按服务商原生 JSON 声明透传，原生结果与正文引用保存在统一消息块中并按同源上下文回放，远程 MCP 审批复用同一条审批管线。

### 3.5 低内存稳态与零放大热路径
- **冷会话偏移索引与静息态脱水**：落盘会话逐行记录字节偏移与轻量元数据，回合落稳或压缩后自动驱逐重型消息体，常规统计与列表扫描零全量读盘，运行前按需水合。
- **单副本请求与增量流事件**：流式更新事件仅传增量 `delta`；线协议适配器在进入网络 `.await` 前主动释放临时 DOM 与历史副本，避免挂起期间内存放大。
- **有界可回收渲染缓存**：`jimu-tui` 跨主题共享语法集并对编译缓存与视口外滚屏条目做有界淘汰，空闲自动卸载并归还操作系统物理页。
