import Foundation

enum IntegrationProvider: String, CaseIterable, Identifiable, Sendable {
    case gmail, drive, calendar, whatsapp, telegram, line, wechat

    var id: Self { self }

    var name: String {
        switch self {
        case .gmail: "Gmail"
        case .drive: "Google Drive"
        case .calendar: "Google Calendar"
        case .whatsapp: "WhatsApp"
        case .telegram: "Telegram"
        case .line: "LINE"
        case .wechat: "WeChat"
        }
    }

    var summary: String {
        switch self {
        case .gmail: "Read and draft emails"
        case .drive: "Search and save files"
        case .calendar: "Check availability and events"
        case .whatsapp: "Read chats, draft, or send messages"
        case .telegram: "Connect bots or personal accounts"
        case .line: "Connect Official API or personal accounts"
        case .wechat: "Connect WeCom, Official, or personal accounts"
        }
    }

    var elevatedAccess: IntegrationAccess {
        switch self {
        case .gmail: .readDraft
        case .drive, .calendar: .readWrite
        case .whatsapp, .telegram, .line, .wechat: .readSend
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
        case .drive, .calendar:
            return account.elevatedAccess || current == elevatedAccess ? [.none, .read, elevatedAccess] : [.none, .read]
        case .whatsapp, .telegram, .line, .wechat:
            return [.none, .read, .readDraft, .readSend, .sendOnly]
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
        if provider == .whatsapp, let whatsapp = HerdrWhatsApp.Access(rawValue: rawValue) {
            return whatsapp.title
        }
        if provider == .telegram, let telegram = HerdrTelegram.AccessLevel(integrationAccess: self) {
            return telegram.title
        }
        if provider == .line, let line = HerdrLine.AccessLevel(integrationAccess: self) {
            return line.title
        }
        if provider == .wechat, let wechat = HerdrWeChat.AccessLevel(integrationAccess: self) {
            return wechat.title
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
    var telegram: HerdrTelegram.Account? = nil
    var line: HerdrLine.Account? = nil
    var wechat: HerdrWeChat.Account? = nil
    var defaults: IntegrationDefaults?

    var lastError: String?
    var scopeBadge: String? = nil

    var connectionIssue: String? {
        guard let lastError, !lastError.isEmpty else { return nil }
        return lastError
    }

    var isConnected: Bool { whatsapp?.isConnected ?? telegram?.isConnected ?? line?.isConnected ?? wechat?.isConnected ?? (connectionIssue == nil) }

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

    init(telegram account: HerdrTelegram.Account) {
        self.init(id: account.id, name: account.displayName, enabled: account.enabled,
                  updatedMs: account.updatedMs, elevatedAccess: true,
                  grants: account.grants.reduce(into: [:]) { grants, grant in
            grants[grant.botName] = grant.access.integrationAccess
        }, telegram: account, lastError: account.lastError)
    }

    init(line account: HerdrLine.Account) {
        self.init(id: account.id, name: account.resolvedName, enabled: account.enabled,
                  updatedMs: account.updatedMs, elevatedAccess: true,
                  grants: account.grants.reduce(into: [:]) { grants, grant in
            grants[grant.botName] = grant.access.integrationAccess
        }, line: account, lastError: account.lastError)
    }

    init(wechat account: HerdrWeChat.Account) {
        self.init(id: account.id, name: account.resolvedName, enabled: account.enabled,
                  updatedMs: account.updatedMs, elevatedAccess: true,
                  grants: account.grants.reduce(into: [:]) { grants, grant in
            grants[grant.botName] = grant.access.integrationAccess
        }, wechat: account, lastError: account.lastError)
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
    var botApiReady = true
    var mtprotoReady = false
    var mtprotoHint: String? = nil
    var lineMessagingApiReady = true
    var lineBridgeReady = false
    var wechatWecomReady = true
    var wechatOfficialAccountReady = true
    var wechatBridgeReady = false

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
        case .telegram:
            let listing = try await telegramAccounts()
            return IntegrationListing(ready: listing.botApiReady || listing.mtprotoReady,
                                      vaultReady: listing.vaultConfigured,
                                      bots: listing.bots,
                                      accounts: listing.accounts.map(IntegrationAccount.init(telegram:)),
                                      botApiReady: listing.botApiReady,
                                      mtprotoReady: listing.mtprotoReady,
                                      mtprotoHint: listing.mtprotoHint)
        case .line:
            let listing = try await lineAccounts()
            return IntegrationListing(ready: listing.messagingApiReady || listing.bridgeReady,
                                      bridgeHint: listing.bridgeHint,
                                      vaultReady: listing.vaultConfigured,
                                      bots: listing.bots,
                                      accounts: listing.accounts.map(IntegrationAccount.init(line:)),
                                      lineMessagingApiReady: listing.messagingApiReady,
                                      lineBridgeReady: listing.bridgeReady)
        case .wechat:
            let listing = try await wechatAccounts()
            return IntegrationListing(ready: listing.wecomReady || listing.officialAccountReady || listing.bridgeReady,
                                      bridgeHint: listing.bridgeHint,
                                      vaultReady: listing.vaultConfigured,
                                      bots: listing.bots,
                                      accounts: listing.accounts.map(IntegrationAccount.init(wechat:)),
                                      wechatWecomReady: listing.wecomReady,
                                      wechatOfficialAccountReady: listing.officialAccountReady,
                                      wechatBridgeReady: listing.bridgeReady)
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
        case .whatsapp, .telegram, .line, .wechat:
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

    func decideTelegramDraft(_ draftID: String, action: HerdrTelegram.DraftAction) async -> (
        decision: Result<HerdrTelegram.OutboundDraft, Error>,
        listing: Result<IntegrationListing, Error>
    ) {
        let decision: Result<HerdrTelegram.OutboundDraft, Error>
        do {
            switch action {
            case .approve:
                decision = .success(try await telegramApproveDraft(draftId: draftID))
            case .reject, .dismiss:
                decision = .success(try await telegramRejectDraft(draftId: draftID, dismissApproved: action == .dismiss))
            }
        } catch {
            decision = .failure(error)
        }

        do { return (decision, .success(try await integrationAccounts(.telegram))) }
        catch { return (decision, .failure(error)) }
    }

    func decideLineDraft(_ draftID: String, action: HerdrLine.DraftAction) async -> (
        decision: Result<HerdrLine.OutboundDraft, Error>,
        listing: Result<IntegrationListing, Error>
    ) {
        let decision: Result<HerdrLine.OutboundDraft, Error>
        do {
            switch action {
            case .approve:
                decision = .success(try await lineApproveDraft(draftId: draftID))
            case .reject, .dismiss:
                decision = .success(try await lineRejectDraft(draftId: draftID, dismissApproved: action == .dismiss))
            }
        } catch {
            decision = .failure(error)
        }

        do { return (decision, .success(try await integrationAccounts(.line))) }
        catch { return (decision, .failure(error)) }
    }

    func decideWeChatDraft(_ draftID: String, action: HerdrWeChat.DraftAction) async -> (
        decision: Result<HerdrWeChat.OutboundDraft, Error>,
        listing: Result<IntegrationListing, Error>
    ) {
        let decision: Result<HerdrWeChat.OutboundDraft, Error>
        do {
            switch action {
            case .approve:
                decision = .success(try await wechatApproveDraft(draftId: draftID))
            case .reject, .dismiss:
                decision = .success(try await wechatRejectDraft(draftId: draftID, dismissApproved: action == .dismiss))
            }
        } catch {
            decision = .failure(error)
        }

        do { return (decision, .success(try await integrationAccounts(.wechat))) }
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
        case .telegram: _ = try await telegramUpdateAccount(accountId: id, .init(enabled: enabled))
        case .line: _ = try await lineUpdateAccount(accountId: id, .init(enabled: enabled))
        case .wechat: _ = try await wechatUpdateAccount(accountId: id, .init(enabled: enabled))
        }
    }

    func setIntegrationGrant(_ provider: IntegrationProvider, id: String, bot: String,
                             access: IntegrationAccess, allowGroups: Bool,
                             chatAllowlist: [String]? = nil) async throws {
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
        case .telegram:
            guard let access = HerdrTelegram.AccessLevel(integrationAccess: access) else { return }
            _ = try await telegramSetGrant(
                accountId: id,
                botName: bot,
                access: access,
                allowGroups: allowGroups,
                chatAllowlist: chatAllowlist
            )
        case .line:
            guard let access = HerdrLine.AccessLevel(integrationAccess: access) else { return }
            _ = try await lineSetGrant(
                accountId: id,
                botName: bot,
                access: access,
                allowGroups: allowGroups,
                chatAllowlist: chatAllowlist
            )
        case .wechat:
            guard let access = HerdrWeChat.AccessLevel(integrationAccess: access) else { return }
            _ = try await wechatSetGrant(
                accountId: id,
                botName: bot,
                access: access,
                allowGroups: allowGroups,
                chatAllowlist: chatAllowlist
            )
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
        case .telegram:
            let result = try await telegramTestAccount(accountId: id)
            return result.summaryMessage
        case .line:
            let result = try await lineTestAccount(accountId: id)
            return result.summaryMessage
        case .wechat:
            let result = try await wechatTestAccount(accountId: id)
            return result.summaryMessage
        }
    }

    func disconnectIntegration(_ provider: IntegrationProvider, id: String) async throws {
        switch provider {
        case .gmail: try await gmailDeleteAccount(id: id)
        case .drive: _ = try await gdriveDelete(id: id)
        case .calendar: _ = try await gcalDeleteAccount(id: id)
        case .whatsapp: _ = try await whatsappDisconnect(accountId: id)
        case .telegram: _ = try await telegramDisconnect(accountId: id)
        case .line: _ = try await lineDisconnect(accountId: id)
        case .wechat: _ = try await wechatDisconnect(accountId: id)
        }
    }
}
