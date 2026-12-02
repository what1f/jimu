import CJimu
import Foundation

/// Pending OpenAI Codex OAuth PKCE authorization request.
public struct JimuCodexAuthorization: Sendable, Equatable {
    public let url: URL
    public let state: String
    public let codeVerifier: String
    public let redirectURI: String

    public init(url: URL, state: String, codeVerifier: String, redirectURI: String) {
        self.url = url
        self.state = state
        self.codeVerifier = codeVerifier
        self.redirectURI = redirectURI
    }
}

/// Persisted OpenAI Codex / ChatGPT OAuth credentials.
public struct JimuCodexCredentials: Codable, Sendable, Equatable {
    public var accessToken: String
    public var refreshToken: String?
    public var accountID: String?
    public var expiresAt: Date?

    public init(
        accessToken: String,
        refreshToken: String? = nil,
        accountID: String? = nil,
        expiresAt: Date? = nil
    ) {
        self.accessToken = accessToken
        self.refreshToken = refreshToken
        self.accountID = accountID
        self.expiresAt = expiresAt
    }

    /// Decodes the unverified payload claims of a JWT via `jimu-ai::oauth`.
    public static func decodeJWTClaims(_ token: String) -> JSONValue? {
        let raw = token.withCString { jimu_codex_oauth_decode_jwt_claims($0) }
        guard let json = takeOwnedCString(raw), let data = json.data(using: .utf8) else {
            return nil
        }
        return try? JSONDecoder().decode(JSONValue.self, from: data)
    }

    /// Account email parsed from the access token's JWT claims, if present.
    public var email: String? {
        guard let claims = Self.decodeJWTClaims(accessToken) else { return nil }
        if let profileEmail = claims["https://api.openai.com/profile"]?["email"]?.stringValue,
           !profileEmail.isEmpty
        {
            return profileEmail
        }
        if let directEmail = claims["email"]?.stringValue, !directEmail.isEmpty {
            return directEmail
        }
        return nil
    }

    /// Validates `accessToken` and fills missing `accountID` and `expiresAt` fields from JWT claims.
    public func normalized() throws -> JimuCodexCredentials {
        let trimmedAccess = accessToken.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmedAccess.isEmpty else {
            throw JimuCodexOAuthError.invalidCredentials
        }

        let claims = Self.decodeJWTClaims(trimmedAccess)
        var resolvedAccountID = accountID?.trimmingCharacters(in: .whitespacesAndNewlines)
        if resolvedAccountID?.isEmpty ?? true {
            if let claimAccount = claims?["https://api.openai.com/auth"]?["chatgpt_account_id"]?.stringValue,
               !claimAccount.isEmpty
            {
                resolvedAccountID = claimAccount
            } else {
                resolvedAccountID = nil
            }
        }

        var resolvedExpiresAt = expiresAt
        if resolvedExpiresAt == nil, let exp = claims?["exp"]?.doubleValue {
            resolvedExpiresAt = Date(timeIntervalSince1970: exp)
        }

        let resolvedRefresh = refreshToken?.trimmingCharacters(in: .whitespacesAndNewlines)
        return JimuCodexCredentials(
            accessToken: trimmedAccess,
            refreshToken: (resolvedRefresh?.isEmpty ?? true) ? nil : resolvedRefresh,
            accountID: resolvedAccountID,
            expiresAt: resolvedExpiresAt
        )
    }
}

/// Errors produced by `JimuCodexOAuth` and `JimuCodexSubscription`.
public enum JimuCodexOAuthError: Error, Sendable, Equatable, LocalizedError {
    case invalidCallback
    case stateMismatch
    case invalidCredentials
    case tokenExchangeFailed(statusCode: Int, message: String)
    case refreshFailed(statusCode: Int, message: String)

    public var errorDescription: String? {
        switch self {
        case .invalidCallback:
            return "Invalid OAuth callback URL or authorization code"
        case .stateMismatch:
            return "OAuth state mismatch"
        case .invalidCredentials:
            return "Invalid or missing Codex OAuth credentials"
        case .tokenExchangeFailed(let statusCode, let message):
            return "Codex OAuth token exchange failed (HTTP \(statusCode)): \(message)"
        case .refreshFailed(let statusCode, let message):
            return "Codex OAuth token refresh failed (HTTP \(statusCode)): \(message)"
        }
    }
}

/// Thin Swift 6 wrapper over `jimu-ai::oauth` via `jimu-ffi` and `JimuHTTPClient`.
public struct JimuCodexOAuth: Sendable {
    public static let clientID = "app_EMoamEEZ73f0CkXaXp7hrann"
    public static let authorizeURL = "https://auth.openai.com/oauth/authorize"
    public static let tokenURL = "https://auth.openai.com/oauth/token"
    public static let defaultRedirectURI = "http://localhost:1455/auth/callback"
    public static let codexBaseURL = "https://chatgpt.com/backend-api"
    public static let callbackPort: UInt16 = 1455
    public static let callbackPath = "/auth/callback"

    private let httpClient: any JimuHTTPClient
    public let redirectURI: String

    public init(
        httpClient: any JimuHTTPClient = JimuURLSessionHTTPClient(),
        redirectURI: String = Self.defaultRedirectURI
    ) {
        self.httpClient = httpClient
        self.redirectURI = redirectURI
    }

    /// Generates a PKCE verifier, S256 challenge, random state, and OpenAI authorization URL.
    public func startAuthorization() throws -> JimuCodexAuthorization {
        var errorPtr: UnsafeMutablePointer<CChar>?
        let rawPtr = redirectURI.withCString { jimu_codex_oauth_begin($0, &errorPtr) }
        guard let json = takeOwnedCString(rawPtr), let data = json.data(using: .utf8) else {
            let message = takeOwnedCString(errorPtr) ?? "Failed to initialize Codex OAuth"
            throw JimuError.internalError(message)
        }
        let wire = try JSONDecoder().decode(WireCodexAuthRequest.self, from: data)
        guard let url = URL(string: wire.url) else {
            throw JimuCodexOAuthError.invalidCallback
        }
        return JimuCodexAuthorization(
            url: url,
            state: wire.state,
            codeVerifier: wire.codeVerifier,
            redirectURI: wire.redirectURI
        )
    }

    /// Completes authorization from a full redirect URL, `code#state`, query string, or raw code.
    public func completeAuthorization(
        _ authorization: JimuCodexAuthorization,
        callback: String
    ) async throws -> JimuCodexCredentials {
        let request = WireExchangeRequest(
            auth: WireCodexAuthRequest(authorization),
            callback: callback
        )
        let json = try await invokeOAuthFFI(
            requestJSON: try encodeJSONString(request),
            isRefresh: false,
            start: jimu_codex_oauth_exchange
        )
        let wire = try JSONDecoder().decode(WireCodexCredentials.self, from: Data(json.utf8))
        return wire.toPublic()
    }

    /// Exchanges a refresh token for fresh credentials, preserving omitted `refreshToken`/`accountID`.
    public func refreshCredentials(
        _ credentials: JimuCodexCredentials
    ) async throws -> JimuCodexCredentials {
        let json = try await invokeOAuthFFI(
            requestJSON: try encodeJSONString(WireCodexCredentials(credentials)),
            isRefresh: true,
            start: jimu_codex_oauth_refresh
        )
        let wire = try JSONDecoder().decode(WireCodexCredentials.self, from: Data(json.utf8))
        return wire.toPublic()
    }

    /// Fetches and filters the Codex subscription model catalog via `jimu-ai::oauth::fetch_codex_models`.
    func fetchModels(
        baseURL: String?,
        credentials: JimuCodexCredentials,
        clientVersion: String
    ) async throws -> [JimuCodexCatalogModel] {
        let request = WireFetchModelsRequest(
            baseURL: baseURL,
            credentials: WireCodexCredentials(credentials),
            clientVersion: clientVersion
        )
        let json = try await invokeCatalogFFI(
            requestJSON: try encodeJSONString(request),
            start: jimu_codex_fetch_models
        )
        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase
        return try decoder.decode([JimuCodexCatalogModel].self, from: Data(json.utf8))
    }

    // MARK: - FFI Transport Helpers

    private func invokeOAuthFFI(
        requestJSON: String,
        isRefresh: Bool,
        start: (UnsafePointer<CChar>?, JimuHttpCallbacks, UnsafeMutableRawPointer?, JimuResultDoneFn?) -> Void
    ) async throws -> String {
        do {
            return try await runAsyncFFI(requestJSON: requestJSON, start: start)
        } catch let failure as WireOAuthFailure {
            throw mapOAuthError(failure, isRefresh: isRefresh)
        }
    }

    private func invokeCatalogFFI(
        requestJSON: String,
        start: (UnsafePointer<CChar>?, JimuHttpCallbacks, UnsafeMutableRawPointer?, JimuResultDoneFn?) -> Void
    ) async throws -> String {
        do {
            return try await runAsyncFFI(requestJSON: requestJSON, start: start)
        } catch let failure as WireOAuthFailure {
            if let payload = failure.decoded {
                if payload.kind == "cancelled" {
                    throw JimuError.cancelled
                }
                throw JimuError.io(payload.message)
            }
            throw mapStatusError(failure.status, message: failure.rawMessage)
        }
    }

    private func runAsyncFFI(
        requestJSON: String,
        start: (UnsafePointer<CChar>?, JimuHttpCallbacks, UnsafeMutableRawPointer?, JimuResultDoneFn?) -> Void
    ) async throws -> String {
        let bridge = JimuSessionBridge(
            httpClient: httpClient,
            authorizeRequest: nil,
            beforeRequest: nil,
            initialTools: []
        )
        return try await withTaskCancellationHandler {
            try await withCheckedThrowingContinuation { continuation in
                let httpPointer = Unmanaged.passRetained(bridge).toOpaque()
                let httpCallbacks = JimuHttpCallbacks(
                    ctx: httpPointer,
                    start: jimuHttpStartTrampoline,
                    cancel: jimuHttpCancelTrampoline,
                    destroy: jimuBridgeDestroyTrampoline
                )
                let box = OAuthResultContinuationBox(continuation)
                let boxPtr = Unmanaged.passRetained(box).toOpaque()
                requestJSON.withCString { cstr in
                    start(cstr, httpCallbacks, boxPtr, jimuOAuthResultDoneTrampoline)
                }
            }
        } onCancel: {
            bridge.cancelAll()
        }
    }
}

/// Model metadata published for the current subscription.
public struct JimuCodexCatalogModel: Codable, Sendable, Equatable {
    public let id: String
    public let displayName: String?
    public let contextWindow: UInt32?
    public let maxOutputTokens: UInt32?
    public let reasoningLevels: [String]
    public let defaultReasoningLevel: String?
    public let supportsImages: Bool
    public let supportsFast: Bool
    public let priority: Int?
    public let visibility: String?
}

/// Shared OpenAI Codex subscription manager that coalesces concurrent refreshes and exposes `requestAuthorizer`.
public actor JimuCodexSubscription {
    private static let refreshLeewaySeconds: TimeInterval = 300

    private let loadCredentials: @Sendable () async throws -> JimuCodexCredentials
    private let onRefresh: @Sendable (JimuCodexCredentials) async throws -> Void
    private let oauth: JimuCodexOAuth
    private let allowedBaseURL: URL

    private struct PendingSave {
        let sourceAccountID: String?
        let sourceRefreshToken: String?
        let credentials: JimuCodexCredentials
    }

    /// Retains rotated credentials per account/token identity if `onRefresh` transiently threw or
    /// was deferred across an account switch after a single-use token rotation.
    private var pendingSaves: [String: PendingSave] = [:]
    private var inFlightRefreshes: [String: Task<JimuCodexCredentials, any Error>] = [:]

    public init(
        credentials: @escaping @Sendable () async throws -> JimuCodexCredentials,
        onRefresh: @escaping @Sendable (JimuCodexCredentials) async throws -> Void,
        httpClient: any JimuHTTPClient = JimuURLSessionHTTPClient(),
        allowedBaseURL: URL = URL(string: JimuCodexOAuth.codexBaseURL)!
    ) {
        self.loadCredentials = credentials
        self.onRefresh = onRefresh
        self.oauth = JimuCodexOAuth(httpClient: httpClient)
        self.allowedBaseURL = allowedBaseURL
    }

    /// Fetch metadata only. The host chooses whether and where to persist it.
    public func availableModels(clientVersion: String = "0.172.0") async throws -> [JimuCodexCatalogModel] {
        try validateTargetURL(allowedBaseURL)
        let credentials = try await currentCredentials()
        return try await oauth.fetchModels(
            baseURL: allowedBaseURL.absoluteString,
            credentials: credentials,
            clientVersion: clientVersion
        )
    }

    private static func identityKey(for creds: JimuCodexCredentials) -> String {
        "\(creds.accountID ?? "")|\(creds.refreshToken ?? creds.accessToken)"
    }

    /// Returns valid credentials, re-reading `loadCredentials` to pick up account switches or external
    /// CLI token rotations while coalescing concurrent refreshes for the same account/token.
    public func currentCredentials(forceRefresh: Bool = false) async throws -> JimuCodexCredentials {
        let diskCreds = try await loadCredentials().normalized()
        let diskKey = Self.identityKey(for: diskCreds)

        let current: JimuCodexCredentials
        if let pending = pendingSaves[diskKey],
           pending.sourceAccountID == diskCreds.accountID,
           pending.sourceRefreshToken == diskCreds.refreshToken
        {
            try await onRefresh(pending.credentials)
            pendingSaves.removeValue(forKey: diskKey)
            current = pending.credentials
        } else {
            current = diskCreds
        }

        let key = Self.identityKey(for: current)
        if let activeTask = inFlightRefreshes[key] {
            return try await activeTask.value
        }

        let isExpiring = current.expiresAt.map { $0.timeIntervalSinceNow <= Self.refreshLeewaySeconds } ?? false
        let shouldRefresh = forceRefresh || (isExpiring && current.refreshToken != nil)
        guard shouldRefresh else {
            return current
        }

        let oauth = self.oauth
        let refreshTask = Task<JimuCodexCredentials, any Error> {
            try await oauth.refreshCredentials(current)
        }
        inFlightRefreshes[key] = refreshTask
        defer {
            inFlightRefreshes.removeValue(forKey: key)
        }

        let refreshed = try await refreshTask.value
        pendingSaves[key] = PendingSave(
            sourceAccountID: current.accountID,
            sourceRefreshToken: current.refreshToken,
            credentials: refreshed
        )

        if let latestDisk = try? await loadCredentials().normalized(),
           latestDisk.accountID == current.accountID,
           latestDisk.refreshToken == current.refreshToken
        {
            try await onRefresh(refreshed)
            pendingSaves.removeValue(forKey: key)
        }
        return refreshed
    }

    nonisolated private func validateTargetURL(_ targetURL: URL?) throws {
        guard let targetURL,
              let scheme = targetURL.scheme?.lowercased(),
              let host = targetURL.host?.lowercased(),
              let expectedScheme = allowedBaseURL.scheme?.lowercased(),
              let expectedHost = allowedBaseURL.host?.lowercased()
        else {
            throw JimuCodexOAuthError.invalidCredentials
        }
        let isLoopback = host == "localhost" || host == "127.0.0.1" || host == "::1"
        guard scheme == "https" || (isLoopback && scheme == expectedScheme) else {
            throw JimuCodexOAuthError.invalidCredentials
        }
        guard scheme == expectedScheme, host == expectedHost, targetURL.port == allowedBaseURL.port else {
            throw JimuCodexOAuthError.invalidCredentials
        }
        let basePrefix = allowedBaseURL.path.isEmpty ? "/codex" : allowedBaseURL.path
        guard targetURL.path.hasPrefix(basePrefix) || targetURL.path.contains("/codex/") else {
            throw JimuCodexOAuthError.invalidCredentials
        }
    }

    /// Per-request authorizer compatible with `JimuConfiguration.authorizeRequest`.
    /// Validates target HTTPS origin & Codex path before attaching ChatGPT credentials.
    public nonisolated var requestAuthorizer: JimuRequestAuthorizer {
        { [self] request in
            try self.validateTargetURL(request.url)
            let creds = try await self.currentCredentials()
            request.setValue("Bearer \(creds.accessToken)", forHTTPHeaderField: "Authorization")
            if let accountID = creds.accountID, !accountID.isEmpty {
                request.setValue(accountID, forHTTPHeaderField: "chatgpt-account-id")
            }
            request.setValue("responses=experimental", forHTTPHeaderField: "OpenAI-Beta")
            request.setValue("jimu", forHTTPHeaderField: "originator")
        }
    }
}

// MARK: - Private Wire Types & FFI Trampoline

private struct WireCodexAuthRequest: Codable {
    let url: String
    let state: String
    let codeVerifier: String
    let redirectURI: String

    enum CodingKeys: String, CodingKey {
        case url
        case state
        case codeVerifier = "code_verifier"
        case redirectURI = "redirect_uri"
    }

    init(_ auth: JimuCodexAuthorization) {
        self.url = auth.url.absoluteString
        self.state = auth.state
        self.codeVerifier = auth.codeVerifier
        self.redirectURI = auth.redirectURI
    }
}

private struct WireCodexCredentials: Codable {
    let accessToken: String
    let refreshToken: String?
    let accountID: String?
    let expiresAtMs: UInt64?

    enum CodingKeys: String, CodingKey {
        case accessToken = "access_token"
        case refreshToken = "refresh_token"
        case accountID = "account_id"
        case expiresAtMs = "expires_at_ms"
    }

    init(_ creds: JimuCodexCredentials) {
        self.accessToken = creds.accessToken
        self.refreshToken = creds.refreshToken
        self.accountID = creds.accountID
        self.expiresAtMs = creds.expiresAt.map { UInt64(max(0, $0.timeIntervalSince1970 * 1000)) }
    }

    func toPublic() -> JimuCodexCredentials {
        JimuCodexCredentials(
            accessToken: accessToken,
            refreshToken: refreshToken,
            accountID: accountID,
            expiresAt: expiresAtMs.map { Date(timeIntervalSince1970: Double($0) / 1000.0) }
        )
    }
}

private struct WireExchangeRequest: Encodable {
    let auth: WireCodexAuthRequest
    let callback: String
}

private struct WireFetchModelsRequest: Encodable {
    let baseURL: String?
    let credentials: WireCodexCredentials
    let clientVersion: String

    enum CodingKeys: String, CodingKey {
        case baseURL = "base_url"
        case credentials
        case clientVersion = "client_version"
    }
}

private struct WireOAuthErrorPayload: Decodable {
    let kind: String
    let statusCode: Int?
    let message: String

    enum CodingKeys: String, CodingKey {
        case kind
        case statusCode = "status_code"
        case message
    }
}

private struct WireOAuthFailure: Error {
    let status: JimuStatus
    let rawMessage: String?

    var decoded: WireOAuthErrorPayload? {
        guard let rawMessage, let data = rawMessage.data(using: .utf8) else { return nil }
        return try? JSONDecoder().decode(WireOAuthErrorPayload.self, from: data)
    }
}

private func mapOAuthError(_ failure: WireOAuthFailure, isRefresh: Bool) -> any Error {
    guard let payload = failure.decoded else {
        return mapStatusError(failure.status, message: failure.rawMessage)
    }
    switch payload.kind {
    case "state_mismatch":
        return JimuCodexOAuthError.stateMismatch
    case "invalid_callback":
        return JimuCodexOAuthError.invalidCallback
    case "invalid_credentials":
        return JimuCodexOAuthError.invalidCredentials
    case "cancelled":
        return JimuError.cancelled
    default:
        let code = payload.statusCode ?? 0
        return isRefresh
            ? JimuCodexOAuthError.refreshFailed(statusCode: code, message: payload.message)
            : JimuCodexOAuthError.tokenExchangeFailed(statusCode: code, message: payload.message)
    }
}

private final class OAuthResultContinuationBox: @unchecked Sendable {
    let continuation: CheckedContinuation<String, any Error>

    init(_ continuation: CheckedContinuation<String, any Error>) {
        self.continuation = continuation
    }
}

private let jimuOAuthResultDoneTrampoline: JimuResultDoneFn = { ctx, status, resultJSONPtr, errorPtr in
    guard let ctx else { return }
    let box = Unmanaged<OAuthResultContinuationBox>.fromOpaque(ctx).takeRetainedValue()
    if status != JIMU_OK {
        let errMsg = errorPtr.map { String(cString: $0) }
        box.continuation.resume(throwing: WireOAuthFailure(status: status, rawMessage: errMsg))
        return
    }
    guard let resultJSONPtr else {
        box.continuation.resume(throwing: JimuError.internalError("Missing OAuth result payload"))
        return
    }
    box.continuation.resume(returning: String(cString: resultJSONPtr))
}
