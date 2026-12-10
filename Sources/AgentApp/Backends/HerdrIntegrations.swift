import Foundation

enum IntegrationProvider: String, CaseIterable, Identifiable, Sendable {
    case gmail, drive, calendar, whatsapp

    var id: Self { self }

    var name: String {
        switch self {
        case .gmail: "Gmail"
        case .drive: "Google Drive"
        case .calendar: "Google Calendar"
        case .whatsapp: "WhatsApp"
        }
    }

    var summary: String {
        switch self {
        case .gmail: "Read and draft emails"
        case .drive: "Search and save files"
        case .calendar: "Check availability and events"
        case .whatsapp: "Read chats and approve replies"
        }
    }

    var elevatedAccess: IntegrationAccess {
        switch self {
        case .gmail, .whatsapp: .readDraft
        case .drive, .calendar: .readWrite
        }
    }
}

enum IntegrationAccess: String, Identifiable, Sendable {
    case none, read
    case readDraft = "read_draft"
    case readWrite = "read_write"

    var id: Self { self }

    var title: String {
        switch self {
        case .none: "Off"
        case .read: "Read"
        case .readDraft: "Read & Draft"
        case .readWrite: "Read & Write"
        }
    }
}

struct IntegrationAccount: Identifiable, Sendable {
    let id: String
    let name: String
    let enabled: Bool
    let updatedMs: Int64
    let elevatedAccess: Bool
    let grants: [String: IntegrationAccess]
    var whatsapp: HerdrWhatsApp.Account?

    var isConnected: Bool { whatsapp?.isConnected ?? true }

    func access(for bot: String) -> IntegrationAccess {
        grants.first { $0.key.caseInsensitiveCompare(bot) == .orderedSame }?.value ?? .none
    }
}

extension IntegrationAccount {
    init(whatsapp account: HerdrWhatsApp.Account) {
        self.init(id: account.id, name: account.phoneNumber ?? account.label, enabled: account.enabled,
                  updatedMs: account.updatedMs, elevatedAccess: true,
                  grants: account.grants.reduce(into: [:]) { grants, grant in
            grants[grant.botName] = IntegrationAccess(rawValue: grant.access.rawValue)
        }, whatsapp: account)
    }
}

struct IntegrationListing: Sendable {
    let ready: Bool
    var vaultReady = true
    var redirectURI: String?
    var bots: [String] = []
    var accounts: [IntegrationAccount]

    var connectedAccounts: [IntegrationAccount] { accounts.filter(\.isConnected) }
}

extension HerdrClient {
    func integrationAccounts(_ provider: IntegrationProvider) async throws -> IntegrationListing {
        switch provider {
        case .gmail:
            let listing = try await gmailAccounts()
            return IntegrationListing(ready: listing.oauthConfigured, vaultReady: listing.vaultConfigured,
                                      redirectURI: listing.redirectUri, accounts: listing.accounts.map { account in
                IntegrationAccount(id: account.id, name: account.email, enabled: account.enabled,
                                   updatedMs: account.updatedMs, elevatedAccess: account.canSend,
                                   grants: account.grants.reduce(into: [:]) { grants, grant in
                    grants[grant.botName] = IntegrationAccess(rawValue: grant.access.rawValue)
                })
            })
        case .drive:
            let listing = try await gdriveAccounts()
            return IntegrationListing(ready: listing.oauthConfigured, vaultReady: listing.vaultConfigured,
                                      redirectURI: listing.redirectUri, bots: listing.bots.map(\.name),
                                      accounts: listing.accounts.map { account in
                IntegrationAccount(id: account.id, name: account.email, enabled: account.enabled,
                                   updatedMs: account.updatedMs, elevatedAccess: account.isReadWriteScope,
                                   grants: account.grants.compactMapValues { IntegrationAccess(rawValue: $0.rawValue) })
            })
        case .calendar:
            let listing = try await gcalAccounts()
            return IntegrationListing(ready: listing.oauthConfigured, vaultReady: listing.vaultConfigured,
                                      redirectURI: listing.redirectUri, bots: listing.bots.map(\.name),
                                      accounts: listing.accounts.map { account in
                IntegrationAccount(id: account.id, name: account.email, enabled: account.enabled,
                                   updatedMs: account.updatedMs, elevatedAccess: account.scopeKind.allowsWrite,
                                   grants: account.grants.compactMapValues { IntegrationAccess(rawValue: $0) })
            })
        case .whatsapp:
            let listing = try await whatsappAccounts()
            return IntegrationListing(ready: listing.bridgeReady, bots: listing.bots,
                                      accounts: listing.accounts.map(IntegrationAccount.init(whatsapp:)))
        }
    }

    func integrationOAuthURL(_ provider: IntegrationProvider, elevated: Bool) async throws -> URL {
        let address: String
        switch provider {
        case .gmail:
            return try await gmailOAuthStart(label: "", send: elevated)
        case .drive:
            address = try await gdriveOAuthStart(label: "", write: elevated, rootFolderId: nil).url
        case .calendar:
            address = try await gcalStartOAuth(label: "", write: elevated).url
        case .whatsapp:
            throw Failure.invalidURL
        }
        guard let url = URL(string: address) else { throw Failure.invalidURL }
        return url
    }

    func setIntegrationEnabled(_ provider: IntegrationProvider, id: String, enabled: Bool) async throws {
        switch provider {
        case .gmail: _ = try await gmailToggleAccount(id: id, enabled: enabled)
        case .drive: _ = try await gdriveToggle(id: id, enabled: enabled)
        case .calendar: _ = try await gcalToggleAccount(id: id, enabled: enabled)
        case .whatsapp: _ = try await whatsappUpdateAccount(accountId: id, enabled: enabled)
        }
    }

    func setIntegrationGrant(_ provider: IntegrationProvider, id: String, bot: String,
                             access: IntegrationAccess, allowGroups: Bool) async throws {
        let value = access.rawValue
        switch provider {
        case .gmail:
            guard let access = HerdrGmail.Access(rawValue: value) else { return }
            _ = try await gmailUpdateGrants(accountId: id, grants: [(bot, access)])
        case .drive:
            guard let access = GDriveAccess(rawValue: value) else { return }
            _ = try await gdriveUpdateGrants(id: id, grants: [bot: access])
        case .calendar:
            guard let access = GcalAccess(rawValue: value) else { return }
            _ = try await gcalUpdateGrants(id: id, grants: [bot: access])
        case .whatsapp:
            guard let access = HerdrWhatsApp.Access(rawValue: value) else { return }
            _ = try await whatsappSetGrant(accountId: id, botName: bot, access: access, allowGroups: allowGroups)
        }
    }

    func testIntegration(_ provider: IntegrationProvider, id: String) async throws -> String {
        switch provider {
        case .gmail:
            let result = try await gmailTestAccount(id: id)
            return result.ok ? "Connection verified" : result.error ?? "Connection test failed"
        case .drive:
            let result = try await gdriveTest(id: id)
            return result.ok ? "Connection verified" : result.error ?? "Connection test failed"
        case .calendar:
            let result = try await gcalTestAccount(id: id)
            return result.ok ? "Connection verified" : result.error ?? "Connection test failed"
        case .whatsapp:
            let result = try await whatsappQR(accountId: id)
            return result.status == "connected" ? "Linked device is online" : "Linked device is offline"
        }
    }

    func disconnectIntegration(_ provider: IntegrationProvider, id: String) async throws {
        switch provider {
        case .gmail: try await gmailDeleteAccount(id: id)
        case .drive: _ = try await gdriveDelete(id: id)
        case .calendar: _ = try await gcalDeleteAccount(id: id)
        case .whatsapp: _ = try await whatsappLogout(accountId: id)
        }
    }
}
