# Jimu Swift SDK (`JimuKit`) 接入指南

`JimuKit` 是面向 macOS 15+ 与 iOS 17+ 的零第三方依赖 Swift 6 原生 SDK（底层链接 `JimuCore.xcframework`）。网络经 `HttpTransport` 复用系统无痕 `URLSession`（零 `reqwest`/`rustls`），内置工具与会话内核由跨平台 Rust 代码单源驱动。

---

## 1. 构建与引入

先在 Jimu 仓库构建多平台静态库框架：
```bash
./swift/scripts/build-xcframework.sh --all-platforms --zip
```

在 `Package.swift` 中引入：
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
    thinkingLevel: .high,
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

- **Fast 模式与会话显示名**：通过 `JimuConfiguration.fast` / `agent.setFast(_:)` 控制极速模式；通过 `agent.setSessionName("...")` / `agent.sessionName()` 读写会话标题（落盘为标准 `session_info`，与 Rust / CLI / ACP / RPC 互通）。
- **ChatGPT / Codex 订阅登录**：使用 `JimuCodexOAuth` 与 `JimuCodexSubscription`（底层复用 `jimu-ai::oauth` + 无痕 `URLSession`，内置并发刷新合并）；通过 `subscription.availableModels()` 拉取订阅可见模型，缓存与刷新策略由原生宿主决定。

---

## 3. 内置工具裁剪、Swift 原生工具与审批切面

### 3.1 按需挂载内置工具（`-dead_strip` 自动瘦身）
- 每个内置工具都有独立 C 构造入口，Xcode Release 编译默认 `-dead_strip` 会自动剔除未引用的重型工具（如内嵌 `ripgrep` 的 `grep` 或 HTML 解析器 `webFetch`）。
- **平台边界**：`read`、`write`、`edit`、`find`、`grep`、`sleep`、`webFetch` 在 **macOS 与 iOS 全可用**；子进程工具（`execCommandOneShot` / `execCommand` / `writeStdin` / `monitor`）仅 **macOS** 可用（iOS 编译期隔离）。
- 每个内置工具均支持覆盖名称、描述与隐藏参数默认值。

### 3.2 编写 Swift 宿主原生工具
涉及日历、剪贴板、窗口控制等系统原生 API 的工具直接用 `JimuTool` 编写，可自由选择常驻或延迟（`deferred: true`）：

```swift
let clipboardTool = JimuTool(
    name: "read_clipboard",
    description: "Read plain text from the macOS system pasteboard.",
    parameters: ["type": "object", "properties": [:]],
    deferred: true
) { _, _ in
    .text(NSPasteboard.general.string(forType: .string) ?? "")
}
```

### 3.3 权限审批、远程服务端工具与输出脱敏
- 通过 `JimuToolApproval`、`JimuPermissionMode` / `JimuToolPermission`（直连 Rust `jimu-tools` 唯一四档权限与工具分类真源）以及执行前后拦截钩子统一处理工具审批、参数改写与敏感输出脱敏；用户取消时审批等待自动响应 Swift Concurrency `CancellationError`。
- 原生服务端工具通过 `model.serverTools` 传入上游原生 JSON 对象，订阅 `JimuEvent.providerOutput(contentIndex:data:)` 读取结果与正文引用；远程 MCP 审批通过 `JimuConfiguration.approveServerTool` 交由宿主决定（未配置或返回 `nil` 时默认拒绝）。

---

## 4. 指令、Skills、隐藏上下文与生命周期

- **库层中立配置**：默认只识别 `.agents/skills` 与 `~/.agents`，宿主通过 `userDirs` / `projectSkillDirs`、`JimuWalkBoundary`（`.projectRoot` / `.filesystemRoot` / `.currentDirOnly`）与 `maxBytes` 覆盖；测试环境可关闭 `includeUserInstructions` / `includeUserSkills`。
- **Skills 热加载**：默认每轮对话前自动重扫（`JimuConfiguration.autoReloadSkills`），增量发送变更并以隐藏 `isMeta` 展开显式 `/skill` / `$skill`；空闲态监听目录可借助 `JimuSkillDiscovery.watchDirectories(config:)` 复用 Rust 监听目录规则。
- **动态工具与隐藏上下文（`isMeta`）**：运行期热更新外部工具调 `upsertTools` / `removeTools`；仅模型可见的隐藏注入使用 `setContext`、`appendContext`、`appendMeta`，或向 `prompt` / `steer` / `followUp` 传入 `isMeta: true`；读取 `entries()` 时可用 `entry.isMeta` 过滤 UI 展示。
- **插话、后台唤醒与关闭**：运行中插话用 `steer` / `followUp`，停止用 `await agent.interrupt()`（收尾完成后立即可发下一轮），空闲后台事件唤醒可通过 `backgroundEvents`、`enqueueBackgroundEvent(_:)` 与 `runBackgroundTurn()` 驱动；结束时调 `await agent.close()` 自动回收后台进程组。
