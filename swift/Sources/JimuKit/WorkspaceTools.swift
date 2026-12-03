import Foundation

/// Environment variables and secret values to redact from shell tool output for one invocation.
public struct JimuShellEnvironment: Sendable, Equatable {
    public var values: [String: String]
    public var secrets: [String]

    public init(values: [String: String] = [:], secrets: [String] = []) {
        self.values = values
        self.secrets = secrets
    }
}

private final class ShellSnapshotStore: @unchecked Sendable {
    private let lock = NSLock()
    private var entries: [(id: UUID, snapshot: JimuShellEnvironment)] = []

    func push(_ snapshot: JimuShellEnvironment) -> UUID {
        let id = UUID()
        lock.withLock { entries.append((id, snapshot)) }
        return id
    }

    func remove(_ id: UUID) {
        lock.withLock { entries.removeAll { $0.id == id } }
    }

    func current() -> JimuShellEnvironment? {
        lock.withLock { entries.last?.snapshot }
    }
}

/// Reusable workspace tools with optional approval for calls that change state.
public struct JimuWorkspaceTools: Sendable {
    public enum ToolKind: Sendable, Hashable {
        case readFile, writeFile, editFile, applyPatch, findFiles, grep
        case shell, execCommand, writeStdin, monitor, sleep, webFetch
    }

    public let workspace: URL
    public let approval: JimuToolApproval?
    public let pluginID: String
    public let environment: (@Sendable () async -> [String: String])?
    public let shellEnvironment: (@Sendable () async -> JimuShellEnvironment)?
    public let shellOutputLimit: Int
    private let snapshotStore: ShellSnapshotStore?
    private let native: Result<JimuWorkspaceEnvironment, any Error>

    /// The underlying workspace environment created for this tool set, if initialization succeeded.
    public var workspaceEnvironment: JimuWorkspaceEnvironment? {
        try? native.get()
    }

    public init(
        workspace: URL,
        approval: JimuToolApproval? = nil,
        pluginID: String = "jimu-workspace",
        environment: (@Sendable () async -> [String: String])? = nil,
        shellOutputLimit: Int = JimuWorkspaceEnvironment.defaultMaxOutputBytes
    ) {
        self.workspace = workspace.standardizedFileURL
        self.approval = approval
        self.pluginID = pluginID
        self.environment = environment
        self.shellEnvironment = nil
        self.snapshotStore = nil
        self.shellOutputLimit = max(1, shellOutputLimit)
        native = Result {
            try JimuWorkspaceEnvironment(
                workspace: workspace,
                environment: environment,
                shellOutputLimit: max(1, shellOutputLimit)
            )
        }
    }

    /// Creates workspace tools whose `shell` invocations atomically capture one
    /// `JimuShellEnvironment` snapshot for subprocess execution and redact `secrets` from the
    /// structured shell output before returning it to the model.
    public init(
        workspace: URL,
        approval: JimuToolApproval? = nil,
        pluginID: String = "jimu-workspace",
        shellEnvironment: (@Sendable () async -> JimuShellEnvironment)?,
        shellOutputLimit: Int = JimuWorkspaceEnvironment.defaultMaxOutputBytes
    ) {
        self.workspace = workspace.standardizedFileURL
        self.approval = approval
        self.pluginID = pluginID
        let store = shellEnvironment != nil ? ShellSnapshotStore() : nil
        let valuesProvider: (@Sendable () async -> [String: String])? = shellEnvironment.map { source in
            { @Sendable in
                if let pinned = store?.current() { return pinned.values }
                return await source().values
            }
        }
        self.environment = valuesProvider
        self.shellEnvironment = shellEnvironment
        self.snapshotStore = store
        self.shellOutputLimit = max(1, shellOutputLimit)
        native = Result {
            try JimuWorkspaceEnvironment(
                workspace: workspace,
                environment: valuesProvider,
                shellOutputLimit: max(1, shellOutputLimit)
            )
        }
    }

    /// Builds the requested tools in order, wrapping each with `approval` when configured.
    public func tools(
        _ kinds: [ToolKind] = [.readFile, .shell, .editFile, .writeFile]
    ) -> [JimuTool] {
        kinds.compactMap { kind in
            guard let environment = try? native.get(),
                  let (tool, effect) = try? Self.make(
                      kind,
                      environment: environment,
                      shellEnvironment: shellEnvironment,
                      snapshotStore: snapshotStore
                  ) else { return nil }
            return approval?.wrap(tool: tool, pluginID: pluginID, effect: effect) ?? tool
        }
    }

    private static func make(
        _ kind: ToolKind,
        environment: JimuWorkspaceEnvironment,
        shellEnvironment: (@Sendable () async -> JimuShellEnvironment)?,
        snapshotStore: ShellSnapshotStore?
    ) throws -> (JimuTool, JimuToolEffect)? {
        switch kind {
        case .readFile: (try JimuBuiltinTools.read(environment), .readOnly)
        case .writeFile: (try JimuBuiltinTools.write(environment), .write)
        case .editFile: (try JimuBuiltinTools.edit(environment), .write)
        case .applyPatch: (try JimuBuiltinTools.applyPatch(environment), .write)
        case .findFiles: (try JimuBuiltinTools.find(environment), .readOnly)
        case .grep: (try JimuBuiltinTools.grep(environment), .readOnly)
        case .sleep: (try JimuBuiltinTools.sleep(environment), .readOnly)
        case .webFetch: (try JimuBuiltinTools.webFetch(environment), .readOnly)
        #if os(macOS)
        case .shell:
            (
                shell(
                    try JimuBuiltinTools.execCommandOneShot(
                        environment,
                        override: JimuToolDefinitionOverride(rename: "bash")
                    ),
                    shellEnvironment: shellEnvironment,
                    snapshotStore: snapshotStore
                ),
                .dangerous
            )
        case .execCommand: (try JimuBuiltinTools.execCommand(environment), .dangerous)
        case .writeStdin: (try JimuBuiltinTools.writeStdin(environment), .dangerous)
        case .monitor: (try JimuBuiltinTools.monitor(environment), .dangerous)
        #else
        case .shell, .execCommand, .writeStdin, .monitor: nil
        #endif
        }
    }

    #if os(macOS)
    private static func shell(
        _ tool: JimuTool,
        shellEnvironment: (@Sendable () async -> JimuShellEnvironment)?,
        snapshotStore: ShellSnapshotStore?
    ) -> JimuTool {
        var wrapped = JimuTool(
            name: tool.name,
            description: tool.description,
            parameters: tool.parameters,
            executionMode: tool.executionMode
        ) { context, args in
            // Hosts may redact shell output after execution. Keep raw output out of progress events.
            let context = JimuToolCallContext(toolCallID: context.toolCallID, toolName: context.toolName)
            let snapshot: JimuShellEnvironment?
            let token: UUID?
            if let shellEnvironment, let snapshotStore {
                let captured = await shellEnvironment()
                snapshot = captured
                token = snapshotStore.push(captured)
            } else {
                snapshot = nil
                token = nil
            }
            defer {
                if let token, let snapshotStore {
                    snapshotStore.remove(token)
                }
            }
            let result = try await tool.execute(context, args)
            guard var payload = result.structuredContent else { return result }
            if let secrets = snapshot?.secrets.filter({ !$0.isEmpty }), !secrets.isEmpty,
               case .object(var fields) = payload,
               case .string(var output)? = fields["output"]
            {
                for secret in secrets.sorted(by: { $0.count > $1.count }) {
                    output = output.replacingOccurrences(of: secret, with: "[redacted]")
                }
                fields["output"] = .string(output)
                payload = .object(fields)
            }
            return JimuToolOutput(
                content: [.text(try encodeJSONString(payload))],
                structuredContent: payload,
                isError: result.isError
            )
        }
        wrapped.associatedEnvironment = tool.associatedEnvironment
        return wrapped
    }
    #endif
}
