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

    func accessChoices(for account: IntegrationAccount, current: IntegrationAccess) -> [IntegrationAccess] {
        switch self {
        case .gmail:
            if account.elevatedAccess {
                return [.none, .read, .draftOnly, .sendOnly, .readDraft, .readSend]
            }
            var choices: [IntegrationAccess] = [.none, .read]
            if [.draftOnly, .sendOnly, .readDraft, .readSend].contains(current) {
                choices.append(current)
            }
            return choices
        case .drive, .calendar, .whatsapp:
            return account.elevatedAccess || current == elevatedAccess ? [.none, .read, elevatedAccess] : [.none, .read]
        }
    }
}

enum IntegrationAccess: String, Identifiable, Sendable {
    case none, read
    case draftOnly = "draft_only"
    case sendOnly = "send_only"
    case readDraft = "read_draft"
    case readSend = "read_send"
    case readWrite = "read_write"

    var id: Self { self }

    var title: String {
        switch self {
        case .none: "Off"
        case .read: "Read"
        case .draftOnly: "Draft only"
        case .sendOnly: "Send only"
        case .readDraft: "Read & Draft"
        case .readSend: "Read & Send"
        case .readWrite: "Read & Write"
        }
    }

    func title(for provider: IntegrationProvider) -> String {
        if provider == .gmail, let gmail = HerdrGmail.Access(rawValue: rawValue) {
            return gmail.label
        }
        return title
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
    var defaults: IntegrationDefaults?

    var lastError: String?
    var scopeBadge: String? = nil

    var connectionIssue: String? {
        guard let lastError, !lastError.isEmpty else { return nil }
        return lastError
    }

    var isConnected: Bool { whatsapp?.isConnected ?? (connectionIssue == nil) }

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

enum IntegrationDefaults: Equatable, Sendable {
    case calendar(id: String, timezone: String)
    case drive(folderID: String?)

    init?(calendarID: String, timezone: String) {
        let id = calendarID.trimmingCharacters(in: .whitespacesAndNewlines)
        let zone = timezone.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !id.isEmpty, !zone.isEmpty else { return nil }
        self = .calendar(id: id, timezone: zone)
    }

    init(driveFolderID: String) {
        let id = driveFolderID.trimmingCharacters(in: .whitespacesAndNewlines)
        self = .drive(folderID: id.isEmpty ? nil : id)
    }
}

enum IntegrationOAuthGoal: Equatable {
    case newAccount(existingIDs: Set<String>)
    case elevatedAccess(accountID: String)

    static func connect(_ provider: IntegrationProvider, listing: IntegrationListing) -> Self {
        // Gmail and Drive repair expired accounts in place, preserving their IDs and grants.
        let baseline = provider == .gmail || provider == .drive ? listing.connectedAccounts : listing.accounts
        return .newAccount(existingIDs: Set(baseline.map(\.id)))
    }

    func isComplete(in accounts: [IntegrationAccount]) -> Bool {
        switch self {
        case .newAccount(let existingIDs):
            accounts.contains { $0.isConnected && !existingIDs.contains($0.id) }
        case .elevatedAccess(let accountID):
            accounts.contains { $0.id == accountID && $0.isConnected && $0.elevatedAccess }
        }
    }
}

struct IntegrationDraftDecisions {
    private var awaitingRefresh: Set<String> = []
    private var completed: Set<String> = []

    func canDecide(_ draftID: String) -> Bool {
        !awaitingRefresh.contains(draftID) && !completed.contains(draftID)
    }

    func isCompleted(_ draftID: String) -> Bool { completed.contains(draftID) }

    mutating func recordResult(for draftID: String, succeeded: Bool) {
        if succeeded { completed.insert(draftID) }
        else { awaitingRefresh.insert(draftID) }
    }

    mutating func reconcile() {
        awaitingRefresh.removeAll()
    }
}

struct IntegrationListing: Sendable {
    let ready: Bool
    var bridgeHint: String? = nil
    var oauthMode: String? = nil

    static func googleReady(mode: String?, legacy: Bool) -> Bool {
        guard let mode else { return legacy }
        return mode == "custom" || mode == "broker"
    }

    var vaultReady = true
    var redirectURI: String?
    var bots: [String] = []
    var accounts: [IntegrationAccount]

    var resumableWhatsAppAccount: HerdrWhatsApp.Account? {
        accounts.lazy.compactMap(\.whatsapp).first { !$0.isLoggedOut && !$0.isConnected }
    }

    var connectedAccounts: [IntegrationAccount] { accounts.filter(\.isConnected) }
}

extension HerdrClient {
    func integrationAccounts(_ provider: IntegrationProvider) async throws -> IntegrationListing {
        switch provider {
        case .gmail:
            let listing = try await gmailAccounts()
            return IntegrationListing(ready: IntegrationListing.googleReady(mode: listing.oauthMode, legacy: listing.oauthConfigured),
                                      oauthMode: listing.oauthMode, vaultReady: listing.vaultConfigured,
                                      redirectURI: listing.redirectUri, accounts: listing.accounts.map { account in
                IntegrationAccount(id: account.id, name: account.email, enabled: account.enabled,
                                   updatedMs: account.updatedMs, elevatedAccess: account.canSend,
                                   grants: account.grants.reduce(into: [:]) { grants, grant in
                    grants[grant.botName] = IntegrationAccess(rawValue: grant.access.rawValue)
                }, lastError: account.lastError, scopeBadge: account.scopeBadge)
            })
        case .drive:
            let listing = try await gdriveAccounts()
            return IntegrationListing(ready: IntegrationListing.googleReady(mode: listing.oauthMode, legacy: listing.oauthConfigured),
                                      oauthMode: listing.oauthMode, vaultReady: listing.vaultConfigured,
                                      redirectURI: listing.redirectUri, bots: listing.bots.map(\.name),
                                      accounts: listing.accounts.map { account in
                IntegrationAccount(id: account.id, name: account.email, enabled: account.enabled,
                                   updatedMs: account.updatedMs, elevatedAccess: account.isReadWriteScope,
                                   grants: account.grants.compactMapValues { IntegrationAccess(rawValue: $0.rawValue) },
                                   defaults: .drive(folderID: account.rootFolderId), lastError: account.lastError)
            })
        case .calendar:
            let listing = try await gcalAccounts()
            return IntegrationListing(ready: IntegrationListing.googleReady(mode: listing.oauthMode, legacy: listing.oauthConfigured),
                                      oauthMode: listing.oauthMode, vaultReady: listing.vaultConfigured,
                                      redirectURI: listing.redirectUri, bots: listing.bots.map(\.name),
                                      accounts: listing.accounts.map { account in
                IntegrationAccount(id: account.id, name: account.email, enabled: account.enabled,
                                   updatedMs: account.updatedMs, elevatedAccess: account.scopeKind.allowsWrite,
                                   grants: account.grants.compactMapValues { IntegrationAccess(rawValue: $0) },
                                   defaults: .calendar(id: account.defaultCalendarId, timezone: account.timezone),
                                   lastError: account.lastError)
            })
        case .whatsapp:
            let listing = try await whatsappAccounts()
            return IntegrationListing(ready: listing.bridgeReady, bridgeHint: listing.bridgeHint, bots: listing.bots,
                                      accounts: listing.accounts.map(IntegrationAccount.init(whatsapp:)))
        }
    }

    func integrationConnectionStatus() async -> Bool? {
        await withTaskGroup(of: Bool?.self) { group in
            for provider in IntegrationProvider.allCases {
                group.addTask {
                    guard let listing = try? await self.integrationAccounts(provider) else { return nil }
                    return !listing.connectedAccounts.isEmpty
                }
            }

            var allSucceeded = true
            for await connected in group {
                if connected == true {
                    group.cancelAll()
                    return true
                }
                if connected == nil { allSucceeded = false }
            }
            return allSucceeded ? false : nil
        }
    }

    func integrationOAuthURL(_ provider: IntegrationProvider, elevated: Bool, driveFolderID: String?) async throws -> URL {
        let address: String
        switch provider {
        case .gmail:
            return try await gmailOAuthStart(label: "", send: elevated)
        case .drive:
            address = try await gdriveOAuthStart(label: "", write: elevated, rootFolderId: driveFolderID).url
        case .calendar:
            address = try await gcalStartOAuth(label: "", write: elevated).url
        case .whatsapp:
            throw Failure.invalidURL
        }
        guard let url = URL(string: address) else { throw Failure.invalidURL }
        return url
    }

    func decideIntegrationDraft(_ draftID: String, action: HerdrWhatsApp.DraftAction) async -> (
        decision: Result<HerdrWhatsApp.OutboundDraft, Error>,
        listing: Result<IntegrationListing, Error>
    ) {
        let decision: Result<HerdrWhatsApp.OutboundDraft, Error>
        do {
            switch action {
            case .approve:
                decision = .success(try await whatsappApproveDraft(draftId: draftID))
            case .reject, .dismiss:
                decision = .success(try await whatsappRejectDraft(draftId: draftID, dismissApproved: action == .dismiss))
            }
        } catch {
            decision = .failure(error)
        }

        // The broker may have processed the decision before the response was lost.
        do { return (decision, .success(try await integrationAccounts(.whatsapp))) }
        catch { return (decision, .failure(error)) }
    }

    func setIntegrationDefaults(_ defaults: IntegrationDefaults, id: String) async throws {
        switch defaults {
        case .calendar(let calendarID, let timezone):
            _ = try await gcalUpdateAccount(id: id, defaultCalendarId: calendarID, timezone: timezone)
        case .drive(let folderID):
            _ = try await gdriveUpdate(id: id, label: nil, rootFolderId: .some(folderID))
        }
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
        case .whatsapp: _ = try await whatsappDisconnect(accountId: id)
        }
    }
}
