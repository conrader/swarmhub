import Foundation

public enum IntegrationsAPIError: Error, LocalizedError, Equatable, Sendable {
    case olderServer
    case offline(String)
    case unauthorized
    case forbidden
    case serverError(String)
    case invalidAccountID

    public var errorDescription: String? {
        switch self {
        case .olderServer:
            return SwarmHubL10n.tr("This workspace server does not support this action yet. Update the workspace server.")
        case .offline(let detail):
            return detail.isEmpty ? SwarmHubL10n.tr("The workspace server could not be reached.") : detail
        case .unauthorized:
            return SwarmHubL10n.tr("The access key was not accepted.")
        case .forbidden:
            return SwarmHubL10n.tr("The workspace server refused this request.")
        case .serverError(let message):
            return message
        case .invalidAccountID:
            return SwarmHubL10n.tr("Invalid account identifier.")
        }
    }
}

/// Abstract backend for `IntegrationsViewModel`, implemented by `SwarmHubIntegrationsClient`
/// and mockable in unit tests without live network traffic.
public protocol IntegrationsBackendProtocol: Sendable {
    func listAccounts(provider: MobileIntegrationProvider) async throws -> MobileIntegrationListing
    func startGoogleOAuth(
        provider: MobileIntegrationProvider,
        elevated: Bool,
        callbackPort: UInt16,
        accountID: String?,
        loginHint: String?,
        driveFolderID: String?
    ) async throws -> GoogleOAuthStartReply
    func completeGoogleOAuth(
        state: OAuthSecretToken,
        code: OAuthSecretToken?,
        error: String?,
        callbackPort: UInt16
    ) async throws -> GoogleOAuthCompleteResponse
    func testAccount(provider: MobileIntegrationProvider, accountID: String) async throws -> String
    func setEnabled(provider: MobileIntegrationProvider, accountID: String, enabled: Bool) async throws
    func disconnectAccount(provider: MobileIntegrationProvider, accountID: String) async throws
    func removeAccount(provider: MobileIntegrationProvider, accountID: String) async throws
    func logoutWhatsApp(accountID: String) async throws -> String?
    func connectMessagingAccount(provider: MobileIntegrationProvider, accountID: String) async throws -> String?
    func syncMessagingAccount(provider: MobileIntegrationProvider, accountID: String) async throws -> String
    func setIngestGroups(provider: MobileIntegrationProvider, accountID: String, enabled: Bool) async throws
    func setWhatsAppSelfChatDrafts(accountID: String, enabled: Bool) async throws
    func setDefaults(provider: MobileIntegrationProvider, accountID: String, defaults: MobileIntegrationDefaults) async throws
    func setBotGrant(
        provider: MobileIntegrationProvider,
        accountID: String,
        botName: String,
        access: MobileIntegrationAccess,
        allowGroups: Bool,
        chatAllowlist: [String]?
    ) async throws
    func setBulkBotGrants(
        provider: MobileIntegrationProvider,
        accountID: String,
        updates: [MobileBulkGrantUpdate]
    ) async throws -> Int
}

/// Concrete REST client using any `SwarmHubHTTPTransport` (e.g. iOS `WorkspaceAPI` or `SwarmHubURLSessionTransport`).
public struct SwarmHubIntegrationsClient<Transport: SwarmHubHTTPTransport>: IntegrationsBackendProtocol, Sendable {
    public let transport: Transport

    public init(transport: Transport) {
        self.transport = transport
    }

    public static func validatedAccountID(_ id: String) throws -> String {
        guard !id.isEmpty, id.utf8.count <= 128,
              id.utf8.allSatisfy({
                  (48...57).contains($0) || (65...90).contains($0) || (97...122).contains($0) || $0 == 45 || $0 == 95
              })
        else {
            throw IntegrationsAPIError.invalidAccountID
        }
        return id
    }

    private func run(
        path: String,
        method: SwarmHubHTTPMethod = .get,
        jsonBody: Any? = nil,
        timeout: TimeInterval = 20
    ) async throws -> SwarmHubHTTPResponse {
        let body: Data? = try jsonBody.map { try JSONSerialization.data(withJSONObject: $0) }
        let endpoint = SwarmHubEndpoint(method: method, path: path, body: body, timeout: timeout)
        return try await transport.execute(endpoint)
    }

    public func listAccounts(provider: MobileIntegrationProvider) async throws -> MobileIntegrationListing {
        let response = try await run(path: "/api/integrations/\(provider.apiSegment)/accounts", method: .get, timeout: 15)
        return try MobileIntegrationWireDecoder.decodeListing(for: provider, from: response.data)
    }

    public func startGoogleOAuth(
        provider: MobileIntegrationProvider,
        elevated: Bool,
        callbackPort: UInt16,
        accountID: String?,
        loginHint: String?,
        driveFolderID: String?
    ) async throws -> GoogleOAuthStartReply {
        guard provider.isGoogle else {
            throw IntegrationsAPIError.serverError("Google sign-in is only available for Gmail, Drive, and Calendar.")
        }
        var components = URLComponents()
        components.path = "/api/integrations/\(provider.apiSegment)/oauth/start"
        var items: [URLQueryItem] = []
        switch provider {
        case .gmail:
            items.append(URLQueryItem(name: "label", value: ""))
            items.append(URLQueryItem(name: "send", value: elevated ? "1" : "0"))
        case .drive:
            items.append(URLQueryItem(name: "write", value: elevated ? "1" : "0"))
            if let folder = driveFolderID?.trimmingCharacters(in: .whitespacesAndNewlines), !folder.isEmpty {
                items.append(URLQueryItem(name: "root_folder_id", value: folder))
            }
        case .calendar:
            items.append(URLQueryItem(name: "write", value: elevated ? "1" : "0"))
        default:
            break
        }
        if let accountID = accountID?.trimmingCharacters(in: .whitespacesAndNewlines), !accountID.isEmpty {
            items.append(URLQueryItem(name: "account_id", value: accountID))
        }
        if let loginHint = loginHint?.trimmingCharacters(in: .whitespacesAndNewlines), !loginHint.isEmpty {
            items.append(URLQueryItem(name: "login_hint", value: loginHint))
        }
        items.append(URLQueryItem(name: "callback_port", value: String(callbackPort)))
        components.queryItems = items
        guard let path = components.string else {
            throw IntegrationsAPIError.invalidAccountID
        }
        let response = try await run(path: path, method: .get, timeout: 15)
        return try JSONDecoder().decode(GoogleOAuthStartReply.self, from: response.data)
    }

    public func completeGoogleOAuth(
        state: OAuthSecretToken,
        code: OAuthSecretToken?,
        error: String?,
        callbackPort: UInt16
    ) async throws -> GoogleOAuthCompleteResponse {
        var payload: [String: Any] = [
            "state": state.rawValue,
            "callback_port": Int(callbackPort),
        ]
        if let code, !code.isEmpty {
            payload["code"] = code.rawValue
        }
        if let error, !error.isEmpty {
            payload["error"] = error
        }
        let response = try await run(
            path: "/api/integrations/google/oauth/complete",
            method: .post,
            jsonBody: payload,
            timeout: 30
        )
        return try JSONDecoder().decode(GoogleOAuthCompleteResponse.self, from: response.data)
    }

    public func testAccount(provider: MobileIntegrationProvider, accountID: String) async throws -> String {
        let safeID = try Self.validatedAccountID(accountID)
        switch provider {
        case .gmail, .drive, .calendar:
            let response = try await run(
                path: "/api/integrations/\(provider.apiSegment)/accounts/\(safeID)/test",
                method: .post,
                jsonBody: provider == .gmail ? [:] : nil,
                timeout: 30
            )
            let result = try JSONDecoder().decode(SimpleTestWire.self, from: response.data)
            if result.ok == true {
                return SwarmHubL10n.tr("Connection verified")
            }
            throw IntegrationsAPIError.serverError(result.error?.nonEmptyTrimmed ?? SwarmHubL10n.tr("Connection test failed"))
        case .whatsapp:
            let response = try await run(
                path: "/api/integrations/whatsapp/accounts/\(safeID)/qr",
                method: .get,
                timeout: 12
            )
            let result = try JSONDecoder().decode(WhatsAppQRWire.self, from: response.data)
            if result.status == "connected" { return SwarmHubL10n.tr("Linked device is online") }
            throw IntegrationsAPIError.serverError(result.lastError?.nonEmptyTrimmed ?? SwarmHubL10n.tr("Linked device is offline"))
        case .telegram, .line, .wechat:
            let response = try await run(
                path: "/api/integrations/\(provider.apiSegment)/accounts/\(safeID)/test",
                method: .post,
                jsonBody: [:],
                timeout: 25
            )
            let result = try JSONDecoder().decode(MessagingTestWire.self, from: response.data)
            if result.ok == true {
                return result.message?.nonEmptyTrimmed ?? SwarmHubL10n.tr("Connection verified")
            }
            throw IntegrationsAPIError.serverError(
                result.error?.nonEmptyTrimmed ?? result.message?.nonEmptyTrimmed ?? SwarmHubL10n.tr("Connection test failed")
            )
        case .github:
            let response = try await run(
                path: "/api/integrations/github/accounts/\(safeID)/test",
                method: .post,
                timeout: 30
            )
            let result = try JSONDecoder().decode(GitHubTestWire.self, from: response.data)
            if result.ok == true {
                // Signed in is not the same as usable: the listing shows which repositories are missing.
                return SwarmHubL10n.tr("Connection verified")
            }
            throw IntegrationsAPIError.serverError(
                result.lastError?.nonEmptyTrimmed ?? SwarmHubL10n.tr("Connection test failed")
            )
        case .messenger:
            let response = try await run(
                path: "/api/integrations/messenger/accounts/\(safeID)/status?refresh=1",
                method: .get,
                timeout: 25
            )
            let result = try JSONDecoder().decode(MessengerStatusWire.self, from: response.data)
            if result.status == "connected" {
                return result.statusMessage?.nonEmptyTrimmed ?? SwarmHubL10n.tr("Connected")
            }
            throw IntegrationsAPIError.serverError(
                result.statusMessage?.nonEmptyTrimmed ?? result.lastError?.nonEmptyTrimmed ?? SwarmHubL10n.tr("Needs attention")
            )
        }
    }

    public func setEnabled(provider: MobileIntegrationProvider, accountID: String, enabled: Bool) async throws {
        let safeID = try Self.validatedAccountID(accountID)
        switch provider {
        case .gmail, .drive, .calendar:
            _ = try await run(
                path: "/api/integrations/\(provider.apiSegment)/accounts/\(safeID)/toggle",
                method: .post,
                jsonBody: ["enabled": enabled],
                timeout: 15
            )
        case .whatsapp, .telegram, .line, .wechat, .messenger, .github:
            _ = try await run(
                path: "/api/integrations/\(provider.apiSegment)/accounts/\(safeID)",
                method: .patch,
                jsonBody: ["enabled": enabled],
                timeout: 15
            )
        }
    }

    public func disconnectAccount(provider: MobileIntegrationProvider, accountID: String) async throws {
        let safeID = try Self.validatedAccountID(accountID)
        switch provider {
        case .gmail, .drive, .calendar, .github:
            _ = try await run(
                path: "/api/integrations/\(provider.apiSegment)/accounts/\(safeID)",
                method: .delete,
                timeout: 15
            )
        case .whatsapp, .telegram, .line, .wechat, .messenger:
            _ = try await run(
                path: "/api/integrations/\(provider.apiSegment)/accounts/\(safeID)/disconnect",
                method: .post,
                jsonBody: [:],
                timeout: 15
            )
        }
    }

    public func removeAccount(provider: MobileIntegrationProvider, accountID: String) async throws {
        let safeID = try Self.validatedAccountID(accountID)
        _ = try await run(
            path: "/api/integrations/\(provider.apiSegment)/accounts/\(safeID)",
            method: .delete,
            timeout: 15
        )
    }

    public func logoutWhatsApp(accountID: String) async throws -> String? {
        let safeID = try Self.validatedAccountID(accountID)
        let response = try await run(
            path: "/api/integrations/whatsapp/accounts/\(safeID)/logout",
            method: .post,
            jsonBody: [:],
            timeout: 20
        )
        let result = try? JSONDecoder().decode(WhatsAppLogoutWire.self, from: response.data)
        if result?.remoteUnlinked == false, let err = result?.lastError?.nonEmptyTrimmed {
            return err
        }
        return nil
    }

    public func connectMessagingAccount(provider: MobileIntegrationProvider, accountID: String) async throws -> String? {
        let safeID = try Self.validatedAccountID(accountID)
        let response = try await run(
            path: "/api/integrations/\(provider.apiSegment)/accounts/\(safeID)/connect",
            method: .post,
            jsonBody: [:],
            timeout: 20
        )
        let result = try? JSONDecoder().decode(MessagingTestWire.self, from: response.data)
        return result?.message?.nonEmptyTrimmed
    }

    public func syncMessagingAccount(provider: MobileIntegrationProvider, accountID: String) async throws -> String {
        let safeID = try Self.validatedAccountID(accountID)
        let response = try await run(
            path: "/api/integrations/\(provider.apiSegment)/accounts/\(safeID)/sync",
            method: .post,
            jsonBody: [:],
            timeout: 30
        )
        let result = try? JSONDecoder().decode(MessagingTestWire.self, from: response.data)
        return result?.message?.nonEmptyTrimmed ?? SwarmHubL10n.tr("Sync completed")
    }

    public func setIngestGroups(provider: MobileIntegrationProvider, accountID: String, enabled: Bool) async throws {
        let safeID = try Self.validatedAccountID(accountID)
        _ = try await run(
            path: "/api/integrations/\(provider.apiSegment)/accounts/\(safeID)",
            method: .patch,
            jsonBody: ["ingest_groups": enabled],
            timeout: 15
        )
    }

    public func setWhatsAppSelfChatDrafts(accountID: String, enabled: Bool) async throws {
        let safeID = try Self.validatedAccountID(accountID)
        _ = try await run(
            path: "/api/integrations/whatsapp/accounts/\(safeID)",
            method: .patch,
            jsonBody: ["self_chat_drafts": enabled],
            timeout: 15
        )
    }

    public func setDefaults(
        provider: MobileIntegrationProvider,
        accountID: String,
        defaults: MobileIntegrationDefaults
    ) async throws {
        let safeID = try Self.validatedAccountID(accountID)
        switch defaults {
        case .calendar(let id, let timezone):
            _ = try await run(
                path: "/api/integrations/gcal/accounts/\(safeID)",
                method: .patch,
                jsonBody: ["default_calendar_id": id, "timezone": timezone],
                timeout: 15
            )
        case .drive(let folderID):
            let payload: [String: Any] = ["root_folder_id": folderID ?? NSNull()]
            _ = try await run(
                path: "/api/integrations/gdrive/accounts/\(safeID)",
                method: .patch,
                jsonBody: payload,
                timeout: 15
            )
        }
    }

    public func setBotGrant(
        provider: MobileIntegrationProvider,
        accountID: String,
        botName: String,
        access: MobileIntegrationAccess,
        allowGroups: Bool,
        chatAllowlist: [String]?
    ) async throws {
        let safeID = try Self.validatedAccountID(accountID)
        let wireAccess = provider.wireAccessValue(for: access)
        switch provider {
        case .gmail:
            _ = try await run(
                path: "/api/integrations/gmail/accounts/\(safeID)/grants",
                method: .put,
                jsonBody: ["grants": [["bot_name": botName, "access": wireAccess]]],
                timeout: 15
            )
        case .drive, .calendar:
            _ = try await run(
                path: "/api/integrations/\(provider.apiSegment)/accounts/\(safeID)/grants",
                method: .put,
                jsonBody: ["grants": [botName: wireAccess]],
                timeout: 15
            )
        case .whatsapp:
            _ = try await run(
                path: "/api/integrations/whatsapp/accounts/\(safeID)/grants",
                method: .put,
                jsonBody: ["bot_name": botName, "access": wireAccess, "allow_groups": allowGroups],
                timeout: 15
            )
        case .github:
            // The tier alone: the server keeps the saved repositories.
            try await setGitHubGrant(accountID: safeID, botName: botName, access: access, repos: nil)
        case .telegram, .line, .wechat, .messenger:
            var entry: [String: Any] = [
                "bot_name": botName,
                "access": wireAccess,
                "allow_groups": allowGroups,
            ]
            if let chatAllowlist {
                entry["chat_allowlist"] = chatAllowlist
            }
            _ = try await run(
                path: "/api/integrations/\(provider.apiSegment)/accounts/\(safeID)/grants",
                method: .put,
                jsonBody: entry,
                timeout: 15
            )
        }
    }

    public func setBulkBotGrants(
        provider: MobileIntegrationProvider,
        accountID: String,
        updates: [MobileBulkGrantUpdate]
    ) async throws -> Int {
        guard !updates.isEmpty else { return 0 }
        let safeID = try Self.validatedAccountID(accountID)
        switch provider {
        case .gmail:
            let payload = updates.map { ["bot_name": $0.bot, "access": provider.wireAccessValue(for: $0.access)] }
            _ = try await run(
                path: "/api/integrations/gmail/accounts/\(safeID)/grants",
                method: .put,
                jsonBody: ["grants": payload],
                timeout: 20
            )
            return updates.count
        case .drive, .calendar:
            var map: [String: String] = [:]
            for u in updates { map[u.bot] = provider.wireAccessValue(for: u.access) }
            _ = try await run(
                path: "/api/integrations/\(provider.apiSegment)/accounts/\(safeID)/grants",
                method: .put,
                jsonBody: ["grants": map],
                timeout: 20
            )
            return updates.count
        case .github:
            try await putGitHubGrants(
                accountID: safeID,
                Dictionary(
                    updates.map { ($0.bot, GitHubRequestBody.Grant(access: $0.access.rawValue)) },
                    uniquingKeysWith: { _, last in last }
                )
            )
            return updates.count
        case .telegram, .line, .wechat, .messenger:
            let payload: [[String: Any]] = updates.map { u in
                var item: [String: Any] = [
                    "bot_name": u.bot,
                    "access": provider.wireAccessValue(for: u.access),
                    "allow_groups": u.allowGroups,
                ]
                if let list = u.chatAllowlist { item["chat_allowlist"] = list }
                return item
            }
            _ = try await run(
                path: "/api/integrations/\(provider.apiSegment)/accounts/\(safeID)/grants",
                method: .put,
                jsonBody: ["grants": payload],
                timeout: 25
            )
            return updates.count
        case .whatsapp:
            for u in updates {
                try await setBotGrant(
                    provider: .whatsapp,
                    accountID: safeID,
                    botName: u.bot,
                    access: u.access,
                    allowGroups: u.allowGroups,
                    chatAllowlist: nil
                )
            }
            return updates.count
        }
    }

    // MARK: Private Wire Structs

    private struct SimpleTestWire: Decodable {
        let ok: Bool?
        let error: String?
    }
    private struct GitHubTestWire: Decodable {
        let ok: Bool?
        let lastError: String?
        enum CodingKeys: String, CodingKey {
            case ok
            case lastError = "last_error"
        }
    }
    private struct WhatsAppQRWire: Decodable {
        let status: String?
        let lastError: String?
        enum CodingKeys: String, CodingKey {
            case status
            case lastError = "last_error"
        }
    }
    private struct WhatsAppLogoutWire: Decodable {
        let remoteUnlinked: Bool?
        let lastError: String?
        enum CodingKeys: String, CodingKey {
            case remoteUnlinked = "remote_unlinked"
            case lastError = "last_error"
        }
    }
    private struct MessagingTestWire: Decodable {
        let ok: Bool?
        let message: String?
        let error: String?
    }
    private struct MessengerStatusWire: Decodable {
        let status: String?
        let statusMessage: String?
        let lastError: String?
        enum CodingKeys: String, CodingKey {
            case status
            case statusMessage = "status_message"
            case lastError = "last_error"
        }
    }
}

private extension String {
    var nonEmptyTrimmed: String? {
        let t = trimmingCharacters(in: .whitespacesAndNewlines)
        return t.isEmpty ? nil : t
    }
}
