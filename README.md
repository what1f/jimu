# Jimu

用 Rust 构建的超轻量、模块化、Prompt Cache 友好的无头（Headless）Agent 运行时引擎。底层提供纯无头单会话内核与单源可裁剪工具箱，中层提供全项可选的标准宿主组装层（`jimu-host`），上层原生驱动 **Rust SDK**、零外部依赖的 **Swift 6 SDK (`JimuKit`)**，以及统一二进制 **`jimu`**（TUI / ACP / JSONL RPC / one-shot）。

---

## 核心特性

- **多协议无损流式引擎 (`jimu-ai`)**：统一 OpenAI Responses、OpenAI Codex（OAuth PKCE）、Chat Completions、Anthropic Messages 与 Google Gemini；跨模型切换自动完成推理签名降级。
- **Prompt Cache 一等公民 (`jimu-session` + `jimu-kit`)**：锁定基础指令与常驻工具顺序；具名动态上下文去重尾部追加；Skills 增量 Diff 与 `is_meta` 隐藏展开；请求前保前缀自动压缩。
- **单源实现、按需裁剪的工具箱 (`jimu-tools`)**：`read` / `write` / `edit`、`find` / `grep`（内嵌 `ripgrep`）、统一前后台终端 `exec_command` + `write_stdin`、事件唤醒 `monitor`、可打断 `sleep`、正文提纯 `web_fetch`；支持定义覆盖与 `-dead_strip` 死代码剔除。
- **全项可选的标准宿主层 (`jimu-host`)**：统一 `ProviderStore`、`McpHub`、`HookRuntime`（Claude Code 协议兼容）、`CommandTools`、唯一权限与审批管线及 `HostSession`，让 TUI / ACP / RPC 与外部宿主（如 Dora、Meerkat）共用同一条底层链路。
- **受限工具编排与事务恢复 (`jimu-codemode` / `jimu-durable`)**：内嵌禁 JIT 的 QuickJS 沙盒支持批量工具编排；另提供实验性 SQLite WAL 事务恢复内核（`jimu-durable`）面向常驻后台服务。

---

## 文档导航

- **[仓库维护规范 (`AGENTS.md`)](./AGENTS.md)**：工程宪法、单链路分层红线、核心不变量与门禁（贡献必读）。
- **[架构与设计边界 (`docs/architecture.md`)](./docs/architecture.md)**：设计哲学、三层拓扑与五大核心机制。
- **[Rust SDK 接入指南 (`docs/guide-rust.md`)](./docs/guide-rust.md)**：按层选包、内置工具裁剪、Skills、隐藏上下文与可选宿主层。
- **[Swift SDK (`JimuKit`) 接入指南 (`docs/guide-swift.md`)](./docs/guide-swift.md)**：macOS / iOS 集成、Codex 订阅登录、按需工具裁剪与审批。
- **[Rust 终端 UI 嵌入指南 (`docs/guide-tui.md`)](./docs/guide-tui.md)**：`jimu-tui` 双屏框架与 `TuiHarness` / `JimuHarness` 接入。
- **[ACP 编辑器接入指南 (`docs/guide-acp.md`)](./docs/guide-acp.md)**：Zed、JetBrains、Neovim 等标准 ACP 客户端集成。
- **[JSONL RPC 协议指南 (`docs/guide-rpc.md`)](./docs/guide-rpc.md)**：`jimu rpc` 跨进程 JSONL 命令、事件与双向审批协议。
- **[CLI 用户手册 (`apps/jimu/docs/index.md`)](./apps/jimu/docs/index.md)**：`jimu` 命令行安装、登录、模型配置、快捷键、Hooks 与定制。

---

## 快速构建与验证

```bash
# 1. Rust 全仓门禁与 E2E 测试
cargo fmt --all --check
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo test --workspace --all-features

# 2. 构建全平台 JimuCore.xcframework (macOS + iOS + Simulator) 并跑 Swift 6 E2E
./swift/scripts/build-xcframework.sh --all-platforms --zip
swift test --package-path swift

# 3. 构建统一 CLI（默认含 TUI；加 --no-default-features 构建零 TUI 依赖的无头二进制）
cargo build --release -p jimu
cargo build --release -p jimu --no-default-features
```
