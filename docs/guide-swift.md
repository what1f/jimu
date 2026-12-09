# Jimu Swift SDK (`JimuKit`) 接入指南

`JimuKit` 是面向 macOS 15+ 与 iOS 17+ 的零第三方依赖 Swift 6 原生 SDK（底层链接 `JimuCore.xcframework`）。网络直接复用系统无痕 `URLSession`，内置工具与 Skills/动态工具能力由跨平台 Rust 内核统一驱动。

---

## 1. 引入依赖

### 本地路径引入（Monorepo / 开发联调）
先在 Jimu 仓库构建多平台静态库框架：
```bash
./swift/scripts/build-xcframework.sh --all-platforms --zip
```
在你的 `Package.swift` 中引入：
```swift
dependencies: [
    .package(path: "../jimu/swift"),
],
targets: [
    .target(
        name: "MyAppAgent",
        dependencies: [.product(name: "JimuKit", package: "JimuKit")]
    ),
]
```

---

## 2. 创建会话与流式对话

使用布尔属性 `JimuConfiguration.fast` 设置初始快速模式，或在会话空闲时调用 `JimuAgent.setFast(_:)`。`--fast <on|off>` 只用于 CLI。

```swift
import Foundation
import JimuKit

let model = JimuModel(
    id: "claude-sonnet-5-5",
    provider: "anthropic",
    api: .anthropicMessages,
    baseURL: "https://api.anthropic.com/v1",
    contextWindow: 200_000,
    maxOutputTokens: 16_384,
    supportsImages: true,
    supportsReasoning: true
)

let env = try JimuWorkspaceEnvironment(workspace: workspaceURL)
let tools = [
    try JimuBuiltinTools.read(env),
    try JimuBuiltinTools.edit(env),
    try JimuBuiltinTools.grep(env),
    try JimuBuiltinTools.webFetch(env),
]

var config = JimuConfiguration(
    model: model,
    systemPrompt: "You are a helpful macOS assistant.",
    tools: tools,
    thinkingLevel: .medium,
    persistenceURL: workspaceURL.appendingPathComponent(".my-app/session.jsonl"),
    cwd: workspaceURL.path
)
config.workspaceEnvironment = env
config.authorizeRequest = { req in
    req.setValue("Bearer \(apiKeyFromKeychain())", forHTTPHeaderField: "Authorization")
}

let agent = try await JimuAgent.open(configuration: config)
let stream = try await agent.prompt("帮我看看当前目录有哪些 Swift 文件")

for try await event in stream {
    switch event {
    case .textDelta(_, let delta):
        print(delta, terminator: "")
    case .toolStarted(_, let name, let args):
        print("\n[Tool] \(name) \(args)")
    case .turnEnded:
        print("\n--- Done ---")
    default:
        break
    }
}
```

### ChatGPT / Codex 订阅账号登录（OAuth PKCE）
无需手工管理 Token 刷新，直接使用内置 `JimuCodexOAuth` 与 `JimuCodexSubscription`（底层经 FFI 复用 `jimu-ai::oauth` + 无痕 `URLSession`，Swift 侧只保留多账号并发刷新合并与请求头注入，自动防旧账号刷新覆盖新账号凭证）：
- 生成 PKCE 授权链接并在回调后换取凭证；
- 将 `JimuCodexSubscription` 挂入 `JimuConfiguration`，使用 `.openaiCodexResponses` 协议即可直连订阅模型。

---

CLI 的 `model-network.log` 不适用于 Swift SDK；Swift 使用宿主的 `URLSession` 传输，不创建该文件。会话显示名可通过 `try await agent.setSessionName("...")` 与 `try await agent.sessionName()` 读写（落盘为标准 `session_info` 条目，与 Rust / CLI / ACP / RPC 互通）。

## 3. 选用内置工具与编写 Swift 自定义工具

### 3.1 按需挂载内置工作区工具（自动死代码裁剪）
内置工具底层全部由 Rust `jimu-tools` 单一实现驱动，每个工具对应独立的构造入口：
- **打包自动瘦身**：Xcode Release 编译默认开启 `-dead_strip`，你的代码里没引用的重型工具（如内嵌 `ripgrep` 的 `grep` 或内嵌 Defuddle HTML 解析器的 `webFetch`）会在最终打 `.app` 包时被链接器整块剔除。
- **平台边界**：`read`、`write`、`edit`、`find`、`grep`、`sleep`、`webFetch` 在 **macOS 与 iOS 全可用**；涉及子进程的 `execCommandOneShot` / `execCommand` / `writeStdin` / `monitor` 仅在 **macOS** 可用（iOS 编译期自动隔离）。
- **定制描述与 Schema**：每个内置工具均支持传入覆盖配置（改工具名、替换/追加描述文案、隐藏特定可选参数并固定默认值）。
- **网页访问**：`webFetch` 默认访问公网地址，支持符合公网域名规则的名称解析到 `198.18.0.0/15` TUN Fake-IP。工具逐跳检查重定向并拦截本地和链路本地地址。`URLSession` 使用系统解析与代理配置。

### 3.2 用 Swift 闭包注册宿主专属工具
涉及 macOS / iOS 系统原生 API（如读取日历、控制窗口、剪贴板）的工具，直接用 `JimuTool` 编写，可自由选择设为常驻（`deferred: false`）或延迟加载（`deferred: true`）：

```swift
let clipboardTool = JimuTool(
    name: "read_clipboard",
    description: "Read plain text from the macOS system pasteboard.",
    parameters: [
        "type": "object",
        "properties": [:],
    ],
    deferred: true
) { _, _ in
    .text(NSPasteboard.general.string(forType: .string) ?? "")
}
```

### 3.3 权限审批、输入改写与输出脱敏（`JimuToolHooks`）
通过 `JimuConfiguration.toolHooks`（底层桥接 `jimu-agent::AgentMiddleware`，统一覆盖常驻、延迟 `call_tool` 与 `exec` 沙盒内的全部工具调用）集中处理审批拦截、参数改写与密钥脱敏，无需逐个手包工具：
- `beforeToolCall`：返回 `.block(reason:)` 拦截执行，或返回 `.rewriteArguments(...)` 在执行前改写参数（如展开密钥占位符）；用户取消回复时任务会自动收到 `CancellationError`。
- `afterToolCall`：按字段替换工具结果（如统一对输出文本做密钥脱敏或截断），`JimuWorkspaceTools` 仅负责透传 `environment` 环境变量。
- 后台终端观测（macOS）：`JimuWorkspaceEnvironment` 提供 `execSessionsChanged` 事件流、`listExecSessions()` 与 `killExecSession(_:)`（均经 `@_alwaysEmitIntoClient` 保持未使用时 `-dead_strip` 零体积开销），供宿主展示与手动停止后台 `exec_command` 会话。

---

## 4. Skills、动态工具与后台唤醒最佳实践

1. **`AGENTS.md` 规则与 Skills 目录配置**：
   - 库层零品牌目录硬编码：默认只识别跨生态 `.agents/skills` 与 `~/.agents`，宿主通过 `userDirs` / `projectSkillDirs` 挂载自有目录（如 `~/.dora`、`.dora/skills`）；自动化测试中可将 `includeUserInstructions` / `includeUserSkills` 设为 `false` 隔离本机全局目录。
   - 共用 `JimuWalkBoundary`（`.projectRoot` 停在 `.git` 根、`.filesystemRoot` 一路爬到 `/`、`.currentDirOnly` 仅当前目录）；`JimuInstructionDiscovery.Configuration` 默认开启相同正文自动去重与 `32 KiB` 可调上限（传 `nil` 不限上限）。
   - Skills 默认在每轮 `prompt` 与 `steer`/`follow_up` 前自动重扫（`JimuConfiguration.autoReloadSkills`，默认 `true`，可设为 `false` 关闭）并只追加 `# Skills changed` 增删/软链重定向增量；用户显式提及 `/skill` 或 `$skill` 时自动以隐藏 `isMeta` 上下文展开 `SKILL.md` 正文。空闲态监听目录变更可用 `JimuSkillCatalog(config:)` / `JimuSkillDiscovery.watchDirectories(config:)`（直接复用 Rust `collect_skill_watch_dirs` 规则并用原生 `O_EVTONLY` 监听），`AGENTS.md` 或关闭自动重扫后需要手动刷新时可调用 `reloadInstructions()` / `reloadSkills()`。
2. **MCP 与海量工具热更新**：
   - 会话运行期增删外部 MCP 工具调用 `upsertTools` / `removeTools`（仅操作延迟工具池，保证顶层常驻工具字节不变）。
3. **隐藏系统上下文（`isMeta`）、中途插话与生命周期**：
   - **仅模型可见的隐藏消息**：轮前排队用 `try await agent.setContext(name:text:)`（去重）、`try await agent.appendContext(_:name:)` 或无标签包装的 `try await agent.appendMeta(_:)`；无用户发言直接触发隐藏轮次用 `try await agent.prompt("...", isMeta: true)`；运行中注入隐藏纠偏用 `await agent.steer(text: "...", isMeta: true)`（不会触发 `.steered` 用户气泡事件）或 `try await agent.followUp(text: "...", isMeta: true)`；读取 `agent.entries()` 时可直接用 `entry.isMeta` 过滤 UI 展示。
   - **用户插话与停止**：回复进行中用户发新消息可调 `agent.steer(text:)` 实时插话，或调 `agent.followUp(text:)` 排入下一轮；用户点击停止调 `await agent.interrupt()`，该函数会等待在途工具取消与未读插话清理完毕后才返回，随后可立即安全发起下一轮 `prompt`。
   - 会话不用时调 `await agent.close()`（或释放引用），底层自动回收该会话启动的所有后台子进程组与 `Monitor`。

## 订阅模型与服务端工具

用 `try await subscription.availableModels()` 读取当前 Codex 账号的可见模型。结果按服务端优先级排序。此方法只查询目录，宿主可将结果写入自己的缓存。CLI 的后台刷新与惰性 reqwest 客户端不影响 Swift；`URLSession` 传输和目录刷新时机仍由原生宿主控制。

```swift
model.serverTools = [["codeExecution": .object([:])]]  // Gemini
```

每个对象使用当前服务商的原生字段。模型可同时使用宿主工具和服务端工具。订阅 `JimuEvent.providerOutput(contentIndex:data:)` 可读取服务端结果和正文引用。Swift 默认拒绝服务商发回的远程 MCP 审批请求。
