import CJimu
import Foundation

/// Unified four-tier permission mode backed by Rust `jimu_tools::PermissionMode`.
public enum JimuPermissionMode: String, Codable, Sendable, Equatable, Hashable, CaseIterable {
    case `default` = "default"
    case acceptEdits = "acceptEdits"
    case plan = "plan"
    case bypassPermissions = "bypassPermissions"

    /// Parses a canonical wire identifier or supported alias using Rust `jimu_tools`.
    public static func parse(_ raw: String) throws -> JimuPermissionMode {
        var outMode = JIMU_PERMISSION_DEFAULT
        var outError: UnsafeMutablePointer<CChar>?
        let status = raw.withCString { cstr in
            jimu_permission_mode_parse(cstr, &outMode, &outError)
        }
        guard status == JIMU_OK else {
            throw mapStatusError(status, message: takeOwnedCString(outError))
        }
        return JimuPermissionMode(cValue: outMode)
    }

    var cValue: CJimu.JimuPermissionMode {
        switch self {
        case .default: return JIMU_PERMISSION_DEFAULT
        case .acceptEdits: return JIMU_PERMISSION_ACCEPT_EDITS
        case .plan: return JIMU_PERMISSION_PLAN
        case .bypassPermissions: return JIMU_PERMISSION_BYPASS_PERMISSIONS
        }
    }

    init(cValue: CJimu.JimuPermissionMode) {
        switch cValue {
        case JIMU_PERMISSION_DEFAULT: self = .default
        case JIMU_PERMISSION_ACCEPT_EDITS: self = .acceptEdits
        case JIMU_PERMISSION_PLAN: self = .plan
        case JIMU_PERMISSION_BYPASS_PERMISSIONS: self = .bypassPermissions
        default: self = .default
        }
    }

    /// Evaluates `toolName` under this permission mode using `jimu_tools`.
    public func evaluate(toolName: String) -> JimuToolPermissionEvaluation {
        JimuToolPermission.evaluate(toolName: toolName, mode: self)
    }

    /// Whether calling `toolName` requires interactive approval under this permission mode.
    public func requiresApproval(for toolName: String) -> Bool {
        evaluate(toolName: toolName).requiresApproval
    }

    /// Whether calling `toolName` is blocked under this permission mode (true only in `.plan`
    /// for mutating/executing tools).
    public func blocks(toolName: String) -> Bool {
        self == .plan && evaluate(toolName: toolName).blockedInPlan
    }
}

/// Risk class of a tool, backed by Rust `jimu_tools::ToolPermissionClass`.
public enum JimuToolPermissionClass: String, Codable, Sendable, Equatable, Hashable, CaseIterable {
    case gateway
    case readOnly
    case edit
    case execute

    init(cValue: CJimu.JimuToolPermissionClass) {
        switch cValue {
        case JIMU_TOOL_PERMISSION_GATEWAY: self = .gateway
        case JIMU_TOOL_PERMISSION_READ_ONLY: self = .readOnly
        case JIMU_TOOL_PERMISSION_EDIT: self = .edit
        case JIMU_TOOL_PERMISSION_EXECUTE: self = .execute
        default: self = .execute
        }
    }
}

/// Result of evaluating a tool name against a `JimuPermissionMode` via Rust `jimu_tools`.
public struct JimuToolPermissionEvaluation: Sendable, Equatable, Hashable {
    public let permissionClass: JimuToolPermissionClass
    public let requiresApproval: Bool
    public let blockedInPlan: Bool

    public init(
        permissionClass: JimuToolPermissionClass,
        requiresApproval: Bool,
        blockedInPlan: Bool
    ) {
        self.permissionClass = permissionClass
        self.requiresApproval = requiresApproval
        self.blockedInPlan = blockedInPlan
    }
}

/// Queries the single-source-of-truth Rust `jimu_tools` permission policy.
public enum JimuToolPermission {
    /// Model-facing denial message used when a tool is blocked in `.plan` mode.
    public static var planModeDenialMessage: String {
        guard let ptr = jimu_plan_mode_denial_message() else {
            return ""
        }
        return String(cString: ptr)
    }

    /// Classifies `toolName` using Rust `jimu_tools::classify_tool_permission`.
    public static func classify(_ toolName: String) -> JimuToolPermissionClass {
        evaluate(toolName: toolName, mode: .default).permissionClass
    }

    /// Whether `toolName` is blocked when `JimuPermissionMode.plan` is active.
    public static func isBlockedInPlan(_ toolName: String) -> Bool {
        evaluate(toolName: toolName, mode: .plan).blockedInPlan
    }

    /// Whether `toolName` requires interactive approval under `mode`.
    public static func requiresApproval(_ toolName: String, mode: JimuPermissionMode) -> Bool {
        evaluate(toolName: toolName, mode: mode).requiresApproval
    }

    /// Evaluates classification, approval requirement, and Plan-mode blocking for `toolName`.
    public static func evaluate(
        toolName: String,
        mode: JimuPermissionMode
    ) -> JimuToolPermissionEvaluation {
        var raw = CJimu.JimuToolPermissionEvaluation(
            permission_class: JIMU_TOOL_PERMISSION_EXECUTE,
            requires_approval: true,
            blocked_in_plan: true
        )
        var outError: UnsafeMutablePointer<CChar>?
        let status = toolName.withCString { cstr in
            jimu_tool_permission_evaluate(cstr, mode.cValue, &raw, &outError)
        }
        _ = takeOwnedCString(outError)
        guard status == JIMU_OK else {
            return JimuToolPermissionEvaluation(
                permissionClass: .execute,
                requiresApproval: mode != .bypassPermissions,
                blockedInPlan: true
            )
        }
        return JimuToolPermissionEvaluation(
            permissionClass: JimuToolPermissionClass(cValue: raw.permission_class),
            requiresApproval: raw.requires_approval,
            blockedInPlan: raw.blocked_in_plan
        )
    }
}

/// Effect classification assigned by the host to a tool implementation.
public enum JimuToolEffect: Sendable, Equatable {
    case readOnly
    case write
    case dangerous
}

/// Authorizes host tool closures with readOnly/write/dangerous grants & revocation versioning.
public actor JimuToolApproval {
    public struct Request: Sendable {
        public let pluginID: String
        public let toolName: String
        public let input: JSONValue
        public let context: JimuToolCallContext
        public let effect: JimuToolEffect

        public init(
            pluginID: String,
            toolName: String,
            input: JSONValue,
            context: JimuToolCallContext,
            effect: JimuToolEffect
        ) {
            self.pluginID = pluginID
            self.toolName = toolName
            self.input = input
            self.context = context
            self.effect = effect
        }
    }

    public enum Decision: Sendable, Equatable {
        case allowOnce
        case allowPlugin
        case deny
    }

    public enum Failure: Error, Sendable, Equatable, LocalizedError {
        case denied

        public var errorDescription: String? {
            switch self {
            case .denied: return "Tool execution denied"
            }
        }
    }

    private let onApproval: @Sendable (Request) async throws -> Decision
    private var grants: Set<String> = []
    private var revocations: [String: UInt64] = [:]

    public init(onApproval: @escaping @Sendable (Request) async throws -> Decision) {
        self.onApproval = onApproval
    }

    /// Snapshot of plugin IDs currently granted persistent write approval.
    public var allowedPlugins: Set<String> {
        grants
    }

    /// Pre-grants write approval for a plugin (for example restored from host preferences).
    public func allow(pluginID: String) {
        grants.insert(pluginID)
    }

    /// Revokes write approval and increments the plugin's revocation epoch so in-flight
    /// approval prompts cannot resurrect a stale grant.
    public func revoke(pluginID: String) {
        grants.remove(pluginID)
        revocations[pluginID, default: 0] += 1
    }

    /// Wraps a `JimuTool`, preserving its descriptor and authorizing each invocation.
    public nonisolated func wrap(
        tool: JimuTool,
        pluginID: String,
        effect: JimuToolEffect
    ) -> JimuTool {
        var wrapped = JimuTool(
            name: tool.name,
            description: tool.description,
            parameters: tool.parameters,
            deferred: tool.deferred,
            executionMode: tool.executionMode
        ) { context, input in
            try await self.authorize(
                Request(
                    pluginID: pluginID,
                    toolName: tool.name,
                    input: input,
                    context: context,
                    effect: effect
                )
            )
            try Task.checkCancellation()
            return try await tool.execute(context, input)
        }
        wrapped.associatedEnvironment = tool.associatedEnvironment
        return wrapped
    }

    private func authorize(_ request: Request) async throws {
        try Task.checkCancellation()
        if request.effect == .readOnly {
            return
        }
        if request.effect == .write, grants.contains(request.pluginID) {
            return
        }

        let version = revocations[request.pluginID, default: 0]
        let decision = try await onApproval(request)
        try Task.checkCancellation()
        switch decision {
        case .deny:
            throw Failure.denied
        case .allowOnce:
            break
        case .allowPlugin:
            if request.effect == .write, revocations[request.pluginID, default: 0] == version {
                grants.insert(request.pluginID)
            }
        }
    }
}
