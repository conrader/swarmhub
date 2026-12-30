import Foundation

/// All 9 service integrations supported by HerdrWorkspace and SwarmHub.
public enum MobileIntegrationProvider: String, CaseIterable, Identifiable, Codable, Sendable {
    case gmail
    case drive
    case calendar
    case whatsapp
    case telegram
    case line
    case wechat
    case messenger
    case github

    public var id: Self { self }

    public var isGoogle: Bool {
        switch self {
        case .gmail, .drive, .calendar: true
        case .whatsapp, .telegram, .line, .wechat, .messenger, .github: false
        }
    }

    public var apiSegment: String {
        switch self {
        case .gmail: "gmail"
        case .drive: "gdrive"
        case .calendar: "gcal"
        case .whatsapp: "whatsapp"
        case .telegram: "telegram"
        case .line: "line"
        case .wechat: "wechat"
        case .messenger: "messenger"
        case .github: "github"
        }
    }

    public var displayName: String {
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

    public var summaryKey: String {
        switch self {
        case .gmail: "Read and draft emails"
        case .drive: "Search and save files"
        case .calendar: "Check availability and events"
        case .whatsapp: "Read chats, draft, or send messages"
        case .telegram: "Connect bots or personal accounts"
        case .line: "Connect Official API or personal accounts"
        case .wechat: "Connect WeCom, Official, or personal accounts"
        case .messenger: "Personal chats via Browser Box"
        case .github: "Read repositories, propose comments, issues, and pull requests"
        }
    }

    /// Plain-language explanation shown on iPhone for actions that require SwarmHub for Mac.
    public var macOnlyConnectReasonKey: String? {
        switch self {
        case .gmail, .drive, .calendar, .whatsapp, .github:
            return nil
        case .telegram:
            return "To add a Telegram account, use SwarmHub for Mac: it needs a bot token or a sign-in code entered there."
        case .line:
            return "To add a LINE account, use SwarmHub for Mac: it needs channel keys or a sign-in in its browser."
        case .wechat:
            return "To add a WeChat account, use SwarmHub for Mac: it needs keys or a QR code shown there."
        case .messenger:
            return "To add Messenger, use SwarmHub for Mac: you sign in to Facebook in its browser."
        }
    }

    public var elevatedAccess: MobileIntegrationAccess {
        switch self {
        case .gmail: .readDraft
        case .drive, .calendar: .readWrite
        case .whatsapp, .telegram, .line, .wechat, .messenger: .readSend
        case .github: .write
        }
    }

    public func accessChoices(for account: MobileIntegrationAccount, current: MobileIntegrationAccess) -> [MobileIntegrationAccess] {
        switch self {
        case .gmail:
            if account.elevatedAccess {
                return [.none, .read, .draftOnly, .sendOnly, .readDraft, .readSend]
            }
            var choices: [MobileIntegrationAccess] = [.none, .read]
            if [.draftOnly, .sendOnly, .readDraft, .readSend].contains(current) {
                choices.append(current)
            }
            return choices
        case .drive, .calendar:
            return (account.elevatedAccess || current == elevatedAccess)
                ? [.none, .read, elevatedAccess]
                : [.none, .read]
        case .whatsapp, .telegram, .line, .wechat, .messenger:
            return [.none, .read, .readDraft, .readSend, .sendOnly]
        case .github:
            return [.none, .read, .comment, .write]
        }
    }

    public func bulkAccessChoices(for account: MobileIntegrationAccount) -> [MobileIntegrationAccess] {
        accessChoices(for: account, current: .none)
    }

    /// Wire string used when sending a grant update to the server.
    public func wireAccessValue(for access: MobileIntegrationAccess) -> String {
        if self == .telegram && access == .read {
            return "read_only"
        }
        return access.rawValue
    }
}

public enum MobileIntegrationAccess: String, CaseIterable, Identifiable, Codable, Sendable {
    case none
    case read
    case draftOnly = "draft_only"
    case sendOnly = "send_only"
    case readDraft = "read_draft"
    case readSend = "read_send"
    case readWrite = "read_write"
    /// GitHub: read, and propose comments. A person approves each one.
    case comment
    /// GitHub: read, and propose comments, issues, and pull requests. A person approves each one.
    case write

    public var id: Self { self }

    public init(wireValue: String) {
        let normalized = wireValue.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        if normalized == "read_only" {
            self = .read
        } else {
            self = MobileIntegrationAccess(rawValue: normalized) ?? .none
        }
    }

    public var labelKey: String {
        switch self {
        case .none: "Off"
        case .read: "Read"
        case .draftOnly: "Draft only"
        case .sendOnly: "Send only"
        case .readDraft: "Read & Draft"
        case .readSend: "Read & Send"
        case .readWrite: "Read & Write"
        case .comment: "Comment"
        case .write: "Write"
        }
    }

    public func labelKey(for provider: MobileIntegrationProvider) -> String {
        switch (provider, self) {
        case (.whatsapp, .read): "Read & Search"
        case (.telegram, .read), (.line, .read), (.wechat, .read), (.messenger, .read): "Read only"
        default: labelKey
        }
    }
}

/// Plain-language connection state shown in the iPhone Integrations list and detail view.
public enum MobileIntegrationAccountState: Equatable, Sendable {
    case connected
    case needsReconnect(String?)
    /// Signed in to GitHub, but no repository was chosen for the app there yet.
    case needsRepositories
    case off
    case pairing
    case error(String)

    public var badgeKey: String {
        switch self {
        case .connected: "Connected"
        case .needsReconnect: "Needs reconnect"
        case .needsRepositories: "Choose repositories"
        case .off: "Off"
        case .pairing: "Pairing"
        case .error: "Error"
        }
    }

    public var detailMessage: String? {
        switch self {
        case .needsReconnect(let message): message
        case .error(let message): message
        case .connected, .needsRepositories, .off, .pairing: nil
        }
    }
}

public enum MobileIntegrationDefaults: Equatable, Sendable {
    case calendar(id: String, timezone: String)
    case drive(folderID: String?)

    public init?(calendarID: String, timezone: String) {
        let id = calendarID.trimmingCharacters(in: .whitespacesAndNewlines)
        let zone = timezone.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !id.isEmpty, !zone.isEmpty else { return nil }
        self = .calendar(id: id, timezone: zone)
    }

    public init(driveFolderID: String) {
        let id = driveFolderID.trimmingCharacters(in: .whitespacesAndNewlines)
        self = .drive(folderID: id.isEmpty ? nil : id)
    }
}

public struct MobileIntegrationBotGrant: Equatable, Sendable {
    public let botName: String
    public let access: MobileIntegrationAccess
    public let allowGroups: Bool
    public let chatAllowlist: [String]
    /// GitHub only.
    public let repoScope: MobileIntegrationRepoScope
    public let repos: [AllowedRepo]

    public init(
        botName: String,
        access: MobileIntegrationAccess,
        allowGroups: Bool = false,
        chatAllowlist: [String] = [],
        repoScope: MobileIntegrationRepoScope = .selected,
        repos: [AllowedRepo] = []
    ) {
        self.botName = botName
        self.access = access
        self.allowGroups = allowGroups
        self.chatAllowlist = chatAllowlist
        self.repoScope = repoScope
        self.repos = repos
    }

    /// No repository is allowed yet, so a GitHub tier alone would give the bot nothing.
    public var needsRepositories: Bool { repoScope == .selected && repos.isEmpty }
}

public struct MobileIntegrationAccount: Identifiable, Equatable, Sendable {
    public let id: String
    public let provider: MobileIntegrationProvider
    public let name: String
    public let label: String?
    public let handle: String?
    public let enabled: Bool
    public let updatedMs: Int64
    public let lastSyncMs: Int64?
    public let elevatedAccess: Bool
    public let scopeBadgeKey: String?
    public let modeBadge: String?
    public let rawStatus: String
    public let lastError: String?
    public let grants: [MobileIntegrationBotGrant]
    public let defaults: MobileIntegrationDefaults?
    public let ingestGroups: Bool
    public let selfChatDrafts: Bool?
    public let canSync: Bool
    public let canPause: Bool
    public let isLoggedOut: Bool
    public let isUnlinked: Bool
    public let requiresTakeControl: Bool
    public let takeControlHint: String?
    public let chatCount: Int64?
    public let messageCount: Int64?
    /// Owner, policy and linking of a WhatsApp number.
    public let whatsApp: WhatsAppAccount?
    /// How a GitHub account signed in. Nil for other services.
    public let gitHubAuth: GitHubAuthKind?

    public init(
        id: String,
        provider: MobileIntegrationProvider,
        name: String,
        label: String? = nil,
        handle: String? = nil,
        enabled: Bool,
        updatedMs: Int64,
        lastSyncMs: Int64? = nil,
        elevatedAccess: Bool,
        scopeBadgeKey: String? = nil,
        modeBadge: String? = nil,
        rawStatus: String = "connected",
        lastError: String? = nil,
        grants: [MobileIntegrationBotGrant] = [],
        defaults: MobileIntegrationDefaults? = nil,
        ingestGroups: Bool = false,
        selfChatDrafts: Bool? = nil,
        canSync: Bool = false,
        canPause: Bool = false,
        isLoggedOut: Bool = false,
        isUnlinked: Bool = false,
        requiresTakeControl: Bool = false,
        takeControlHint: String? = nil,
        chatCount: Int64? = nil,
        messageCount: Int64? = nil,
        whatsApp: WhatsAppAccount? = nil,
        gitHubAuth: GitHubAuthKind? = nil
    ) {
        self.id = id
        self.provider = provider
        self.name = name
        self.label = label
        self.handle = handle
        self.enabled = enabled
        self.updatedMs = updatedMs
        self.lastSyncMs = lastSyncMs
        self.elevatedAccess = elevatedAccess
        self.scopeBadgeKey = scopeBadgeKey
        self.modeBadge = modeBadge
        self.rawStatus = rawStatus
        self.lastError = lastError
        self.grants = grants
        self.defaults = defaults
        self.ingestGroups = ingestGroups
        self.selfChatDrafts = selfChatDrafts
        self.canSync = canSync
        self.canPause = canPause
        self.isLoggedOut = isLoggedOut
        self.isUnlinked = isUnlinked
        self.requiresTakeControl = requiresTakeControl
        self.takeControlHint = takeControlHint
        self.chatCount = chatCount
        self.messageCount = messageCount
        self.whatsApp = whatsApp
        self.gitHubAuth = gitHubAuth
    }

    public var isGoogle: Bool { provider.isGoogle }

    public var trimmedError: String? {
        guard let lastError else { return nil }
        let trimmed = lastError.trimmingCharacters(in: .whitespacesAndNewlines)
        return trimmed.isEmpty ? nil : trimmed
    }

    public var state: MobileIntegrationAccountState {
        if whatsApp?.needsRelink == true {
            return .needsReconnect(trimmedError)
        }
        if !enabled {
            return .off
        }
        if isGoogle {
            if let err = trimmedError {
                return .needsReconnect(err)
            }
            return .connected
        }
        if requiresTakeControl {
            return .needsReconnect(takeControlHint ?? trimmedError)
        }
        if provider == .github {
            switch rawStatus {
            case "needs_install": return .needsRepositories
            case "needs_reconnect": return .needsReconnect(trimmedError)
            default: break
            }
        }
        switch rawStatus {
        case "connected":
            if let err = trimmedError {
                return .error(err)
            }
            return .connected
        case "pairing", "reconnecting":
            return .pairing
        case "logged_out":
            return .needsReconnect(trimmedError)
        case "error":
            return .error(trimmedError ?? SwarmHubL10n.tr("Connection error"))
        default:
            if let err = trimmedError {
                return .error(err)
            }
            return .needsReconnect(nil)
        }
    }

    /// Why this account can only be signed in again on the Mac, or nil when the phone can do it.
    public var macOnlyReconnectReasonKey: String? {
        guard !isGoogle else { return nil }
        if requiresTakeControl {
            return "Sign in again in SwarmHub for Mac: it opens the service's own sign-in page there."
        }
        // The phone links WhatsApp itself. Only a retired account is past that.
        if isLoggedOut || (isUnlinked && provider != .whatsapp) {
            return "Link this account again in SwarmHub for Mac: it shows a code to scan with the phone."
        }
        return nil
    }

    public var isConnected: Bool {
        if case .connected = state { return true }
        return false
    }

    public func grant(for botName: String) -> MobileIntegrationBotGrant {
        if let found = grants.first(where: { $0.botName.caseInsensitiveCompare(botName) == .orderedSame }) {
            return found
        }
        return MobileIntegrationBotGrant(botName: botName, access: .none)
    }

    public func access(for botName: String) -> MobileIntegrationAccess {
        grant(for: botName).access
    }

    /// A GitHub tier needs repositories: ask for them before giving a bot its first rights.
    public func asksForRepositories(botName: String, access: MobileIntegrationAccess) -> Bool {
        provider == .github && access != .none && grant(for: botName).needsRepositories
    }

    public func allowGroups(for botName: String) -> Bool {
        grant(for: botName).allowGroups
    }

    public func chatAllowlist(for botName: String) -> [String]? {
        let list = grant(for: botName).chatAllowlist
        return list.isEmpty ? nil : list
    }

    public var grantedBotCount: Int {
        grants.filter { $0.access != .none }.count
    }

    /// Plain-language access summary shown on list rows (e.g. "Read & Send", "Read-only", "3 bots").
    public var accessLevelBadgeKey: String {
        if let scopeBadgeKey, !scopeBadgeKey.isEmpty {
            return scopeBadgeKey
        }
        if let modeBadge, !modeBadge.isEmpty {
            return modeBadge
        }
        return elevatedAccess ? "Read & Send" : "Read-only"
    }
}

public struct MobileIntegrationListing: Equatable, Sendable {
    public let provider: MobileIntegrationProvider
    public let ready: Bool
    public let vaultReady: Bool
    public let oauthMode: String?
    public let bridgeHint: String?
    public let bots: [String]
    public let accounts: [MobileIntegrationAccount]
    public let unsupportedByServer: Bool
    public let loadError: String?
    /// GitHub: this server can sign in with the GitHub App. A pasted token works without it.
    public let gitHubAppReady: Bool
    /// GitHub: the page where the person chooses repositories for the app.
    public let installURL: String?

    public init(
        provider: MobileIntegrationProvider,
        ready: Bool = true,
        vaultReady: Bool = true,
        oauthMode: String? = nil,
        bridgeHint: String? = nil,
        bots: [String] = [],
        accounts: [MobileIntegrationAccount] = [],
        unsupportedByServer: Bool = false,
        loadError: String? = nil,
        gitHubAppReady: Bool = false,
        installURL: String? = nil
    ) {
        self.provider = provider
        self.ready = ready
        self.vaultReady = vaultReady
        self.oauthMode = oauthMode
        self.bridgeHint = bridgeHint
        self.bots = bots
        self.accounts = accounts
        self.unsupportedByServer = unsupportedByServer
        self.loadError = loadError
        self.gitHubAppReady = gitHubAppReady
        self.installURL = installURL
    }

    /// What was last known, after a failed load.
    static func failed(
        _ provider: MobileIntegrationProvider, keeping existing: MobileIntegrationListing?, error: String
    ) -> MobileIntegrationListing {
        MobileIntegrationListing(
            provider: provider,
            ready: existing?.ready ?? false,
            vaultReady: existing?.vaultReady ?? true,
            oauthMode: existing?.oauthMode,
            bridgeHint: existing?.bridgeHint,
            bots: existing?.bots ?? [],
            accounts: existing?.accounts ?? [],
            loadError: error,
            gitHubAppReady: existing?.gitHubAppReady ?? false,
            installURL: existing?.installURL
        )
    }

    public static func googleReady(mode: String?, legacy: Bool) -> Bool {
        guard let mode else { return legacy }
        return mode == "custom" || mode == "broker"
    }
}

public struct GoogleOAuthCompleteResponse: Decodable, Equatable, Sendable {
    public let ok: Bool
    public let provider: String?
    public let accountId: String?
    public let email: String?
    public let error: String?

    enum CodingKeys: String, CodingKey {
        case ok, provider, email, error
        case accountId = "account_id"
    }
}

public enum MobileBotAccessFilter: String, CaseIterable, Identifiable, Sendable {
    case all, granted, noAccess
    public var id: Self { self }
}

public struct MobileBulkGrantUpdate: Equatable, Sendable {
    public let bot: String
    public let access: MobileIntegrationAccess
    public let allowGroups: Bool
    public let chatAllowlist: [String]?

    public init(
        bot: String,
        access: MobileIntegrationAccess,
        allowGroups: Bool = false,
        chatAllowlist: [String]? = nil
    ) {
        self.bot = bot
        self.access = access
        self.allowGroups = allowGroups
        self.chatAllowlist = chatAllowlist
    }
}

public enum MobileBotAccessPlan {
    public static func mergedBotNames(listed: [String], extra: [String], granted: [String]) -> [String] {
        var seen = Set<String>()
        return (listed + extra + granted)
            .map { $0.trimmingCharacters(in: .whitespacesAndNewlines) }
            .filter { !$0.isEmpty && seen.insert($0.lowercased()).inserted }
            .sorted { $0.localizedCaseInsensitiveCompare($1) == .orderedAscending }
    }

    public static func sortedBots(_ bots: [String], in account: MobileIntegrationAccount) -> [String] {
        bots.sorted { lhs, rhs in
            let lg = account.access(for: lhs) != .none
            let rg = account.access(for: rhs) != .none
            if lg != rg { return lg }
            return lhs.localizedCaseInsensitiveCompare(rhs) == .orderedAscending
        }
    }

    public static func filteredBots(
        _ bots: [String],
        in account: MobileIntegrationAccount,
        filter: MobileBotAccessFilter,
        query: String
    ) -> [String] {
        let trimmed = query.trimmingCharacters(in: .whitespacesAndNewlines)
        let matched = bots.filter { bot in
            let isGranted = account.access(for: bot) != .none
            switch filter {
            case .all: break
            case .granted: if !isGranted { return false }
            case .noAccess: if isGranted { return false }
            }
            if trimmed.isEmpty { return true }
            return bot.localizedCaseInsensitiveContains(trimmed)
        }
        return sortedBots(matched, in: account)
    }

    public static func counts(for bots: [String], in account: MobileIntegrationAccount) -> (total: Int, granted: Int, noAccess: Int) {
        let granted = bots.reduce(into: 0) { count, bot in
            if account.access(for: bot) != .none { count += 1 }
        }
        return (bots.count, granted, bots.count - granted)
    }

    /// Skips bots that have `access` already, and GitHub bots without repositories: a tier alone gives those
    /// nothing, so they are asked for one by one.
    public static func setAccess(
        _ access: MobileIntegrationAccess,
        for bots: [String],
        in account: MobileIntegrationAccount
    ) -> [MobileBulkGrantUpdate] {
        bots.compactMap { bot in
            guard account.access(for: bot) != access,
                  !account.asksForRepositories(botName: bot, access: access) else { return nil }
            return MobileBulkGrantUpdate(
                bot: bot,
                access: access,
                allowGroups: account.allowGroups(for: bot),
                chatAllowlist: account.chatAllowlist(for: bot)
            )
        }
    }
}

// MARK: - Wire Decoding (All 9 Providers)

public enum MobileIntegrationWireDecoder {
    public static func decodeListing(for provider: MobileIntegrationProvider, from data: Data) throws -> MobileIntegrationListing {
        let decoder = JSONDecoder()
        switch provider {
        case .gmail:
            let wire = try decoder.decode(GmailListingWire.self, from: data)
            let ready = MobileIntegrationListing.googleReady(mode: wire.oauthMode, legacy: wire.oauthConfigured ?? false)
            return MobileIntegrationListing(
                provider: .gmail,
                ready: ready,
                vaultReady: wire.vaultConfigured ?? true,
                oauthMode: wire.oauthMode,
                accounts: wire.accounts.map { a in
                    let canSend = a.canSend ?? false
                    return MobileIntegrationAccount(
                        id: a.id,
                        provider: .gmail,
                        name: a.email,
                        label: nonEmpty(a.label),
                        enabled: a.enabled ?? true,
                        updatedMs: a.updatedMs ?? 0,
                        lastSyncMs: a.lastSyncMs,
                        elevatedAccess: canSend,
                        scopeBadgeKey: canSend ? "Read & Send" : "Read-only",
                        rawStatus: nonEmpty(a.lastError) == nil ? "connected" : "error",
                        lastError: nonEmpty(a.lastError),
                        grants: (a.grants ?? []).map {
                            MobileIntegrationBotGrant(botName: $0.botName, access: MobileIntegrationAccess(wireValue: $0.access))
                        }
                    )
                }
            )

        case .drive:
            let wire = try decoder.decode(DriveListingWire.self, from: data)
            let ready = MobileIntegrationListing.googleReady(mode: wire.oauthMode, legacy: wire.oauthConfigured ?? false)
            return MobileIntegrationListing(
                provider: .drive,
                ready: ready,
                vaultReady: wire.vaultConfigured ?? true,
                oauthMode: wire.oauthMode,
                bots: (wire.bots ?? []).map(\.name),
                accounts: wire.accounts.map { a in
                    let isRW = a.scopes == "read_write"
                    return MobileIntegrationAccount(
                        id: a.id,
                        provider: .drive,
                        name: a.email,
                        label: nonEmpty(a.label),
                        enabled: a.enabled ?? true,
                        updatedMs: a.updatedMs ?? 0,
                        lastSyncMs: a.lastSyncMs,
                        elevatedAccess: isRW,
                        scopeBadgeKey: isRW ? "Read & Write" : "Read-only",
                        rawStatus: nonEmpty(a.lastError) == nil ? "connected" : "error",
                        lastError: nonEmpty(a.lastError),
                        grants: (a.grants ?? [:]).map {
                            MobileIntegrationBotGrant(botName: $0.key, access: MobileIntegrationAccess(wireValue: $0.value))
                        },
                        defaults: .drive(folderID: nonEmpty(a.rootFolderId))
                    )
                }
            )

        case .calendar:
            let wire = try decoder.decode(CalendarListingWire.self, from: data)
            let ready = MobileIntegrationListing.googleReady(mode: wire.oauthMode, legacy: wire.oauthConfigured ?? false)
            return MobileIntegrationListing(
                provider: .calendar,
                ready: ready,
                vaultReady: wire.vaultConfigured ?? true,
                oauthMode: wire.oauthMode,
                bots: (wire.bots ?? []).map(\.name),
                accounts: wire.accounts.map { a in
                    let isRW = a.scopes == "read_write"
                    return MobileIntegrationAccount(
                        id: a.id,
                        provider: .calendar,
                        name: a.email,
                        label: nonEmpty(a.label),
                        enabled: a.enabled ?? true,
                        updatedMs: a.updatedMs ?? 0,
                        lastSyncMs: a.lastSyncMs,
                        elevatedAccess: isRW,
                        scopeBadgeKey: isRW ? "Read & Write" : "Read-only",
                        rawStatus: nonEmpty(a.lastError) == nil ? "connected" : "error",
                        lastError: nonEmpty(a.lastError),
                        grants: (a.grants ?? [:]).map {
                            MobileIntegrationBotGrant(botName: $0.key, access: MobileIntegrationAccess(wireValue: $0.value))
                        },
                        defaults: .calendar(
                            id: nonEmpty(a.defaultCalendarId) ?? "primary",
                            timezone: nonEmpty(a.timezone) ?? "UTC"
                        )
                    )
                }
            )

        case .whatsapp:
            let wire = try decoder.decode(WhatsAppListingWire.self, from: data)
            let numbers = Dictionary(
                try decoder.decode(WhatsAppAccountListing.self, from: data).accounts.map { ($0.id, $0) },
                uniquingKeysWith: { first, _ in first }
            )
            return MobileIntegrationListing(
                provider: .whatsapp,
                ready: wire.bridgeReady ?? false,
                bridgeHint: nonEmpty(wire.bridgeHint),
                bots: wire.bots ?? [],
                accounts: wire.accounts.map { a in
                    let status = a.status ?? "disconnected"
                    let unlinked = nonEmpty(a.jid) == nil && nonEmpty(a.phoneNumber) == nil
                    let canPause = ["connected", "reconnecting", "pairing"].contains(status)
                    return MobileIntegrationAccount(
                        id: a.id,
                        provider: .whatsapp,
                        name: nonEmpty(a.phoneNumber) ?? nonEmpty(a.label) ?? "WhatsApp",
                        label: nonEmpty(a.label),
                        handle: nonEmpty(a.phoneNumber),
                        enabled: a.enabled ?? true,
                        updatedMs: a.updatedMs ?? 0,
                        elevatedAccess: true,
                        rawStatus: status,
                        lastError: nonEmpty(a.lastError),
                        grants: (a.grants ?? []).map {
                            MobileIntegrationBotGrant(
                                botName: $0.botName,
                                access: MobileIntegrationAccess(wireValue: $0.access),
                                allowGroups: $0.allowGroups ?? false
                            )
                        },
                        ingestGroups: a.ingestGroups ?? false,
                        selfChatDrafts: a.selfChatDrafts ?? false,
                        canPause: canPause,
                        isLoggedOut: status == "logged_out",
                        isUnlinked: unlinked,
                        chatCount: a.chatCount,
                        messageCount: a.messageCount,
                        whatsApp: numbers[a.id]
                    )
                }
            )

        case .telegram:
            let wire = try decoder.decode(TelegramListingWire.self, from: data)
            return MobileIntegrationListing(
                provider: .telegram,
                ready: (wire.botApiReady ?? true) || (wire.mtprotoReady ?? false),
                vaultReady: wire.vaultConfigured ?? true,
                bridgeHint: nonEmpty(wire.mtprotoHint),
                bots: wire.bots ?? [],
                accounts: wire.accounts.map { a in
                    let isMtproto = (a.mode ?? "bot_api").lowercased() == "mtproto"
                    let handle: String? = if let u = nonEmpty(a.username) {
                        u.hasPrefix("@") ? u : "@\(u)"
                    } else {
                        nonEmpty(a.phoneNumber)
                    }
                    let name = nonEmpty(a.label) ?? handle ?? (isMtproto ? "Telegram Personal" : "Telegram Bot")
                    return MobileIntegrationAccount(
                        id: a.id,
                        provider: .telegram,
                        name: name,
                        label: nonEmpty(a.label),
                        handle: handle,
                        enabled: a.enabled ?? true,
                        updatedMs: a.updatedMs ?? 0,
                        elevatedAccess: true,
                        modeBadge: isMtproto ? "Personal" : "Bot",
                        rawStatus: a.status ?? "disconnected",
                        lastError: nonEmpty(a.lastError),
                        grants: (a.grants ?? []).map {
                            MobileIntegrationBotGrant(
                                botName: $0.botName,
                                access: MobileIntegrationAccess(wireValue: $0.access),
                                allowGroups: $0.allowGroups ?? false,
                                chatAllowlist: $0.chatAllowlist ?? []
                            )
                        },
                        ingestGroups: a.ingestGroups ?? false,
                        canSync: !isMtproto,
                        chatCount: a.chatCount,
                        messageCount: a.messageCount
                    )
                }
            )

        case .line:
            let wire = try decoder.decode(LineListingWire.self, from: data)
            return MobileIntegrationListing(
                provider: .line,
                ready: (wire.messagingApiReady ?? true) || (wire.bridgeReady ?? false),
                vaultReady: wire.vaultConfigured ?? true,
                bridgeHint: nonEmpty(wire.bridgeHint),
                bots: wire.bots ?? [],
                accounts: wire.accounts.map { a in
                    let isBridge = (a.mode ?? "messaging_api").lowercased() == "browser_bridge"
                    let handle = nonEmpty(a.basicId).map { $0.hasPrefix("@") ? $0 : "@\($0)" }
                        ?? nonEmpty(a.channelId)
                        ?? nonEmpty(a.botUserId)
                    let name = nonEmpty(a.label) ?? nonEmpty(a.displayName) ?? handle ?? (isBridge ? "LINE Personal" : "LINE Official")
                    return MobileIntegrationAccount(
                        id: a.id,
                        provider: .line,
                        name: name,
                        label: nonEmpty(a.label),
                        handle: handle,
                        enabled: a.enabled ?? true,
                        updatedMs: a.updatedMs ?? 0,
                        lastSyncMs: a.lastSyncMs,
                        elevatedAccess: true,
                        modeBadge: isBridge ? "Personal" : "Official",
                        rawStatus: a.status ?? "disconnected",
                        lastError: nonEmpty(a.lastError),
                        grants: (a.grants ?? []).map {
                            MobileIntegrationBotGrant(
                                botName: $0.botName,
                                access: MobileIntegrationAccess(wireValue: $0.access),
                                allowGroups: $0.allowGroups ?? false,
                                chatAllowlist: $0.chatAllowlist ?? []
                            )
                        },
                        ingestGroups: a.ingestGroups ?? false,
                        canSync: isBridge,
                        chatCount: a.chatCount,
                        messageCount: a.messageCount
                    )
                }
            )

        case .wechat:
            let wire = try decoder.decode(WeChatListingWire.self, from: data)
            return MobileIntegrationListing(
                provider: .wechat,
                ready: (wire.wecomReady ?? true) || (wire.officialAccountReady ?? true) || (wire.bridgeReady ?? false),
                vaultReady: wire.vaultConfigured ?? true,
                bridgeHint: nonEmpty(wire.bridgeHint),
                bots: wire.bots ?? [],
                accounts: wire.accounts.map { a in
                    let mode = (a.mode ?? "wecom").lowercased()
                    let isBridge = mode == "browser_bridge"
                    let badge = switch mode {
                    case "official_account": "Official"
                    case "browser_bridge": "Personal"
                    default: "WeCom"
                    }
                    let handle = nonEmpty(a.accountHandle) ?? nonEmpty(a.corpId) ?? nonEmpty(a.appId)
                    let name = nonEmpty(a.label) ?? nonEmpty(a.displayName) ?? handle ?? "WeChat"
                    return MobileIntegrationAccount(
                        id: a.id,
                        provider: .wechat,
                        name: name,
                        label: nonEmpty(a.label),
                        handle: handle,
                        enabled: a.enabled ?? true,
                        updatedMs: a.updatedMs ?? 0,
                        lastSyncMs: a.lastSyncMs,
                        elevatedAccess: true,
                        modeBadge: badge,
                        rawStatus: a.status ?? "disconnected",
                        lastError: nonEmpty(a.lastError),
                        grants: (a.grants ?? []).map {
                            MobileIntegrationBotGrant(
                                botName: $0.botName,
                                access: MobileIntegrationAccess(wireValue: $0.access),
                                allowGroups: $0.allowGroups ?? false,
                                chatAllowlist: $0.chatAllowlist ?? []
                            )
                        },
                        ingestGroups: a.ingestGroups ?? false,
                        canSync: isBridge,
                        chatCount: a.chatCount,
                        messageCount: a.messageCount
                    )
                }
            )

        case .messenger:
            let wire = try decoder.decode(MessengerListingWire.self, from: data)
            return MobileIntegrationListing(
                provider: .messenger,
                ready: wire.bridgeReady ?? false,
                bridgeHint: nonEmpty(wire.bridgeHint),
                bots: wire.bots ?? [],
                accounts: wire.accounts.map { a in
                    let isPage = (a.mode ?? "browser_bridge").lowercased() == "page_api"
                    let status = a.status ?? "disconnected"
                    let needsTakeControl = (a.needsTakeControl ?? false) || status == "needs_login" || status == "needs_pin"
                    let handle = nonEmpty(a.accountHandle) ?? nonEmpty(a.pageId)
                    let name = nonEmpty(a.label) ?? nonEmpty(a.displayName) ?? handle ?? (isPage ? "Messenger Page" : "Messenger Personal")
                    return MobileIntegrationAccount(
                        id: a.id,
                        provider: .messenger,
                        name: name,
                        label: nonEmpty(a.label),
                        handle: handle,
                        enabled: a.enabled ?? true,
                        updatedMs: a.updatedMs ?? 0,
                        lastSyncMs: a.lastSyncMs,
                        elevatedAccess: true,
                        modeBadge: isPage ? "Page API" : "Personal",
                        rawStatus: status,
                        lastError: nonEmpty(a.lastError),
                        grants: (a.grants ?? []).map {
                            MobileIntegrationBotGrant(
                                botName: $0.botName,
                                access: MobileIntegrationAccess(wireValue: $0.access),
                                allowGroups: $0.allowGroups ?? false,
                                chatAllowlist: $0.chatAllowlist ?? []
                            )
                        },
                        ingestGroups: a.ingestGroups ?? false,
                        canSync: !isPage,
                        requiresTakeControl: needsTakeControl,
                        takeControlHint: nonEmpty(a.statusMessage) ?? (needsTakeControl ? SwarmHubL10n.tr("Sign in again in SwarmHub for Mac.") : nil),
                        chatCount: a.chatCount,
                        messageCount: a.messageCount
                    )
                }
            )

        case .github:
            return gitHubListing(try decoder.decode(GitHubListingWire.self, from: data))
        }
    }

    private static func gitHubListing(_ wire: GitHubListingWire) -> MobileIntegrationListing {
        MobileIntegrationListing(
            provider: .github,
            ready: true,
            vaultReady: wire.vaultConfigured ?? true,
            bots: (wire.bots ?? []).map(\.name),
            accounts: wire.accounts.map { a in
                let auth = GitHubAuthKind(rawValue: a.authKind ?? "") ?? .app
                return MobileIntegrationAccount(
                    id: a.id,
                    provider: .github,
                    name: "@\(a.login)",
                    label: nonEmpty(a.label),
                    handle: "@\(a.login)",
                    enabled: a.enabled ?? true,
                    updatedMs: a.updatedMs ?? 0,
                    lastSyncMs: a.lastSyncMs,
                    elevatedAccess: true,
                    modeBadge: auth.labelKey,
                    rawStatus: a.status ?? "connected",
                    lastError: nonEmpty(a.lastError),
                    grants: (a.grants ?? [:]).map { bot, grant in
                        MobileIntegrationBotGrant(
                            botName: bot,
                            access: MobileIntegrationAccess(wireValue: grant.access),
                            repoScope: MobileIntegrationRepoScope(wireValue: grant.repoScope),
                            repos: grant.repos ?? []
                        )
                    }.sorted { $0.botName < $1.botName },
                    gitHubAuth: auth
                )
            },
            gitHubAppReady: wire.appConfigured ?? false,
            installURL: nonEmpty(wire.installURL)
        )
    }

    private static func nonEmpty(_ value: String?) -> String? {
        guard let value else { return nil }
        let trimmed = value.trimmingCharacters(in: .whitespacesAndNewlines)
        return trimmed.isEmpty ? nil : trimmed
    }

    // MARK: Private Wire Structs

    private struct BotSummaryWire: Decodable { let name: String }
    private struct BotGrantWire: Decodable {
        let botName: String
        let access: String
        let allowGroups: Bool?
        let chatAllowlist: [String]?
        enum CodingKeys: String, CodingKey {
            case access
            case botName = "bot_name"
            case allowGroups = "allow_groups"
            case chatAllowlist = "chat_allowlist"
        }
    }

    private struct GitHubGrantWire: Decodable {
        let access: String
        let repoScope: String?
        let repos: [AllowedRepo]?
        enum CodingKeys: String, CodingKey {
            case access, repos
            case repoScope = "repo_scope"
        }
    }

    private struct GitHubAccountWire: Decodable {
        let id: String
        let login: String
        let label: String?
        let authKind: String?
        let enabled: Bool?
        let status: String?
        let lastSyncMs: Int64?
        let lastError: String?
        let updatedMs: Int64?
        let grants: [String: GitHubGrantWire]?
        enum CodingKeys: String, CodingKey {
            case id, login, label, enabled, status, grants
            case authKind = "auth_kind"
            case lastSyncMs = "last_sync_ms"
            case lastError = "last_error"
            case updatedMs = "updated_ms"
        }
    }

    private struct GitHubListingWire: Decodable {
        let appConfigured: Bool?
        let installURL: String?
        let vaultConfigured: Bool?
        let bots: [BotSummaryWire]?
        let accounts: [GitHubAccountWire]
        enum CodingKeys: String, CodingKey {
            case bots, accounts
            case appConfigured = "app_configured"
            case installURL = "install_url"
            case vaultConfigured = "vault_configured"
        }
    }

    private struct GmailAccountWire: Decodable {
        let id: String
        let email: String
        let label: String?
        let canSend: Bool?
        let enabled: Bool?
        let lastSyncMs: Int64?
        let lastError: String?
        let updatedMs: Int64?
        let grants: [BotGrantWire]?
        enum CodingKeys: String, CodingKey {
            case id, email, label, enabled, grants
            case canSend = "can_send"
            case lastSyncMs = "last_sync_ms"
            case lastError = "last_error"
            case updatedMs = "updated_ms"
        }
    }
    private struct GmailListingWire: Decodable {
        let oauthConfigured: Bool?
        let oauthMode: String?
        let vaultConfigured: Bool?
        let accounts: [GmailAccountWire]
        enum CodingKeys: String, CodingKey {
            case accounts
            case oauthConfigured = "oauth_configured"
            case oauthMode = "oauth_mode"
            case vaultConfigured = "vault_configured"
        }
    }

    private struct DriveAccountWire: Decodable {
        let id: String
        let email: String
        let label: String?
        let scopes: String?
        let rootFolderId: String?
        let enabled: Bool?
        let lastSyncMs: Int64?
        let lastError: String?
        let updatedMs: Int64?
        let grants: [String: String]?
        enum CodingKeys: String, CodingKey {
            case id, email, label, scopes, enabled, grants
            case rootFolderId = "root_folder_id"
            case lastSyncMs = "last_sync_ms"
            case lastError = "last_error"
            case updatedMs = "updated_ms"
        }
    }
    private struct DriveListingWire: Decodable {
        let oauthConfigured: Bool?
        let oauthMode: String?
        let vaultConfigured: Bool?
        let bots: [BotSummaryWire]?
        let accounts: [DriveAccountWire]
        enum CodingKeys: String, CodingKey {
            case bots, accounts
            case oauthConfigured = "oauth_configured"
            case oauthMode = "oauth_mode"
            case vaultConfigured = "vault_configured"
        }
    }

    private struct CalendarAccountWire: Decodable {
        let id: String
        let email: String
        let label: String?
        let scopes: String?
        let defaultCalendarId: String?
        let timezone: String?
        let enabled: Bool?
        let lastSyncMs: Int64?
        let lastError: String?
        let updatedMs: Int64?
        let grants: [String: String]?
        enum CodingKeys: String, CodingKey {
            case id, email, label, scopes, timezone, enabled, grants
            case defaultCalendarId = "default_calendar_id"
            case lastSyncMs = "last_sync_ms"
            case lastError = "last_error"
            case updatedMs = "updated_ms"
        }
    }
    private struct CalendarListingWire: Decodable {
        let oauthConfigured: Bool?
        let oauthMode: String?
        let vaultConfigured: Bool?
        let bots: [BotSummaryWire]?
        let accounts: [CalendarAccountWire]
        enum CodingKeys: String, CodingKey {
            case bots, accounts
            case oauthConfigured = "oauth_configured"
            case oauthMode = "oauth_mode"
            case vaultConfigured = "vault_configured"
        }
    }

    private struct WhatsAppAccountWire: Decodable {
        let id: String
        let label: String?
        let phoneNumber: String?
        let jid: String?
        let status: String?
        let enabled: Bool?
        let ingestGroups: Bool?
        let selfChatDrafts: Bool?
        let lastError: String?
        let updatedMs: Int64?
        let chatCount: Int64?
        let messageCount: Int64?
        let grants: [BotGrantWire]?
        enum CodingKeys: String, CodingKey {
            case id, label, jid, status, enabled, grants
            case phoneNumber = "phone_number"
            case ingestGroups = "ingest_groups"
            case selfChatDrafts = "self_chat_drafts"
            case lastError = "last_error"
            case updatedMs = "updated_ms"
            case chatCount = "chat_count"
            case messageCount = "message_count"
        }
    }
    private struct WhatsAppListingWire: Decodable {
        let accounts: [WhatsAppAccountWire]
        let bots: [String]?
        let bridgeReady: Bool?
        let bridgeHint: String?
        enum CodingKeys: String, CodingKey {
            case accounts, bots
            case bridgeReady = "bridge_ready"
            case bridgeHint = "bridge_hint"
        }
    }

    private struct TelegramAccountWire: Decodable {
        let id: String
        let mode: String?
        let label: String?
        let username: String?
        let phoneNumber: String?
        let status: String?
        let enabled: Bool?
        let ingestGroups: Bool?
        let lastError: String?
        let updatedMs: Int64?
        let chatCount: Int64?
        let messageCount: Int64?
        let grants: [BotGrantWire]?
        enum CodingKeys: String, CodingKey {
            case id, mode, label, username, status, enabled, grants
            case phoneNumber = "phone_number"
            case ingestGroups = "ingest_groups"
            case lastError = "last_error"
            case updatedMs = "updated_ms"
            case chatCount = "chat_count"
            case messageCount = "message_count"
        }
    }
    private struct TelegramListingWire: Decodable {
        let accounts: [TelegramAccountWire]
        let bots: [String]?
        let vaultConfigured: Bool?
        let botApiReady: Bool?
        let mtprotoReady: Bool?
        let mtprotoHint: String?
        enum CodingKeys: String, CodingKey {
            case accounts, bots
            case vaultConfigured = "vault_configured"
            case botApiReady = "bot_api_ready"
            case mtprotoReady = "mtproto_ready"
            case mtprotoHint = "mtproto_hint"
        }
    }

    private struct LineAccountWire: Decodable {
        let id: String
        let mode: String?
        let label: String?
        let botUserId: String?
        let basicId: String?
        let displayName: String?
        let channelId: String?
        let status: String?
        let enabled: Bool?
        let ingestGroups: Bool?
        let lastSyncMs: Int64?
        let lastError: String?
        let updatedMs: Int64?
        let chatCount: Int64?
        let messageCount: Int64?
        let grants: [BotGrantWire]?
        enum CodingKeys: String, CodingKey {
            case id, mode, label, status, enabled, grants
            case botUserId = "bot_user_id"
            case basicId = "basic_id"
            case displayName = "display_name"
            case channelId = "channel_id"
            case ingestGroups = "ingest_groups"
            case lastSyncMs = "last_sync_ms"
            case lastError = "last_error"
            case updatedMs = "updated_ms"
            case chatCount = "chat_count"
            case messageCount = "message_count"
        }
    }
    private struct LineListingWire: Decodable {
        let accounts: [LineAccountWire]
        let bots: [String]?
        let vaultConfigured: Bool?
        let messagingApiReady: Bool?
        let bridgeReady: Bool?
        let bridgeHint: String?
        enum CodingKeys: String, CodingKey {
            case accounts, bots
            case vaultConfigured = "vault_configured"
            case messagingApiReady = "messaging_api_ready"
            case bridgeReady = "bridge_ready"
            case bridgeHint = "bridge_hint"
        }
    }

    private struct WeChatAccountWire: Decodable {
        let id: String
        let mode: String?
        let label: String?
        let corpId: String?
        let appId: String?
        let accountHandle: String?
        let displayName: String?
        let status: String?
        let enabled: Bool?
        let ingestGroups: Bool?
        let lastSyncMs: Int64?
        let lastError: String?
        let updatedMs: Int64?
        let chatCount: Int64?
        let messageCount: Int64?
        let grants: [BotGrantWire]?
        enum CodingKeys: String, CodingKey {
            case id, mode, label, status, enabled, grants
            case corpId = "corp_id"
            case appId = "app_id"
            case accountHandle = "account_handle"
            case displayName = "display_name"
            case ingestGroups = "ingest_groups"
            case lastSyncMs = "last_sync_ms"
            case lastError = "last_error"
            case updatedMs = "updated_ms"
            case chatCount = "chat_count"
            case messageCount = "message_count"
        }
    }
    private struct WeChatListingWire: Decodable {
        let accounts: [WeChatAccountWire]
        let bots: [String]?
        let vaultConfigured: Bool?
        let wecomReady: Bool?
        let officialAccountReady: Bool?
        let bridgeReady: Bool?
        let bridgeHint: String?
        enum CodingKeys: String, CodingKey {
            case accounts, bots
            case vaultConfigured = "vault_configured"
            case wecomReady = "wecom_ready"
            case officialAccountReady = "official_account_ready"
            case bridgeReady = "bridge_ready"
            case bridgeHint = "bridge_hint"
        }
    }

    private struct MessengerAccountWire: Decodable {
        let id: String
        let mode: String?
        let label: String?
        let accountHandle: String?
        let displayName: String?
        let pageId: String?
        let status: String?
        let needsTakeControl: Bool?
        let statusMessage: String?
        let enabled: Bool?
        let ingestGroups: Bool?
        let lastSyncMs: Int64?
        let lastError: String?
        let updatedMs: Int64?
        let chatCount: Int64?
        let messageCount: Int64?
        let grants: [BotGrantWire]?
        enum CodingKeys: String, CodingKey {
            case id, mode, label, status, enabled, grants
            case accountHandle = "account_handle"
            case displayName = "display_name"
            case pageId = "page_id"
            case needsTakeControl = "needs_take_control"
            case statusMessage = "status_message"
            case ingestGroups = "ingest_groups"
            case lastSyncMs = "last_sync_ms"
            case lastError = "last_error"
            case updatedMs = "updated_ms"
            case chatCount = "chat_count"
            case messageCount = "message_count"
        }
    }
    private struct MessengerListingWire: Decodable {
        let accounts: [MessengerAccountWire]
        let bots: [String]?
        let bridgeReady: Bool?
        let bridgeHint: String?
        enum CodingKeys: String, CodingKey {
            case accounts, bots
            case bridgeReady = "bridge_ready"
            case bridgeHint = "bridge_hint"
        }
    }
}
