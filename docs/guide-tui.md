# Rust 终端界面（`jimu-tui`）

`jimu-tui` 是一个**框架中立、按需勾选能力编译**的桌面终端 UI crate，底层原版迁移自 Grok Build 的终端渲染引擎（全 6 套明暗主题 + `Auto` 自适应、流式 Markdown 表格/代码块/LaTeX、多行原子元素输入器、VTE 与 Diff 原语），上层抽象出极薄的 `TuiHarness` 契约——**默认零 `jimu-*` 依赖**，既可直接接入任意自定义 Agent Harness，也可通过 `features = ["jimu"]` 原生直连 `KitSession`（零 ACP 限制）。

---

## 1. 按需勾选 Feature 编译

```toml
# 场景 A：接入自己的 Agent Harness（零 jimu-* 依赖）
jimu-tui = { path = "crates/jimu-tui" }

# 场景 B：原生直连 Jimu（KitSession + 审批 + 上下文进度条 + 树形回溯 + 后台进程）
jimu-tui = { path = "crates/jimu-tui", features = ["jimu"] }

# 场景 C：按需额外开启剪贴板贴图 / 终端内联图片 / Mermaid 接口
jimu-tui = { path = "crates/jimu-tui", features = ["jimu", "clipboard-image", "inline-image", "mermaid"] }
```

| Feature | 默认 | 说明 |
| :--- | :---: | :--- |
| `syntax` | ✓ | 纯 Rust `syntect`（`default-fancy`）+ `two-face` 语法高亮（跨主题共享单份语法集、有界编译语法轮换、空闲 10s 自动卸载归还内存，含预构建 Swift 语法） |
| `system-appearance` | ✓ | OSC11 + 系统暗/亮外观监听（自动在 `Light` 浅色与 `Dark` 深色间切换） |
| `history-search` | ✓ | `Ctrl+R` 历史输入模糊搜索 |
| `scrolling-regions` | ✓ | DECSTBM 滚动区域优化 |
| `jimu` | — | 开启 `jimu_tui::jimu` 原生适配器（直连 `KitSession` / `AgentMiddleware` / `ProcessSessionManager` / `MonitorManager`） |
| `clipboard-image` | — | 剪贴板图片校验、缩放与 MIME/Base64 辅助 |
| `inline-image` | — | Kitty / iTerm2 终端内联图片渲染 |
| `mermaid` | — | 可插拔 `MermaidEngine` trait 与超时隔离封装 |

---

## 2. 原生接入 Jimu（`features = ["jimu"]`）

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
        theme_kind: ThemeKind::Auto, // 自动跟随终端/系统明暗（Light / Dark）
        ..Default::default()
    };
    TuiApp::new(harness, config).run().await?;
    Ok(())
}
```

`JimuHarness` 可按需挂接更多能力：
- `.with_models(models)`：解锁 `/model` 与 `/effort`（`/thinking`）模型与思考档位切换；
- `.with_permission_mode(controller)`：解锁 `/permissions` 与 `Shift+Tab` 权限档位循环；
- `.with_mcp(mcp_cap)`：解锁 `/mcp` 查看已连接 MCP 服务器及暴露工具数；
- `.with_session_controller(controller)`：解锁 `/resume` 恢复历史会话与 `/new`（`/clear`）新建会话；
- `.with_branch_model_resolver(resolver)`：为 `/rewind` 分支切换注入与会话打开一致的模型元数据补全；
- `.with_rewind_filter(filter)`：设置 `/rewind` / `/tree` 与双击 `Esc` 的默认节点范围（`RewindFilter::UserOnly` 默认仅展示用户消息，`RewindFilter::All` 展开含 AI 回复、Tool call 与压缩摘要的全量树）；
- `.with_shell_cwd(cwd)` / `.with_shell_env_provider(provider)`：开启 `!` 本地快捷 Shell 模式并绑定工作目录与会话环境（`ShellCap`），独立进程组运行、始终剥离 `OSC7577_TOKEN` 并支持 `Ctrl+C`/`Esc` 随时取消，结果渲染到对话区并追加至会话上下文；
- `.with_process_manager(pm)` / `.with_monitor_manager(mm)`：当有后台 `exec_command` 或 `monitor` 运行时，自动在底部状态条展示，点击可查看与终止（空闲无后台进程时自动隐藏）；
- 默认已自动接通：`ContextMeterCap`（状态栏上下文进度条与 `/context`）、`RewindCap`（原生树形分支 `/rewind` / `/tree` 与双击 `Esc`）、`CompactionCap`（`/compact`）、`SkillsCap`（`/skills`，随回合与查询自动热加载）、后台事件自动唤醒。

---

## 3. 接入自定义 Agent Harness（零 `jimu-*` 依赖）

任何 Rust Agent 运行时只需实现 `jimu_tui::harness::TuiHarness` 的 3 个核心方法（`submit` / `subscribe` / `abort`）即可复用全部终端 UI 能力；高阶能力通过 `capabilities()` 返回 `Option<&dyn ...>` 按需点亮（未实现的自动隐藏）：

- `ContextMeterCap`：上下文进度条与 `/context`
- `ModelPickerCap`：模型与思考档位切换（`/model`、`/effort` / `/thinking`、`Alt+P`、`Alt+T`）
- `PermissionModeCap`：权限模式切换（`/permissions`、`Shift+Tab`）
- `SessionPickerCap`：会话恢复与新建（`/resume`、`/new` / `/clear`）
- `RewindCap`：紧凑树形会话回溯与分支切换（`/rewind [user|all]` / `/tree [user|all]`、空框双击 `Esc`；默认仅显示用户消息 `RewindFilter::UserOnly`，可通过 `TuiAppConfig.rewind_filter`、`TuiController::set_rewind_filter` 或 `/tree all` 展开全量 AI 回复与 Tool call；单链保持平铺不右漂，分叉处以 `├─`/`└─` 与竖线对齐，活跃分支排前且打开时默认聚焦当前叶子 `●`；选中 user 节点回退并回填输入框编辑重发，选中 assistant 节点直接切换活跃叶节点）
- `TasksCap`：底部活跃后台进程提示条与点击终止
- `ShellCap`（`HarnessCapabilities::shell`）：空输入按 `!` 进入本地快捷 Shell 模式（独立进程组执行，支持 `Ctrl+C`/`Esc` 取消，结果渲染到对话区并追加至会话上下文）
- `SkillsCap` / `McpCap` / `CompactionCap` / `QueueCap`

交互弹窗通过发送 `TuiEvent::Interaction(InteractionRequest::...)` 或调用 `app.controller()` 发起，内置支持：
- `ApproveTool`（工具审批：Allow / Always allow / Deny）
- `AskQuestion`（单选 / 多选 / 自由输入提问卡）
- `ApprovePlan`（带 Markdown 预览的审批卡）
- `Select`（通用可过滤选择弹窗）

---

## 4. 主题、图片粘贴、快捷键与扩展插槽

- **6 套内置原版主题 + `Auto` + 外部 JSON 自定义主题**：`dark`（默认深色）、`light`（浅色）、`tokyonight`、`rosepine-moon`、`oscura-midnight`、`terminal`（透明跟随终端底色）、`auto`（先用 `COLORFGBG` 或默认色绘制，首帧后异步接收 OSC 11 背景色并监听系统明暗；终端不回包也能输入）。通过 `TuiAppConfig.custom_themes` / `initial_custom_theme` / `theme_overrides`（`ThemeOverrides { base, colors }`）或 `TuiController::register_custom_theme` / `set_theme_overrides` 注入外部自定义主题与增量覆盖；使用 `/theme <name>` 或 `/theme` 弹窗切换，`on_theme_name_change` 同步持久化内置与自定义主题名。
- **图片粘贴与 `[Image #N]` 芯片**：按 `Ctrl+V`（终端拦截时可用 `Alt+V`）读取剪贴板图片，或在输入框粘贴/拖入本地图片路径，均自动转为原子 `[Image #N]` 芯片并在会话记录中保留 `[Image #N]` 占位标识。
- **极简默认布局（居中单卡启动页 + 默认隐藏顶栏 + 极简底部默认状态栏）**：
  - 全屏启动页采用居中 72 列单卡片输入 Dock（内嵌当前模型/Effort 与 `⏎` 提示）+ 下方单行可点击/键盘聚焦的快捷操作条（`/resume`、`Alt+P`、`/theme`、`?`），彻底移除冗余顶栏与空闲提示行；宿主可通过 `ChromeConfig.welcome_logo`（`WelcomeBrandLogo`）传入内联 PNG（在 Kitty / Ghostty / WezTerm / Warp / Rex、启动探测确认支持 Kitty Graphics 的未知终端，或设置 `JIMU_TUI_GRAPHICS_PROTOCOL=kitty|iterm2` 显式覆盖时渲染高清图标；设置 `JIMU_TUI_GRAPHICS_PROTOCOL=none` 可强制关闭）与/或 Unicode 半块像素画（`PixelArtLogo`，在纯字符终端自动自适应亮/暗色降级）。
  - `ChromeConfig.show_header` 默认为 `false`，将顶部空间留给对话区；底部默认状态栏展示当前模型（对话态）、Effort、`fast` 标记、工作目录与 Git 分支图标、紧凑上下文进度槽（≥ 75% 自动展开精确 token 比值）、人类可读权限徽标（常规询问态隐藏，`acceptEdits` → `● auto-edit`，`bypassPermissions` → `● yolo`，不暴露内部枚举名）与运行中 Spinner。
  - 正文可用宽度不足 56 列时，不为时间戳保留右栏：已发送的用户消息不显示时间，助手消息将时间放在下方的现有间隔行。输入框不显示时间，宽屏仍在首行右侧显示。
- **多行输入、外置编辑器与历史持久化**：
  - **多行输入与外置编辑器**：`Shift+Enter` / `Alt+Enter`（`Option+Enter`）/ `Ctrl+J` / `\`+`Enter` 换行；`Ctrl+Enter` 排队 `follow_up`；`Alt+M`（Kitty 终端下也支持 `Ctrl+M`）或 `/multiline` 切换持久多行模式；`Ctrl+G` 或 `/edit` 调用 `$VISUAL`/`$EDITOR` 编辑长 Prompt（`TuiAppConfig::external_editor` 可自定义覆盖）。
  - **历史回溯与跨会话持久化**：`Up`/`Down` 在首行/末行原地回溯历史并暂存当前草稿；`Ctrl+R` 或 `/history` 打开模糊搜索面板；通过 `TuiAppConfig::prompt_history_path` 与 `prompt_history_limit`（默认 `Some(1000)`）启用跨会话 JSONL 持久化历史（库层零品牌目录硬编码，`apps/jimu` 传入 `~/.jimu/history.jsonl`）。
  - **草稿保护、芯片与快捷交互**：`Ctrl+S` / `Alt+S` 暂存与恢复草稿（发送后自动恢复，刚暂存后按 `Ctrl+Z` 立即取回）；`Ctrl+C` 清空草稿后可按 `Ctrl+Z` 撤销恢复；粘贴/文件/图片芯片支持 `Enter` 交互，`@file` 支持 `Ctrl+L` / `:` 文件预览；空输入按 `Up` 优先聚焦 Queue、按 `Enter` 立即发送队首；补全下拉框支持 `Ctrl+P`/`Ctrl+N`/`Shift+Tab` 导航，选中无参斜杠命令按 `Enter` 一步执行。
  - **快捷 Bash 模式（`!`）**：空输入按 `!` 进入本地 Shell 模式（`HarnessCapabilities::shell` / `ShellCap`，`JimuHarness::with_shell_cwd`），独立进程组运行并支持 `Ctrl+C`/`Esc` 随时取消，结果渲染到对话区并追加至会话上下文。
- **常用快捷键**：
  - `Esc`：中止当前生成 / 关闭浮层 / 取消 `!` Shell 命令 / 空输入框**双击 `Esc`** 打开 Rewind / Tree 面板；严格空输入框（无前导空格、非 `!` 模式）按 `?` 打开快捷键帮助，手动关闭后紧接着再按 `?` 直接输入字面 `?`
  - `Ctrl+C`：中止当前生成 / 取消 `!` Shell 命令 / 清空草稿（可 `Ctrl+Z` 撤销恢复）/ 空输入框**连按两次退出**
  - `Ctrl+D`（空框）/ `Ctrl+Q`（随时）：退出
  - `Ctrl+V` / `Alt+V`：从剪贴板粘贴图片为 `[Image #N]` 芯片
  - `Shift+Tab`：循环切换权限模式（补全下拉打开时用于反向导航）
  - `Alt+T`：循环切换思考强度；`Alt+P`：打开模型选择器
  - `Ctrl+O`：展开/折叠全部工具与思考块；`Ctrl+R`：输入历史搜索；`Ctrl+G`：外置编辑器；`Ctrl+S` / `Alt+S`：暂存/恢复草稿
  - 全屏对话区内，点击标题可切换展开状态；工具或思考块展开后，单击其内容也能收起，不需要滚回标题。拖选文字正常生效；文件链接需按住 `Cmd`（macOS）/ `Ctrl`（Windows/Linux）悬停显示下划线后点击才触发跳转，避免普通单击误触。
  - `Enter` 发送/插话、`Shift+Enter` / `Alt+Enter` / `Ctrl+J` / `\`+`Enter` 换行、`Ctrl+Enter` 排队 `follow_up`、`Alt+M` 切换持久多行、`Tab` 补全
- **内置 Slash Commands、Skills 与高亮**：
  - 严格行首 `/` 触发命令与 Skill（保留前导空格；多段/带点绝对路径或已存在的单段路径自动放行作为普通消息；真实拼错给出编辑距离 ≤ 2 的相近命令提示）；粘贴事件主动关闭补全不打断输入。
  - 行首 `/` 下拉同时合并内置/宿主命令与动态发现的 Skills（`/<skill-name>`，重名时支持 `/skill:<name>`），行首与句中显式引用（`/<skill>` / `$<skill>`）统一由 `jimu-kit` 内核以隐藏 `is_meta` 消息自动展开 `SKILL.md` 正文（支持 `$ARGUMENTS` / `$1` 参数替换），输入框、插话队列、已发送记录与 `resume` 回放始终只展示技能名称与原始输入；输入 `/model `、`/effort `、`/permissions `、`/theme `、`/fast ` 及任意实现 `SlashCommand::completions` 的宿主命令均支持参数 Inline 模糊补全；输入框内所有已识别的 `/command`、`/skill` 与 `$skill` 均以主题强调色实时高亮。
  - `/model`（`Alt+P`）打开组合选择器：上方可搜索模型列表（`↑`/`↓`），下方 Effort 进度条（`←`/`→` 或鼠标点选），回车应用选择。TUI 仅将用户更改的偏好字段写入 `~/.jimu/settings.json`。
  - 会话：`/new`（别名 `/clear`，新建会话）、`/rename <name>`（重命名当前会话并写入 `.meta.json`）、`/resume`、`/rewind [user|all]`（别名 `/tree [user|all]`）、`/export [path]`、`/exit`（别名 `/quit`）
  - 模型与权限：`/model [provider/id]`、`/effort`（别名 `/thinking`）、`/fast [on|off]`、`/compact`、`/context`、`/permissions`
  - 输入与历史：`/multiline`、`/edit`、`/history`
  - 扩展与界面：`/skills`、`/mcp`、`/reload`（热重载 Command Tools、Hooks、`status_line` 与自定义 JSON 主题）、`/copy`、`/theme`、`/help`（别名 `/hotkeys`）
- **工具卡片与 `ChromeSlots` 装饰钩子**：
  - 通过 `config.tool_renderers.register(name, ...)` 覆盖或扩展任意工具卡片；
  - 通过 `config.chrome.slots`（`ChromeSlots`）同步定制 `welcome` / `header` / `above_prompt` / `footer` / `status_line` / 动态 `status_flags` / `spinner_override`，以及面向消息与工具行的 `decorate_user_message` / `decorate_tool_row`（返回 `SurfaceDecoration { prefix_lines, suffix_lines, left_border, replace }`：留空 `replace` 可在不丢失原生高亮、图片芯片与 Diff 渲染的前提下包裹前后缀与左侧色条，设置 `replace` 则整块替换）；
  - 通过 `config.slash_commands` 注入或覆盖内置命令。
- **终端程序状态与重启恢复**：
  - **OSC 7501（Program Status Protocol）**：默认发送，覆盖空闲、工作中、等待权限或回答、完成、错误和退出清理。使用 `ChromeConfig::app_name` 配置程序标识，通过 `osc7501_enabled` 控制是否发送。
  - **OSC 7577（Program Resume Protocol）**：检测到宿主终端（如 Rex、Herdr、Ghostty）注入的 `OSC7577_TOKEN` 时自动启用（可通过 `ChromeConfig::osc7577_enabled` 关闭）。通过 `TuiAppConfig::resume_command` 动态上报当前会话恢复命令与 `cwd`（在会话切换 `/resume`、新建 `/new` / `/clear`、外置编辑器返回及 `SIGCONT` 后自动刷新），用户主动退出时发送 `clear=1`，而在 `SIGHUP` / `SIGTERM` 或终端断开时严格保留恢复记录；同时自动从所有子进程（Shell 工具、`monitor`、stdio MCP、`status_line`、外置编辑器等）环境中移除 `OSC7577_TOKEN`。

---

## 5. 直接通过统一 CLI 启动（默认 `jimu`）

`jimu` 默认进入交互 TUI。`jimu "问题"` 发送初始消息，`-c` 续接当前目录最近会话，`-r` 打开会话选择器，`-r <id>` / `--resume <id>` 或 `--session <id|path>` 可直接按完整或前缀 session ID 恢复 `$JIMU_HOME/sessions` 中的会话（也支持显式 `.jsonl` 文件路径；OSC 7577 对默认目录下的会话统一上报 `--resume <session_id>`）。TUI 与 ACP、RPC、`-p` 共用 `core/` 的配置、认证和工具装配。默认启用 11 个工具，含 `exec`、`sleep`、`monitor`。用 `--tools=-exec` 移除脚本编排，用 `--no-tools` 清空内置工具。

启动时依次读取用户、项目、本地配置和各次 `--settings <file|json>`，CLI 参数最后生效。用 `--fast on` 或 `--fast off` 覆盖启动配置；会话内仍用 `/fast [on|off]`。`--setting-sources` 选择自动读取的层，`-e/--env` 设置会话变量。TUI 遇到未信任的项目设置时先询问。拒绝后跳过，同意后记住目录并加载。`--trust-project` 允许单次加载。共享项目配置中的 `tui` 字段会收到警告并被忽略。OSC 7577 恢复命令保留这些启动参数，文件参数采用绝对路径。完整字段见 [配置手册](../apps/jimu/docs/customization.md)。

如果工具已完成但模型迟迟没回应，查看 `$JIMU_HOME/model-network.log`（默认 `~/.jimu/model-network.log`）。OpenAI Responses / Codex Responses 的发送、响应头、首个正文块、首条带类型的 SSE 事件和结束状态按请求关联。以启动环境 `JIMU_MODEL_TRACE=0` 关闭。

```bash
# 默认启动交互 TUI（指定模型、思考强度与权限档位）
cargo run --release -p jimu -- \
  --provider deepseek -m deepseek-flash --api-key-env TEST_DEEPSEEK_API_KEY \
  --thinking high --permission-mode default

# 带初始消息启动 / 续接上次会话 / 选会话恢复
jimu "帮我排查构建失败的原因"
jimu -c
jimu -r

# 非交互一次性执行（纯文本 / JSONL 事件流）
jimu -p "总结当前仓库结构"
jimu -p --mode json "总结当前仓库结构"

# 无头构建（零 jimu-tui 依赖）
cargo build --release -p jimu --no-default-features
```

TUI 权限模式保留 3 档（`default` / `acceptEdits` / `bypassPermissions`，可用 `Shift+Tab` 或 `/permissions` 实时切换），默认开启 `!` 本地快捷 Shell 模式（绑定当前工作目录）与 `~/.jimu/history.jsonl` 跨会话输入历史持久化，同时支持 `/fast [on|off]`、`/effort`、`/model`、`/resume`、`/new`、`/rewind`（双击 `Esc`）、`/multiline`、`/edit`、`/history`、`/copy`、`/export`、`/theme`、`/reload` 等全部命令，并提供零阻塞的终端定制与钩子能力：
- **外部 `status_line` Shell 命令 & JSON 主题**：在 `~/.jimu/settings.json` 的 `tui` 对象中配置 `show_header`、`tree_show_all`（默认 `false` 仅展示用户消息，设为 `true` 展开全量 AI 回复与 Tool call，`/reload` 即时生效）与 `status_line`（`{ "command", "refresh_ms", "timeout_ms" }`），子进程以独立进程组在后台异步执行（stdin 接收标准状态 JSON，stdout 解析完整 ANSI SGR 样式，超时/退出强制 `SIGKILL` 回收进程组，渲染热路径 O(1) 读缓存）；将 `<name>.json` 放入 `~/.jimu/themes/` 或 `<cwd>/.jimu/themes/`（项目级覆盖用户级）即可直接通过 `--theme` 与 `/theme` 选用。
- **Command Tools & Claude Code 对标 Hooks**：在 `settings.json` 配置 `command_tools` 与 `hooks`（支持 12 个单会话事件：`SessionStart` / `SessionEnd` / `UserPromptSubmit` / `PreToolUse` / `PostToolUse` / `PostToolUseFailure` / `PermissionRequest` / `PreCompact` / `PostCompact` / `Stop` / `StopFailure` / `Notification`，以及 `async: true` 后台执行）；`PreToolUse` / `PermissionRequest` 自动与 TUI 权限弹窗协同，编辑后执行 `/reload` 即可热重载。首次启动时自动将内置用户使用手册同步到 `~/.jimu/docs/`，并在默认系统提示词中按需索引，用户可直接向 Jimu 询问配置、模型、Skills、Hooks 或工具用法。

## 订阅模型与服务端工具

运行 `jimu login` 后打开模型选择器，即可选取当前 Codex 订阅可见的模型。启动首先使用本地配置和缓存（允许过期）；已有登录时后台刷新，随后打开 `/model` 可见新候选。刷新不切换当前模型，也不阻塞 `-c` 或已选模型的首轮请求。目录缓存有效期默认为一小时。刷新失败时使用上次的目录。可在 `providers.json` 的 `openai-codex` 项设置 `"discover_models": false` 仅使用手工配置。

在服务商配置中填写 `server_tools`，然后启动会话。工具由提供方执行。服务商要求确认远程 MCP 调用时，TUI 展示服务名、工具名和参数，使用现有审批交互。
