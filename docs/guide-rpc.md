# Jimu JSONL-over-stdio RPC 接入指南

对于 Node.js、Python、Go、Tauri 外部宿主或跨进程隔离场景，可以直接启动 `jimu rpc`（等价于 `jimu --mode rpc`）子进程，通过标准输入输出（严格 `\n` LF 分隔的 UTF-8 JSON 行）驱动完整 Jimu 会话。

---

## 1. 启动参数

```bash
jimu --mode rpc \
  --cwd /path/to/workspace \
  --session /path/to/session.jsonl \
  --provider anthropic \
  --model claude-sonnet-5-5 \
  --skill-dir /path/to/extra-skills
```

- **输入（`stdin`）**：每行一条 JSON 命令对象（可选携带 `"id": "req-1"` 用于请求-响应关联）。
- **输出（`stdout`）**：每行一条 JSON 消息，分为三类：
  - `"type": "response"`：对应某条输入命令的同步确认或查询结果（原样回传 `"id"`、`"command"`、`"success"`、`"data"` / `"error"`）；
  - 流式会话事件：回合执行期间实时推送的 `agent_start`、`message_update`（含 `text_delta` / `thinking_delta` / `toolcall_delta`）、`tool_execution_start`、`tool_execution_end`、`agent_end`、`compaction_start` / `compaction_end`、`hook_error` 等事件；
  - `"type": "approval_request"`：当宿主通过 `set_approval_enabled` 开启双向审批后，CLI 在执行需审批的工具或远程 MCP 审批前主动发出的异步请求，等待宿主通过 `approval_response` 回复。
- **单次命令行模式与全局配置**：若只需跑一轮非交互任务，可直接用 `jimu -p "你的问题"`（或配合 `--mode json` 输出 JSONL 事件流；失败或报错时向 `stderr` 输出原因并以非 0 状态码退出）。`jimu -p`、`--mode text|json` 与 `jimu rpc` 统一读取全局 `~/.jimu/providers.json`（`base_url`、`api`、`api_key_env`、`headers`、`models`）与 `~/.jimu/auth.json`，优先级为 `CLI 参数 > providers.json > 内置接入预设`。默认思考档位为 `high`（不支持思考的模型自动回退到 `off`）。
- RPC 和单次执行依次读取用户、项目、本地和显式 `--settings <file|json>`。CLI 参数优先级最高。用 `--fast on` 或 `--fast off` 覆盖启动配置；RPC 的 `set_fast` 仍接收布尔值。`--setting-sources` 过滤前三层，`-e/--env KEY=VALUE` 覆盖会话环境。未信任时跳过项目和本地设置，警告写到 stderr。可传 `--trust-project` 单次加载。见 [配置手册](../apps/jimu/docs/customization.md)。
- 四个模式默认开启 11 个工具，包括 `exec`、`sleep` 和 `monitor`。用 `--tools=-exec` 移除脚本编排，普通名替换工具集，`--no-tools` 清空内置工具。内置工具、`command_tools` 或 MCP 启用时还会注册 `tool_search` 和 `call_tool`。MCP 支持各层 `mcp_servers` 及 `--mcp-config`、`--mcp-server`；`hooks` 对标 Claude Code 协议支持 12 个单会话事件（`SessionStart`、`SessionEnd`、`UserPromptSubmit`、`PreToolUse`、`PostToolUse`、`PostToolUseFailure`、`PermissionRequest`、`PreCompact`、`PostCompact`、`Stop`、`StopFailure`、`Notification`）与 `async: true` 后台执行。
- **Skills 自动热加载与默认展开**：每轮 `prompt`、`steer`/`follow_up` 与 `jimu -p` 前自动重扫 Skills 目录，对显式引用的 `/<skill> [args]` 与 `$<skill>` 自动以隐藏 `is_meta` 上下文展开 `SKILL.md` 正文（支持 `$ARGUMENTS` / `$1` 替换），中途增删、移动或软链重定向时自动追加 `# Skills changed` 增量而不破坏前缀缓存。
- **网页访问**：RPC 会话中的 `web_fetch` 逐跳检查目标。符合公网域名规则的名称可解析到 `198.18.0.0/15` TUN Fake-IP。工具拦截该网段的 IP 字面量、本地地址和链路本地地址。

---

Responses / Codex Responses 的请求阶段追加到 `$JIMU_HOME/model-network.log`（默认 `~/.jimu/model-network.log`），不写入 JSONL stdout。以启动环境 `JIMU_MODEL_TRACE=0` 关闭。

## 2. 核心命令速查

### 对话与流中控制
```json
{"id":"1","type":"prompt","message":"重构 src/lib.rs 并跑通测试"}
{"id":"2","type":"steer","message":"先别改公开函数签名"}
{"id":"3","type":"follow_up","message":"改完顺便检查一下 clippy"}
{"id":"4","type":"abort"}
```
- 当回合正在进行时，发送 `"type": "prompt"` 也可携带 `"streamingBehavior": "steer"` 或 `"followUp"`。
- 支持多模态图片输入：在 `prompt` / `steer` / `follow_up` 中附带 `"images": [{"data": "<base64>", "mimeType": "image/png"}]`。

### 模型、思考档位与动态隐藏上下文（`isMeta`）
```json
{"id":"5","type":"set_model","provider":"openai","modelId":"gpt-5.4","api":"openai-responses"}
{"id":"6","type":"set_thinking_level","level":"high"}
{"id":"7","type":"set_fast","enabled":true}
{"id":"8","type":"set_context","name":"git_status","text":"branch: main (clean)"}
{"id":"9","type":"append_context","name":"file_watch","text":"Cargo.toml changed externally"}
{"id":"10","type":"append_meta","text":"<system-reminder>Custom unwrapped reminder</system-reminder>"}
{"id":"11","type":"prompt","message":"Run background check","isMeta":true}
{"id":"12","type":"steer","message":"Complete pending verification first","isMeta":true}
{"id":"13","type":"get_messages","includeMeta":false}
```
- `set_model` 切换的模型会自动持久化进会话元数据（`jimu.rpc.model`），进程重启恢复同一会话文件时自动还原。
- `set_context` 同名同值自动去重，仅在内容变化时于下一轮前作为 `<system-reminder>` 追加，不破坏已有前缀缓存。
- `prompt` / `steer` / `follow_up` 携带 `"isMeta": true`（或使用 `append_context` / `append_meta`）时，消息对模型正常可见但标记 `"is_meta": true`（隐藏插话不发 `steered` 事件）；调用 `get_messages` 传 `"includeMeta": false` 可直接获取过滤掉系统注入后的纯对话列表。

### 会话树、重命名、分叉、热重载与上下文压缩
```json
{"id":"9","type":"compact","customInstructions":"保留所有文件路径和未解决报错"}
{"id":"10","type":"set_session_name","name":"重构认证模块"}
{"id":"11","type":"get_tree"}
{"id":"12","type":"fork","entryId":"entry_01..."}
{"id":"13","type":"switch_session","sessionPath":"/path/to/another.jsonl"}
{"id":"14","type":"reload"}
```
- `set_session_name` 追加标准 `session_info` 条目并同步更新 `.meta.json` 侧车（`get_state` 返回当前 `session_name`）。
- `compact` 为异步可取消任务：执行期间仍可发送 `{"type":"abort"}` 立即中断压缩，不会阻塞 RPC 控制循环。
- `reload` 在空闲态重新读取配置，热更新 `command_tools`、`hooks`、Skills，并同步刷新后续新会话的 `mcp_servers`、模型凭据与代理传输配置。

### 双向工具审批与权限模式
```json
{"id":"14","type":"set_permission_mode","mode":"default"}
{"id":"15","type":"set_approval_enabled","enabled":true}
```
- 默认 `approval_enabled: false`（无交互兼容：本地工具直接放行，远程 MCP 显式审批默认拒绝）。
- 启用 `set_approval_enabled: true` 后，需要审批的本地工具（按 `permission_mode`、`PreToolUse` 覆盖与 `PermissionRequest` Hook 决定）或远程 MCP 审批会在 `stdout` 推送：
  ```json
  {"type":"approval_request","request_id":"apr_...","kind":"tool","tool_name":"write","tool_call_id":"call_1","input":{"path":"a.txt","content":"..."}}
  ```
- 宿主在回合运行期间向 `stdin` 回复 `approval_response` 即可放行（可选改写入参）或拒绝：
  ```json
  {"id":"16","type":"approval_response","request_id":"apr_...","decision":"allow","updated_input":{"path":"a.txt","content":"edited"}}
  {"id":"17","type":"approval_response","request_id":"apr_...","decision":"deny","reason":"Rejected by host policy"}
  ```
- 若等待期间宿主发送 `abort`，审批请求会自动取消并安全结束本轮。

## 在 providers.json 配置服务端工具

```json
{
  "openai-codex": {
    "discover_models": true,
    "server_tools": [{ "type": "web_search" }]
  },
  "openai": {
    "server_tools": [{ "type": "code_interpreter", "container": { "type": "auto" } }]
  },
  "anthropic": {
    "server_tools": [{ "type": "code_execution_20250825", "name": "code_execution" }]
  },
  "google": {
    "server_tools": [{ "codeExecution": {} }]
  }
}
```

`server_tools` 是 JSON 对象数组。将目标端点文档中的 `tools[]` 元素直接放入数组。Jimu 保留每个对象的字段，将声明追加到现有工具后面。服务商决定哪些字段和组合有效。修改后在新会话生效。可用 `--no-tools` 关闭本地工具并单独使用服务端工具。通过助手消息的 `content[].type == "provider"` 读取原生结果，正文引用见 `annotations`。未启用 `set_approval_enabled` 时，RPC 默认拒绝远程 MCP 的显式审批请求；启用后通过 `approval_request` (`kind: "server_tool"`) 交给宿主决定。

RPC 启动不查询订阅目录，读取本地模型和缓存（可过期）；发送 `prompt` 时若仍无可用模型，才等待目录选择默认值。执行 `jimu login` 或显式 `get_available_models` 时检查缓存并按需查询，返回合并结果。`-p` 仅在没有显式、已保存或可恢复的模型时等待目录选择默认值。CLI 把目录写入 `$JIMU_HOME/cache/models-<hash>.json`。账号和端点分别隔离，默认缓存一小时。用服务商字段 `model_cache_ttl_secs` 设置有效秒数，设为 `0` 时每次查询都刷新。相同模型 ID 的手工字段优先。将 `openai-codex.discover_models` 设为 `false` 可停用订阅目录。
