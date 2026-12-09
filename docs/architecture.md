# Jimu 架构与设计边界

> **一句话定位**：用 Rust 编写的超轻量、模块化、Prompt Cache 友好的无头（Headless）Agent 运行时内核，配齐产品级单源内置工具箱、可扩展 Skills 与动态工具体系，原生提供 Rust Crate、Swift 6 SDK（`JimuKit`）与跨语言 JSONL RPC（`jimu --mode rpc`）。

---

## 1. 核心设计哲学

### 1.1 为什么既有「极简微内核」又有「产品级内置工具箱」？
像 `pi` 这类编程向框架内核极轻，但内置工具过于简陋（只有同步 `bash` 和基础读写，缺 `rg` 全文检索、后台长驻终端、`Monitor` 事件唤醒、网页正文提纯与可扩展 Skill 目录），直接拿去做产品时每个宿主都得重造一遍轮子。

Jimu 采用**「微内核分层 + 单源可裁剪工具包」**架构同时解决这两个矛盾：
- **核心层极度纯粹**：`jimu-schema`、`jimu-ai`、`jimu-agent`、`jimu-session` 零磁盘子进程依赖、零网络库绑定，任何沙盒环境（含 iOS、边缘运行时）均可嵌入。
- **底层通用能力内核单源、全端同步支持**：凡属会话或运行时层的通用能力（如会话重命名 `session_info`、模型/思考档位切换、上下文注入、分支 `fork`、压缩、Skills/指令刷新等），统一沉淀在 `jimu-session` / `jimu-kit` 作为单一真源，并由 **Rust SDK、`jimu-ffi` / Swift `JimuKit`、TUI、ACP、RPC** 各端同步透出，保证跨入口行为一致、存储互通，不出现只在某一端可用的孤岛能力。
- **产品级工具单源实现、按需裁剪**：`jimu-tools` 在 Rust 内统一实现一套工业级工作区工具（内嵌 `ripgrep` 的 `find`/`grep`、4 级容错 `edit`、带 PTY 的前后台 `exec_command`/`write_stdin`、按行防抖与防刷屏的 `monitor`、可提前打断的 `sleep`、移植自 Defuddle 的 `web_fetch`）。Rust 端靠 Cargo Features 裁剪，预编译 SDK（如 Swift `.xcframework`）靠独立 C 构造入口配合链接器 `-dead_strip` 自动剔除未选工具的重型依赖，彻底终结「每种语言 SDK 各抄一遍工具」的维护灾难。

### 1.2 单会话引擎 vs 多 Agent 产品宿主的分工边界
Jimu 严格守住**单会话运行时**边界，不与上层产品宿主（如 Dora、Meerkat）抢调度权：

```mermaid
flowchart TB
    subgraph Host["产品宿主层（如 Dora / Meerkat / 业务 App）"]
        GlobalSched["跨会话调度：持久化 Cron 定时、多 Agent 派小弟（Workers）、远程 Webhook"]
        UI["交互与系统集成：审批弹窗卡片、选择题 UI（ask_user）、系统通知、窗口/日历原生工具"]
    end

    subgraph Jimu["Jimu 单会话运行时内核"]
        Kit["jimu-kit：会话编排 · 可扩展 Skills（增量 Diff） · BM25 延迟工具网关 · MCP · 后台唤醒收件箱"]
        Tools["jimu-tools：read / write / edit / find / grep / exec_command / write_stdin / monitor / sleep / web_fetch"]
        Loop["jimu-agent + jimu-session：回合状态机 · 5 阶拦截钩子 · 追加式会话树 · 保前缀自动压缩"]
        Wire["jimu-ai：OpenAI Responses / Codex / Completions / Anthropic / Gemini 流式协议与跨模型切换"]
    end

    Host -->|"挂自定义工具 & 前后置钩子（审批/环境变量/密钥脱敏）"| Kit
    Kit --> Tools
    Kit --> Loop
    Loop --> Wire
```

---

## 2. Workspace 包拓扑与职责

```mermaid
flowchart TD
    subgraph Entry["接入入口层"]
        Swift["swift/JimuKit (Swift 6 Actor SDK)"]
        FFI["jimu-ffi (C-ABI 静态库桥接，零 reqwest/rustls)"]
        TUI["jimu-tui (框架中立双屏 TUI + 可选 jimu 原生适配器)"]
        CLI["apps/jimu (统一二进制 jimu · 可选 TUI · JSONL RPC · ACP v1 · one-shot)"]
    end

    subgraph Runtime["会话组装与扩展层"]
        Kit["jimu-kit (KitSession · Skills · Deferred Tools · MCP · Wakeup Inbox)"]
        Tools["jimu-tools (模块化内置工具箱 + Schema 覆盖)"]
        Durable["jimu-durable (可选单机 SQLite WAL 事务恢复引擎)"]
        CodeMode["jimu-codemode (QuickJS 受限工具编排沙盒)"]
        HTTP["jimu-http (reqwest + rustls + 系统根证书)"]
    end

    subgraph Core["纯核心层（零 tokio / 零网络库）"]
        Session["jimu-session (会话树 · Fork · Context 快照 · 保前缀压缩)"]
        Agent["jimu-agent (Turn Loop · 并发工具调度 · Steer · Middleware)"]
        AI["jimu-ai (多服务商流式线协议 · OAuth · HttpTransport Trait)"]
        Schema["jimu-schema (Schema 构建 · 三遍参数纠偏 · 内置 NFA 校验)"]
    end

    Swift --> FFI
    FFI --> Kit
    FFI --> Tools
    TUI -.->|"可选 jimu feature"| Kit
    CLI --> Kit
    CLI --> Tools
    CLI --> HTTP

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

---

`jimu-tui` 默认零 `jimu-*` 依赖，由四层组成。`engine` 提供主题、流式 Markdown、输入器和终端原语。`harness` 定义 `TuiHarness` 及其可选能力。`ui` 渲染对话滚屏、输入框和弹窗。`app` 管理鼠标和键盘输入、全屏与行内切换、终端恢复、OSC 7501 状态与 OSC 7577 重启恢复协议。启用 `feature = "jimu"` 后激活 `jimu_tui::jimu` 原生直连 `KitSession`（零 ACP 序列化）。iOS 与 Swift FFI 保持完全隔离。

## 3. 四大关键架构机制

### 3.1 双轨网络抽象（`HttpTransport`）
- **Linux / Windows / CLI / 服务端**：直接注入 `jimu-http::ReqwestTransport`（纯 Rust `reqwest` + `rustls` + 操作系统原生根证书库），单文件静态分发，完美避开 Linux OpenSSL 版本冲突与 Windows WinHTTP 流式缺陷，同时兼容企业内网根证书与系统代理。
- **macOS / iOS 原生 App（`JimuKit`）**：`jimu-ffi` 不打包任何网络或 TLS 库，由 Swift 侧无痕 `URLSession` 实现同一套 `HttpTransport`。不仅省掉双份 TLS 体积，还能天然支持 iOS 联网权限弹窗、VPN 分流工具按应用规则代理以及 `web_fetch` 零额外依赖联网。
- **网页访问策略**：`jimu-tools` 为每次页面请求和每一跳重定向检查 DNS 和地址范围。符合公网域名规则的名称可以解析到 `198.18.0.0/15` TUN Fake-IP。ACP 复用这套检查，用标准权限请求批准指定来源的本地访问。链路本地地址始终拦截。本地主机名解析到 IPv6 链路本地地址和其他可用地址时，只用可用地址继续。

- **模型网络诊断**：Responses / Codex Responses 适配器用 tracing span 标识请求，在协议层记录首条带类型的 SSE 事件及结束状态。`jimu-http` 在同一 span 内记录发送、响应头、首个正文块和 IO 错误分类，非 2xx 在读正文前记录状态。只有 CLI 宿主选择落盘，文件不包含正文或凭据。诊断不改变重试、超时或线协议。

- **自报身份与会话亲和**：`jimu-ai` 在统一出口 `send_cancellable` 给每个模型请求（各线协议与 OAuth 换票一致）补上 `user-agent: jimu/<版本> (<os>; <arch>)`（`jimu_ai::USER_AGENT`），模型自身 `headers` 里的 `user-agent` 优先；五个线协议在 `options.session_id` 非空时默认发送 `x-session-id` 请求头（可通过 `ModelCompat::send_session_id` 或 `options.headers` 设为 `None` 关闭），OpenAI Responses / Completions 按 `ModelCompat::prompt_cache_key` 发送 `prompt_cache_key`，Anthropic Messages 按需透传 `options.metadata["user_id"]`。请求头不参与 Prompt Cache 前缀，本地网关（如 magpie）与上游可据此维持稳定的会话粘性路由。

### 3.2 Prompt Cache 绝对前缀保护
所有动态能力均围绕「已发送前缀字节恒定」设计：
1. **常驻与延迟严格分池**：顶层 `tools` 数组在会话建立时锁定顺序；外部 MCP 工具或超预算工具自动进入 `DeferredToolRegistry`，通过常驻的 `tool_search`（BM25 分词相关性排序）按需拉取参数定义，通过 `call_tool` 执行（事件流自动透出内部真实工具名供 UI 展示）或在 `exec`（QuickJS 沙盒）中批量编排。
2. **无品牌硬编码的 `AGENTS.md` 与 Skills 多级发现**：
   - 库层只内置中立规范（`.agents/skills`、`~/.agents`、`AGENTS.override.md` > `AGENTS.md`），零 `.jimu` 写死路径，所有自定义目录、回溯边界（`ProjectRoot` 停 `.git` / `FilesystemRoot` 爬到 `/` / `CurrentDirOnly`）与指令体积上限（默认指令 `32 KiB` 可设 `None`）均交由宿主覆盖；多份正文完全一致的 `AGENTS.md` 自动去重不重复加载；所有可见 Skills 全量渲染进 `<available_skills>`（不截断、不做路径别名压缩）。
   - **首轮与压缩后保真，中途自动热加载且只发增删 Diff**：`AGENTS.md` 走具名上下文块，压缩后自动保留防遗忘；`Skills` 默认在每轮对话前自动重扫并在桌面端通过可选跨平台 `SkillWatcher` 实时监听（兼容软链与尚未创建的 Skill 目录），会话运行中若新增、删除、移动或重指向软链 Skill，只在末尾追加 `# Skills changed` 增量块，原地修改已有 `SKILL.md` 正文静默不刷屏。
3. **请求前自动压缩与前缀缓存保护**：自动压缩在每次模型采样前触发（Pre-Turn 计入新提问估算优先压旧历史 + 工具循环内通过 `TurnDecision::Pause` 执行 Mid-Turn 压缩后无缝续跑，不做回合结束后的 Post-Turn 强制压缩）；默认预留双段安全垫 `min(max_output_tokens, 20k) + 13k`（200k 窗 167k 触发、1M 窗 967k 触发）；摘要请求优先直接复用上一轮完整消息与工具前缀命中缓存，遇上游超窗报错时自动反应式压缩（并在摘要超窗时对工作副本渐进裁剪）且附带连续失败熔断保护。

### 3.3 前后台统一终端、`Monitor` 事件唤醒与 `Sleep`
告别低效耗费 Token 的轮询等待：
- **`exec_command` + `write_stdin`**：默认非 TTY 下 `stdin` 接 `/dev/null` 防假卡死，仅 `tty=true` 开启 PTY 交互输入；短命令在 `yield_time_ms`（默认 60s）内跑完直接返回输出；大输出超限时保留头尾并在中间插入断言式截断标记与完整落盘文件路径（`0600` 临时文件）；超过 `yield_time_ms` 被动转后台后走纯 Pull 轮询（不发退出回调，默认 300s 兜底回收，仅可提前唤醒 `sleep`）；仅显式 `background=true` 且退出尚未被 `write_stdin` 消费时触发 `ShellExited` 回调唤醒。
- **`monitor` + 会话唤醒收件箱**：在后台监听命令标准输出（200ms 防抖合并成批，stderr 仅落盘日志，1 分钟超 200 行自动触发防刷屏熔断）。当 Agent 处于空闲态时，收件箱将到达的后台事件合并为单条 `<monitor_event>` 消息自动唤醒新一轮推理（或转交重宿主自己的调度器）；当 Agent 正在执行 `sleep` 时，新消息或 `monitor` 事件会立即提前打断休眠。

### 3.4 宿主拦截切面与工具 Schema 自定义
宿主无需重写内置工具代码即可完成产品化定制：
- **定义层覆盖（`ToolDefinitionOverride`）**：挂载内置工具时可改工具名（如把 `exec_command` 暴露为 `bash`）、替换或追加工具描述文案、隐藏指定可选参数并注入固定默认值。
- **执行层切面（`AgentMiddleware` / SDK Hooks）**：`before_tool_call` 统一拦截权限审批与参数改写；`env_provider` 动态注入终端环境变量；`after_tool_call` 统一对输出中的敏感密钥打码脱敏或落盘截断。

### 3.5 通用隐藏上下文原语（`is_meta` / `isMeta`）
宿主在注入系统提醒、后台事件唤醒或中途协议纠偏时，无需靠正则过滤 `<system-reminder>` 标签：
- **底层统一标记**：`UserMessage` 原生携带 `is_meta: bool`（Swift / JSON 兼容 `isMeta`），向模型发请求时完全等同于标准 `user` 消息（不向任何上游模型 API 泄露额外字段，100% 保持缓存前缀字节一致），而对 UI 历史与实时事件天然区分用户发言与系统注入。
- **全时机覆盖**：所有 `<system-reminder>`（`set_context` / `append_context` / `append_named_context`）、无标签隐藏块（`append_meta`）、自动压缩摘要、后台 `Monitor` 唤醒轮次、独立触发的隐藏轮次（`prompt_meta` / `submit_meta`）以及运行中隐藏插话（`steer_meta` / `follow_up_meta`，不触发面向用户的 `Steered` 气泡事件）均统一标记 `is_meta: true`，`visible_messages()` 与 ACP 历史回放自动过滤。

### 3.6 轻量化扩展：Command Tools、Claude Code 对标 Hooks 与 TUI 主题/`status_line`
CLI 宿主放弃重型嵌入式脚本运行时，统一采用「声明式配置 + 单次隔离进程」模型（全部复用 `apps/jimu/src/core/subprocess.rs` 的独立进程组与超时/取消强杀机制）：
- **一次性 Command Tools（`command_tools`）**：在 `settings.json` 中声明名称、描述、JSON Schema 与 Shell 命令；调用时将参数 JSON 喂给 `stdin`、从 `stdout` 读取纯文本或结构化结果 JSON，通过 `tool_search` / `call_tool` 延迟网关挂载，无需常驻 MCP 进程。
- **Claude Code 对标 Hooks（`hooks`）**：支持 12 个单会话生命周期事件（`SessionStart` / `SessionEnd` / `UserPromptSubmit` / `PreToolUse` / `PostToolUse` / `PostToolUseFailure` / `PermissionRequest` / `PreCompact` / `PostCompact` / `Stop` / `StopFailure` / `Notification`）、正则 `matcher`、`command`（`stdin` JSON、退出码 `0` 放行 / `2` 拦截并回传 `stderr`、`stdout` 结构化 JSON 控制 `permissionDecision` / `decision` / `updatedInput` / `additionalContext`，以及 `SessionStart` 通过 `JIMU_ENV_FILE`/`CLAUDE_ENV_FILE` 导出会话环境变量）、`http`（复用 `HttpTransport` 与代理设置）及 `"async": true` 后台异步执行。其中 `UserPromptSubmit` / `PreCompact` / `PostCompact` 通过 `jimu-kit::SessionLifecycleHook` 在内核层统一收口；`PreToolUse` 与 `PermissionRequest` 与 TUI/RPC/ACP 审批层协同；`PostToolUse` 与 `PostToolUseFailure` 按执行成败分离；`Stop` 与 `StopFailure` 按正常收尾与 API 报错分离。
- **TUI 定制（声明式主题 + 外部 `status_line`）**：`~/.jimu/themes/*.json` 与 `<cwd>/.jimu/themes/*.json` 直接映射到 `jimu-tui` 的 `ThemeOverrides`；`tui.status_line` 由 `StatusLineRunner` 在后台以独立进程组执行（stdin 接收标准状态 JSON，stdout 解析完整 ANSI SGR，热路径 O(1) 读缓存，未配置时回退默认状态栏）。深度 UI 定制归宿主 Rust `ChromeSlots` / `ToolRendererRegistry`。

### 3.7 CLI 宿主配置

`apps/jimu/src/core/` 负责配置合并、项目信任、环境、服务商、工具、Command Tools、Hooks 和会话装配。`src/modes/{tui,acp,rpc,print}/` 将同一套宿主能力接到对应界面或协议。CLI 的四个模式默认开启 11 个工具，含 `exec`、`sleep` 和 `monitor`。注册选择在创建会话时生效。

`ConfigLoader` 从低到高读取 user、project、local、显式 `--settings` 四层，最后应用专用 CLI 参数。`--fast <on|off>` 在共享 CLI 解析层转换为布尔配置 `fast`，不改变 SDK 或协议接口。`--setting-sources` 可筛选前三层。项目根为最近含 `.git` 的目录，找不到时用工作目录。项目和本地配置按规范路径检查信任。TUI 接受后将路径原子写入用户目录下的 `trusted_projects.json`，Unix 权限为 `0600`。非交互模式跳过未信任的来源并向 stderr 提示。`--trust-project` 允许单次加载。即使已信任，共享项目配置也不能设置 `tui`。

`ResolvedEnv` 按进程环境、各层 `env`、`-e/--env` 合并，保留显式删除的键，供密钥解析与子进程启动使用。stdio MCP 的服务器变量可覆盖会话变量，子进程均剥离 `OSC7577_TOKEN`。未修改代理变量时，HTTP 使用 `ReqwestTransport::new()`。会话修改任一代理变量后，宿主将 HTTP、HTTPS、通用代理与排除列表传给 `ReqwestTransport::with_proxy_config(ProxyConfig)`；显式空配置关闭自动代理。配置字段与资源路径示例见 [CLI 配置手册](../apps/jimu/docs/customization.md)。

### 服务端工具与模型目录

`jimu-ai` 在各协议完成本地工具序列化后，将模型的 `server_tools` 顺序追加到请求的 `tools` 数组。数组元素保留服务商定义的字段、嵌套对象和顺序。服务商校验声明、选择并执行工具。新增同协议工具可以仅改配置。新增线协议或新的流式结果格式时，由协议适配器处理。

原生结果保存在助手消息的 `provider` 块，宿主可以读取 `data`。适配器只在同提供方、模型、协议和端点回放标为 `replay` 的块。引用保存在正文的 `annotations`。Anthropic 的容器 ID 用于后续请求，`pause_turn` 触发下一次生成。需要显式审批的远程 MCP 请求交给 `AgentMiddleware::approve_server_tool`。

CLI 启动用本地模型配置、恢复记录和目录快照（允许过期），不等待目录网络。TUI/ACP 在后台刷新候选，不修改当前模型。RPC 按显式目录查询刷新，RPC 和单次执行在没有本地可用模型时才为 prompt 等待发现。CLI 首个实际 HTTP 请求才在阻塞线程池创建共享客户端；独立 Rust SDK 构造器不变。缓存与 `providers.json` 分开保存，账号和端点决定缓存身份。SDK 使用相同的目录解析代码，存储策略归宿主。

### 3.8 低内存稳态与零放大热路径

长会话与高吞吐流式场景下，引擎在每一层显式控制驻留与峰值内存：
- **JSONL 偏移索引与冷数据驱逐（`jimu-session` / `jimu-kit`）**：落盘会话为每条日志记录字节偏移 `EntryLocation` 与轻量元数据（token 估算、计费、分支结构），压缩或回合结束后自动驱逐冷/已落盘消息体（`evict_cold_entries` / `evict_disk_backed_messages`），仅保留 `Agent` 侧单份活跃上下文；`usage_summary`、`context_usage`、`has_messages` 直接命中元数据缓存，`entries()` / `entries_since()` / `active_branch_since()` 按需读盘水合；CLI 会话目录扫描使用扁平流式扫描器跳过消息体与图片字段。
- **单副本请求生命周期与增量流事件（`jimu-ai` / `jimu-agent`）**：`AgentEvent::MessageUpdate` 仅传递增量 `delta`（不再按 token 克隆整条 `AssistantMessage`）；`jimu-agent` 与 5 套线协议适配器在进入网络 `.await` 前提前释放历史消息副本与临时 JSON DOM，避免流式响应期间内存放大；`jimu-tools` 对图片解码设置像素与内存上限、`web_fetch`（Defuddle）按值传递 DOM 零全树克隆、`read` 达上限后走纯字节计数尾扫。
- **有界可释放高亮与滚屏渲染缓存（`jimu-tui`）**：跨主题共享单份 `Arc<SyntaxSet>` 并限制常驻编译语法数（超限轮换、空闲 10s 自动卸载并调用 `malloc_zone_pressure_relief` / `malloc_trim` 归还 OS 物理页）；滚屏条目采用惰性解析与视口外/行内提交即驱逐，开放代码块增量追加并复用已提交高亮行，流式增量按帧合批且禁止在 token delta 上重算会话遥测。
