import Foundation

/// Redacted wrapper for sensitive OAuth values (`state`, `code`, tokens) so they
/// can never accidentally appear in logs, error messages, or test output.
public struct OAuthSecretToken: Equatable, Hashable, Sendable, CustomStringConvertible, CustomDebugStringConvertible, CustomReflectable {
    public let rawValue: String

    public init(_ rawValue: String) {
        self.rawValue = rawValue
    }

    public var isEmpty: Bool { rawValue.isEmpty }
    public var description: String { "<redacted>" }
    public var debugDescription: String { "<redacted>" }
    /// `dump` and test reports read the mirror, not the description.
    public var customMirror: Mirror { Mirror(self, children: [:]) }

    /// Constant-time comparison against another token of arbitrary length.
    public func constantTimeEquals(_ other: OAuthSecretToken) -> Bool {
        let a = Array(rawValue.utf8)
        let b = Array(other.rawValue.utf8)
        guard a.count == b.count else { return false }
        var diff: UInt8 = 0
        for i in 0..<a.count {
            diff |= a[i] ^ b[i]
        }
        return diff == 0
    }
}

public enum GoogleOAuthValidationError: Error, Equatable, Sendable {
    case invalidLink
    case callbackPort
}

public enum GoogleOAuthService: Equatable, Sendable {
    case gmail(send: Bool)
    case drive(write: Bool)
    case calendar(write: Bool)
}

public struct GoogleOAuthStartReply: Decodable, Equatable, Sendable {
    public let url: String
    public let redirectUri: String?
    public let scopes: String?

    public init(url: String, redirectUri: String?, scopes: String? = nil) {
        self.url = url
        self.redirectUri = redirectUri
        self.scopes = scopes
    }

    enum CodingKeys: String, CodingKey {
        case url
        case redirectUri = "redirect_uri"
        case scopes
    }
}

public struct ValidatedGoogleOAuthStart: Equatable, Sendable {
    public let url: URL
    public let state: OAuthSecretToken
    public let callbackPort: Int

    public init(url: URL, state: OAuthSecretToken, callbackPort: Int) {
        self.url = url
        self.state = state
        self.callbackPort = callbackPort
    }
}

/// Validates Google OAuth start URLs returned by HerdrWorkspace for Gmail, Drive, and Calendar.
/// Shared between macOS (`HerdrGmail.authorizationURL`) and iOS (`IntegrationsViewModel`).
public enum GoogleOAuthValidator {
    public static let callbackPath = "/api/integrations/google/oauth/callback"

    public static var defaultBrokerOrigin: String {
        ProcessInfo.processInfo.environment["SWARMHUB_GOOGLE_OAUTH_BROKER_URL"] ?? "https://oauth.swarmhub.org"
    }

    /// Validates the authorization link, requested scopes, PKCE S256 parameters, broker or direct
    /// Google authority, and loopback `redirect_uri` bound to `localPort`.
    public static func validateStart(
        _ reply: GoogleOAuthStartReply,
        service: GoogleOAuthService,
        localPort: Int,
        brokerOrigin: String = defaultBrokerOrigin
    ) throws -> ValidatedGoogleOAuthStart {
        guard let parts = URLComponents(string: reply.url),
              parts.scheme == "https",
              parts.user == nil,
              parts.password == nil,
              parts.fragment == nil,
              let url = parts.url
        else {
            throw GoogleOAuthValidationError.invalidLink
        }

        let direct = parts.percentEncodedHost == "accounts.google.com"
            && parts.port == nil
            && parts.percentEncodedPath == "/o/oauth2/v2/auth"
        if !direct {
            guard let broker = URLComponents(string: brokerOrigin.trimmingCharacters(in: .whitespacesAndNewlines)),
                  broker.scheme == "https",
                  let host = broker.percentEncodedHost, !host.isEmpty,
                  broker.user == nil,
                  broker.password == nil,
                  broker.query == nil,
                  broker.fragment == nil,
                  ["", "/"].contains(broker.percentEncodedPath),
                  parts.percentEncodedHost == host,
                  parts.port == broker.port,
                  parts.percentEncodedPath == "/v1/google/oauth/start"
            else {
                throw GoogleOAuthValidationError.invalidLink
            }
        }

        var values: [String: String] = [:]
        for item in parts.queryItems ?? [] {
            guard let value = item.value, values.updateValue(value, forKey: item.name) == nil else {
                throw GoogleOAuthValidationError.invalidLink
            }
        }

        let expectedSets = expectedScopeSets(for: service)
        guard let scope = values["scope"],
              expectedSets.contains(Set(scope.split(whereSeparator: { $0 == "+" || $0 == " " }).map(String.init))),
              values["response_type"] == "code",
              values["code_challenge_method"] == "S256",
              direct ? values["client_id"]?.isEmpty == false : values["client_id"] == nil,
              let state = values["state"], !state.isEmpty,
              let challenge = values["code_challenge"], !challenge.isEmpty,
              let redirect = values["redirect_uri"], redirect == reply.redirectUri
        else {
            throw GoogleOAuthValidationError.invalidLink
        }

        try validateCallback(redirect, localPort: localPort)
        return ValidatedGoogleOAuthStart(url: url, state: OAuthSecretToken(state), callbackPort: localPort)
    }

    public static func validateCallback(_ redirect: String, localPort: Int) throws {
        guard let port = URLComponents(string: redirect)?.port,
              (1...65535).contains(port),
              redirect == "http://127.0.0.1:\(port)\(callbackPath)"
        else {
            throw GoogleOAuthValidationError.invalidLink
        }
        if localPort != port {
            throw GoogleOAuthValidationError.callbackPort
        }
    }

    private static func expectedScopeSets(for service: GoogleOAuthService) -> [Set<String>] {
        let prefix = "https://www.googleapis.com/auth/"
        let email = prefix + "userinfo.email"
        switch service {
        case .gmail(let send):
            if send {
                return [
                    Set([prefix + "gmail.readonly", email, prefix + "gmail.send"]),
                    Set([prefix + "gmail.readonly", email, prefix + "gmail.send", prefix + "gmail.compose"]),
                ]
            } else {
                return [Set([prefix + "gmail.readonly", email])]
            }
        case .drive(let write):
            if write {
                return [Set([prefix + "drive", email])]
            } else {
                return [Set([prefix + "drive.readonly", email])]
            }
        case .calendar(let write):
            if write {
                return [
                    Set([prefix + "calendar.readonly", prefix + "calendar.events", email]),
                    Set([prefix + "calendar.events", email]),
                ]
            } else {
                return [Set([prefix + "calendar.readonly", email])]
            }
        }
    }
}
