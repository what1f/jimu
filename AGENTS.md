# Jimu 仓库维护规范

Jimu 是面向全端嵌入（Rust / Swift / 跨进程 RPC / 未来其他语言 SDK）的超轻量、模块化、无头（Headless）Agent 运行时引擎。

## 1. 先读与文档同步规约

改动任何模块前先读对应文档；**凡是涉及公开 API、工具参数、配置项、分层边界或协议行为的改动，必须在同一次提交里同步更新下列文档**，绝不允许代码与文档脱节：

- `AGENTS.md`（本文件）：仓库维护红线、分层边界、缓存与并发不变量、测试与提交规约。
- `docs/architecture.md`：整体分层拓扑、设计理念、为什么这么切边界、核心状态机与体积控制机制。
- `docs/guide-rust.md`：Rust 进程内接入指南（按层选包、内置工具与覆盖、Skills、动态工具与 MCP、拦截钩子、`jimu-durable`）。
- `docs/guide-swift.md`：Swift 6 `JimuKit`（macOS / iOS）接入指南（模型与订阅登录、按需工具裁剪、审批与脱敏、后台唤醒）。
- `docs/guide-tui.md`：Rust 终端宿主的双屏、工具卡片、审批和宿主扩展。
- `docs/guide-acp.md`：`jimu acp`（`apps/jimu`）标准 Agent Client Protocol（Zed / JetBrains / Neovim 等）接入指南。
- `docs/guide-rpc.md`：`jimu --mode rpc`（`apps/jimu`）跨语言子进程 JSONL 通信协议指南。

---

## 2. 核心理念与职责边界

1. **只做单会话无头内核，不越界做多 Agent 宿主**：
   - **归 Jimu 管的**：多模型流式协议、回合循环、当前会话级工具（文件、补丁、`rg` 检索、前后台交互终端、`monitor` 监听、`sleep`、`web_fetch`）、Skills 发现与增量同步、延迟工具网关（`tool_search` / `call_tool` / `exec`）、上下文压缩、会话级后台事件唤醒。
   - **归上层产品宿主（如 Dora / Meerkat）管的**：跨天持久化 Cron 定时调度、多 Agent 派生与汇报（Workers / 小弟）、UI 交互弹窗（如选择题卡片 `ask_user`、权限审批弹窗）、系统通知。严禁把具体产品的 UI 或全局调度塞进内核。
2. **内置工具单源实现 + 按需裁剪，拒绝多语言重复造轮子**：
   - 所有标准内置工作区工具只在 `jimu-tools`（Rust）实现一份。
   - 各语言 SDK 只做薄绑定（每个内置工具暴露独立构造入口，保证链接器 `-dead_strip` 能自动剔除未引用工具及其重型依赖，如 `ripgrep` 正则引擎或 HTML 解析库），并通过执行前后拦截钩子（审批、环境变量注入、输出脱敏）做宿主定制；只有宿主平台专属能力（如 macOS 日历、窗口控制）才在宿主语言编写。
3. **纯库中立（零品牌目录硬编码）+「默认值优先、全项可配」**：
   - Jimu 是底层无头库，不是某个固定品牌的终端产品。**严禁**在任何库级包（`crates/*` 除独立 CLI 外、以及 `swift/Sources/JimuKit`）中硬编码 `.jimu`、`~/.jimu` 等特定产品目录名；库层默认只识别跨生态公共标准（如 `.agents/skills`、`~/.agents`、`AGENTS.override.md`、`AGENTS.md`），宿主自有目录一律通过配置参数传入。
   - **减少写死的策略逻辑**：凡涉及目录范围、向上回溯边界（如停 `.git` 根 vs 爬到 `/` vs 仅当前目录）、候选文件名、体积/字节预算上限（支持传 `None` 不限上限）、去重开关等策略项，一律采用**合理默认值优先 + 全字段开放自定义覆盖**。
4. **双轨网络栈**：
   - Linux / Windows / CLI / 服务端使用 `jimu-http`（`reqwest` + `rustls` + 系统原生根证书库），纯静态编译零 OpenSSL 动态库依赖。
   - macOS / iOS 原生 SDK（`jimu-ffi` + `JimuKit`）不引入 `jimu-http`/`rustls`，通过统一 `HttpTransport` 桥接系统原生无痕 `URLSession`，自动继承系统 VPN/代理分流与 iOS 网络权限。
5. **未正式发布阶段：零兼容、零迁移、零死代码**：
   - 接口、存储格式或参数不合理时直接改为最干净的终态，彻底删除旧实现，严禁留向后兼容垫片、旧字段 fallback 或无用死代码。
6. **底层通用能力内核单源 + 全端同步透出**：
   - 凡属会话或运行时的底层通用能力（如会话重命名 `session_info`、模型与思考档位切换、隐藏上下文注入、分支 `fork`、压缩、Skills/指令刷新等），一律沉到 `jimu-session` / `jimu-kit` 内核作为单一真源，并在同一次变更里同步透出到 **Rust SDK、FFI / Swift SDK、TUI、ACP 与 RPC** 各端，严禁只在单一入口打补丁造成各端能力割裂。

---

## 3. 包依赖单向红线与平台限制

每个 Crate 必须保持独立可用，严禁反向依赖或跨层耦合：

| Crate | 职责边界 | 硬性依赖与平台红线 |
| :--- | :--- | :--- |
| `jimu-schema` | JSON Schema 构建、三遍松散参数纠偏、内置 NFA `pattern` 校验 | **仅** `serde`、`serde_json`（严禁引 `regex`、`thiserror`） |
| `jimu-ai` | 多模型流式线协议、跨模型消息 Handoff、Codex OAuth PKCE、`HttpTransport` 抽象 | **零** `tokio`、**零** `reqwest`、**零** TLS；100% 兼容 iOS / Wasm |
| `jimu-http` | 基于 `reqwest` + `rustls`（含系统根证书）的流式传输实现 | 仅独立 Rust 宿主与 `apps/jimu` 引用；**严禁**被 `jimu-ffi` 引用 |
| `jimu-agent` | 纯内存回合循环、并发/串行工具调度、`steer`/`follow_up`/`abort`、5 阶段 Middleware | 零 `tokio`、零磁盘与子进程调用 |
| `jimu-codemode` | 受限 QuickJS（`rquickjs` 纯解释模式，禁 JIT 满足 iOS App Store 合规）工具编排沙盒 | 零网络、零文件系统暴露，强制内存上限与执行超时 |
| `jimu-session` | 追加式会话树（内存 / JSONL）、分支 `fork`、具名 `<system-reminder>` 去重、保前缀压缩 | 仅依赖 `jimu-agent` |
| `jimu-durable` | 可选单机 SQLite WAL（`IMMEDIATE` + `synchronous=FULL`）事务级 Checkpoint、租约隔离与恢复 | 仅无外部调度器的嵌入式守护进程选用 |
| `jimu-tools` | 模块化内置工具箱（`fs`、`patch`、`search`、`shell`、`monitor`、`sleep`、`web-fetch` + Schema 覆盖） | 子进程工具（`exec_command`、`write_stdin`、`monitor`）必须用 `#[cfg(not(target_os = "ios"))]` 隔离，确保全仓库可通过 `aarch64-apple-ios` 编译 |
| `jimu-kit` | 高阶无头会话组装（可扩展 `SkillCatalog` + 回合前自动刷新与可选跨平台 `SkillWatcher`、增量 Diff、BM25 `tool_search`、MCP、后台唤醒收件箱） | 默认关 `stdio` 时零 `tokio`；`watch` feature 仅在非 Wasm / 非 iOS 平台引入 `notify` |
| `jimu-tui` | 源自 Grok Build 原版引擎的 Inline / Fullscreen 双屏终端 UI 框架（默认零 `jimu-*` 依赖，含 `[Image #N]` 图片粘贴、默认隐藏顶栏 + 底部默认状态栏、`ThemeOverrides`、`ChromeSlots` 装饰钩子；可选 `jimu` feature 原生直连 `KitSession`） | 默认不含 `jimu-*` 依赖；重型媒体能力（`clipboard-image`/`inline-image`/`mermaid`）按 feature 可选；`syntect` 走纯 Rust `default-fancy`；隔离 iOS，严禁被 `jimu-ffi` 引用，在 `apps/jimu` 中仅允许通过可选 `tui` feature 引入 |
| `jimu-ffi` | C-ABI 桥接层（薄包装 `KitSession`、复用 `jimu-ai::oauth` 与 `jimu-kit::collect_skill_watch_dirs`，供 Swift `JimuKit` 等原生 SDK 链接） | **严禁**引入 `jimu-http` / `reqwest` / `rustls` / `jimu-tui` |
| `apps/jimu` (`jimu`) | `src/core/` 负责配置、信任、环境、认证、工具权限分类、MCP、热重载、模型恢复、会话扫描与会话装配。`src/modes/` 提供 TUI、ACP、RPC 和单次执行入口。四个模式共用工具选择、`HookRuntime`、`AuthStreamProvider` 与 `KitSession`。 | RPC/ACP 的 `stdout` 只输出协议 JSON；`--no-default-features` 无头构建保持零 `jimu-tui` 依赖。 |

---

### CLI 配置约定

- CLI 默认把 OpenAI Responses / Codex Responses 的网络阶段诊断追加到 `$JIMU_HOME/model-network.log`，用进程 ID 与本地请求序号关联；进程启动环境 `JIMU_MODEL_TRACE=0` 可关闭。只记时序、状态码、允许列表内的上游请求 ID 与错误分类，禁止记录对话、凭据、完整 URL 或原始响应，不污染协议 stdout。

- 配置按用户 `settings.json`、项目 `.jimu/settings.json`、项目 `.jimu/settings.local.json`、各次 `--settings <file|json>`、专用 CLI 参数的顺序合并。`--setting-sources` 只筛选前三个来源。文件中的资源路径相对文件目录，内联配置和 CLI 资源路径相对 CLI 工作目录。`--fast <on|off>` 必须显式指定值，映射到布尔配置 `fast`。
- 项目配置与本地配置（含其中的 `command_tools`、`hooks`、`mcp_servers`、`env`）需要项目信任。TUI 同意后保存规范路径，`--trust-project` 仅对本次运行生效。未信任时跳过这些来源并提示。项目共享配置中的整个 `tui` 对象始终忽略并提示。TUI 偏好每次只修改用户文件中的对应字段。
- 四个模式默认开启 11 个工具，包括 `exec`、`sleep`、`monitor`。配置 `tools` 和可重复的 `--tools` 共用规则，普通名称替换集合，`+name` / `-name` 增删，空数组或 `--no-tools` 清空内置集合。`command_tools` 注册一次性外部命令工具（延迟加载），`hooks` 对标 Claude Code 协议支持 12 个单会话事件（`SessionStart` / `SessionEnd` / `UserPromptSubmit` / `PreToolUse` / `PostToolUse` / `PostToolUseFailure` / `PermissionRequest` / `PreCompact` / `PostCompact` / `Stop` / `StopFailure` / `Notification`），支持 `command` / `http` 与 `async: true` 后台执行。
- `ResolvedEnv` 依次应用进程环境、各层 `env`、`-e/--env`。`null` 删除变量，子进程始终剥离 `OSC7577_TOKEN`。模型密钥、代理、Shell、TUI `!cmd`、stdio MCP、`command_tools`、`hooks` 与 `tui.status_line` 使用同一份会话配置。代理设置通过库中立的 `jimu_http::ProxyConfig` 和 `ReqwestTransport::with_proxy_config` 传入。

## 4. Prompt Cache 前缀稳定与核心不变量（铁律）

任何涉及提示词、工具、Skills、动态上下文、会话恢复或压缩的改动，必须逐条核对：

1. **前缀字节恒定**：
   - 会话一旦建立，基础指令与顶层常驻 `tools` 列表（含参数属性顺序，`serde_json/preserve_order`）整场会话保持字节级不变。
   - 动态工具增减一律走延迟网关（`deferred_tools` 上下文块 + `tool_search` + `call_tool`），绝不改写顶层 `tools` 数组。
2. **动态上下文与 Skills 增量更新**：
   - `set_context(name, text)` 同名同值严格去重，变化时只在两轮之间以 `<system-reminder>` 追加在对话末尾，绝不回改头部系统指令。
   - **Skills 增量 Diff、自动热加载与统一 `is_meta` 展开**：仅在新开会话和压缩后发送一次完整 `<available_skills>`（全量渲染所有可见 Skills，不做预算截断或路径别名压缩）；默认在每轮 `prompt` 与 `steer`/`follow_up` 准入前自动重扫 Skills（可由 `auto_reload_skills` 关闭），并在非 iOS / 非 Wasm 平台提供可选 `SkillWatcher` 实时感知目录变更（目录收集规则由 `collect_skill_watch_dirs` 跨平台共享）。显式 Skill 引用（行首 `/<skill> [args]`、`/skill:<name>`、句中 `/<skill>` 与 `$<skill>`，含普通消息与插话）统一在 `jimu-kit` 内核以 `is_meta = true` 隐藏上下文展开 `SKILL.md` 正文，**严禁前端改写 `UserMessage` 原文**，确保输入框、队列、已发送记录与 `resume` 回放始终只展示用户原始输入。会话中途增删、移动或重指向软链 Skill 只在末尾追加 `# Skills changed` 增量，单纯原地修改已有 `SKILL.md` 正文静默不刷屏。
3. **压缩（Compaction）与 Token 估算**：
   - 自动压缩在**每次调用 LLM 前**触发（含新回合发请求前的 Pre-Turn 检查、工具调用循环内的 Mid-Turn 暂停压缩，以及 `steer`/`follow_up` 经 `PauseReason` 统一准入时的 Pre-Turn 检查），默认不做回合结束后的 Post-Turn 强制压缩（保护 Prompt Cache、避免闲置浪费）；若上游返回上下文超限错误（`is_context_overflow_error`），触发每步至多 1 次反应式压缩重试（摘要请求超限时自动对副本渐进裁剪后重试），并由连续失败熔断器（`MAX_CONSECUTIVE_AUTOCOMPACT_FAILURES = 3`）防死循环。
   - 自动压缩生成摘要时，优先原样复用父请求完整前缀并在末尾追加摘要指令，最大化命中服务端缓存读取。
   - Token 估算统一以 `jimu-ai` 为单一真源（计入 `model.server_tools`、排除图片原始 base64 字节，单图按 `1_200` tokens 计），默认预留采用双段安全垫 `min(max_output_tokens, 20_000) + 13_000`（如 200k 窗口 167k 触发、1M 窗口 967k 触发，同时受 `context_window / 2` 下限保护，可由 `compaction_reserve_tokens` / `--compact-tokens` 显式覆盖）。
4. **线协议与模型兼容硬约束**：
   - **单一跨模型与端点 Handoff 真源**：同源同模型判定 `(provider, api, id, endpoint)`、加密推理签名/`item_id`/`thought_signature`/图片降级统一由 `jimu-ai::transform_messages` 完成，各 provider 直接序列化其输出。
   - **Anthropic Messages / Google Gemini / OpenAI Completions**：相邻的 `role: "user"` 消息（如多条 `<system-reminder>`、用户发言、`tool_result`/`functionResponse` 后紧跟的提醒或插话）在传输序列化层自动合并为单条 `user` 消息，避免触发上游或兼容网关的 `roles must alternate` 400 报错；Anthropic `is_error: true` 结果里的图片拆成后续独立图片块；Claude 4.7+/5.x 自动走 `adaptive` 思考模式，旧模型手动 `budget_tokens` 在 `max_tokens <= 1024` 时自动跳过思考块防 400 报错；保留根级 `$ref`/组合器工具 Schema。
   - **OpenAI Responses / Completions**：Responses 与 Codex Responses 共用公共请求构建与流驱动（reasoning 模型自动屏蔽 `temperature`）；同模型同端点保留 `item_id` 与加密推理签名，跨模型切换时自动剥离私有签名降级为纯文本并按需合成合法 `fc_` `item_id`；Completions 工具结果中的图片拆为紧随的用户多模态消息块保留视觉上下文。
   - **助手正文纯净**：严禁往助手 `text` 块拼接长度截断等系统提示，截断一律通过 `StopReason::Length` 表达。
   - **请求自报身份与会话亲和**：所有模型请求（五个线协议与 OAuth 换票）由 `jimu-ai` 统一出口 `send_cancellable` 补 `user-agent: jimu/<版本> (<os>; <arch>)`（`jimu_ai::USER_AGENT`），模型 `headers` 显式给的 `user-agent` 优先；五个线协议在 `options.session_id` 非空时默认发送 `x-session-id` 请求头（可通过 `ModelCompat::send_session_id = Some(false)` 或 `options.headers` 设为 `None` 关闭；Codex 保留 `session_id` 头）；OpenAI Responses 默认、Completions 对 `api.openai.com` 默认发 `prompt_cache_key`（均受 `ModelCompat::prompt_cache_key` 控制）；Anthropic Messages 仅在 `options.metadata["user_id"]` 显式传入时透传 `metadata.user_id`。上述请求头与 `metadata` 均不影响 Prompt Cache 前缀。`providers.json` 支持 provider 级与 model 级自定义 `headers`（合并优先级低于 `secrets.json` 与运行时 `options.headers`）。CLI 默认 `thinking` 档位为 `high`（不支持思考的模型自动回退到 `off`）。
5. **进程、安全与取消收尾**：
   - **零孤儿进程与控制终端隔离**：所有子进程（`exec_command`、`monitor`、stdio MCP、`command_tools`、`hooks`、`status_line`、TUI `!cmd`）在 Unix 非 PTY 模式下必须通过 `setsid()`（`EPERM` 时回退 `setpgid(0, 0)`）脱离宿主控制终端 `/dev/tty` 并独立成进程组，防止交互式子 shell 抢占前台进程组触发 `SIGTTIN` 挂起宿主 TUI；超时、取消或会话关闭时对整个负进程组发送 `SIGKILL` 并回收句柄。
   - **取消收尾义务**：`Agent` 非流式与流式运行统一走 `SharedRunDriver`；`abort()` 即使在事件流未被外部轮询时也必须推进底层取消收尾，清理未消费的 `steer` 队列，确保紧接着的下一轮调用绝不误报 `Busy`。
   - **网络与文件安全**：Swift `URLSession` 必须使用无痕会话（`ephemeral`、`urlCache = nil`）。`web_fetch` 逐跳检查目标，默认限制为公网访问，仅对域名解析结果放行 `198.18.0.0/15` TUN Fake-IP。ACP 的本地访问许可只覆盖同一协议、主机和端口。IPv4 和 IPv6 链路本地地址始终拦截。本地主机名的解析结果可丢弃 IPv6 链路本地地址，再用剩余地址执行审批和访问。`write`/`edit` 遇到软链接时写入真实目标文件而非破坏软链接本身。
6. **低内存稳态与零放大热路径**：
   - **冷会话按偏移按需分页**：`jimu-session` 通过 `EntryLocation` 与 `SessionStore::{load_indexed, append_entry_located, read_entry_at}` 为 JSONL 落盘会话建立轻量元数据索引，压缩后及回合落稳时自动驱逐冷/已落盘消息体（`evict_cold_entries` / `evict_disk_backed_messages`）；`usage_summary`、`context_usage`、`has_messages`、`active_window_message_count` 走元数据零克隆缓存，全量/增量读取通过 `entries()` / `entries_since()` / `active_branch_since()` 按需水合。
   - **流式增量不整包拷贝**：`AgentEvent::MessageUpdate` 仅携带 `{ delta }`（严禁按 token 克隆整条 `AssistantMessage`）；`jimu-ai` 各线协议适配器在发起网络 `.await` 前主动释放 `Context` 与临时 `serde_json::Value` DOM，避免流式挂起期间保活多份请求副本。
   - **TUI 语法高亮与滚屏缓存有界可回收**：`jimu-tui` 全局共享单份 `Arc<SyntaxSet>`（所有主题复用，编译语法按 LRU 上限轮换并在空闲 10s 后整体释放，触发平台内存归还 `reclaim_allocator_memory()`）；Inline 提交与 Fullscreen 视口外滚屏条目主动释放排版/Markdown 渲染缓存，流式文本增量按帧合批渲染且绝不在 `MessageUpdate` / `ToolExecutionUpdate` 增量上重算遥测。

---

## 5. 测试、代码风格与提交规范

- **永久禁止单元测试**：**严禁**在任何 `src/` 文件中出现 `#[cfg(test)]`（合入前必跑 `! rg -n "#\[cfg\(test\)\]" crates/*/src apps/*/src`）。
- **只写极简核心业务 E2E 测试**：统一放在 `crates/<crate>/tests/*_e2e.rs`、`apps/<app>/tests/*_e2e.rs` 或 `swift/Tests/`，每个核心能力 1~3 条端到端主干用例，新增测试代码不超过产品代码的一半。
- **测试零时间依赖**：**严禁**在测试里用 `sleep` 轮询或硬编码耗时阈值，一律使用通道、事件通知或确定性 Mock Transport。
- **零告警门禁**：
  - `cargo fmt --all --check`
  - `cargo clippy --workspace --all-targets --all-features -- -D warnings`
  - 若改动 `jimu-ffi` 或 `swift/`：必须跑 `./swift/scripts/build-xcframework.sh --all-platforms --zip` 与 `swift test --package-path swift`，确认 macOS 与 iOS 真机/模拟器全架构零警告通过。
- **Git 与版本发布卫生**：
  - 版本号以根目录 `Cargo.toml` 的 `[workspace.package].version` 为单一真源，配套 `vX.Y.Z` Tag；本地发版用 `./scripts/release.sh <version|patch|minor|major>`，推送 `myapps` 用 `./scripts/push-myapps.sh`；`.github/workflows/ci.yml` 与 `release.yml` 负责 CI 门禁、多平台 CLI/XCFramework Release 与 `what1f/homebrew-tap` Formula 自动更新。
  - 严禁提交密钥、`.env`、`target/`、`.build/` 或构建产物 `*.xcframework`。
  - 严禁 `git add .` / `git add -A`，必须按明确路径暂存提交：`git commit -m "..." -- <paths>`；Commit 信息禁止写 `Closes #N` / `Fixes #N`。
  - 默认仅本地提交，未经明确指示严禁 `git push`。

### 服务端工具与订阅目录

- `jimu-ai::Model.server_tools` 保存协议原生 JSON 对象。请求按声明顺序把它们追加到常驻工具后面。工具由提供方执行。宿主在同一会话使用固定的声明快照。
- 原生结果按协议、提供方、模型和端点回放。Anthropic 的 `pause_turn` 继续同一任务。Responses 的远程 MCP 审批由宿主决定，未提供决定时拒绝。
- 交互首屏和已选模型的首轮请求不得等待 Codex 模型目录；TUI/ACP 后台更新候选，不替换当前模型。CLI HTTP 客户端按实际请求初始化，保持原代理和证书策略。TUI 自动主题首帧后才发 OSC 11，由同一输入循环接收回包。CLI 将 Codex 模型目录按账号、端点缓存。手工模型配置优先。Rust 库和 Swift SDK 由宿主选择存储位置。
