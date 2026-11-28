import CJimu
import CryptoKit
import Foundation
import Security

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

    /// Decodes the unverified payload claims of a JWT (RFC 4648 base64url middle segment).
    public static func decodeJWTClaims(_ token: String) -> JSONValue? {
        let parts = token.split(separator: ".", omittingEmptySubsequences: false)
        guard parts.count == 3, !parts[1].isEmpty else { return nil }
        guard let payloadData = decodeBase64URL(String(parts[1])) else { return nil }
        return try? JSONDecoder().decode(JSONValue.self, from: payloadData)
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

/// Pure-Swift 6 OpenAI Codex OAuth PKCE client using `CryptoKit`, `Security`, and `JimuHTTPClient`.
public struct JimuCodexOAuth: Sendable {
    public static let clientID = "app_EMoamEEZ73f0CkXaXp7hrann"
    public static let authorizeURL = "https://auth.openai.com/oauth/authorize"
    public static let tokenURL = "https://auth.openai.com/oauth/token"
    public static let defaultRedirectURI = "http://localhost:1455/auth/callback"
    public static let codexBaseURL = "https://chatgpt.com/backend-api"
    public static let callbackPort: UInt16 = 1455
    public static let callbackPath = "/auth/callback"

    private static let scope = "openid profile email offline_access"
    private static let originator = "jimu"
    private static let maxTokenResponseBytes = 4 * 1024 * 1024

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
        let verifierBytes = try randomBytes(count: 32)
        let codeVerifier = encodeBase64URL(verifierBytes)
        let digest = SHA256.hash(data: Data(codeVerifier.utf8))
        let codeChallenge = encodeBase64URL(Data(digest))
        let stateBytes = try randomBytes(count: 16)
        let state = stateBytes.map { String(format: "%02x", $0) }.joined()

        guard var components = URLComponents(string: Self.authorizeURL) else {
            throw JimuCodexOAuthError.invalidCallback
        }
        components.queryItems = [
            URLQueryItem(name: "response_type", value: "code"),
            URLQueryItem(name: "client_id", value: Self.clientID),
            URLQueryItem(name: "redirect_uri", value: redirectURI),
            URLQueryItem(name: "scope", value: Self.scope),
            URLQueryItem(name: "code_challenge", value: codeChallenge),
            URLQueryItem(name: "code_challenge_method", value: "S256"),
            URLQueryItem(name: "state", value: state),
            URLQueryItem(name: "id_token_add_organizations", value: "true"),
            URLQueryItem(name: "codex_cli_simplified_flow", value: "true"),
            URLQueryItem(name: "originator", value: Self.originator),
        ]
        guard let url = components.url else {
            throw JimuCodexOAuthError.invalidCallback
        }

        return JimuCodexAuthorization(
            url: url,
            state: state,
            codeVerifier: codeVerifier,
            redirectURI: redirectURI
        )
    }

    /// Completes authorization from a full redirect URL, `code#state`, query string, or raw code.
    public func completeAuthorization(
        _ authorization: JimuCodexAuthorization,
        callback: String
    ) async throws -> JimuCodexCredentials {
        let parsed = parseCallbackInput(callback)
        if parsed.requiresState {
            guard let returnedState = parsed.state, returnedState == authorization.state else {
                throw JimuCodexOAuthError.stateMismatch
            }
        } else if let returnedState = parsed.state, !returnedState.isEmpty, returnedState != authorization.state {
            throw JimuCodexOAuthError.stateMismatch
        }
        guard let code = parsed.code, !code.isEmpty else {
            throw JimuCodexOAuthError.invalidCallback
        }

        let formBody = encodeFormURL([
            ("grant_type", "authorization_code"),
            ("client_id", Self.clientID),
            ("code", code),
            ("code_verifier", authorization.codeVerifier),
            ("redirect_uri", authorization.redirectURI),
        ])
        let tokenResponse = try await postTokenRequest(body: formBody, isRefresh: false)
        let expiresAt = tokenResponse.expiresIn.map { Date().addingTimeInterval($0) }
        return try JimuCodexCredentials(
            accessToken: tokenResponse.accessToken,
            refreshToken: tokenResponse.refreshToken,
            accountID: nil,
            expiresAt: expiresAt
        ).normalized()
    }

    /// Exchanges a refresh token for fresh credentials, preserving omitted `refreshToken`/`accountID`.
    public func refreshCredentials(
        _ credentials: JimuCodexCredentials
    ) async throws -> JimuCodexCredentials {
        guard let refreshToken = credentials.refreshToken?.trimmingCharacters(in: .whitespacesAndNewlines),
              !refreshToken.isEmpty
        else {
            throw JimuCodexOAuthError.invalidCredentials
        }

        let formBody = encodeFormURL([
            ("grant_type", "refresh_token"),
            ("refresh_token", refreshToken),
            ("client_id", Self.clientID),
        ])
        let tokenResponse = try await postTokenRequest(body: formBody, isRefresh: true)
        let expiresAt = tokenResponse.expiresIn.map { Date().addingTimeInterval($0) }
        let nextRefresh = tokenResponse.refreshToken.flatMap { $0.isEmpty ? nil : $0 } ?? refreshToken

        var updated = try JimuCodexCredentials(
            accessToken: tokenResponse.accessToken,
            refreshToken: nextRefresh,
            accountID: nil,
            expiresAt: expiresAt
        ).normalized()

        if updated.accountID == nil,
           let preservedAccount = credentials.accountID,
           !preservedAccount.isEmpty
        {
            updated.accountID = preservedAccount
        }
        return updated
    }

    // MARK: - Private Helpers

    private struct TokenPayload: Decodable {
        let accessToken: String?
        let refreshToken: String?
        let expiresIn: Double?

        enum CodingKeys: String, CodingKey {
            case accessToken = "access_token"
            case refreshToken = "refresh_token"
            case expiresIn = "expires_in"
        }
    }

    private struct ValidatedTokenPayload {
        let accessToken: String
        let refreshToken: String?
        let expiresIn: Double?
    }

    private func postTokenRequest(body: Data, isRefresh: Bool) async throws -> ValidatedTokenPayload {
        guard let url = URL(string: Self.tokenURL) else {
            throw isRefresh
                ? JimuCodexOAuthError.refreshFailed(statusCode: 0, message: "Invalid token URL")
                : JimuCodexOAuthError.tokenExchangeFailed(statusCode: 0, message: "Invalid token URL")
        }

        let request = JimuHTTPRequest(
            method: "POST",
            url: url,
            headers: [
                ("Content-Type", "application/x-www-form-urlencoded"),
                ("Accept", "application/json"),
            ],
            body: body,
            timeoutInterval: 30
        )

        let response = try await httpClient.send(request)
        defer { response.cancel() }

        var rawBody = Data()
        for try await chunk in response.body {
            rawBody.append(chunk)
            if rawBody.count > Self.maxTokenResponseBytes {
                let message = "Token response exceeded maximum size"
                throw isRefresh
                    ? JimuCodexOAuthError.refreshFailed(statusCode: response.statusCode, message: message)
                    : JimuCodexOAuthError.tokenExchangeFailed(statusCode: response.statusCode, message: message)
            }
        }

        guard (200..<300).contains(response.statusCode) else {
            let safeError = Self.extractSafeOAuthErrorMessage(from: rawBody, statusCode: response.statusCode)
            throw isRefresh
                ? JimuCodexOAuthError.refreshFailed(statusCode: response.statusCode, message: safeError)
                : JimuCodexOAuthError.tokenExchangeFailed(statusCode: response.statusCode, message: safeError)
        }

        guard let payload = try? JSONDecoder().decode(TokenPayload.self, from: rawBody),
              let accessToken = payload.accessToken?.trimmingCharacters(in: .whitespacesAndNewlines),
              !accessToken.isEmpty
        else {
            // Never echo 2xx rawBody into LocalizedError to prevent leaking tokens on partial schema mismatch.
            let message = "Invalid or incomplete token response payload"
            throw isRefresh
                ? JimuCodexOAuthError.refreshFailed(statusCode: response.statusCode, message: message)
                : JimuCodexOAuthError.tokenExchangeFailed(statusCode: response.statusCode, message: message)
        }

        return ValidatedTokenPayload(
            accessToken: accessToken,
            refreshToken: payload.refreshToken,
            expiresIn: payload.expiresIn
        )
    }

    private struct OAuthErrorEnvelope: Decodable {
        let error: String?
        let errorDescription: String?

        enum CodingKeys: String, CodingKey {
            case error
            case errorDescription = "error_description"
        }
    }

    private static func extractSafeOAuthErrorMessage(from rawBody: Data, statusCode: Int) -> String {
        if let env = try? JSONDecoder().decode(OAuthErrorEnvelope.self, from: rawBody) {
            let parts = [env.error, env.errorDescription].compactMap { $0?.trimmingCharacters(in: .whitespacesAndNewlines) }.filter { !$0.isEmpty }
            if !parts.isEmpty {
                return String(parts.joined(separator: ": ").prefix(256))
            }
        }
        return "HTTP \(statusCode)"
    }

    private func parseCallbackInput(_ input: String) -> (code: String?, state: String?, requiresState: Bool) {
        let value = input.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !value.isEmpty else { return (nil, nil, false) }

        if let components = URLComponents(string: value), components.scheme != nil {
            let code = components.queryItems?.first(where: { $0.name == "code" })?.value
            let state = components.queryItems?.first(where: { $0.name == "state" })?.value
            return (code, state, true)
        }

        if let hashIndex = value.firstIndex(of: "#") {
            let code = String(value[..<hashIndex])
            let state = String(value[value.index(after: hashIndex)...])
            return (code.isEmpty ? nil : code, state.isEmpty ? nil : state, true)
        }

        if value.contains("code=") || value.contains("state=") || value.hasPrefix("?") {
            let query = value.hasPrefix("?") ? String(value.dropFirst()) : value
            if let components = URLComponents(string: "http://localhost?\(query)") {
                let code = components.queryItems?.first(where: { $0.name == "code" })?.value
                let state = components.queryItems?.first(where: { $0.name == "state" })?.value
                return (code, state, true)
            }
            return (nil, nil, true)
        }

        return (value, nil, false)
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
    private let httpClient: any JimuHTTPClient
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
        self.httpClient = httpClient
        self.loadCredentials = credentials
        self.onRefresh = onRefresh
        self.oauth = JimuCodexOAuth(httpClient: httpClient)
        self.allowedBaseURL = allowedBaseURL
    }

    /// Fetch metadata only. The host chooses whether and where to persist it.
    public func availableModels(clientVersion: String = "0.172.0") async throws -> [JimuCodexCatalogModel] {
        var base = allowedBaseURL
        if base.lastPathComponent == "responses" { base.deleteLastPathComponent() }
        if base.lastPathComponent != "codex" { base.appendPathComponent("codex") }
        let url = base.appendingPathComponent("models")
            .appending(queryItems: [URLQueryItem(name: "client_version", value: clientVersion)])
        try validateTargetURL(url)
        let credentials = try await currentCredentials()
        var headers = [("Accept", "application/json"), ("Authorization", "Bearer \(credentials.accessToken)"), ("originator", "jimu")]
        if let account = credentials.accountID { headers.append(("chatgpt-account-id", account)) }
        let reply = try await httpClient.send(JimuHTTPRequest(method: "GET", url: url, headers: headers, timeoutInterval: 10))
        defer { reply.cancel() }
        guard (200..<300).contains(reply.statusCode) else { throw JimuError.io("Could not load models (HTTP \(reply.statusCode)).") }
        var body = Data()
        for try await chunk in reply.body {
            guard chunk.count <= 4 * 1024 * 1024 - body.count else { throw JimuError.io("Model list is too large.") }
            body.append(chunk)
        }
        guard let json = String(data: body, encoding: .utf8), !json.utf8.contains(0) else { throw JimuError.io("Invalid model list.") }
        var error: UnsafeMutablePointer<CChar>?
        let ptr = json.withCString { jimu_parse_codex_catalog($0, &error) }
        guard let result = takeOwnedCString(ptr) else { throw JimuError.io(takeOwnedCString(error) ?? "Invalid model list.") }
        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase
        return try decoder.decode([JimuCodexCatalogModel].self, from: Data(result.utf8))
            .filter { $0.visibility == nil || $0.visibility == "list" }
            .sorted { ($0.priority ?? .max) < ($1.priority ?? .max) }
    }

    private static func identityKey(for creds: JimuCodexCredentials) -> String {
        "\(creds.accountID ?? "")|\(creds.refreshToken ?? creds.accessToken)"
    }

    /// Returns valid credentials, re-reading `loadCredentials` to pick up account switches or external
    /// CLI token rotations while coalescing concurrent refreshes for the same account/token.
    public func currentCredentials(forceRefresh: Bool = false) async throws -> JimuCodexCredentials {
        let diskCreds = try await loadCredentials().normalized()
        let diskKey = Self.identityKey(for: diskCreds)

        // If a previous rotation succeeded in OAuth for this exact account/token but `onRefresh`
        // failed or was deferred during an account switch, retry `onRefresh` only while the store
        // still holds this account/token.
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
        // Retain rotated token per account/token identity BEFORE persisting so a transient error
        // or account switch never loses a single-use refresh token.
        pendingSaves[key] = PendingSave(
            sourceAccountID: current.accountID,
            sourceRefreshToken: current.refreshToken,
            credentials: refreshed
        )

        // Re-check the underlying store before invoking `onRefresh` so a late-finishing refresh
        // for Account A never overwrites Account B after an account switch.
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

// MARK: - Encoding & Random Helpers

private func randomBytes(count: Int) throws -> Data {
    var bytes = Data(count: count)
    let status = bytes.withUnsafeMutableBytes { buf -> OSStatus in
        guard let base = buf.baseAddress else { return errSecAllocate }
        return SecRandomCopyBytes(kSecRandomDefault, count, base)
    }
    guard status == errSecSuccess else {
        throw JimuError.internalError("SecRandomCopyBytes failed with status \(status)")
    }
    return bytes
}

private func encodeBase64URL(_ data: Data) -> String {
    data.base64EncodedString()
        .replacingOccurrences(of: "+", with: "-")
        .replacingOccurrences(of: "/", with: "_")
        .replacingOccurrences(of: "=", with: "")
}

private func decodeBase64URL(_ input: String) -> Data? {
    let rem = input.count % 4
    guard rem != 1 else { return nil }
    var base64 = input
        .replacingOccurrences(of: "-", with: "+")
        .replacingOccurrences(of: "_", with: "/")
    if rem != 0 {
        base64 += String(repeating: "=", count: 4 - rem)
    }
    return Data(base64Encoded: base64)
}

private let formURLAllowedCharacters = CharacterSet(
    charactersIn: "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-._~"
)

private func encodeFormURL(_ pairs: [(String, String)]) -> Data {
    let body = pairs.map { key, value in
        let k = key.addingPercentEncoding(withAllowedCharacters: formURLAllowedCharacters) ?? key
        let v = value.addingPercentEncoding(withAllowedCharacters: formURLAllowedCharacters) ?? value
        return "\(k)=\(v)"
    }.joined(separator: "&")
    return Data(body.utf8)
}
