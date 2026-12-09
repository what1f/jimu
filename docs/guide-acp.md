# Jimu ACP（Agent Client Protocol）接入指南

`jimu acp`（由统一 CLI 包 `apps/jimu` 提供，无头部署可用 `--no-default-features` 零 TUI 依赖构建）是 Jimu 官方的 **Agent Client Protocol（ACP v1 + 编辑器增强扩展）** 入口，可直接接入 **Zed**、**JetBrains 全家桶**、**Neovim（CodeCompanion / Avante）**、**Emacs（agent-shell）**、**Toad** 等所有兼容 ACP 的编辑器与客户端。

---

## 1. 编译与安装

在仓库根目录编译统一无头二进制（内置 RPC 与 ACP，零 TUI 依赖）：

```bash
cargo build --release -p jimu --no-default-features
# 产物位于 ./target/release/jimu
```

Responses / Codex Responses 的请求阶段可在 `$JIMU_HOME/model-network.log` 排查（默认 `~/.jimu/model-network.log`）。以启动环境 `JIMU_MODEL_TRACE=0` 关闭；文件诊断不进入 ACP stdout。

### 认证方式（任选其一）

1. **环境变量 API Key（零配置自动识别）**：
   按优先级自动识别 `ANTHROPIC_API_KEY`、`OPENAI_API_KEY`、`GEMINI_API_KEY`（或 `GOOGLE_API_KEY`）、`DEEPSEEK_API_KEY`、`OPENROUTER_API_KEY`。
2. **ChatGPT / Codex 订阅账号登录（OAuth PKCE）**：
   ```bash
   jimu login
   ```
   登录凭证以 `0600` 权限保存在 `~/.jimu/auth.json`（若本机已通过 Codex CLI 登录过 `~/.codex/auth.json`，也会自动只读复用并在刷新时写入 `~/.jimu/auth.json`）。也可以直接在编辑器面板点击登录按钮触发内置终端登录流程。
3. **全局服务商与模型配置（`~/.jimu/providers.json`，与 TUI / RPC / `-p` 全模式共享）**：
   内置预设提供协议、端点和密钥变量名。使用 `api_key_env` 可以指定其他密钥变量。通过 `~/.jimu/providers.json` 覆写或禁用内置预设（`api` / `base_url` 均可选，例如 `{"openai": {"disabled": true}}`）、新增自定义服务商、配置 provider 级或 model 级非敏感自定义 `headers` 与 `compat`（如 `send_session_id`、`prompt_cache_key`），并按模型声明显示名、上下文窗口（`context_window`）、最大输出（`max_output_tokens`）、图片支持（`supports_images`）与可选思考档位（`thinking_levels`）。所有模式的会话文件统一保存在 `~/.jimu/sessions/` 下：
   ```json
   {
     "openai": { "disabled": true },
     "deepseek": {
       "models": [
         { "id": "deepseek-chat", "name": "DeepSeek Chat", "context_window": 128000, "max_output_tokens": 8192, "supports_images": false, "thinking_levels": ["low", "high", "max"] }
       ]
     }
   }
   ```

---

## 编辑器启动参数

在编辑器的 `args` 中传入 `--settings <file|json>`、`--setting-sources user,project,local`、`-e KEY=VALUE`（或 `--env`），也可传 `--fast on` 或 `--fast off` 设置启动配置。ACP 按会话工作区解析项目和本地设置，优先级为用户、项目、本地、显式设置、CLI 参数。未信任的项目设置和 JS 扩展会跳过并向 stderr 提示。可在 TUI 中信任目录，或传 `--trust-project` 供本次进程使用。共享项目文件中的 `tui` 字段始终忽略。

ACP 与 TUI、RPC、`-p` 默认开启同样的 11 个工具，包括 `exec`、`sleep`、`monitor`。可传 `--tools=-exec` 移除脚本编排。完整字段见 [配置手册](../apps/jimu/docs/customization.md)。

## 2. 主流编辑器与客户端配置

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

> 若已运行 `jimu login` 登录 ChatGPT/Codex 订阅或在系统环境配好了密钥，`env` 可留空 `{}`；进入会话后可直接在 Zed 顶部下拉框切换 **模型（Model）**、**思考强度（Thought Level）**、**极速模式（Fast）** 与 **权限模式（Mode）**。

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

## 3. 已支持的完整 ACP 特性矩阵

| 能力域 | 具体支持表现 |
| :--- | :--- |
| **编辑器未保存缓冲区与内联 Diff** | 当客户端声明 `fs.readTextFile` / `fs.writeTextFile` 时，`read` 直接读取编辑器当前未保存内容（若编辑器因工作区限制拒读已发现的外部或软链 Skill 目录文件，则自动安全回退至本地读取），`write` / `edit` 在审批前与完成后均输出标准 `Diff` 与行号定位 `ToolCallLocation`，在 IDE 内直接渲染双栏或行内对比 |
| **IDE 内嵌实时终端** | 当客户端声明 `terminal` 能力时，终端命令自动通过 `terminal/create` 在编辑器面板内嵌实时输出流，并在取消或超时时自动 `terminal/kill` + `terminal/release`；无此能力的客户端自动无缝回退至 Jimu 本地终端引擎 |
| **四档权限模式与交互审批** | 与 TUI/RPC 共用统一内置工具权限分类（`read`/`find`/`grep`/`sleep`/公网 `web_fetch` 归为只读），内置 `default`、`acceptEdits`、`plan` 与 `bypassPermissions` 四档模式，并接入 `HookRuntime` 完整支持 12 个单会话 Hook（含 `PreToolUse`、`PermissionRequest` 与 `Notification` 审批协同） |
| **网页访问** | 公网地址直接访问，含解析到 TUN Fake-IP 的公网域名。本地地址通过 `session/request_permission` 审批，记住的许可按协议、主机和端口生效。`bypassPermissions` 直接许可本地来源。公网链接重定向到本地地址、跳转到其他本地来源、以及任何链路本地地址都会被拦截。本地主机名可使用剔除 IPv6 链路本地地址后剩余的地址 |
| **会话全生命周期持久化** | 完整实现 `session/new`、`session/load`（严格按序回放历史消息、思考、工具卡片与压缩记录）、`session/resume`（免回放秒连）、`session/list`（按工作目录筛选与游标分页）、`session/fork`、`session/delete`、`session/archive`、`session/set_title`（首轮自动生成会话标题） |
| **流中插话（`_session/steering`）与随时取消** | 兼容 `codex-acp` / `claude-agent-acp` 的 `_session/steering` 扩展（运行中实时注入指令，空闲时支持 `promptRequired`，携带 `"isMeta": true` 时作为仅模型可见的隐藏提醒注入且不在 `session/load` 回放用户气泡）；收到 `session/cancel` 立即中断流式生成、在途终端与审批等待并返回 `cancelled` |
| **动态面板配置、MCP 与斜杠命令** | 原生暴露模型、思考档位、`fast` 模式与权限模式选择器；统一复用共享宿主 MCP 管线，自动合并各层配置中的 `mcp_servers`、CLI `--mcp-config`/`--mcp-server` 与编辑器传入的 `mcpServers`（`stdio` + `http`，同名以编辑器传入覆盖）；自动将 `/compact`、`/plan`、`/reload-skills` 及项目 `.agents/skills` / `.jimu/skills` 注册为编辑器 `/` 快捷命令，并通过跨平台目录监听与回合前自动刷新实时热更新 `/` 命令列表与 `# Skills changed` 增量（兼容软链与中途新建的 Skills 目录） |
| **可配置 `AGENTS.md`、工具裁剪与默认系统提示词** | 默认加载 `~/.agents` 与工作区层级的 `AGENTS.override.md` / `AGENTS.md`（自动兼容客户端传入的 `additionalDirectories` 并对完全一致的正文自动去重）；未传 `--system-prompt` 时自动附带简洁通用的默认系统提示词与 `<environment>`（工作目录/OS）；支持可重复的 `--tools <spec>`、`--no-tools`、`--permission-mode <mode>`、`--walk-boundary <project-root\|filesystem-root\|cwd-only>`、`--instruction-max-bytes <bytes\|none>`、`--instruction-file <path>`、`--no-user-instructions`、`--no-instructions`、`--jimu-home <dir>` 按需定制 |

---

## 4. 在 Rust 宿主中直接作为库嵌入

除了独立子进程运行，`jimu::acp` 也可在任意异步管道（如内存双工流、WebSocket 桥接或测试桩）上直接运行：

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

## 服务端工具与订阅目录

ACP 创建和重新打开会话时先用本地模型和缓存；目录在后台刷新，不阻塞协议响应，也不会替换当前模型。之后生成的配置选项可见更新后的候选。客户端可从模型选择项中读取目录。全局配置的 `server_tools` 同样适用于 ACP。通过认证配置提供服务商时，也可在该请求的 `_meta` 传入 `server_tools` 和 `discover_models`。服务商要求审批的远程 MCP 调用使用当前 ACP 权限模式和标准权限请求。
