# Jimu ACP（Agent Client Protocol）接入指南

`jimu acp` 是统一 CLI 二进制 `apps/jimu` 提供的 **Agent Client Protocol（ACP v1 + 编辑器扩展）** 入口，可直接接入 **Zed**、**JetBrains 全家桶**、**Neovim（CodeCompanion / Avante）**、**Emacs（agent-shell）** 等兼容 ACP 的编辑器。

> `jimu acp` 与 TUI / RPC / `-p` 共用同一套底层宿主链路（模型认证、分层 `settings.json`、项目信任、工具选择、MCP、`command_tools`、Hooks、Skills 与网络诊断日志）。通用 CLI 参数、模型与定制配置请查阅唯一的 CLI 用户手册：[apps/jimu/docs/index.md](../apps/jimu/docs/index.md)（[models.md](../apps/jimu/docs/models.md) / [customization.md](../apps/jimu/docs/customization.md)）。

---

## 1. 编译与认证

无头部署推荐关闭 TUI 特性构建（零 `jimu-tui` 依赖）：
```bash
cargo build --release -p jimu --no-default-features
# 产物位于 ./target/release/jimu
```

认证方式与 CLI 完全一致（任选其一，详见 [models.md](../apps/jimu/docs/models.md)）：
- 导出对应服务商 API Key 环境变量（`ANTHROPIC_API_KEY`、`OPENAI_API_KEY`、`GEMINI_API_KEY` 等）；
- 运行 `jimu login` 登录 ChatGPT / Codex 订阅（或直接在编辑器面板触发内置登录）；
- 在 `~/.jimu/providers.json` 配置自定义服务商、模型、`server_tools` 与自定义请求头。

---

## 2. 主流编辑器配置

编辑器的 `args` 可传入任何通用 CLI 启动参数（如 `--settings`、`--setting-sources`、`--trust-project`、`--tools`、`--thinking`、`--fast on|off`、`-e KEY=VALUE`）。

### 2.1 Zed（`~/.config/zed/settings.json`）
```json
{
  "agent_servers": {
    "Jimu": {
      "command": "/path/to/jimu/target/release/jimu",
      "args": ["acp"],
      "env": {
        "ANTHROPIC_API_KEY": "sk-ant-..."
      }
    }
  }
}
```
> 若已运行 `jimu login` 或配置了系统环境变量，`env` 可留空 `{}`；进入会话后可直接在 Zed 顶部下拉框切换模型、思考强度、极速模式与权限模式。

### 2.2 JetBrains IDEs（`~/.jetbrains/acp.json`）
```json
{
  "agent_servers": {
    "Jimu": {
      "command": "/path/to/jimu/target/release/jimu",
      "args": ["acp", "--thinking", "high"],
      "env": {}
    }
  }
}
```

### 2.3 Neovim（`codecompanion.nvim`）
```lua
require("codecompanion").setup({
  adapters = {
    acp = {
      jimu = function()
        return require("codecompanion.adapters").extend("claude_code", {
          name = "jimu",
          formatted_name = "Jimu",
          commands = {
            default = {
              "/path/to/jimu/target/release/jimu",
              "acp",
            },
          },
        })
      end,
    },
  },
})
```

---

## 3. ACP 协议特性矩阵

| 能力域 | 协议表现 |
| :--- | :--- |
| **编辑器缓冲区与内联 Diff** | 客户端声明 `fs.readTextFile` / `fs.writeTextFile` 时，`read` 直接读取未保存缓冲区（外部/软链 Skill 越界拒读时自动安全回退本地读取），`write` / `edit` 在审批前与完成后输出标准 `Diff` 与行号定位 `ToolCallLocation` |
| **IDE 内嵌终端** | 客户端声明 `terminal` 能力时通过 `terminal/create` 实时流式输出，取消或超时自动 `terminal/kill` + `terminal/release`；否则无缝回退至内置终端引擎 |
| **统一权限模式与审批** | 复用 `jimu-host` 唯一四档权限模式（`default` / `acceptEdits` / `plan` / `bypassPermissions`）与统一审批+Hook 管线；本地网页来源与远程 MCP 服务端工具审批统一经 `session/request_permission` 发起 |
| **会话全生命周期** | 支持 `session/new`、`session/load`（按序回放）、`session/resume`（免回放秒连）、`session/list`（目录筛选与游标分页）、`session/fork`、`session/delete`、`session/archive`、`session/set_title`（并与标准 `session_info` 互通） |
| **流中插话与取消** | 兼容 `_session/steering` 扩展（运行中插话、空闲 `promptRequired`、支持 `"isMeta": true` 隐藏注入不污染回放）；收到 `session/cancel` 立即中断流式生成、终端与审批并返回 `cancelled` |
| **面板配置、MCP 与斜杠命令** | 暴露模型（含后台非阻塞刷新订阅目录）、思考档位、`fast` 与权限模式选择器；合并配置层、CLI 参数与编辑器传入的 `mcpServers`（同名以编辑器覆盖）；通过认证配置 `_meta` 支持传入 `server_tools` / `discover_models`；暴露 `/compact`、`/plan`、`/reload`、`/reload-skills` 与发现的 Skills 为编辑器 `/` 命令并实时热更新 |

---

## 4. 在 Rust 宿主中作为库嵌入

除子进程外，`jimu::acp` 可直接挂在任意异步双工流（内存通道、WebSocket 桥接等）上运行：

```rust
use jimu::acp::{AcpConfig, AcpServer, serve_io};
use std::sync::Arc;

pub async fn serve_custom_stream<R, W>(reader: R, writer: W) -> Result<(), String>
where
    R: tokio::io::AsyncBufRead + Unpin + Send + 'static,
    W: tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let server = Arc::new(AcpServer::new(AcpConfig::default())?);
    serve_io(server, reader, writer).await
}
```
