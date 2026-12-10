# Jimu JSONL-over-stdio RPC 协议指南

对于 Node.js、Python、Go、Tauri 等外部宿主或跨进程隔离场景，可启动 `jimu rpc`（等价于 `jimu --mode rpc`）子进程，通过标准输入输出（严格 `\n` LF 分隔的 UTF-8 JSON 行）驱动完整 Jimu 会话。

> `jimu rpc` 与 TUI / ACP / `-p` 共用同一套底层宿主链路（模型认证与目录缓存、分层 `settings.json`、项目信任、工具选择、MCP、`command_tools`、Hooks、Skills 与网络诊断日志；诊断仅写日志文件，绝不污染 `stdout`）。通用 CLI 参数、配置与模型字段请查阅唯一的 CLI 用户手册：[apps/jimu/docs/index.md](../apps/jimu/docs/index.md)（[models.md](../apps/jimu/docs/models.md) / [customization.md](../apps/jimu/docs/customization.md)）。

---

## 1. 启动与帧格式

```bash
jimu rpc \
  --cwd /path/to/workspace \
  --session /path/to/session.jsonl \
  --provider anthropic \
  --model claude-sonnet-5-5 \
  --skill-dir /path/to/extra-skills
```

- **输入（`stdin`）**：每行一条 JSON 命令对象（可选携带 `"id": "req-1"` 关联响应）。
- **输出（`stdout`）**：每行一条 JSON 消息，分三类：
  - `"type": "response"`：命令同步响应（回传 `"id"`、`"command"`、`"success"`、`"data"` / `"error"`）；
  - **会话事件流**：`agent_start`、`message_update`（`text_delta` / `thinking_delta` / `toolcall_delta`）、`tool_execution_start`、`tool_execution_end`、`agent_end`、`compaction_start` / `compaction_end`、`hook_error` 等；
  - `"type": "approval_request"`：开启双向审批后，在需审批的本地工具或远程 MCP 调用前推送，等待宿主回复 `approval_response`。
- **单次非交互模式**：若只需执行单轮任务，可直接用 `jimu -p "你的问题"`（或配合 `--mode json` 输出 JSONL 事件流）。

---

## 2. 核心命令速查

### 对话、多模态与流中控制
```json
{"id":"1","type":"prompt","message":"重构 src/lib.rs 并跑通测试"}
{"id":"2","type":"steer","message":"先别改公开函数签名"}
{"id":"3","type":"follow_up","message":"改完顺便检查一下 clippy"}
{"id":"4","type":"abort"}
```
- 回合进行中发送 `prompt` 可带 `"streamingBehavior": "steer" | "followUp"`。
- 多模态图片输入可在 `prompt` / `steer` / `follow_up` 中附带 `"images": [{"data": "<base64>", "mimeType": "image/png"}]`。

### 模型、思考档位与隐藏上下文（`isMeta`）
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
{"id":"14","type":"get_available_models"}
```
- `set_model` 切换结果持久化进会话元数据，重启恢复同一会话自动还原。
- `prompt` / `steer` / `follow_up` 携带 `"isMeta": true` 或调用 `set_context` / `append_context` / `append_meta` 均标记 `is_meta: true`；`get_messages` 传 `"includeMeta": false` 可过滤系统注入消息。
- 助手消息中的原生服务端工具结果通过 `content[].type == "provider"` 读取，正文引用在 `annotations`。

### 会话树、重命名、分叉、压缩与热重载
```json
{"id":"15","type":"compact","customInstructions":"保留所有文件路径和未解决报错"}
{"id":"16","type":"set_session_name","name":"重构认证模块"}
{"id":"17","type":"get_tree"}
{"id":"18","type":"fork","entryId":"entry_01..."}
{"id":"19","type":"switch_session","sessionPath":"/path/to/another.jsonl"}
{"id":"20","type":"reload"}
```
- `set_session_name` 追加标准 `session_info` 条目并同步更新侧车元数据（`get_state` 返回 `session_name`）。
- `compact` 异步执行，期间发送 `abort` 可立即中断而不阻塞控制循环。
- `reload` 在空闲态重新加载配置、热更新 `command_tools`、`hooks`、Skills，并刷新后续新会话的 MCP、凭据与代理配置。

### 双向工具审批与权限模式
```json
{"id":"21","type":"set_permission_mode","mode":"default"}
{"id":"22","type":"set_approval_enabled","enabled":true}
```
- 支持统一四档权限模式：`default`、`acceptEdits`、`plan`、`bypassPermissions`。
- 默认 `approval_enabled: false`（无交互兼容：本地工具按非交互策略执行，远程 MCP 显式审批默认拒绝）。
- 启用 `set_approval_enabled: true` 后，需审批的本地工具（`kind: "tool"`）或远程 MCP 调用（`kind: "server_tool"`）会在 `stdout` 推送：
  ```json
  {"type":"approval_request","request_id":"apr_...","kind":"tool","tool_name":"write","tool_call_id":"call_1","input":{"path":"a.txt","content":"..."}}
  ```
- 宿主在回合进行中向 `stdin` 回复 `approval_response` 放行（可选改写入参）或拒绝；等待期间发送 `abort` 会自动取消审批等待：
  ```json
  {"id":"23","type":"approval_response","request_id":"apr_...","decision":"allow","updated_input":{"path":"a.txt","content":"edited"}}
  {"id":"24","type":"approval_response","request_id":"apr_...","decision":"deny","reason":"Rejected by host policy"}
  ```
