import Foundation
import SwarmHubCore

enum IntegrationProvider: String, CaseIterable, Identifiable, Sendable {
    case gmail, drive, calendar, whatsapp, telegram, line, wechat, messenger, github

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
        case .messenger: "Facebook Messenger"
        case .github: "GitHub"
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
        case .messenger: "Personal chats via Browser Box"
        case .github: SwarmHubL10n.tr(MobileIntegrationProvider.github.summaryKey)
        }
    }

    /// Shown while the person finishes signing in somewhere else.
    var waitingText: String {
        switch self {
        case .gmail, .drive, .calendar: "Waiting for Google authorization"
        case .github: SwarmHubL10n.tr("Waiting for GitHub…")
        case .whatsapp, .telegram, .line, .wechat, .messenger: "Pairing"
        }
    }

    var elevatedAccess: IntegrationAccess {
        switch self {
        case .gmail: .readDraft
        case .drive, .calendar: .readWrite
        case .whatsapp, .telegram, .line, .wechat, .messenger: .readSend
        case .github: .write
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
        case .whatsapp, .telegram, .line, .wechat, .messenger:
            return [.none, .read, .readDraft, .readSend, .sendOnly]
        case .github:
            return [.none, .read, .comment, .write]
        }
    }

    func bulkAccessChoices(for account: IntegrationAccount) -> [IntegrationAccess] {
        accessChoices(for: account, current: .none)
    }
}

enum IntegrationAccess: String, Identifiable, Sendable {
    case none, read
    case draftOnly = "draft_only"
    case sendOnly = "send_only"
    case readDraft = "read_draft"
    case readSend = "read_send"
    case readWrite = "read_write"
    /// GitHub. A person approves everything a bot posts there.
    case comment, write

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
        case .comment: SwarmHubL10n.tr("Comment")
        case .write: SwarmHubL10n.tr("Write")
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
        if provider == .messenger, let messenger = HerdrMessenger.AccessLevel(integrationAccess: self) {
            return messenger.title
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
    var messenger: HerdrMessenger.Account? = nil
    var github: MobileIntegrationAccount? = nil
    var defaults: IntegrationDefaults?

    var lastError: String?
    var scopeBadge: String? = nil
    var lastSyncMs: Int64? = nil
    var label: String? = nil
    /// Owner, policy and contact requests of a WhatsApp number.
    var whatsappNumber: WhatsAppAccount? = nil

    var isGoogle: Bool {
        whatsapp == nil && telegram == nil && line == nil && wechat == nil && messenger == nil && github == nil
    }

    var connectionIssue: String? {
        if let lastError, !lastError.isEmpty { return lastError }
        if let github {
            switch github.state {
            case .needsRepositories:
                return SwarmHubL10n.tr("Signed in. Now choose which repositories SwarmHub may see on GitHub.")
            case .needsReconnect: return SwarmHubL10n.tr("Needs reconnect")
            case .connected, .off, .pairing, .error: return nil
            }
        }
        if let messenger, messenger.requiresTakeControl {
            return messenger.takeControlHint
        }
        if let whatsapp, whatsapp.needsRelink {
            return whatsapp.lastError ?? whatsapp.statusLabel
        }
        return nil
    }

    var isConnected: Bool { github.map { $0.state == .connected || $0.state == .off } ?? whatsapp?.isConnected ?? telegram?.isConnected ?? line?.isConnected ?? wechat?.isConnected ?? messenger?.isConnected ?? (connectionIssue == nil) }

    func access(for bot: String) -> IntegrationAccess {
        grants.first { $0.key.caseInsensitiveCompare(bot) == .orderedSame }?.value ?? .none
    }

    var ingestsGroups: Bool {
        whatsapp?.ingestGroups == true
            || telegram?.ingestGroups == true
            || line?.ingestGroups == true
            || wechat?.ingestGroups == true
            || messenger?.ingestGroups == true
    }

    func allowGroups(for bot: String) -> Bool {
        whatsapp?.grant(for: bot).allowGroups
            ?? telegram?.grant(for: bot).allowGroups
            ?? line?.grant(for: bot).allowGroups
            ?? wechat?.grant(for: bot).allowGroups
            ?? messenger?.grant(for: bot).allowGroups
            ?? false
    }

    func chatAllowlist(for bot: String) -> [String]? {
        telegram.flatMap { tg in
            let list = tg.grant(for: bot).chatAllowlist
            return list.isEmpty ? nil : list
        } ?? line.flatMap { line in
            let list = line.grant(for: bot).chatAllowlist
            return list.isEmpty ? nil : list
        } ?? wechat.flatMap { wechat in
            let list = wechat.grant(for: bot).chatAllowlist
            return list.isEmpty ? nil : list
        } ?? messenger.flatMap { messenger in
            let list = messenger.grant(for: bot).chatAllowlist
            return list.isEmpty ? nil : list
        }
    }
}

struct IntegrationBulkGrantUpdate: Equatable, Sendable {
    let bot: String
    let access: IntegrationAccess
    let allowGroups: Bool
    let chatAllowlist: [String]?
}

struct IntegrationBulkGrantResult: Equatable, Sendable {
    let updated: Int
    let failedBots: [String]
    let firstError: String?

    var hasFailures: Bool { !failedBots.isEmpty }

    var summaryMessage: String? {
        guard !failedBots.isEmpty else { return nil }
        let total = updated + failedBots.count
        let sample = failedBots.prefix(3).joined(separator: ", ")
        let suffix = failedBots.count > 3 ? " and \(failedBots.count - 3) more" : ""
        let detail = firstError.map { " (\($0))" } ?? ""
        return "Updated \(updated) of \(total) bots. Failed for \(sample)\(suffix)\(detail)."
    }
}

enum IntegrationBulkGrantPlan {
    static func filterBots(_ bots: [String], query: String) -> [String] {
        let trimmed = query.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else { return bots }
        return bots.filter { $0.localizedCaseInsensitiveContains(trimmed) }
    }

    /// Plans bulk access changes for `bots`, skipping bots that already have `access`
    /// and preserving each bot's existing `allowGroups` and `chatAllowlist`.
    static func setAccess(
        _ access: IntegrationAccess,
        for bots: [String],
        in account: IntegrationAccount
    ) -> [IntegrationBulkGrantUpdate] {
        bots.compactMap { bot in
            guard account.access(for: bot) != access else { return nil }
            return IntegrationBulkGrantUpdate(
                bot: bot,
                access: access,
                allowGroups: account.allowGroups(for: bot),
                chatAllowlist: account.chatAllowlist(for: bot)
            )
        }
    }

    /// Plans bulk group-chat toggle changes for granted bots (`access != .none`),
    /// preserving each bot's existing `access` and `chatAllowlist`.
    static func setAllowGroups(
        _ allowGroups: Bool,
        for bots: [String],
        in account: IntegrationAccount
    ) -> [IntegrationBulkGrantUpdate] {
        bots.compactMap { bot in
            let currentAccess = account.access(for: bot)
            guard currentAccess != .none, account.allowGroups(for: bot) != allowGroups else { return nil }
            return IntegrationBulkGrantUpdate(
                bot: bot,
                access: currentAccess,
                allowGroups: allowGroups,
                chatAllowlist: account.chatAllowlist(for: bot)
            )
        }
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

    init(messenger account: HerdrMessenger.Account) {
        self.init(id: account.id, name: account.resolvedName, enabled: account.enabled,
                  updatedMs: account.updatedMs, elevatedAccess: true,
                  grants: account.grants.reduce(into: [:]) { grants, grant in
            grants[grant.botName] = grant.access.integrationAccess
        }, messenger: account, lastError: account.lastError)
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

enum BotAccessFilter: String, CaseIterable, Identifiable, Sendable {
    case all, granted, noAccess

    var id: Self { self }
}

struct BotGrantOverviewItem: Identifiable, Equatable, Sendable {
    let provider: IntegrationProvider
    let accountID: String
    let accountName: String
    let access: IntegrationAccess
    let allowGroups: Bool
    let needsAttention: Bool

    var id: String { "\(provider.rawValue):\(accountID)" }
}

enum IntegrationBotAccessPlan {
    /// Sorts bots with granted bots first (alphabetically), then bots without access (alphabetically).
    static func sortedBots(_ bots: [String], in account: IntegrationAccount) -> [String] {
        bots.sorted { lhs, rhs in
            let lhsGranted = account.access(for: lhs) != .none
            let rhsGranted = account.access(for: rhs) != .none
            if lhsGranted != rhsGranted { return lhsGranted }
            return lhs.localizedCaseInsensitiveCompare(rhs) == .orderedAscending
        }
    }

    /// Filters bots by segmented filter and search query, always preserving granted-first alphabetical order.
    static func filteredBots(
        _ bots: [String],
        in account: IntegrationAccount,
        filter: BotAccessFilter,
        query: String
    ) -> [String] {
        let matchingFilter = bots.filter { bot in
            let isGranted = account.access(for: bot) != .none
            switch filter {
            case .all: return true
            case .granted: return isGranted
            case .noAccess: return !isGranted
            }
        }
        let matchingQuery = IntegrationBulkGrantPlan.filterBots(matchingFilter, query: query)
        return sortedBots(matchingQuery, in: account)
    }

    static func counts(for bots: [String], in account: IntegrationAccount) -> (total: Int, granted: Int, noAccess: Int) {
        let granted = bots.reduce(into: 0) { count, bot in
            if account.access(for: bot) != .none { count += 1 }
        }
        return (total: bots.count, granted: granted, noAccess: bots.count - granted)
    }

    static func grantedEntries(for bots: [String], in account: IntegrationAccount) -> [(bot: String, access: IntegrationAccess)] {
        bots.compactMap { bot in
            let access = account.access(for: bot)
            return access == .none ? nil : (bot: bot, access: access)
        }
        .sorted { $0.bot.localizedCaseInsensitiveCompare($1.bot) == .orderedAscending }
    }

    /// Plans a safe "Grant read" update affecting only bots currently at `.none` (never downgrading higher grants).
    static func grantReadToUngranted(for bots: [String], in account: IntegrationAccount) -> [IntegrationBulkGrantUpdate] {
        bots.compactMap { bot in
            guard account.access(for: bot) == .none,
                  !account.asksForRepositories(bot: bot, access: .read) else { return nil }
            return IntegrationBulkGrantUpdate(
                bot: bot,
                access: .read,
                allowGroups: account.allowGroups(for: bot),
                chatAllowlist: account.chatAllowlist(for: bot)
            )
        }
    }

    /// Collects all active integration grants for a single bot across loaded provider listings.
    static func grants(
        for bot: String,
        in listings: [IntegrationProvider: IntegrationListing]
    ) -> [BotGrantOverviewItem] {
        var items: [BotGrantOverviewItem] = []
        for provider in IntegrationProvider.allCases {
            guard let accounts = listings[provider]?.accounts else { continue }
            for account in accounts {
                let access = account.access(for: bot)
                guard access != .none else { continue }
                items.append(BotGrantOverviewItem(
                    provider: provider,
                    accountID: account.id,
                    accountName: account.name,
                    access: access,
                    allowGroups: account.allowGroups(for: bot),
                    needsAttention: account.connectionIssue != nil
                ))
            }
        }
        return items
    }
}

enum IntegrationOAuthGoal: Equatable {
    case newAccount(existingIDs: Set<String>)
    case elevatedAccess(accountID: String)
    case reconnect(accountID: String, previousUpdatedMs: Int64, wasDisconnected: Bool, requireElevated: Bool)

    static func connect(_ provider: IntegrationProvider, listing: IntegrationListing) -> Self {
        // Gmail, Drive, and Calendar repair expired accounts in place, preserving their IDs and grants.
        let baseline = provider == .gmail || provider == .drive || provider == .calendar
            ? listing.connectedAccounts : listing.accounts
        return .newAccount(existingIDs: Set(baseline.map(\.id)))
    }

    static func reconnect(account: IntegrationAccount, requireElevated: Bool) -> Self {
        .reconnect(
            accountID: account.id,
            previousUpdatedMs: account.updatedMs,
            wasDisconnected: !account.isConnected,
            requireElevated: requireElevated
        )
    }

    func isComplete(in accounts: [IntegrationAccount]) -> Bool {
        switch self {
        case .newAccount(let existingIDs):
            accounts.contains { $0.isConnected && !existingIDs.contains($0.id) }
        case .elevatedAccess(let accountID):
            accounts.contains { $0.id == accountID && $0.isConnected && $0.elevatedAccess }
        case .reconnect(let accountID, let previousUpdatedMs, let wasDisconnected, let requireElevated):
            accounts.contains { account in
                guard account.id == accountID, account.isConnected else { return false }
                if requireElevated && !account.elevatedAccess { return false }
                return wasDisconnected || account.updatedMs > previousUpdatedMs
            }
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
    var messengerBridgeReady = false
    var gitHubAppReady = false
    var gitHubInstallURL: URL? = nil

    var resumableWhatsAppAccount: HerdrWhatsApp.Account? {
        accounts.lazy.compactMap(\.whatsapp).first { !$0.isLoggedOut && !$0.isConnected }
    }

    var whatsappNumbers: [WhatsAppAccount] { accounts.compactMap(\.whatsappNumber) }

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
                }, lastError: account.lastError, scopeBadge: account.scopeBadge, lastSyncMs: account.lastSyncMs,
                   label: account.label.isEmpty ? nil : account.label)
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
                                   defaults: .drive(folderID: account.rootFolderId), lastError: account.lastError,
                                   scopeBadge: account.scopeBadgeLabel, lastSyncMs: account.lastSyncMs,
                                   label: account.label.isEmpty ? nil : account.label)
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
                                   lastError: account.lastError, scopeBadge: account.scopeKind.label,
                                   lastSyncMs: account.lastSyncMs,
                                   label: account.label.isEmpty ? nil : account.label)
            })
        case .whatsapp:
            let (listing, numbers) = try await whatsappAccounts()
            return IntegrationListing(ready: listing.bridgeReady, bridgeHint: listing.bridgeHint, bots: listing.bots,
                                      accounts: listing.accounts.map { account in
                var entry = IntegrationAccount(whatsapp: account)
                entry.whatsappNumber = numbers[account.id]
                return entry
            })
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
        case .messenger:
            let listing = try await messengerAccounts()
            return IntegrationListing(ready: listing.bridgeReady,
                                      bridgeHint: listing.bridgeHint,
                                      bots: listing.bots,
                                      accounts: listing.accounts.map(IntegrationAccount.init(messenger:)),
                                      messengerBridgeReady: listing.bridgeReady)
        case .github:
            return IntegrationListing(github: try await github.listAccounts(provider: .github))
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

    func integrationOAuthURL(
        _ provider: IntegrationProvider,
        elevated: Bool,
        driveFolderID: String?,
        accountID: String? = nil,
        loginHint: String? = nil
    ) async throws -> URL {
        let address: String
        switch provider {
        case .gmail:
            return try await gmailOAuthStart(label: "", send: elevated, accountID: accountID, loginHint: loginHint)
        case .drive:
            address = try await gdriveOAuthStart(label: "", write: elevated, rootFolderId: driveFolderID, accountID: accountID, loginHint: loginHint).url
        case .calendar:
            address = try await gcalStartOAuth(label: "", write: elevated, accountID: accountID, loginHint: loginHint).url
        case .whatsapp, .telegram, .line, .wechat, .messenger, .github:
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

    func decideMessengerDraft(_ draftID: String, action: HerdrMessenger.DraftAction) async -> (
        decision: Result<HerdrMessenger.OutboundDraft, Error>,
        listing: Result<IntegrationListing, Error>
    ) {
        let decision: Result<HerdrMessenger.OutboundDraft, Error>
        do {
            switch action {
            case .approve:
                decision = .success(try await messengerApproveDraft(draftId: draftID))
            case .reject:
                decision = .success(try await messengerRejectDraft(draftId: draftID))
            case .dismiss:
                decision = .success(try await messengerDismissDraft(draftId: draftID))
            }
        } catch {
            decision = .failure(error)
        }

        do { return (decision, .success(try await integrationAccounts(.messenger))) }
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
        case .messenger: _ = try await messengerUpdateAccount(accountId: id, .init(enabled: enabled))
        case .github: try await github.setEnabled(provider: .github, accountID: id, enabled: enabled)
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
        case .github:
            // The tier alone: the server keeps the saved repositories.
            try await github.setGitHubGrant(accountID: id, botName: bot, access: access.shared, repos: nil)
        case .messenger:
            guard let access = HerdrMessenger.AccessLevel(integrationAccess: access) else { return }
            _ = try await messengerSetGrant(
                accountId: id,
                botName: bot,
                access: access,
                allowGroups: allowGroups,
                chatAllowlist: chatAllowlist
            )
        }
    }

    func setIntegrationGrantsBulk(
        _ provider: IntegrationProvider,
        id: String,
        updates: [IntegrationBulkGrantUpdate]
    ) async throws -> IntegrationBulkGrantResult {
        guard !updates.isEmpty else {
            return IntegrationBulkGrantResult(updated: 0, failedBots: [], firstError: nil)
        }
        switch provider {
        case .gmail:
            let payload: [(botName: String, access: HerdrGmail.Access)] = updates.compactMap { update in
                guard let access = HerdrGmail.Access(rawValue: update.access.rawValue) else { return nil }
                return (botName: update.bot, access: access)
            }
            guard !payload.isEmpty else {
                return IntegrationBulkGrantResult(updated: 0, failedBots: [], firstError: nil)
            }
            _ = try await gmailUpdateGrants(accountId: id, grants: payload)
            return IntegrationBulkGrantResult(updated: payload.count, failedBots: [], firstError: nil)
        case .drive:
            var payload: [String: GDriveAccess] = [:]
            for update in updates {
                if let access = GDriveAccess(rawValue: update.access.rawValue) {
                    payload[update.bot] = access
                }
            }
            guard !payload.isEmpty else {
                return IntegrationBulkGrantResult(updated: 0, failedBots: [], firstError: nil)
            }
            _ = try await gdriveUpdateGrants(id: id, grants: payload)
            return IntegrationBulkGrantResult(updated: payload.count, failedBots: [], firstError: nil)
        case .calendar:
            var payload: [String: GcalAccess] = [:]
            for update in updates {
                if let access = GcalAccess(rawValue: update.access.rawValue) {
                    payload[update.bot] = access
                }
            }
            guard !payload.isEmpty else {
                return IntegrationBulkGrantResult(updated: 0, failedBots: [], firstError: nil)
            }
            _ = try await gcalUpdateGrants(id: id, grants: payload)
            return IntegrationBulkGrantResult(updated: payload.count, failedBots: [], firstError: nil)
        case .telegram:
            let payload: [HerdrTelegram.GrantUpdate] = updates.compactMap { update in
                guard let access = HerdrTelegram.AccessLevel(integrationAccess: update.access) else { return nil }
                return HerdrTelegram.GrantUpdate(
                    botName: update.bot,
                    access: access,
                    allowGroups: update.allowGroups,
                    chatAllowlist: update.chatAllowlist
                )
            }
            guard !payload.isEmpty else {
                return IntegrationBulkGrantResult(updated: 0, failedBots: [], firstError: nil)
            }
            _ = try await telegramUpdateGrants(accountId: id, grants: payload)
            return IntegrationBulkGrantResult(updated: payload.count, failedBots: [], firstError: nil)
        case .line:
            let payload: [HerdrLine.GrantUpdate] = updates.compactMap { update in
                guard let access = HerdrLine.AccessLevel(integrationAccess: update.access) else { return nil }
                return HerdrLine.GrantUpdate(
                    botName: update.bot,
                    access: access,
                    allowGroups: update.allowGroups,
                    chatAllowlist: update.chatAllowlist
                )
            }
            guard !payload.isEmpty else {
                return IntegrationBulkGrantResult(updated: 0, failedBots: [], firstError: nil)
            }
            _ = try await lineUpdateGrants(accountId: id, grants: payload)
            return IntegrationBulkGrantResult(updated: payload.count, failedBots: [], firstError: nil)
        case .wechat:
            let payload: [HerdrWeChat.GrantUpdate] = updates.compactMap { update in
                guard let access = HerdrWeChat.AccessLevel(integrationAccess: update.access) else { return nil }
                return HerdrWeChat.GrantUpdate(
                    botName: update.bot,
                    access: access,
                    allowGroups: update.allowGroups,
                    chatAllowlist: update.chatAllowlist
                )
            }
            guard !payload.isEmpty else {
                return IntegrationBulkGrantResult(updated: 0, failedBots: [], firstError: nil)
            }
            _ = try await wechatUpdateGrants(accountId: id, grants: payload)
            return IntegrationBulkGrantResult(updated: payload.count, failedBots: [], firstError: nil)
        case .github:
            let updated = try await github.setBulkBotGrants(
                provider: .github,
                accountID: id,
                updates: updates.map { MobileBulkGrantUpdate(bot: $0.bot, access: $0.access.shared) }
            )
            return IntegrationBulkGrantResult(updated: updated, failedBots: [], firstError: nil)
        case .messenger:
            let payload: [HerdrMessenger.GrantUpdate] = updates.compactMap { update in
                guard let access = HerdrMessenger.AccessLevel(integrationAccess: update.access) else { return nil }
                return HerdrMessenger.GrantUpdate(
                    botName: update.bot,
                    access: access,
                    allowGroups: update.allowGroups,
                    chatAllowlist: update.chatAllowlist
                )
            }
            guard !payload.isEmpty else {
                return IntegrationBulkGrantResult(updated: 0, failedBots: [], firstError: nil)
            }
            _ = try await messengerUpdateGrants(accountId: id, grants: payload)
            return IntegrationBulkGrantResult(updated: payload.count, failedBots: [], firstError: nil)
        case .whatsapp:
            let valid: [(bot: String, access: HerdrWhatsApp.Access, allowGroups: Bool)] = updates.compactMap { update in
                guard let access = HerdrWhatsApp.Access(rawValue: update.access.rawValue) else { return nil }
                return (bot: update.bot, access: access, allowGroups: update.allowGroups)
            }
            guard !valid.isEmpty else {
                return IntegrationBulkGrantResult(updated: 0, failedBots: [], firstError: nil)
            }
            let maxConcurrency = 6
            var updatedCount = 0
            var failures: [(index: Int, bot: String, error: Error)] = []
            await withTaskGroup(of: (Int, String, Error?).self) { group in
                var nextIndex = 0
                let initial = min(maxConcurrency, valid.count)
                while nextIndex < initial {
                    let index = nextIndex
                    let item = valid[index]
                    nextIndex += 1
                    group.addTask {
                        do {
                            _ = try await self.whatsappSetGrant(
                                accountId: id,
                                botName: item.bot,
                                access: item.access,
                                allowGroups: item.allowGroups
                            )
                            return (index, item.bot, nil)
                        } catch {
                            return (index, item.bot, error)
                        }
                    }
                }
                for await (index, bot, error) in group {
                    if let error {
                        failures.append((index: index, bot: bot, error: error))
                    } else {
                        updatedCount += 1
                    }
                    if nextIndex < valid.count {
                        let currentIndex = nextIndex
                        let item = valid[currentIndex]
                        nextIndex += 1
                        group.addTask {
                            do {
                                _ = try await self.whatsappSetGrant(
                                    accountId: id,
                                    botName: item.bot,
                                    access: item.access,
                                    allowGroups: item.allowGroups
                                )
                                return (currentIndex, item.bot, nil)
                            } catch {
                                return (currentIndex, item.bot, error)
                            }
                        }
                    }
                }
            }
            failures.sort { $0.index < $1.index }
            if updatedCount == 0, let first = failures.first {
                throw first.error
            }
            return IntegrationBulkGrantResult(
                updated: updatedCount,
                failedBots: failures.map(\.bot),
                firstError: failures.first?.error.localizedDescription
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
        case .messenger:
            let account = try await messengerStatus(accountId: id, refresh: true)
            return account.statusSummaryMessage
        case .github:
            return try await github.testAccount(provider: .github, accountID: id)
        }
    }

    /// Returns the page where the person can also revoke the sign-in, for a service that has one.
    @discardableResult
    func disconnectIntegration(_ provider: IntegrationProvider, id: String) async throws -> URL? {
        switch provider {
        case .gmail: try await gmailDeleteAccount(id: id)
        case .drive: _ = try await gdriveDelete(id: id)
        case .calendar: _ = try await gcalDeleteAccount(id: id)
        case .whatsapp: _ = try await whatsappDisconnect(accountId: id)
        case .telegram: _ = try await telegramDisconnect(accountId: id)
        case .line: _ = try await lineDisconnect(accountId: id)
        case .wechat: _ = try await wechatDisconnect(accountId: id)
        case .messenger: _ = try await messengerDisconnect(accountId: id)
        case .github: return GitHubLink.validated(try await github.disconnectGitHub(accountID: id).revokeURL)
        }
        return nil
    }
}
