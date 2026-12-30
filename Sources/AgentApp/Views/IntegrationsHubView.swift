import SwarmHubCore
import SwarmHubUI
import SwiftUI

struct IntegrationsHubView: View {
    var openBrowser: @MainActor (URL) -> Bool = { ExternalLink.open($0) }
    @EnvironmentObject private var store: AppStore

    var body: some View {
        let server = store.herdrConfigured ? store.theHerdrServer : nil
        IntegrationsHubContent(server: server, openBrowser: openBrowser).id(server)
    }

    nonisolated static func disconnectDialogTitle(for account: IntegrationAccount?) -> String {
        if account?.telegram != nil { return "Remove Telegram account?" }
        if account?.line != nil { return "Remove LINE account?" }
        if account?.wechat != nil { return "Remove WeChat account?" }
        if account?.messenger != nil { return "Remove Messenger account?" }
        if account?.whatsappNumber?.isBotOwned == true { return L10n.tr("Disconnect this bot’s WhatsApp number?") }
        guard let whatsapp = account?.whatsapp else { return "Disconnect account?" }
        return whatsapp.canPause ? "Disconnect account?" : "Log out WhatsApp account?"
    }

    nonisolated static func wechatPairingPollKey(for accounts: [IntegrationAccount]) -> [String] {
        accounts
            .compactMap(\.wechat)
            .filter(\.isPairing)
            .map { account in
                let qr = account.qr ?? ""
                let expires = account.qrExpiresMs.map(String.init) ?? ""
                return "\(account.id):\(qr):\(expires)"
            }
    }

    nonisolated static func messengerAttentionPollKey(for accounts: [IntegrationAccount]) -> [String] {
        accounts
            .compactMap(\.messenger)
            .filter(\.requiresTakeControl)
            .map { "\($0.id):\($0.status):\($0.needsTakeControl)" }
    }
}

enum IntegrationCardStatus: Equatable {
    case loadIssue(String)
    case needsAttention
    case connected
    case disconnected

    init(accounts: [IntegrationAccount], loadIssue: String?) {
        if let loadIssue { self = .loadIssue(loadIssue) }
        else if accounts.contains(where: { $0.connectionIssue != nil }) { self = .needsAttention }
        else if accounts.contains(where: \.isConnected) { self = .connected }
        else { self = .disconnected }
    }
}

enum GmailConnect {
    static func setupNotice(_ listing: IntegrationListing) -> String? {
        if !listing.vaultReady {
            return "Ask your workspace administrator to configure Vault, then choose Refresh."
        }
        if !listing.ready {
            return "Check Google OAuth on this server. Choose … → Use custom Google OAuth… or ask your administrator, then refresh."
        }
        return nil
    }

    static func failureNotice(_ error: Error) -> String {
        switch error {
        case HerdrGmail.AuthorizationError.invalidLink:
            "The server returned an invalid Gmail authorization link. Check the workspace version and Google OAuth setup, then retry."
        case HerdrGmail.AuthorizationError.callbackPort:
            "The Google callback port doesn’t match this connection. Update the workspace server and reconnect."
        case let failure as URLError where failure.code == .timedOut:
            "The workspace timed out. Check the connection and try Connect again."
        case HerdrClient.Failure.http(409, _):
            "Check Vault and Google OAuth on the workspace server, then refresh and retry."
        default:
            "Couldn’t start Gmail authorization. Check the connection in Settings → Servers, then refresh and retry."
        }
    }
}

private struct IntegrationsHubContent: View {
    let server: HerdrServer?
    let openBrowser: @MainActor (URL) -> Bool

    @EnvironmentObject private var store: AppStore
    @Environment(\.openWindow) private var openWindow
    @State private var selected: IntegrationProvider?
    @State private var hubTab: HubTab = .byIntegration
    @State private var query = ""
    @State private var listings: [IntegrationProvider: IntegrationListing] = [:]
    @State private var loadIssues: [IntegrationProvider: String] = [:]
    @State private var notices: [IntegrationProvider: String] = [:]
    @State private var accountFeedback: [String: String] = [:]
    @State private var pendingRefresh = Set(IntegrationProvider.allCases)
    @State private var starting: IntegrationProvider?
    @State private var gitHubSignIn: GitHubSignInTarget?
    @State private var gitHubRevokeURL: URL?
    @State private var connectTask: Task<Void, Never>?
    @State private var busy = false
    @State private var flow: ConnectFlow?
    @State private var showOAuthSetup = false
    @State private var showWhatsAppConnect = false
    @State private var showTelegramConnect = false
    @State private var showLineConnect = false
    @State private var showWeChatConnect = false
    @State private var showMessengerConnect = false
    @State private var disconnectCandidate: IntegrationAccount?
    @State private var defaultsAccount: IntegrationAccount?
    @State private var managingAccess: AccessSheetTarget?
    @State private var draftDecisions = IntegrationDraftDecisions()
    @State private var bulkApplyingAccountID: String?

    private enum HubTab: String, CaseIterable, Identifiable {
        case byIntegration, byBot
        var id: Self { self }
    }

    private struct AccessSheetTarget: Identifiable, Equatable {
        let provider: IntegrationProvider
        let accountID: String
        var id: String { "\(provider.rawValue):\(accountID)" }
    }

    private struct GitHubSignInTarget: Identifiable {
        let id = UUID()
        let model: GitHubSignInModel
        /// The token account whose token is replaced.
        let tokenAccountID: String?
    }

    private enum ConnectFlow: Equatable {
        case google(IntegrationProvider, goal: IntegrationOAuthGoal, attemptID: UUID)
        case pairing(accountID: String)
        /// The sheet asks the server how far it has come, so `watch` leaves this one alone.
        case github

        var provider: IntegrationProvider {
            switch self {
            case .google(let provider, _, _): provider
            case .pairing: .whatsapp
            case .github: .github
            }
        }
    }

    private var refreshing: Bool { !pendingRefresh.isEmpty }

    private func canConnect(_ provider: IntegrationProvider) -> Bool {
        guard server != nil, !busy, flow == nil else { return false }
        return provider == .gmail ? !pendingRefresh.contains(.gmail) : !refreshing
    }

    private var working: Bool { refreshing || busy || flow != nil }

    private var wechatPairingPollKey: [String] {
        IntegrationsHubView.wechatPairingPollKey(for: listings[.wechat]?.accounts ?? [])
    }

    private var messengerAttentionPollKey: [String] {
        IntegrationsHubView.messengerAttentionPollKey(for: listings[.messenger]?.accounts ?? [])
    }

    private var availableBrowserBots: [Bot] {
        guard let server else { return [] }
        return store.herdrBots(on: server)
            .filter { $0.sampleProfile == nil && !$0.isReadOnlyArchive && !$0.isDemo }
            .sorted { $0.name.localizedCaseInsensitiveCompare($1.name) == .orderedAscending }
    }

    private var currentBrowserBoxHolder: BrowserBoxHolderTarget? {
        guard let server else { return nil }
        return BrowserBoxHolderTarget.resolve(
            holder: store.browserBoxBots[server.id],
            bots: store.herdrBots(on: server),
            isMain: { store.createsHerdrBots($0) }
        )
    }

    private func browserBoxTarget(for browserBotId: String?) -> BrowserBoxHolderTarget? {
        if let raw = browserBotId?.trimmingCharacters(in: .whitespacesAndNewlines), !raw.isEmpty {
            let lowered = raw.lowercased()
            if let matched = availableBrowserBots.first(where: { $0.id.uuidString.lowercased() == lowered }) {
                return BrowserBoxHolderTarget(botID: matched.id, botName: matched.name)
            }
            if let uuid = UUID(uuidString: raw) {
                return BrowserBoxHolderTarget(botID: uuid, botName: "Browser Box")
            }
        }
        return currentBrowserBoxHolder
    }

    private func browserBoxBotLabel(for browserBotId: String?) -> String {
        if let raw = browserBotId?.trimmingCharacters(in: .whitespacesAndNewlines), !raw.isEmpty {
            let lowered = raw.lowercased()
            if let matched = availableBrowserBots.first(where: { $0.id.uuidString.lowercased() == lowered }) {
                return matched.name
            }
            return raw
        }
        if let holder = currentBrowserBoxHolder {
            return "\(holder.botName) (Browser Box holder)"
        }
        return "Auto (Browser Box holder)"
    }

    private var botLookup: [String: Bot] {
        guard let server else { return [:] }
        var map: [String: Bot] = [:]
        for bot in store.herdrBots(on: server) {
            map[bot.name.lowercased()] = bot
        }
        return map
    }

    private var allHubBotNames: [String] {
        let listed = listings.values.flatMap(\.bots)
        let granted = listings.values.flatMap { $0.accounts.flatMap { Array($0.grants.keys) } }
        return botNames(listed, granted: granted)
    }

    var body: some View {
        AppFrame(title: selected?.name ?? L10n.tr("Integrations"),
                 subtitle: refreshing && server != nil ? L10n.tr("Checking connections…") : L10n.tr("Connect your accounts once and choose which bots can use them"),
                 symbol: "link", back: selected == nil ? nil : { selected = nil }) {
            headerActions
        } bar: {
            headerBar
        } content: {
            ScrollView {
                Group {
                    if let selected {
                        detail(selected)
                    } else if hubTab == .byBot {
                        IntegrationsByBotView(
                            bots: FleetTodosView.matching(query, in: allHubBotNames) { [$0] },
                            botLookup: botLookup,
                            listings: listings,
                            onManageAccount: { provider, account in
                                managingAccess = AccessSheetTarget(provider: provider, accountID: account.id)
                            }
                        )
                    } else {
                        grid
                    }
                }
                .buttonStyle(.appleSecondary)
                .padding(FrameMetrics.contentPadding)
                .frame(maxWidth: FrameMetrics.placeWidth, alignment: .leading)
                .frame(maxWidth: .infinity)
            }
        }
        .accessibilityIdentifier("workspace.integrations")
        .task {
            await refresh()
            if let server {
                await store.refreshBrowserBoxHolder(on: server)
            }
        }
        .onDisappear {
            connectTask?.cancel()
            if case .pairing(let accountID) = flow,
               let account = listings[.whatsapp]?.accounts.first(where: { $0.id == accountID })?.whatsapp,
               account.isUnlinked,
               let client = try? client() {
                Task { _ = try? await client.whatsappDeleteAccount(accountId: accountID, onlyUnlinked: true) }
            }
        }
        .task(id: flow) {
            if let flow { await watch(flow) }
        }
        .task(id: wechatPairingPollKey) {
            guard !wechatPairingPollKey.isEmpty else { return }
            let deadline = ContinuousClock.now + .seconds(300)
            while ContinuousClock.now < deadline {
                do { try await Task.sleep(for: .seconds(2)) } catch { return }
                guard !Task.isCancelled, isCurrentServer, let api = try? client() else { return }
                if let listing = try? await api.integrationAccounts(.wechat), isCurrentServer {
                    record(listing, for: .wechat)
                    if !listing.accounts.contains(where: { $0.wechat?.isPairing == true }) {
                        return
                    }
                }
            }
        }
        .task(id: messengerAttentionPollKey) {
            guard !messengerAttentionPollKey.isEmpty else { return }
            let deadline = ContinuousClock.now + .seconds(300)
            while ContinuousClock.now < deadline {
                do { try await Task.sleep(for: .seconds(3)) } catch { return }
                guard !Task.isCancelled, isCurrentServer, let api = try? client() else { return }
                if let listing = try? await api.integrationAccounts(.messenger), isCurrentServer {
                    record(listing, for: .messenger)
                    if !listing.accounts.contains(where: { $0.messenger?.requiresTakeControl == true }) {
                        return
                    }
                }
            }
        }
        .sheet(isPresented: $showOAuthSetup) {
            let google = listings[.gmail] ?? listings[.drive] ?? listings[.calendar]
            IntegrationOAuthSetupView(redirectURI: google?.redirectURI, vaultReady: google?.vaultReady ?? true) { id, secret in
                let credentials = ["client_id": id, "client_secret": secret]
                let data = try JSONEncoder().encode(credentials)
                try await client().vaultAdd(name: "google oauth client", value: String(decoding: data, as: UTF8.self))
                await refresh()
            }
        }
        .sheet(item: $defaultsAccount) { account in
            if let defaults = account.defaults {
                IntegrationDefaultsEditor(accountName: account.name, defaults: defaults) { defaults in
                    try await client().setIntegrationDefaults(defaults, id: account.id)
                    await refresh()
                }
            }
        }
        .sheet(item: $managingAccess) { target in
            if let listing = listings[target.provider],
               let liveAccount = listing.accounts.first(where: { $0.id == target.accountID }) {
                let names = botNames(listing.bots, granted: Array(liveAccount.grants.keys))
                BotAccessManagerSheet(
                    provider: target.provider,
                    account: liveAccount,
                    bots: names,
                    botLookup: botLookup,
                    working: working,
                    bulkApplying: bulkApplyingAccountID == liveAccount.id,
                    feedback: accountFeedback[liveAccount.id],
                    onSetGrant: { bot, nextAccess, allowGroups, allowlist in
                        perform(target.provider) {
                            try await $0.setIntegrationGrant(
                                target.provider,
                                id: liveAccount.id,
                                bot: bot,
                                access: nextAccess,
                                allowGroups: allowGroups,
                                chatAllowlist: allowlist
                            )
                        }
                    },
                    onApplyBulk: { updates in
                        applyBulkGrants(updates, provider: target.provider, accountID: liveAccount.id)
                    },
                    gitHub: target.provider == .github ? gitHubActions(accountID: liveAccount.id) : nil
                )
            }
        }
        .sheet(item: $gitHubSignIn, onDismiss: { if flow == .github { flow = nil } }) { target in
            GitHubSignInSheet(
                model: target.model,
                appReady: listings[.github]?.gitHubAppReady == true,
                installURL: listings[.github]?.gitHubInstallURL,
                tokenAccountID: target.tokenAccountID
            )
        }
        .sheet(isPresented: $showWhatsAppConnect) {
            WhatsAppAddNumberForm(
                bots: listings[.whatsapp]?.bots ?? [],
                numbers: listings[.whatsapp]?.whatsappNumbers ?? [],
                onCancel: { showWhatsAppConnect = false },
                create: { request in
                    let api = try client()
                    let created = try await api.whatsappNumbers.createWhatsAppAccount(request)
                    // The number exists now: a failed refresh must not offer to create it again.
                    let refreshed = try? await api.integrationAccounts(.whatsapp)
                    guard isCurrentServer else { return }
                    if let refreshed { record(refreshed, for: .whatsapp) }
                    notices[.whatsapp] = nil
                    selected = .whatsapp
                    flow = .pairing(accountID: created.id)
                    showWhatsAppConnect = false
                }
            )
            .frame(width: 480, height: 520)
        }
        .sheet(isPresented: $showTelegramConnect) {
            let listing = listings[.telegram]
            TelegramConnectSheet(
                vaultReady: listing?.vaultReady ?? true,
                mtprotoReady: listing?.mtprotoReady ?? false,
                mtprotoHint: listing?.mtprotoHint
            ) { payload in
                let api = try client()
                let created = try await api.telegramCreateAccount(payload)
                let refreshed = try await api.integrationAccounts(.telegram)
                guard isCurrentServer else { return }
                record(refreshed, for: .telegram)
                accountFeedback[created.id] = nil
                notices[.telegram] = nil
                selected = .telegram
            }
        }
        .sheet(isPresented: $showLineConnect) {
            let listing = listings[.line]
            LineConnectSheet(
                vaultReady: listing?.vaultReady ?? true,
                messagingApiReady: listing?.lineMessagingApiReady ?? true,
                bridgeReady: listing?.lineBridgeReady ?? false,
                bridgeHint: listing?.bridgeHint
            ) { payload in
                let api = try client()
                let created = try await api.lineCreateAccount(payload)
                let refreshed = try await api.integrationAccounts(.line)
                guard isCurrentServer else { return }
                record(refreshed, for: .line)
                accountFeedback[created.id] = nil
                notices[.line] = nil
                selected = .line
            }
        }
        .sheet(isPresented: $showWeChatConnect) {
            let listing = listings[.wechat]
            WeChatConnectSheet(
                vaultReady: listing?.vaultReady ?? true,
                wecomReady: listing?.wechatWecomReady ?? true,
                officialAccountReady: listing?.wechatOfficialAccountReady ?? true,
                bridgeReady: listing?.wechatBridgeReady ?? false,
                bridgeHint: listing?.bridgeHint
            ) { payload in
                let api = try client()
                let created = try await api.wechatCreateAccount(payload)
                let refreshed = try await api.integrationAccounts(.wechat)
                guard isCurrentServer else { return }
                record(refreshed, for: .wechat)
                accountFeedback[created.id] = nil
                notices[.wechat] = nil
                selected = .wechat
            }
        }
        .sheet(isPresented: $showMessengerConnect) {
            let listing = listings[.messenger]
            let holder = currentBrowserBoxHolder
            let botChoices = availableBrowserBots.map { bot in
                MessengerConnectSheet.BotChoice(
                    id: bot.id.uuidString.lowercased(),
                    name: bot.name,
                    isHolder: holder?.botID == bot.id
                )
            }
            MessengerConnectSheet(
                bridgeReady: listing?.messengerBridgeReady ?? false,
                bridgeHint: listing?.bridgeHint,
                browserBots: botChoices,
                defaultBrowserBotId: holder?.botID.uuidString.lowercased()
            ) { payload in
                let api = try client()
                let created = try await api.messengerCreateAccount(payload)
                let connectOutcome = try? await api.messengerConnect(accountId: created.id)
                let refreshed = try await api.integrationAccounts(.messenger)
                guard isCurrentServer else { return }
                record(refreshed, for: .messenger)
                accountFeedback[created.id] = connectOutcome?.summaryMessage
                notices[.messenger] = nil
                selected = .messenger
            }
        }
        .confirmationDialog(
            IntegrationsHubView.disconnectDialogTitle(for: disconnectCandidate),
            isPresented: Binding(
                get: { disconnectCandidate != nil },
                set: { if !$0 { disconnectCandidate = nil } }
            ),
            titleVisibility: .visible,
            presenting: disconnectCandidate
        ) { account in
            if let telegram = account.telegram {
                Button("Remove", role: .destructive) {
                    perform(.telegram) { client in
                        _ = try await client.telegramDeleteAccount(accountId: telegram.id)
                        accountFeedback[telegram.id] = nil
                    }
                }
            } else if let line = account.line {
                Button("Remove", role: .destructive) {
                    perform(.line) { client in
                        _ = try await client.lineDeleteAccount(accountId: line.id)
                        accountFeedback[line.id] = nil
                    }
                }
            } else if let wechat = account.wechat {
                Button("Remove", role: .destructive) {
                    perform(.wechat) { client in
                        _ = try await client.wechatDeleteAccount(accountId: wechat.id)
                        accountFeedback[wechat.id] = nil
                    }
                }
            } else if let messenger = account.messenger {
                Button("Remove", role: .destructive) {
                    perform(.messenger) { client in
                        _ = try await client.messengerDeleteAccount(accountId: messenger.id)
                        accountFeedback[messenger.id] = nil
                    }
                }
            } else if let whatsapp = account.whatsapp {
                if whatsapp.canPause {
                    Button("Pause") {
                        perform(.whatsapp) { client in
                            try await client.disconnectIntegration(.whatsapp, id: account.id)
                            accountFeedback[account.id] = nil
                        }
                    }
                }
                if account.whatsappNumber?.isBotOwned == true {
                    if !whatsapp.needsRelink {
                        Button(L10n.tr("Unlink, keep history")) { logoutWhatsApp(account.id) }
                    }
                    Button(L10n.tr("Delete number and history"), role: .destructive) { deleteWhatsApp(account.id) }
                } else {
                    Button("Log Out & Remove", role: .destructive) {
                        logoutWhatsApp(account.id)
                    }
                }
            } else {
                Button("Disconnect", role: .destructive) {
                    guard let provider = selected else { return }
                    perform(provider) { client in
                        let revokeURL = try await client.disconnectIntegration(provider, id: account.id)
                        if provider == .github { gitHubRevokeURL = revokeURL }
                        accountFeedback[account.id] = nil
                    }
                }
            }
        } message: { account in
            if account.telegram != nil {
                Text("Bots will lose access to \(account.name), and its stored credentials and synced messages will be removed from SwarmHub.")
            } else if account.line != nil {
                Text("Bots will lose access to \(account.name), and its stored credentials and synced messages will be removed from SwarmHub.")
            } else if account.wechat != nil {
                Text("Bots will lose access to \(account.name), and its stored credentials and synced messages will be removed from SwarmHub.")
            } else if account.messenger != nil {
                Text("Bots will lose access to \(account.name), and its stored credentials and synced messages will be removed from SwarmHub.")
            } else if account.whatsappNumber?.isBotOwned == true {
                Text(L10n.tr("Unlinking keeps the history, contacts and settings, so you can link the number again. Deleting removes them for good."))
            } else if let whatsapp = account.whatsapp {
                if whatsapp.canPause {
                    Text("Pause disconnects temporarily while keeping the linked session so you can reconnect without scanning a QR code. Log Out & Remove unlinks this device, deletes local credentials, and removes the session from SwarmHub.")
                } else {
                    Text("Unlink this device, delete local credentials, and remove this WhatsApp session from SwarmHub.")
                }
            } else {
                Text("Bots will lose access to \(account.name) until you connect it again.")
            }
        }
    }

    @ViewBuilder private var headerActions: some View {
        if let selected {
            Button { connect(selected) } label: { Label(L10n.tr("Connect another account"), systemImage: "plus") }
                .buttonStyle(.appleProminent)
                .disabled(!canConnect(selected))
        }
        FrameRefreshButton(busy: refreshing && server != nil, disabled: server == nil || working) {
            guard !working else { return }
            pendingRefresh = Set(IntegrationProvider.allCases)
            Task { await refresh() }
        }
        Menu {
            Button("Use custom Google OAuth…") { showOAuthSetup = true }
        } label: {
            Image(systemName: "ellipsis")
        }
        .menuStyle(.button).buttonStyle(.appleIcon).menuIndicator(.hidden)
        .disabled(server == nil || working)
        .help(L10n.tr("Advanced integration options"))
        .accessibilityLabel(L10n.tr("Advanced integration options"))
    }

    /// The view switch and search on the overview; under them, on every page, the sign-in that is waiting for the person.
    @ViewBuilder private var headerBar: some View {
        VStack(alignment: .leading, spacing: 8) {
            if selected == nil {
                HStack(spacing: 12) {
                    SegmentedChoice(title: L10n.tr("View mode"),
                                    options: [(HubTab.byIntegration, L10n.tr("By Integration")), (.byBot, L10n.tr("By Bot"))],
                                    selection: $hubTab)
                        .frame(width: 280)
                    Spacer(minLength: 0)
                    FrameSearchField(prompt: L10n.tr("Search integrations"), text: $query).frame(maxWidth: 240)
                }
            }
            if let starting {
                HStack {
                    ProgressView("Starting \(starting.name) connection…").controlSize(.small)
                    if starting == .gmail {
                        Button(L10n.tr("Cancel")) { connectTask?.cancel() }.buttonStyle(.appleSecondary).controlSize(.small)
                    }
                }
            } else if case .google(let provider, _, _) = flow, selected != provider {
                HStack {
                    Text("Finish \(provider.name) authorization in your browser.").font(.callout)
                    Button(L10n.tr("Cancel")) { flow = nil }.buttonStyle(.appleSecondary).controlSize(.small)
                }
            }
        }
    }

    @ViewBuilder private var grid: some View {
        let shown = FleetTodosView.matching(query, in: IntegrationProvider.allCases) { [$0.name, $0.summary] }
        if shown.isEmpty {
            FrameStateView(kind: .empty, symbol: "magnifyingglass", title: L10n.tr("No results"),
                           detail: L10n.tr("Nothing matches “%@”.", query),
                           actionTitle: L10n.tr("Clear search")) { query = "" }
                .padding(.top, 60)
        } else {
            LazyVGrid(columns: [GridItem(.adaptive(minimum: 260), spacing: 12)], spacing: 12) {
                ForEach(shown) { provider in card(provider) }
            }
        }
    }

    private func card(_ provider: IntegrationProvider) -> some View {
        let accounts = listings[provider]?.accounts ?? []
        let connected = accounts.filter(\.isConnected)
        let attentionAccounts = accounts.filter { $0.connectionIssue != nil }
        let cardStatus = IntegrationCardStatus(accounts: accounts, loadIssue: loadIssues[provider])
        return VStack(alignment: .leading, spacing: 12) {
            HStack(spacing: 12) {
                IntegrationLogo(provider: provider)
                VStack(alignment: .leading, spacing: 3) {
                    Text(provider.name).font(.headline)
                    Text(provider.summary).font(.callout).foregroundStyle(.secondary)
                        .fixedSize(horizontal: false, vertical: true)
                    if let mode = listings[provider]?.oauthMode, mode == "custom" || mode == "broker" {
                        Text(mode == "custom" ? "Custom Google OAuth" : "One-click with SwarmHub")
                            .font(.subheadline).foregroundStyle(.secondary)
                    }
                }
                Spacer(minLength: 0)
            }
            switch cardStatus {
            case .loadIssue(let issue):
                status(issue, color: .orange)
            case .needsAttention:
                status("Needs attention", color: .orange)
                ForEach(attentionAccounts.prefix(2)) { account in
                    Text(account.name)
                        .font(.subheadline.weight(.medium))
                        .foregroundStyle(.orange)
                        .lineLimit(1)
                        .padding(.horizontal, 10).padding(.vertical, 4)
                        .background(.orange.opacity(0.10), in: Capsule())
                        .help(account.connectionIssue ?? account.name)
                }
                if !connected.isEmpty {
                    Text(connected.count == 1 ? "1 other account connected" : "\(connected.count) other accounts connected")
                        .font(.subheadline).foregroundStyle(.secondary)
                }
            case .disconnected:
                disconnectedStatus(provider)
            case .connected:
                status("Connected", color: .green)
                ForEach(connected.prefix(2)) { account in
                    Text(account.name)
                        .font(.subheadline.weight(.medium))
                        .lineLimit(1)
                        .padding(.horizontal, 10).padding(.vertical, 4)
                        .background(.primary.opacity(0.06), in: Capsule())
                        .help(account.name)
                }
                if connected.count > 2 {
                    Text("+\(connected.count - 2) more").font(.subheadline).foregroundStyle(.secondary)
                }
            }
            if let notice = notices[provider] {
                Text(notice).font(.callout).foregroundStyle(.secondary)
                    .fixedSize(horizontal: false, vertical: true)
            }
            Spacer(minLength: 0)
            HStack(spacing: 10) {
                if connected.isEmpty {
                    if flow?.provider == provider {
                        Button(provider == .whatsapp ? "View pairing" : "Cancel") {
                            if provider == .whatsapp { selected = provider }
                            else { flow = nil }
                        }
                    } else {
                        Button("Connect") { connect(provider, reusing: listings[provider]?.resumableWhatsAppAccount) }
                            .disabled(!canConnect(provider))
                            .accessibilityIdentifier("integrations.connect.\(provider.rawValue)")
                    }
                }
                if !accounts.isEmpty {
                    if !connected.isEmpty && !attentionAccounts.isEmpty {
                        Button("Manage") { selected = provider }
                            .buttonStyle(.appleProminent)
                            .tint(.orange)
                            .accessibilityLabel("Manage \(provider.name)")
                    } else {
                        Button("Manage") { selected = provider }
                            .accessibilityLabel("Manage \(provider.name)")
                    }
                }
            }
        }
        .padding(14)
        .frame(maxWidth: .infinity, minHeight: 168, alignment: .leading)
        .modifier(IntegrationPanel())
    }

    @ViewBuilder private func disconnectedStatus(_ provider: IntegrationProvider) -> some View {
        if server == nil {
            status("Set up a workspace server to connect", color: .secondary)
        } else if pendingRefresh.contains(provider) {
            status("Checking connection…", color: .secondary)
        } else if flow?.provider == provider {
            status(provider.waitingText, color: .blue)
        } else {
            status("Not connected", color: .secondary)
        }
    }

    private func status(_ text: String, color: Color) -> some View {
        HStack(spacing: 6) {
            Circle().fill(color).frame(width: 7, height: 7).accessibilityHidden(true)
            Text(text).font(.subheadline.weight(.medium)).foregroundStyle(color == .orange ? .orange : .secondary)
        }
    }

    private func detail(_ provider: IntegrationProvider) -> some View {
        let listing = listings[provider]
        return VStack(alignment: .leading, spacing: 18) {
            if let notice = notices[provider] {
                Text(notice).font(.callout).foregroundStyle(.secondary)
                    .fixedSize(horizontal: false, vertical: true)
            }
            if let issue = loadIssues[provider] {
                Text(issue).font(.callout).foregroundStyle(.orange)
                    .fixedSize(horizontal: false, vertical: true)
            }
            if provider == .github, let gitHubRevokeURL {
                Link(SwarmHubL10n.tr("Also revoke access on GitHub"), destination: gitHubRevokeURL)
                    .font(.callout.weight(.medium))
            }
            if case .google(let current, _, _) = flow, current == provider {
                HStack(spacing: 10) {
                    ProgressView().controlSize(.small)
                    Text("Waiting for Google authorization in your browser…")
                        .font(.callout.weight(.medium))
                        .foregroundStyle(.blue)
                    Spacer()
                    Button("Cancel") { flow = nil }
                }
                .padding(12)
                .background(.blue.opacity(0.08), in: RoundedRectangle(cornerRadius: 10, style: .continuous))
            }
            if let listing {
                ForEach(listing.accounts) { account in accountPanel(account, provider: provider, bots: listing.bots) }
            }
        }
    }

    private func accountPanel(_ account: IntegrationAccount, provider: IntegrationProvider, bots: [String]) -> some View {
        let names = botNames(bots, granted: Array(account.grants.keys))
        return VStack(alignment: .leading, spacing: 16) {
            HStack(alignment: .top, spacing: 12) {
                VStack(alignment: .leading, spacing: 6) {
                    HStack(spacing: 8) {
                        Text(account.name).font(.title3.weight(.semibold)).textSelection(.enabled)
                        if let label = account.label, !label.isEmpty, label.caseInsensitiveCompare(account.name) != .orderedSame {
                            Text(label)
                                .font(.caption.weight(.semibold))
                                .padding(.horizontal, 8).padding(.vertical, 3)
                                .background(.primary.opacity(0.07), in: Capsule())
                        }
                        if let owner = account.whatsappNumber?.ownerBotName {
                            Label(L10n.tr("Belongs to %@", owner), systemImage: "person.crop.circle.badge.checkmark")
                                .font(.caption.weight(.semibold))
                                .padding(.horizontal, 8).padding(.vertical, 3)
                                .background(AppColor.sky.opacity(0.12), in: Capsule())
                                .foregroundStyle(AppColor.sky)
                        }
                        if let scopeBadge = account.scopeBadge, !scopeBadge.isEmpty {
                            Text(scopeBadge)
                                .font(.caption.weight(.semibold))
                                .padding(.horizontal, 8).padding(.vertical, 3)
                                .background(
                                    (account.elevatedAccess ? Color.orange : AppColor.sky).opacity(0.12),
                                    in: Capsule()
                                )
                                .foregroundStyle(account.elevatedAccess ? Color.orange : AppColor.sky)
                        } else if let telegram = account.telegram {
                            Text(telegram.modeBadge)
                                .font(.caption.weight(.semibold))
                                .padding(.horizontal, 8).padding(.vertical, 3)
                                .background(.primary.opacity(0.08), in: Capsule())
                        } else if let line = account.line {
                            Text(line.modeBadge)
                                .font(.caption.weight(.semibold))
                                .padding(.horizontal, 8).padding(.vertical, 3)
                                .background(.primary.opacity(0.08), in: Capsule())
                        } else if let wechat = account.wechat {
                            Text(wechat.modeBadge)
                                .font(.caption.weight(.semibold))
                                .padding(.horizontal, 8).padding(.vertical, 3)
                                .background(.primary.opacity(0.08), in: Capsule())
                        } else if let messenger = account.messenger {
                            Text(messenger.modeBadge)
                                .font(.caption.weight(.semibold))
                                .padding(.horizontal, 8).padding(.vertical, 3)
                                .background(.primary.opacity(0.08), in: Capsule())
                        }
                    }
                    if let telegram = account.telegram {
                        HStack(spacing: 10) {
                            status(telegram.statusLabel, color: telegramStatusColor(telegram))
                            if let handle = telegram.handle {
                                Text(handle)
                                    .font(.subheadline)
                                    .foregroundStyle(.secondary)
                                    .textSelection(.enabled)
                            }
                            Text(telegram.statsSummary)
                                .font(.subheadline)
                                .foregroundStyle(.secondary)
                        }
                        if telegram.isMtproto, let bridge = telegram.mtprotoBridgeUrl, !bridge.isEmpty {
                            Text("Bridge: \(bridge)")
                                .font(.subheadline)
                                .foregroundStyle(.secondary)
                                .textSelection(.enabled)
                        }
                        if let error = telegram.lastError, !error.isEmpty {
                            Text(error).font(.callout).foregroundStyle(.orange)
                                .fixedSize(horizontal: false, vertical: true)
                        }
                    } else if let line = account.line {
                        HStack(spacing: 10) {
                            status(line.statusLabel, color: lineStatusColor(line))
                            if let handle = line.handle {
                                Text(handle)
                                    .font(.subheadline)
                                    .foregroundStyle(.secondary)
                                    .textSelection(.enabled)
                            }
                            Text(line.statsSummary)
                                .font(.subheadline)
                                .foregroundStyle(.secondary)
                        }
                        if line.isMessagingApi {
                            Text("Webhook path: \(line.webhookPath)")
                                .font(.subheadline)
                                .foregroundStyle(.secondary)
                                .textSelection(.enabled)
                            if let webhookUrl = line.webhookUrl, !webhookUrl.isEmpty {
                                Text("Webhook URL: \(webhookUrl)")
                                    .font(.subheadline)
                                    .foregroundStyle(.secondary)
                                    .textSelection(.enabled)
                            }
                        } else if line.isBrowserBridge {
                            if let bridge = line.bridgeUrl, !bridge.isEmpty {
                                Text("Bridge: \(bridge)")
                                    .font(.subheadline)
                                    .foregroundStyle(.secondary)
                                    .textSelection(.enabled)
                            }
                            if let sessionMode = line.sessionMode, !sessionMode.isEmpty {
                                Text("Session mode: \(sessionMode)\(line.bridgeHasSession ? " (session active)" : "")")
                                    .font(.subheadline)
                                    .foregroundStyle(.secondary)
                            }
                        }
                        if let error = line.lastError, !error.isEmpty {
                            Text(error).font(.callout).foregroundStyle(.orange)
                                .fixedSize(horizontal: false, vertical: true)
                        }
                    } else if let wechat = account.wechat {
                        HStack(spacing: 10) {
                            status(wechat.statusLabel, color: wechatStatusColor(wechat))
                            if let handle = wechat.handle {
                                Text(handle)
                                    .font(.subheadline)
                                    .foregroundStyle(.secondary)
                                    .textSelection(.enabled)
                            }
                            Text(wechat.statsSummary)
                                .font(.subheadline)
                                .foregroundStyle(.secondary)
                        }
                        if wechat.usesWebhook {
                            Text("Webhook path: \(wechat.webhookPath)")
                                .font(.subheadline)
                                .foregroundStyle(.secondary)
                                .textSelection(.enabled)
                            if let webhookUrl = wechat.webhookUrl, !webhookUrl.isEmpty {
                                Text("Webhook URL: \(webhookUrl)")
                                    .font(.subheadline)
                                    .foregroundStyle(.secondary)
                                    .textSelection(.enabled)
                            }
                        } else if wechat.isBrowserBridge {
                            if let bridge = wechat.bridgeUrl, !bridge.isEmpty {
                                Text("Bridge: \(bridge)")
                                    .font(.subheadline)
                                    .foregroundStyle(.secondary)
                                    .textSelection(.enabled)
                            } else {
                                Text("Bridge: Built-in local QR bridge")
                                    .font(.subheadline)
                                    .foregroundStyle(.secondary)
                            }
                            if let sessionMode = wechat.sessionMode, !sessionMode.isEmpty {
                                Text("Session mode: \(sessionMode)\(wechat.bridgeHasSession ? " (session active)" : "")")
                                    .font(.subheadline)
                                    .foregroundStyle(.secondary)
                            }
                        }
                        if let error = wechat.lastError, !error.isEmpty {
                            Text(error)
                                .font(.callout)
                                .foregroundStyle(.orange)
                                .fixedSize(horizontal: false, vertical: true)
                                .textSelection(.enabled)
                        }
                    } else if let messenger = account.messenger {
                        HStack(spacing: 10) {
                            status(messenger.statusLabel, color: messengerStatusColor(messenger))
                            if let handle = messenger.handle {
                                Text(handle)
                                    .font(.subheadline)
                                    .foregroundStyle(.secondary)
                                    .textSelection(.enabled)
                            }
                            Text(messenger.statsSummary)
                                .font(.subheadline)
                                .foregroundStyle(.secondary)
                        }
                        if messenger.isBrowserBridge {
                            Text("Browser Box: \(browserBoxBotLabel(for: messenger.browserBotId))")
                                .font(.subheadline)
                                .foregroundStyle(.secondary)
                            if let bridge = messenger.bridgeUrl, !bridge.isEmpty {
                                Text("Bridge: \(bridge)")
                                    .font(.subheadline)
                                    .foregroundStyle(.secondary)
                                    .textSelection(.enabled)
                            }
                        }
                        if let error = messenger.lastError, !error.isEmpty {
                            Text(error)
                                .font(.callout)
                                .foregroundStyle(.orange)
                                .fixedSize(horizontal: false, vertical: true)
                                .textSelection(.enabled)
                        }
                    } else if let whatsapp = account.whatsapp {
                        status(whatsapp.statusLabel, color: whatsapp.isConnected ? .green : (whatsapp.needsRelink ? .orange : .secondary))
                        if let error = whatsapp.lastError {
                            Text(error).font(.callout).foregroundStyle(.orange)
                                .fixedSize(horizontal: false, vertical: true)
                        }
                    } else if account.connectionIssue == nil {
                        status("Connected", color: .green)
                    }
                }
                Spacer()
                Toggle("Enabled", isOn: Binding(get: { account.enabled }, set: { enabled in
                    perform(provider) { try await $0.setIntegrationEnabled(provider, id: account.id, enabled: enabled) }
                }))
                .font(.body)
                .toggleStyle(.switch).controlSize(.small)
                .disabled(working || account.whatsapp?.isLoggedOut == true)
            }

            if account.isGoogle || account.github != nil, let issue = account.connectionIssue {
                HStack(alignment: .top, spacing: 12) {
                    Image(systemName: "exclamationmark.triangle.fill")
                        .font(.body)
                        .foregroundStyle(.orange)
                        .padding(.top, 2)
                        .accessibilityHidden(true)
                    VStack(alignment: .leading, spacing: 4) {
                        Text(L10n.tr("Needs attention"))
                            .font(.headline)
                            .foregroundStyle(.orange)
                        Text(issue)
                            .font(.callout)
                            .foregroundStyle(.primary)
                            .fixedSize(horizontal: false, vertical: true)
                    }
                    Spacer(minLength: 12)
                    Button {
                        reconnect(provider, account: account)
                    } label: {
                        Label(L10n.tr("Reconnect"), systemImage: "arrow.triangle.2.circlepath")
                    }
                    .buttonStyle(.appleProminent)
                    .tint(.orange)
                    .disabled(!canConnect(provider))
                    .accessibilityIdentifier("integrations.reconnect.\(provider.rawValue).\(account.id)")
                    .help("Re-authorize \(account.name) in place without deleting this account or losing bot permissions.")
                }
                .padding(14)
                .frame(maxWidth: .infinity, alignment: .leading)
                .background(.orange.opacity(0.10), in: RoundedRectangle(cornerRadius: 10, style: .continuous))
                .overlay {
                    RoundedRectangle(cornerRadius: 10, style: .continuous)
                        .strokeBorder(.orange.opacity(0.32), lineWidth: 1)
                }
            }

            if let whatsapp = account.whatsapp, flow == .pairing(accountID: account.id) {
                pairingPanel(whatsapp)
            }

            if let whatsapp = account.whatsapp, !whatsapp.isLoggedOut {
                whatsappSettings(whatsapp)
                    .disabled(working)
                if let number = account.whatsappNumber, number.isBotOwned {
                    botNumberSettings(number)
                } else {
                    WhatsAppCoverageNote()
                }
            }

            if let telegram = account.telegram {
                if telegram.isPairing, let qr = telegram.qr, let image = HerdrTelegram.qrImage(from: qr) {
                    VStack(alignment: .leading, spacing: 8) {
                        Text("Scan with Telegram").font(.headline)
                        Text("Open Telegram → Settings → Devices → Link Desktop Device.")
                            .font(.callout).foregroundStyle(.secondary)
                        Image(nsImage: image)
                            .interpolation(.none)
                            .resizable().scaledToFit()
                            .frame(width: 164, height: 164)
                            .padding(12).background(.white, in: RoundedRectangle(cornerRadius: 8))
                            .accessibilityLabel("Telegram pairing QR code")
                    }
                    .padding(14)
                    .background(.primary.opacity(0.04), in: RoundedRectangle(cornerRadius: 10))
                }
                telegramSettings(telegram)
                    .disabled(working)
            }

            if let line = account.line {
                if line.isPairing, let qr = line.qr, let image = HerdrLine.qrImage(from: qr) {
                    VStack(alignment: .leading, spacing: 8) {
                        Text("Scan with LINE").font(.headline)
                        Text("Open LINE on your phone and scan this QR code to pair your Personal Browser Box session.")
                            .font(.callout).foregroundStyle(.secondary)
                        Image(nsImage: image)
                            .interpolation(.none)
                            .resizable().scaledToFit()
                            .frame(width: 164, height: 164)
                            .padding(12).background(.white, in: RoundedRectangle(cornerRadius: 8))
                            .accessibilityLabel("LINE pairing QR code")
                    }
                    .padding(14)
                    .background(.primary.opacity(0.04), in: RoundedRectangle(cornerRadius: 10))
                }
                lineSettings(line)
                    .disabled(working)
            }

            if let wechat = account.wechat {
                if wechat.isPairing {
                    VStack(alignment: .leading, spacing: 8) {
                        HStack(spacing: 8) {
                            Text("Scan with WeChat — Personal (Legacy Web WeChat)").font(.headline)
                            ProgressView().controlSize(.mini)
                            Spacer()
                            Button("Refresh QR") {
                                perform(.wechat) {
                                    _ = try await $0.wechatConnect(accountId: wechat.id)
                                }
                            }
                            .controlSize(.small)
                            .disabled(working)
                        }
                        Text("Mainland China / older personal accounts only. Open WeChat on your phone, scan this QR code, and tap Confirm.")
                            .font(.callout)
                            .foregroundStyle(.secondary)
                            .fixedSize(horizontal: false, vertical: true)
                        if let qr = wechat.qr, let image = HerdrWeChat.qrImage(from: qr) {
                            Image(nsImage: image)
                                .interpolation(.none)
                                .resizable().scaledToFit()
                                .frame(width: 164, height: 164)
                                .padding(12).background(.white, in: RoundedRectangle(cornerRadius: 8))
                                .accessibilityLabel("WeChat pairing QR code")
                        } else {
                            HStack(spacing: 8) {
                                ProgressView().controlSize(.small)
                                Text("Preparing WeChat QR code…")
                                    .font(.callout)
                                    .foregroundStyle(.secondary)
                            }
                            .padding(.vertical, 8)
                        }
                        HStack(alignment: .top, spacing: 8) {
                            Image(systemName: "exclamationmark.triangle")
                                .font(.callout)
                                .foregroundStyle(.orange)
                                .padding(.top, 1)
                            Text("Tencent blocks Web WeChat on most overseas and newer personal accounts. If your phone shows “Service is unavailable for your account”, use WeCom instead.")
                                .font(.callout)
                                .foregroundStyle(.secondary)
                                .fixedSize(horizontal: false, vertical: true)
                        }
                        .padding(10)
                        .frame(maxWidth: .infinity, alignment: .leading)
                        .background(.orange.opacity(0.08), in: RoundedRectangle(cornerRadius: 8))
                    }
                    .padding(14)
                    .background(.primary.opacity(0.04), in: RoundedRectangle(cornerRadius: 10))
                }
                wechatSettings(wechat)
                    .disabled(working)
            }

            if let messenger = account.messenger {
                if messenger.requiresTakeControl {
                    VStack(alignment: .leading, spacing: 8) {
                        HStack(spacing: 8) {
                            Image(systemName: messenger.isNeedsPin ? "lock.shield" : "hand.raised.fill")
                                .foregroundStyle(.orange)
                            Text(messenger.isNeedsPin ? "Enter Messenger E2EE PIN" : "Sign in via Browser Box")
                                .font(.headline)
                            Spacer()
                            if let server, let target = browserBoxTarget(for: messenger.browserBotId) {
                                Button("Open Browser Box") {
                                    openWindow(value: BrowserBoxWindowRequest(
                                        server: server,
                                        bot: target.botID,
                                        botName: target.botName
                                    ))
                                }
                                .buttonStyle(.appleProminent)
                                .controlSize(.small)
                            }
                            Button("Check Status") {
                                perform(.messenger) { client in
                                    accountFeedback[account.id] = try await client.testIntegration(.messenger, id: account.id)
                                }
                            }
                            .controlSize(.small)
                            .disabled(working)
                        }
                        Text(messenger.takeControlHint)
                            .font(.callout)
                            .foregroundStyle(.secondary)
                            .fixedSize(horizontal: false, vertical: true)
                    }
                    .padding(14)
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .background(.orange.opacity(0.08), in: RoundedRectangle(cornerRadius: 10))
                }
                messengerSettings(messenger)
                    .disabled(working)
            }

            Divider()

            IntegrationBotAccessSummary(
                provider: provider,
                account: account,
                bots: names,
                disabled: working || account.whatsapp?.isConnected == false,
                onManage: {
                    managingAccess = AccessSheetTarget(provider: provider, accountID: account.id)
                }
            )

            if let whatsapp = account.whatsapp, whatsapp.isConnected {
                let pending = whatsapp.pendingDrafts.filter { !draftDecisions.isCompleted($0.id) }
                if !pending.isEmpty {
                    Divider()
                    Text("WhatsApp replies").font(.subheadline.weight(.semibold))
                    ForEach(pending) { draft in
                        draftRow(draft, sender: whatsapp.jid)
                    }
                }
            }

            if let telegram = account.telegram {
                let pending = telegram.pendingDrafts.filter { !draftDecisions.isCompleted($0.id) }
                if !pending.isEmpty {
                    Divider()
                    Text("Telegram drafts").font(.subheadline.weight(.semibold))
                    ForEach(pending) { draft in
                        telegramDraftRow(draft, sender: telegram.handle ?? telegram.displayName)
                    }
                }
            }

            if let line = account.line {
                let pending = line.pendingDrafts.filter { !draftDecisions.isCompleted($0.id) }
                if !pending.isEmpty {
                    Divider()
                    Text("LINE drafts").font(.subheadline.weight(.semibold))
                    ForEach(pending) { draft in
                        lineDraftRow(draft, sender: line.handle ?? line.resolvedName)
                    }
                }
            }

            if let wechat = account.wechat {
                let pending = wechat.pendingDrafts.filter { !draftDecisions.isCompleted($0.id) }
                if !pending.isEmpty {
                    Divider()
                    Text("WeChat drafts").font(.subheadline.weight(.semibold))
                    ForEach(pending) { draft in
                        wechatDraftRow(draft, sender: wechat.handle ?? wechat.resolvedName)
                    }
                }
            }

            if let messenger = account.messenger {
                let pending = messenger.pendingDrafts.filter { !draftDecisions.isCompleted($0.id) }
                if !pending.isEmpty {
                    Divider()
                    Text("Messenger drafts").font(.subheadline.weight(.semibold))
                    ForEach(pending) { draft in
                        messengerDraftRow(draft, sender: messenger.handle ?? messenger.resolvedName)
                    }
                }
            }

            if let feedback = accountFeedback[account.id] {
                Text(feedback).font(.callout).foregroundStyle(.secondary)
                    .fixedSize(horizontal: false, vertical: true)
            }
            HStack(spacing: 10) {
                if let telegram = account.telegram {
                    Button("Test") {
                        perform(.telegram) { client in
                            accountFeedback[account.id] = try await client.testIntegration(.telegram, id: account.id)
                        }
                    }
                    if telegram.isBotApi {
                        Button("Sync") {
                            perform(.telegram) { client in
                                let result = try await client.telegramSyncAccount(accountId: telegram.id)
                                accountFeedback[account.id] = result.summaryMessage
                            }
                        }
                    }
                    if telegram.isConnected {
                        Button("Disconnect") {
                            perform(.telegram) { client in
                                _ = try await client.telegramDisconnect(accountId: telegram.id)
                                accountFeedback[account.id] = nil
                            }
                        }
                    } else {
                        Button("Connect") {
                            perform(.telegram) { client in
                                _ = try await client.telegramConnect(accountId: telegram.id)
                                accountFeedback[account.id] = nil
                            }
                        }
                    }
                } else if let line = account.line {
                    Button("Test") {
                        perform(.line) { client in
                            accountFeedback[account.id] = try await client.testIntegration(.line, id: account.id)
                        }
                    }
                    if line.canSync {
                        Button("Sync") {
                            perform(.line) { client in
                                let result = try await client.lineSyncAccount(accountId: line.id)
                                accountFeedback[account.id] = result.summaryMessage
                            }
                        }
                    }
                    if line.isConnected {
                        Button("Disconnect") {
                            perform(.line) { client in
                                _ = try await client.lineDisconnect(accountId: line.id)
                                accountFeedback[account.id] = nil
                            }
                        }
                    } else {
                        Button("Connect") {
                            perform(.line) { client in
                                _ = try await client.lineConnect(accountId: line.id)
                                accountFeedback[account.id] = nil
                            }
                        }
                    }
                } else if let wechat = account.wechat {
                    Button("Test") {
                        perform(.wechat) { client in
                            accountFeedback[account.id] = try await client.testIntegration(.wechat, id: account.id)
                        }
                    }
                    if wechat.canSync {
                        Button("Sync") {
                            perform(.wechat) { client in
                                let result = try await client.wechatSyncAccount(accountId: wechat.id)
                                accountFeedback[account.id] = result.summaryMessage
                            }
                        }
                    }
                    if wechat.isConnected {
                        Button("Disconnect") {
                            perform(.wechat) { client in
                                _ = try await client.wechatDisconnect(accountId: wechat.id)
                                accountFeedback[account.id] = nil
                            }
                        }
                    } else {
                        Button("Connect") {
                            perform(.wechat) { client in
                                _ = try await client.wechatConnect(accountId: wechat.id)
                                accountFeedback[account.id] = nil
                            }
                        }
                    }
                } else if let messenger = account.messenger {
                    Button("Check Status") {
                        perform(.messenger) { client in
                            accountFeedback[account.id] = try await client.testIntegration(.messenger, id: account.id)
                        }
                    }
                    if messenger.canSync {
                        Button("Sync Now") {
                            perform(.messenger) { client in
                                let result = try await client.messengerSyncAccount(accountId: messenger.id)
                                accountFeedback[account.id] = result.summaryMessage
                            }
                        }
                    }
                    if messenger.isConnected || messenger.requiresTakeControl {
                        Button("Disconnect") {
                            perform(.messenger) { client in
                                _ = try await client.messengerDisconnect(accountId: messenger.id)
                                accountFeedback[account.id] = nil
                            }
                        }
                    } else {
                        Button("Connect") {
                            perform(.messenger) { client in
                                let result = try await client.messengerConnect(accountId: messenger.id)
                                accountFeedback[account.id] = result.summaryMessage
                            }
                        }
                    }
                } else if let whatsapp = account.whatsapp, whatsapp.isLoggedOut {
                    Text("Local session cleanup failed. Retry logout to remove this session.").font(.callout)
                    if whatsapp.cleanupFailed ?? (whatsapp.lastError != nil) {
                        Button("Retry logout") {
                            logoutWhatsApp(whatsapp.id)
                        }
                    }
                } else if let whatsapp = account.whatsapp, !whatsapp.isConnected {
                    if whatsapp.needsRelink {
                        Button(L10n.tr("Link again")) { connect(provider, reusing: whatsapp) }
                    } else {
                        Button(whatsapp.isUnlinked ? "Pair device" : "Reconnect") { connect(provider, reusing: whatsapp) }
                    }
                } else {
                    Button("Test") {
                        perform(provider) { client in
                            accountFeedback[account.id] = try await client.testIntegration(provider, id: account.id)
                        }
                    }
                    if account.isGoogle && account.connectionIssue == nil {
                        Button(L10n.tr("Reconnect")) {
                            reconnect(provider, account: account)
                        }
                        .disabled(!canConnect(provider))
                        .accessibilityIdentifier("integrations.reconnect.\(provider.rawValue).\(account.id)")
                        .help("Re-authorize \(account.name) in place without losing bot permissions.")
                    }
                }
                if account.defaults != nil {
                    Button("Edit defaults…") { defaultsAccount = account }
                }
                if account.isGoogle && !account.elevatedAccess {
                    Button(provider == .gmail ? "Authorize sending…" : "Authorize write access…") {
                        connect(provider, upgrading: account.id)
                    }
                    .help("Choose \(account.name) when Google asks which account to authorize.")
                }
                Spacer()
                if account.telegram != nil || account.line != nil || account.wechat != nil || account.messenger != nil {
                    Button("Remove", role: .destructive) { disconnectCandidate = account }
                } else if let whatsapp = account.whatsapp {
                    if !whatsapp.isLoggedOut {
                        if whatsapp.isUnlinked {
                            Button("Remove", role: .destructive) {
                                removeUnlinkedWhatsApp(whatsapp.id)
                            }
                        } else if whatsapp.needsRelink {
                            Button("Remove", role: .destructive) { disconnectCandidate = account }
                        } else if !whatsapp.canPause {
                            Button("Log Out", role: .destructive) { disconnectCandidate = account }
                        } else {
                            Button("Disconnect", role: .destructive) { disconnectCandidate = account }
                        }
                    }
                } else {
                    Button("Disconnect", role: .destructive) { disconnectCandidate = account }
                }
            }
            .disabled(working)
            if let github = account.github { gitHubSettings(github) }
        }
        .padding(18)
        .modifier(IntegrationPanel())
    }

    private func telegramStatusColor(_ account: HerdrTelegram.Account) -> Color {
        if account.isConnected { return .green }
        if account.isPairing || account.isReconnecting { return .blue }
        if account.isError || (account.lastError?.isEmpty == false) { return .orange }
        return .secondary
    }

    private func telegramSettings(_ account: HerdrTelegram.Account) -> some View {
        VStack(alignment: .leading, spacing: 6) {
            Toggle("Ingest group chats", isOn: Binding(get: { account.ingestGroups }, set: { enabled in
                perform(.telegram) {
                    _ = try await $0.telegramUpdateAccount(accountId: account.id, .init(ingestGroups: enabled))
                }
            }))
        }
    }

    private func lineStatusColor(_ account: HerdrLine.Account) -> Color {
        if account.isConnected { return .green }
        if account.isPairing || account.isReconnecting { return .blue }
        if account.isError || (account.lastError?.isEmpty == false) { return .orange }
        return .secondary
    }

    private func lineSettings(_ account: HerdrLine.Account) -> some View {
        VStack(alignment: .leading, spacing: 6) {
            Toggle("Ingest group chats", isOn: Binding(get: { account.ingestGroups }, set: { enabled in
                perform(.line) {
                    _ = try await $0.lineUpdateAccount(accountId: account.id, .init(ingestGroups: enabled))
                }
            }))
        }
    }

    private func wechatStatusColor(_ account: HerdrWeChat.Account) -> Color {
        if account.isConnected { return .green }
        if account.isPairing || account.isReconnecting { return .blue }
        if account.isError || (account.lastError?.isEmpty == false) { return .orange }
        return .secondary
    }

    private func wechatSettings(_ account: HerdrWeChat.Account) -> some View {
        VStack(alignment: .leading, spacing: 6) {
            Toggle("Ingest group chats", isOn: Binding(get: { account.ingestGroups }, set: { enabled in
                perform(.wechat) {
                    _ = try await $0.wechatUpdateAccount(accountId: account.id, .init(ingestGroups: enabled))
                }
            }))
        }
    }

    private func messengerStatusColor(_ account: HerdrMessenger.Account) -> Color {
        if account.isConnected { return .green }
        if account.requiresTakeControl || account.isError || (account.lastError?.isEmpty == false) { return .orange }
        return .secondary
    }

    private func messengerSettings(_ account: HerdrMessenger.Account) -> some View {
        VStack(alignment: .leading, spacing: 6) {
            Toggle("Ingest group chats", isOn: Binding(get: { account.ingestGroups }, set: { enabled in
                perform(.messenger) {
                    _ = try await $0.messengerUpdateAccount(accountId: account.id, .init(ingestGroups: enabled))
                }
            }))
        }
    }

    private func whatsappSettings(_ account: HerdrWhatsApp.Account) -> some View {
        VStack(alignment: .leading, spacing: 6) {
            Toggle("Ingest group chats", isOn: Binding(get: { account.ingestGroups }, set: { enabled in
                perform(.whatsapp) {
                    _ = try await $0.whatsappUpdateAccount(accountId: account.id, ingestGroups: enabled)
                }
            }))
            Toggle("Allow self-chat draft previews", isOn: Binding(get: { account.selfChatDrafts }, set: { enabled in
                perform(.whatsapp) {
                    _ = try await $0.whatsappUpdateAccount(accountId: account.id, selfChatDrafts: enabled)
                }
            }))
        }
    }

    /// Who the number belongs to, who may write to that bot, and the people it knows.
    @ViewBuilder private func botNumberSettings(_ number: WhatsAppAccount) -> some View {
        let listing = listings[.whatsapp]
        WhatsAppNumberSettings(
            account: number,
            bots: listing?.bots ?? [],
            numbers: listing?.whatsappNumbers ?? [],
            save: { change in
                perform(.whatsapp) { _ = try await $0.whatsappNumbers.updateWhatsAppAccount(id: number.id, change) }
            }
        )
        .disabled(working)
        if let backend = try? client() {
            Divider()
            WhatsAppContactsView(
                backend: backend.whatsappNumbers,
                accountID: number.id,
                requests: number.contactRequests,
                onChanged: { Task { await reloadWhatsApp() } }
            )
            .id(number.id)
        }
    }

    private func telegramDraftRow(_ draft: HerdrTelegram.OutboundDraft, sender: String?) -> some View {
        VStack(alignment: .leading, spacing: 6) {
            Text("From \(sender ?? "Telegram account")").font(.subheadline).foregroundStyle(.secondary).textSelection(.enabled)
            Text("To \(draft.recipientLabel)").font(.body.weight(.semibold))
                .fixedSize(horizontal: false, vertical: true).textSelection(.enabled)
            Text("Draft by \(draft.botName)").font(.subheadline)
            if !draft.recipientName.isEmpty && draft.recipientName != draft.chatId {
                Text("Label \(draft.recipientName)").font(.subheadline).foregroundStyle(.secondary)
            }
            Text(draft.body).font(.body).textSelection(.enabled)
            if draft.canApprove {
                HStack {
                    Button("Approve & Send") { decideTelegramDraft(draft.id, action: .approve) }
                        .buttonStyle(.appleProminent)
                    Button("Reject", role: .destructive) { decideTelegramDraft(draft.id, action: .reject) }
                }
                .disabled(working || !draftDecisions.canDecide(draft.id))
            } else if draft.canDismiss {
                Text("Delivery unconfirmed. Check Telegram before sending another message.")
                    .font(.callout).foregroundStyle(.orange)
                Button("Dismiss") { decideTelegramDraft(draft.id, action: .dismiss) }
                    .disabled(working || !draftDecisions.canDecide(draft.id))
            }
        }
        .frame(maxWidth: .infinity, alignment: .leading)
        .padding(12)
        .background(.primary.opacity(0.04), in: RoundedRectangle(cornerRadius: 10))
    }

    private func lineDraftRow(_ draft: HerdrLine.OutboundDraft, sender: String?) -> some View {
        VStack(alignment: .leading, spacing: 6) {
            Text("From \(sender ?? "LINE account")").font(.subheadline).foregroundStyle(.secondary).textSelection(.enabled)
            Text("To \(draft.recipientLabel)").font(.body.weight(.semibold))
                .fixedSize(horizontal: false, vertical: true).textSelection(.enabled)
            Text("Draft by \(draft.botName)").font(.subheadline)
            if !draft.recipientName.isEmpty && draft.recipientName != draft.chatId {
                Text("Label \(draft.recipientName)").font(.subheadline).foregroundStyle(.secondary)
            }
            Text(draft.body).font(.body).textSelection(.enabled)
            if draft.canApprove {
                HStack {
                    Button("Approve & Send") { decideLineDraft(draft.id, action: .approve) }
                        .buttonStyle(.appleProminent)
                    Button("Reject", role: .destructive) { decideLineDraft(draft.id, action: .reject) }
                }
                .disabled(working || !draftDecisions.canDecide(draft.id))
            } else if draft.canDismiss {
                Text("Delivery unconfirmed. Check LINE before sending another message.")
                    .font(.callout).foregroundStyle(.orange)
                Button("Dismiss") { decideLineDraft(draft.id, action: .dismiss) }
                    .disabled(working || !draftDecisions.canDecide(draft.id))
            } else if draft.status == "approved" {
                Text("Sending…")
                    .font(.subheadline)
                    .foregroundStyle(.secondary)
            }
        }
        .frame(maxWidth: .infinity, alignment: .leading)
        .padding(12)
        .background(.primary.opacity(0.04), in: RoundedRectangle(cornerRadius: 10))
    }

    private func wechatDraftRow(_ draft: HerdrWeChat.OutboundDraft, sender: String?) -> some View {
        VStack(alignment: .leading, spacing: 6) {
            Text("From \(sender ?? "WeChat account")").font(.subheadline).foregroundStyle(.secondary).textSelection(.enabled)
            Text("To \(draft.recipientLabel)").font(.body.weight(.semibold))
                .fixedSize(horizontal: false, vertical: true).textSelection(.enabled)
            Text("Draft by \(draft.botName)").font(.subheadline)
            if !draft.recipientName.isEmpty && draft.recipientName != draft.chatId {
                Text("Label \(draft.recipientName)").font(.subheadline).foregroundStyle(.secondary)
            }
            Text(draft.body).font(.body).textSelection(.enabled)
            if draft.canApprove {
                HStack {
                    Button("Approve & Send") { decideWeChatDraft(draft.id, action: .approve) }
                        .buttonStyle(.appleProminent)
                    Button("Reject", role: .destructive) { decideWeChatDraft(draft.id, action: .reject) }
                }
                .disabled(working || !draftDecisions.canDecide(draft.id))
            } else if draft.canDismiss {
                Text("Delivery unconfirmed. Check WeChat before sending another message.")
                    .font(.callout).foregroundStyle(.orange)
                Button("Dismiss") { decideWeChatDraft(draft.id, action: .dismiss) }
                    .disabled(working || !draftDecisions.canDecide(draft.id))
            } else if draft.isInFlight {
                Text("Sending…")
                    .font(.subheadline)
                    .foregroundStyle(.secondary)
            }
        }
        .frame(maxWidth: .infinity, alignment: .leading)
        .padding(12)
        .background(.primary.opacity(0.04), in: RoundedRectangle(cornerRadius: 10))
    }

    private func messengerDraftRow(_ draft: HerdrMessenger.OutboundDraft, sender: String?) -> some View {
        VStack(alignment: .leading, spacing: 6) {
            Text("From \(sender ?? "Messenger account")").font(.subheadline).foregroundStyle(.secondary).textSelection(.enabled)
            Text("To \(draft.recipientLabel)").font(.body.weight(.semibold))
                .fixedSize(horizontal: false, vertical: true).textSelection(.enabled)
            Text("Draft by \(draft.botName)").font(.subheadline)
            if !draft.recipientName.isEmpty && draft.recipientName != draft.chatId {
                Text("Label \(draft.recipientName)").font(.subheadline).foregroundStyle(.secondary)
            }
            Text(draft.body).font(.body).textSelection(.enabled)
            if draft.canApprove {
                HStack {
                    Button("Approve & Send") { decideMessengerDraft(draft.id, action: .approve) }
                        .buttonStyle(.appleProminent)
                    Button("Reject", role: .destructive) { decideMessengerDraft(draft.id, action: .reject) }
                }
                .disabled(working || !draftDecisions.canDecide(draft.id))
            } else if draft.canDismiss {
                Text("Delivery unconfirmed. Check Messenger before sending another message.")
                    .font(.callout).foregroundStyle(.orange)
                Button("Dismiss") { decideMessengerDraft(draft.id, action: .dismiss) }
                    .disabled(working || !draftDecisions.canDecide(draft.id))
            } else if draft.isInFlight {
                Text("Sending…")
                    .font(.subheadline)
                    .foregroundStyle(.secondary)
            }
        }
        .frame(maxWidth: .infinity, alignment: .leading)
        .padding(12)
        .background(.primary.opacity(0.04), in: RoundedRectangle(cornerRadius: 10))
    }

    private func draftRow(_ draft: HerdrWhatsApp.OutboundDraft, sender: String?) -> some View {
        VStack(alignment: .leading, spacing: 6) {
            Text("From \(sender ?? "Unknown account")").font(.subheadline).foregroundStyle(.secondary).textSelection(.enabled)
            Text("To \(draft.recipientLabel)").font(.body.weight(.semibold))
                .fixedSize(horizontal: false, vertical: true).textSelection(.enabled)
            Text("Draft by \(draft.botName)").font(.subheadline)
            if !draft.recipientName.isEmpty && draft.recipientName != draft.chatJid {
                Text("Label \(draft.recipientName)").font(.subheadline).foregroundStyle(.secondary)
            }
            Text(draft.body).font(.body).textSelection(.enabled)
            if draft.canApprove {
                HStack {
                    Button("Approve & Send") { decideDraft(draft.id, action: .approve) }
                        .buttonStyle(.appleProminent)
                        .disabled(sender?.isEmpty != false)
                    Button("Reject", role: .destructive) { decideDraft(draft.id, action: .reject) }
                }
                .disabled(working || !draftDecisions.canDecide(draft.id))
            } else if draft.canDismiss {
                Text("Delivery unconfirmed. Check WhatsApp before sending another message.")
                    .font(.callout).foregroundStyle(.orange)
                Button("Dismiss") { decideDraft(draft.id, action: .dismiss) }
                    .disabled(working || !draftDecisions.canDecide(draft.id))
            }
        }
        .frame(maxWidth: .infinity, alignment: .leading)
        .padding(12)
        .background(.primary.opacity(0.04), in: RoundedRectangle(cornerRadius: 10))
    }

    private func pairingPanel(_ account: HerdrWhatsApp.Account) -> some View {
        VStack(alignment: .leading, spacing: 10) {
            Text(L10n.tr("Link WhatsApp")).font(.headline)
            if let backend = try? client() {
                WhatsAppLinkView(
                    backend: backend.whatsappNumbers,
                    accountID: account.id,
                    phoneNumber: account.phoneNumber,
                    preparingHint: listings[.whatsapp]?.bridgeHint,
                    onLinked: {
                        flow = nil
                        Task { await reloadWhatsApp() }
                    }
                )
                .id(account.id)
            }
            Button(account.isUnlinked ? "Cancel pairing" : "Stop waiting") {
                cancelPairing(account)
            }
        }
        .frame(maxWidth: .infinity, alignment: .leading)
        .padding(14)
        .background(.primary.opacity(0.04), in: RoundedRectangle(cornerRadius: 10))
    }

    private func botNames(_ listed: [String], granted: [String]) -> [String] {
        let local = server.map { store.herdrBots(on: $0).map(\.name) } ?? []
        var seen = Set<String>()
        return (listed + local + granted).filter { seen.insert($0.lowercased()).inserted }
            .sorted { $0.localizedCaseInsensitiveCompare($1) == .orderedAscending }
    }

    private var isCurrentServer: Bool {
        guard let server else { return false }
        return store.herdrConfigured && store.theHerdrServer == server
    }

    private func client() throws -> HerdrClient {
        guard let server, isCurrentServer else { throw HerdrClient.Failure.invalidURL }
        return try store.herdrClient(for: server)
    }

    private func oauthClient() throws -> HerdrClient {
        guard let server, isCurrentServer else { throw HerdrClient.Failure.invalidURL }
        return try store.herdrSSHTunnelClient(for: server)
    }

    private func refresh() async {
        pendingRefresh = Set(IntegrationProvider.allCases)
        defer { pendingRefresh.removeAll() }
        guard server != nil else { return }
        guard let client = try? client() else {
            for provider in IntegrationProvider.allCases { loadIssues[provider] = "Workspace server unavailable" }
            return
        }
        await withTaskGroup(of: (IntegrationProvider, IntegrationListing?).self) { group in
            for provider in IntegrationProvider.allCases {
                group.addTask { (provider, try? await client.integrationAccounts(provider)) }
            }
            for await (provider, listing) in group {
                guard !Task.isCancelled, isCurrentServer else { return }
                pendingRefresh.remove(provider)
                if let listing {
                    record(listing, for: provider)
                    if provider == .gmail { notices[provider] = nil }
                } else { loadIssues[provider] = "Couldn’t load connection status" }
            }
        }
    }

    private func record(_ listing: IntegrationListing, for provider: IntegrationProvider) {
        listings[provider] = listing
        loadIssues[provider] = nil
        if provider == .whatsapp || provider == .telegram || provider == .line || provider == .wechat || provider == .messenger { draftDecisions.reconcile() }
        if let server, !listing.connectedAccounts.isEmpty {
            store.integrationStatusServer = server
        } else if listings.count == IntegrationProvider.allCases.count,
                  listings.values.allSatisfy({ $0.connectedAccounts.isEmpty }) {
            store.integrationStatusServer = nil
        }
    }

    private func reconnect(_ provider: IntegrationProvider, account: IntegrationAccount) {
        guard account.isGoogle, canConnect(provider) else { return }
        busy = true
        starting = provider
        notices[provider] = nil
        accountFeedback[account.id] = nil
        connectTask = Task {
            defer { busy = false; starting = nil; connectTask = nil }
            do {
                let client = try client()
                let listing = try await client.integrationAccounts(provider)
                guard !Task.isCancelled, isCurrentServer else { return }
                record(listing, for: provider)
                if provider == .gmail, let notice = GmailConnect.setupNotice(listing) {
                    notices[provider] = notice
                    return
                }
                guard listing.ready else {
                    notices[provider] = "Google OAuth isn’t enabled on this server yet."
                    return
                }
                guard listing.vaultReady else {
                    notices[provider] = "This server can’t save Google connections yet."
                    return
                }
                let live = listing.accounts.first(where: { $0.id == account.id }) ?? account
                var driveFolderID: String?
                if case .drive(let folderID) = live.defaults { driveFolderID = folderID }
                let elevated = live.elevatedAccess
                let goal = IntegrationOAuthGoal.reconnect(account: live, requireElevated: elevated)
                let oauth = try oauthClient()
                let url = try await oauth.integrationOAuthURL(
                    provider,
                    elevated: elevated,
                    driveFolderID: driveFolderID,
                    accountID: live.id,
                    loginHint: live.name
                )
                guard !Task.isCancelled, isCurrentServer, url.scheme == "https", url.host != nil else {
                    throw HerdrClient.Failure.invalidURL
                }
                let attempt = ConnectFlow.google(provider, goal: goal, attemptID: UUID())
                flow = attempt
                if !openBrowser(url), flow == attempt {
                    flow = nil
                    notices[provider] = "Couldn’t open your browser. Try Reconnect again."
                }
            } catch {
                guard !Task.isCancelled, isCurrentServer else { return }
                if provider == .gmail || error as? HerdrGmail.AuthorizationError == .callbackPort {
                    notices[provider] = GmailConnect.failureNotice(error)
                    return
                }
                notices[provider] = "Couldn’t start Google re-authorization. Refresh and try again."
            }
        }
    }

    private func connect(_ provider: IntegrationProvider, reusing: HerdrWhatsApp.Account? = nil, upgrading accountID: String? = nil) {
        guard canConnect(provider) else { return }
        if provider == .telegram {
            notices[.telegram] = nil
            showTelegramConnect = true
            return
        }
        if provider == .line {
            notices[.line] = nil
            showLineConnect = true
            return
        }
        if provider == .wechat {
            notices[.wechat] = nil
            showWeChatConnect = true
            return
        }
        if provider == .messenger {
            notices[.messenger] = nil
            showMessengerConnect = true
            return
        }
        if provider == .github {
            signInToGitHub()
            return
        }
        busy = true
        starting = provider
        notices[provider] = nil
        connectTask = Task {
            defer { busy = false; starting = nil; connectTask = nil }
            do {
                let client = try client()
                var listing: IntegrationListing
                if provider == .whatsapp, let current = listings[provider], loadIssues[provider] == nil { listing = current }
                else { listing = try await client.integrationAccounts(provider) }
                guard !Task.isCancelled, isCurrentServer else { return }
                record(listing, for: provider)
                if provider == .gmail, let notice = GmailConnect.setupNotice(listing) {
                    notices[provider] = notice
                    return
                }
                guard listing.ready else {
                    notices[provider] = provider == .whatsapp
                        ? (listing.bridgeHint ?? "WhatsApp pairing is unavailable on this server.")
                        : "Google OAuth isn’t enabled on this server yet."
                    return
                }
                if provider == .whatsapp {
                    // A new number first needs to know whom it is for.
                    guard let reusing else {
                        showWhatsAppConnect = true
                        return
                    }
                    let account: HerdrWhatsApp.Account
                    if reusing.isPairing {
                        account = reusing
                    } else if reusing.needsRelink {
                        _ = try await client.whatsappNumbers.relinkWhatsAppAccount(id: reusing.id, phoneNumber: nil)
                        let refreshed = try await client.integrationAccounts(.whatsapp)
                        guard isCurrentServer else { return }
                        record(refreshed, for: provider)
                        selected = .whatsapp
                        flow = .pairing(accountID: reusing.id)
                        return
                    } else {
                        account = try await client.whatsappConnect(accountId: reusing.id)
                    }
                    guard isCurrentServer else { return }
                    var entry = IntegrationAccount(whatsapp: account)
                    entry.whatsappNumber = listing.accounts.first { $0.id == account.id }?.whatsappNumber
                    listing.accounts.removeAll { $0.id == account.id }
                    listing.accounts.insert(entry, at: 0)
                    record(listing, for: provider)
                    selected = .whatsapp
                    flow = .pairing(accountID: account.id)
                } else {
                    guard listing.vaultReady else {
                        notices[provider] = "This server can’t save Google connections yet."
                        return
                    }
                    let goal: IntegrationOAuthGoal
                    var driveFolderID: String?
                    if let accountID {
                        guard let account = listing.accounts.first(where: { $0.id == accountID }) else {
                            notices[provider] = "This account is no longer connected."
                            return
                        }
                        guard !account.elevatedAccess else { return }
                        goal = .elevatedAccess(accountID: accountID)
                        if case .drive(let folderID) = account.defaults { driveFolderID = folderID }
                    } else {
                        goal = .connect(provider, listing: listing)
                    }
                    let oauth = try oauthClient()
                    let url = try await oauth.integrationOAuthURL(
                        provider, elevated: accountID != nil || provider == .gmail, driveFolderID: driveFolderID
                    )
                    guard !Task.isCancelled, isCurrentServer, url.scheme == "https", url.host != nil else {
                        throw HerdrClient.Failure.invalidURL
                    }
                    let attempt = ConnectFlow.google(provider, goal: goal, attemptID: UUID())
                    flow = attempt
                    if !openBrowser(url), flow == attempt {
                        flow = nil
                        notices[provider] = "Couldn’t open your browser. Try Connect again."
                    }
                }
            } catch {
                guard !Task.isCancelled, isCurrentServer else { return }
                if provider == .gmail || error as? HerdrGmail.AuthorizationError == .callbackPort {
                    notices[provider] = GmailConnect.failureNotice(error)
                    return
                }
                notices[provider] = provider == .whatsapp
                    ? "Couldn’t start pairing. Refresh and try again."
                    : "Couldn’t start Google authorization. Refresh and try again."
            }
        }
    }

    /// Signs in to GitHub, or in again. An account keeps its bots' rights either way.
    private func signInToGitHub(replacingTokenOf accountID: String? = nil) {
        guard canConnect(.github), let github = try? client().github else { return }
        notices[.github] = nil
        gitHubRevokeURL = nil
        flow = .github
        gitHubSignIn = GitHubSignInTarget(
            model: GitHubSignInModel(backend: github) { await reloadGitHub() },
            tokenAccountID: accountID
        )
    }

    private func reloadGitHub() async {
        guard let listing = try? await client().integrationAccounts(.github), isCurrentServer else { return }
        record(listing, for: .github)
    }

    private func gitHubActions(accountID: String) -> GitHubBotAccessActions {
        GitHubBotAccessActions(
            installURL: listings[.github]?.gitHubInstallURL,
            load: { try await client().github.listGitHubRepos(accountID: accountID) },
            save: { bot, access, repos in
                do {
                    try await client().github.setGitHubGrant(
                        accountID: accountID, botName: bot, access: access.shared, repos: repos
                    )
                    await reloadGitHub()
                    return nil
                } catch {
                    return error.localizedDescription
                }
            }
        )
    }

    /// Repositories at GitHub, a new sign-in, and what bots want to post through this account.
    @ViewBuilder private func gitHubSettings(_ account: MobileIntegrationAccount) -> some View {
        HStack(spacing: 10) {
            if account.gitHubAuth == .app, let installURL = listings[.github]?.gitHubInstallURL {
                Button(SwarmHubL10n.tr("Choose repositories")) { _ = openBrowser(installURL) }
            }
            Button(SwarmHubL10n.tr(account.gitHubAuth == .pat ? "Replace token" : "Reconnect")) {
                signInToGitHub(replacingTokenOf: account.gitHubAuth == .pat ? account.id : nil)
            }
            .disabled(!canConnect(.github))
            .accessibilityIdentifier("integrations.reconnect.github.\(account.id)")
        }
        if account.gitHubAuth == .pat { GitHubTokenLimitsNote() }
        GitHubRightsNote()
        if let github = try? client().github {
            GitHubDraftList(
                backend: github, accountID: account.id, title: SwarmHubL10n.tr("Waiting for your approval")
            )
            .id(account.id)
        }
    }

    private func watch(_ attempt: ConnectFlow) async {
        if attempt == .github { return }
        let provider = attempt.provider
        guard let client = try? client() else {
            if attempt == flow {
                flow = nil
                notices[provider] = "Check the workspace connection, then refresh and retry."
            }
            return
        }
        // Keep retrying brief network failures while the browser or linked device is completing.
        // Typing a code on the phone, or asking for a second one, takes longer than scanning.
        let deadline = ContinuousClock.now + .seconds(provider == .whatsapp ? 600 : 180)
        while ContinuousClock.now < deadline {
            guard !Task.isCancelled, isCurrentServer, attempt == flow else { return }
            if let listing = try? await client.integrationAccounts(provider) {
                guard !Task.isCancelled, isCurrentServer, attempt == flow else { return }
                record(listing, for: provider)
                switch attempt {
                case .github:
                    return
                case .google(_, let goal, _):
                    if goal.isComplete(in: listing.accounts) {
                        flow = nil
                        return
                    }
                case .pairing(let id):
                    if let account = listing.accounts.first(where: { $0.id == id })?.whatsapp {
                        if account.isConnected || account.isLoggedOut {
                            flow = nil
                            return
                        }
                        if let error = account.lastError, !account.isPairing, !account.isReconnecting {
                            // Only setup errors are written for display. Worker stderr may contain private data.
                            notices[provider] = error.hasPrefix("WhatsApp setup failed.")
                                ? error : "Pairing stopped. Choose Connect to retry."
                            flow = nil
                            if account.isUnlinked {
                                _ = try? await client.whatsappDeleteAccount(accountId: id, onlyUnlinked: true)
                                if let refreshed = try? await client.integrationAccounts(.whatsapp), isCurrentServer {
                                    record(refreshed, for: .whatsapp)
                                }
                            }
                            return
                        }
                    } else {
                        flow = nil
                        return
                    }
                }
            }
            do { try await Task.sleep(for: .seconds(2)) } catch { return }
        }
        guard !Task.isCancelled, isCurrentServer, attempt == flow else { return }
        if case .pairing(let id) = attempt,
           listings[.whatsapp]?.accounts.first(where: { $0.id == id })?.whatsapp?.isUnlinked == true {
            _ = try? await client.whatsappDeleteAccount(accountId: id, onlyUnlinked: true)
            if let refreshed = try? await client.integrationAccounts(.whatsapp), isCurrentServer {
                record(refreshed, for: .whatsapp)
            }
        }
        notices[provider] = provider == .whatsapp
            ? "Pairing expired. Choose Connect to try again."
            : "Authorization timed out. Refresh if you finished in your browser, or start again."
        flow = nil
    }

    private func cancelPairing(_ account: HerdrWhatsApp.Account) {
        flow = nil
        guard account.isUnlinked else { return }
        removeUnlinkedWhatsApp(account.id)
    }

    private func removeUnlinkedWhatsApp(_ accountID: String) {
        if flow == .pairing(accountID: accountID) {
            flow = nil
        }
        perform(.whatsapp) { client in
            _ = try await client.whatsappDeleteAccount(accountId: accountID, onlyUnlinked: true)
            accountFeedback[accountID] = nil
        }
    }

    private func logoutWhatsApp(_ accountID: String) {
        if flow == .pairing(accountID: accountID) {
            flow = nil
        }
        perform(.whatsapp) { client in
            let result = try await client.whatsappLogout(accountId: accountID)
            accountFeedback[accountID] = nil
            if result.remoteUnlinked == false, let warning = result.lastError, !warning.isEmpty {
                notices[.whatsapp] = warning
            }
        }
    }

    /// Deletes a bot's number with its history. Logging out alone would keep both.
    private func deleteWhatsApp(_ accountID: String) {
        if flow == .pairing(accountID: accountID) {
            flow = nil
        }
        perform(.whatsapp) { client in
            let result = try await client.whatsappDeleteAccount(accountId: accountID)
            accountFeedback[accountID] = nil
            if result.remoteUnlinked == false, let warning = result.lastError, !warning.isEmpty {
                notices[.whatsapp] = warning
            }
        }
    }

    private func reloadWhatsApp() async {
        guard let listing = try? await client().integrationAccounts(.whatsapp), isCurrentServer else { return }
        record(listing, for: .whatsapp)
    }

    private func decideDraft(_ draftID: String, action: HerdrWhatsApp.DraftAction) {
        guard !working, draftDecisions.canDecide(draftID) else { return }
        busy = true
        notices[.whatsapp] = nil
        Task {
            defer { busy = false }
            guard let client = try? client() else { return }
            let result = await client.decideIntegrationDraft(draftID, action: action)
            guard isCurrentServer else { return }
            switch result.decision {
            case .success:
                draftDecisions.recordResult(for: draftID, succeeded: true)
            case .failure(let error):
                draftDecisions.recordResult(for: draftID, succeeded: false)
                notices[.whatsapp] = error.localizedDescription
            }
            switch result.listing {
            case .success(let listing):
                record(listing, for: .whatsapp)
            case .failure:
                loadIssues[.whatsapp] = "Couldn’t refresh pending replies. Choose Refresh to check their status."
            }
        }
    }

    private func decideTelegramDraft(_ draftID: String, action: HerdrTelegram.DraftAction) {
        guard !working, draftDecisions.canDecide(draftID) else { return }
        busy = true
        notices[.telegram] = nil
        Task {
            defer { busy = false }
            guard let client = try? client() else { return }
            let result = await client.decideTelegramDraft(draftID, action: action)
            guard isCurrentServer else { return }
            switch result.decision {
            case .success:
                draftDecisions.recordResult(for: draftID, succeeded: true)
            case .failure(let error):
                draftDecisions.recordResult(for: draftID, succeeded: false)
                notices[.telegram] = error.localizedDescription
            }
            switch result.listing {
            case .success(let listing):
                record(listing, for: .telegram)
            case .failure:
                loadIssues[.telegram] = "Couldn’t refresh pending drafts. Choose Refresh to check their status."
            }
        }
    }

    private func decideLineDraft(_ draftID: String, action: HerdrLine.DraftAction) {
        guard !working, draftDecisions.canDecide(draftID) else { return }
        busy = true
        notices[.line] = nil
        Task {
            defer { busy = false }
            guard let client = try? client() else { return }
            let result = await client.decideLineDraft(draftID, action: action)
            guard isCurrentServer else { return }
            switch result.decision {
            case .success:
                draftDecisions.recordResult(for: draftID, succeeded: true)
            case .failure(let error):
                draftDecisions.recordResult(for: draftID, succeeded: false)
                notices[.line] = error.localizedDescription
            }
            switch result.listing {
            case .success(let listing):
                record(listing, for: .line)
            case .failure:
                loadIssues[.line] = "Couldn’t refresh pending drafts. Choose Refresh to check their status."
            }
        }
    }

    private func decideWeChatDraft(_ draftID: String, action: HerdrWeChat.DraftAction) {
        guard !working, draftDecisions.canDecide(draftID) else { return }
        busy = true
        notices[.wechat] = nil
        Task {
            defer { busy = false }
            guard let client = try? client() else { return }
            let result = await client.decideWeChatDraft(draftID, action: action)
            guard isCurrentServer else { return }
            switch result.decision {
            case .success:
                draftDecisions.recordResult(for: draftID, succeeded: true)
            case .failure(let error):
                draftDecisions.recordResult(for: draftID, succeeded: false)
                notices[.wechat] = error.localizedDescription
            }
            switch result.listing {
            case .success(let listing):
                record(listing, for: .wechat)
            case .failure:
                loadIssues[.wechat] = "Couldn’t refresh pending drafts. Choose Refresh to check their status."
            }
        }
    }

    private func decideMessengerDraft(_ draftID: String, action: HerdrMessenger.DraftAction) {
        guard !working, draftDecisions.canDecide(draftID) else { return }
        busy = true
        notices[.messenger] = nil
        Task {
            defer { busy = false }
            guard let client = try? client() else { return }
            let result = await client.decideMessengerDraft(draftID, action: action)
            guard isCurrentServer else { return }
            switch result.decision {
            case .success:
                draftDecisions.recordResult(for: draftID, succeeded: true)
            case .failure(let error):
                draftDecisions.recordResult(for: draftID, succeeded: false)
                notices[.messenger] = error.localizedDescription
            }
            switch result.listing {
            case .success(let listing):
                record(listing, for: .messenger)
            case .failure:
                loadIssues[.messenger] = "Couldn’t refresh pending drafts. Choose Refresh to check their status."
            }
        }
    }

    private func applyBulkGrants(
        _ updates: [IntegrationBulkGrantUpdate],
        provider: IntegrationProvider,
        accountID: String
    ) {
        guard !updates.isEmpty, !working else { return }
        busy = true
        bulkApplyingAccountID = accountID
        notices[provider] = nil
        accountFeedback[accountID] = nil
        Task {
            defer {
                busy = false
                if bulkApplyingAccountID == accountID { bulkApplyingAccountID = nil }
            }
            do {
                let client = try client()
                let result = try await client.setIntegrationGrantsBulk(provider, id: accountID, updates: updates)
                let listing = try await client.integrationAccounts(provider)
                guard isCurrentServer else { return }
                record(listing, for: provider)
                if let summary = result.summaryMessage {
                    accountFeedback[accountID] = summary
                }
            } catch {
                guard isCurrentServer else { return }
                if let listing = try? await client().integrationAccounts(provider), isCurrentServer {
                    record(listing, for: provider)
                }
                notices[provider] = error.localizedDescription
            }
        }
    }

    private func perform(_ provider: IntegrationProvider, action: @escaping (HerdrClient) async throws -> Void) {
        guard !working else { return }
        busy = true
        notices[provider] = nil
        Task {
            defer { busy = false }
            do {
                let client = try client()
                try await action(client)
                let listing = try await client.integrationAccounts(provider)
                guard isCurrentServer else { return }
                record(listing, for: provider)
            } catch {
                guard isCurrentServer else { return }
                // Logout can commit revocation before credential cleanup fails.
                if provider == .whatsapp, let listing = try? await client().integrationAccounts(.whatsapp),
                   isCurrentServer {
                    record(listing, for: .whatsapp)
                }
                notices[provider] = error.localizedDescription
            }
        }
    }
}

private struct IntegrationPanel: ViewModifier {
    func body(content: Content) -> some View {
        content
            .background(AppColor.raised, in: RoundedRectangle(cornerRadius: FrameMetrics.cardCorner, style: .continuous))
            .overlay {
                RoundedRectangle(cornerRadius: FrameMetrics.cardCorner, style: .continuous)
                    .strokeBorder(AppColor.separator)
                    .allowsHitTesting(false)
            }
    }
}

private struct IntegrationDefaultsEditor: View {
    let accountName: String
    let defaults: IntegrationDefaults
    let save: (IntegrationDefaults) async throws -> Void

    @Environment(\.dismiss) private var dismiss
    @State private var defaultID = ""
    @State private var timezone = ""
    @State private var saving = false
    @State private var error: String?

    private var editedDefaults: IntegrationDefaults? {
        switch defaults {
        case .calendar: IntegrationDefaults(calendarID: defaultID, timezone: timezone)
        case .drive: IntegrationDefaults(driveFolderID: defaultID)
        }
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 12) {
            Text("Edit defaults").font(.title2.weight(.semibold))
            Text(accountName).foregroundStyle(.secondary)
            switch defaults {
            case .calendar:
                TextField("Default calendar ID", text: $defaultID)
                TextField("Time zone (e.g. UTC, Europe/Warsaw)", text: $timezone)
            case .drive:
                TextField("Default folder ID (leave blank for My Drive)", text: $defaultID)
                    .help("Bots with access can still specify another folder ID.")
            }
            if let error { Text(error).font(.callout).foregroundStyle(.secondary) }
            HStack {
                Spacer()
                Button("Cancel") { dismiss() }.keyboardShortcut(.cancelAction)
                Button("Save") {
                    guard !saving, let editedDefaults else { return }
                    saving = true
                    error = nil
                    Task {
                        defer { saving = false }
                        do {
                            try await save(editedDefaults)
                            dismiss()
                        } catch {
                            self.error = error.localizedDescription
                        }
                    }
                }
                .buttonStyle(.appleProminent)
                .keyboardShortcut(.defaultAction)
                .disabled(editedDefaults == nil)
            }
        }
        .onAppear {
            switch defaults {
            case .calendar(let id, let zone):
                defaultID = id
                timezone = zone
            case .drive(let folderID):
                defaultID = folderID ?? ""
            }
        }
        .textFieldStyle(.roundedBorder)
        .disabled(saving)
        .interactiveDismissDisabled(saving)
        .padding(24)
        .frame(width: 440)
    }
}

private struct IntegrationOAuthSetupView: View {
    let redirectURI: String?
    let vaultReady: Bool
    let save: (String, String) async throws -> Void

    @Environment(\.dismiss) private var dismiss
    @State private var clientID = ""
    @State private var clientSecret = ""
    @State private var saving = false
    @State private var error: String?

    var body: some View {
        VStack(alignment: .leading, spacing: 14) {
            Text("Custom Google OAuth").font(.title2.weight(.semibold))
            Text("Use credentials from a Google Cloud OAuth client for Gmail, Google Drive, and Google Calendar.")
                .foregroundStyle(.secondary)
            if let redirectURI, !redirectURI.isEmpty {
                LabeledContent("Redirect URI") {
                    Text(redirectURI).textSelection(.enabled)
                }
            }
            if vaultReady {
                TextField("Client ID", text: $clientID)
                SecureField("Client secret", text: $clientSecret)
            } else {
                Text("The workspace Vault must be configured before this server can save OAuth credentials.")
                    .foregroundStyle(.secondary)
            }
            if let error { Text(error).font(.callout).foregroundStyle(.secondary) }
            HStack {
                Spacer()
                Button("Cancel") { dismiss() }.keyboardShortcut(.cancelAction)
                Button("Save") { saveCredentials() }
                    .buttonStyle(.appleProminent)
                    .keyboardShortcut(.defaultAction)
                    .disabled(!vaultReady || clientID.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
                              || clientSecret.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
            }
        }
        .textFieldStyle(.roundedBorder)
        .disabled(saving)
        .padding(24)
        .frame(width: 470)
    }

    private func saveCredentials() {
        saving = true
        error = nil
        Task {
            defer { saving = false }
            do {
                try await save(clientID.trimmingCharacters(in: .whitespacesAndNewlines),
                               clientSecret.trimmingCharacters(in: .whitespacesAndNewlines))
                dismiss()
            } catch {
                self.error = error.localizedDescription
            }
        }
    }
}

private struct TelegramConnectSheet: View {
    let vaultReady: Bool
    let mtprotoReady: Bool
    let mtprotoHint: String?
    let connect: (HerdrTelegram.CreateRequest) async throws -> Void

    @Environment(\.dismiss) private var dismiss
    @State private var mode: HerdrTelegram.Mode = .botApi
    @State private var label = ""
    @State private var botToken = ""
    @State private var phoneNumber = ""
    @State private var bridgeUrl = ""
    @State private var bridgeToken = ""
    @State private var apiIdText = ""
    @State private var apiHash = ""
    @State private var authMethod = ""
    @State private var sessionString = ""
    @State private var ingestGroups = true
    @State private var saving = false
    @State private var error: String?

    private var parsedApiId: Int64? {
        let trimmed = apiIdText.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else { return nil }
        return Int64(trimmed)
    }

    private var apiIdInvalid: Bool {
        let trimmed = apiIdText.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else { return false }
        guard let parsed = Int64(trimmed), parsed > 0 else { return true }
        return false
    }

    private var canSubmit: Bool {
        guard !saving else { return false }
        switch mode {
        case .botApi:
            return !botToken.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
        case .mtproto:
            return !apiIdInvalid
        }
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 14) {
            Text("Connect Telegram").font(.title2.weight(.semibold))
            Picker("Mode", selection: $mode) {
                ForEach(HerdrTelegram.Mode.allCases) { item in
                    Text(item.displayName).tag(item)
                }
            }
            .pickerStyle(.segmented)
            .labelsHidden()

            if !vaultReady {
                Text("Vault isn’t configured on this workspace; Telegram credentials will be stored encrypted locally on the server.")
                    .font(.subheadline)
                    .foregroundStyle(.secondary)
            }

            switch mode {
            case .botApi:
                Text("Create a bot with @BotFather in Telegram and paste its HTTP API token below.")
                    .font(.callout)
                    .foregroundStyle(.secondary)
                SecureField("Bot token (e.g. 123456:ABC-DEF…)", text: $botToken)
                TextField("Label (optional, defaults to @username)", text: $label)
            case .mtproto:
                Text("Connect a personal Telegram account via an MTProto bridge or session configuration.")
                    .font(.callout)
                    .foregroundStyle(.secondary)
                if !mtprotoReady, let hint = mtprotoHint, !hint.isEmpty {
                    Text(hint)
                        .font(.subheadline)
                        .foregroundStyle(.secondary)
                        .padding(10)
                        .frame(maxWidth: .infinity, alignment: .leading)
                        .background(.primary.opacity(0.05), in: RoundedRectangle(cornerRadius: 8))
                        .textSelection(.enabled)
                }
                TextField("Label (optional)", text: $label)
                TextField("Phone number (e.g. +48123456789)", text: $phoneNumber)
                TextField("MTProto bridge URL (e.g. http://127.0.0.1:8790)", text: $bridgeUrl)
                SecureField("Bridge token (optional)", text: $bridgeToken)
                HStack(spacing: 8) {
                    TextField("API ID (optional)", text: $apiIdText)
                    SecureField("API hash (optional)", text: $apiHash)
                }
                if apiIdInvalid {
                    Text("API ID must be a positive integer.").font(.subheadline).foregroundStyle(.orange)
                }
                Picker("Auth method", selection: $authMethod) {
                    Text("Auto").tag("")
                    Text("QR code").tag("qr")
                    Text("Phone").tag("phone")
                    Text("Session string").tag("session")
                }
                SecureField("Session string (optional)", text: $sessionString)
            }

            Toggle("Ingest group chats", isOn: $ingestGroups)

            if let error {
                Text(error).font(.callout).foregroundStyle(.orange)
            }

            HStack {
                Spacer()
                Button("Cancel") { dismiss() }.keyboardShortcut(.cancelAction)
                Button("Connect") { submit() }
                    .buttonStyle(.appleProminent)
                    .keyboardShortcut(.defaultAction)
                    .disabled(!canSubmit)
            }
        }
        .textFieldStyle(.roundedBorder)
        .disabled(saving)
        .interactiveDismissDisabled(saving)
        .padding(24)
        .frame(width: 480)
    }

    private func submit() {
        guard canSubmit else { return }
        saving = true
        error = nil
        let payload: HerdrTelegram.CreateRequest
        switch mode {
        case .botApi:
            payload = .botApi(botToken: botToken, label: label, ingestGroups: ingestGroups)
        case .mtproto:
            payload = .mtproto(
                label: label,
                phoneNumber: phoneNumber,
                apiId: parsedApiId,
                apiHash: apiHash,
                sessionString: sessionString,
                authMethod: authMethod,
                bridgeUrl: bridgeUrl,
                bridgeToken: bridgeToken,
                ingestGroups: ingestGroups
            )
        }
        Task {
            defer { saving = false }
            do {
                try await connect(payload)
                dismiss()
            } catch {
                self.error = error.localizedDescription
            }
        }
    }
}


private struct LineConnectSheet: View {
    let vaultReady: Bool
    let messagingApiReady: Bool
    let bridgeReady: Bool
    let bridgeHint: String?
    let connect: (HerdrLine.CreateRequest) async throws -> Void

    @Environment(\.dismiss) private var dismiss
    @State private var mode: HerdrLine.Mode = .messagingApi
    @State private var label = ""
    @State private var channelAccessToken = ""
    @State private var channelSecret = ""
    @State private var channelId = ""
    @State private var webhookUrl = ""
    @State private var bridgeUrl = ""
    @State private var bridgeToken = ""
    @State private var sessionMode = "browser_box"
    @State private var sessionToken = ""
    @State private var ingestGroups = true
    @State private var saving = false
    @State private var error: String?

    private var canSubmit: Bool {
        guard !saving else { return false }
        switch mode {
        case .messagingApi:
            return !channelAccessToken.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
                && !channelSecret.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
        case .browserBridge:
            return bridgeReady || !bridgeUrl.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
        }
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 14) {
            Text("Connect LINE").font(.title2.weight(.semibold))
            Picker("Mode", selection: $mode) {
                ForEach(HerdrLine.Mode.allCases) { item in
                    Text(item.displayName).tag(item)
                }
            }
            .pickerStyle(.segmented)
            .labelsHidden()

            if !vaultReady {
                Text("Vault isn’t configured on this workspace; LINE credentials will be stored encrypted locally on the server.")
                    .font(.subheadline)
                    .foregroundStyle(.secondary)
            }

            switch mode {
            case .messagingApi:
                Text("Create a Messaging API channel in LINE Developers Console and paste its Channel Access Token and Channel Secret below.")
                    .font(.callout)
                    .foregroundStyle(.secondary)
                if !messagingApiReady {
                    Text("Messaging API setup isn’t reported ready on this workspace; check server configuration if connection fails.")
                        .font(.subheadline)
                        .foregroundStyle(.orange)
                }
                SecureField("Channel access token", text: $channelAccessToken)
                SecureField("Channel secret", text: $channelSecret)
                TextField("Label (optional, defaults to channel display name)", text: $label)
                TextField("Channel ID (optional)", text: $channelId)
                TextField("Public webhook URL (optional, https://…)", text: $webhookUrl)
            case .browserBridge:
                Text("Connect a personal LINE account through a Browser Box bridge service.")
                    .font(.callout)
                    .foregroundStyle(.secondary)
                if !bridgeReady, let hint = bridgeHint, !hint.isEmpty {
                    Text(hint)
                        .font(.subheadline)
                        .foregroundStyle(.secondary)
                        .padding(10)
                        .frame(maxWidth: .infinity, alignment: .leading)
                        .background(.primary.opacity(0.05), in: RoundedRectangle(cornerRadius: 8))
                        .textSelection(.enabled)
                }
                TextField("Label (optional)", text: $label)
                TextField("Bridge URL (e.g. http://127.0.0.1:8791)", text: $bridgeUrl)
                SecureField("Bridge token (optional)", text: $bridgeToken)
                Picker("Session mode", selection: $sessionMode) {
                    Text("Browser Box").tag("browser_box")
                    Text("QR code").tag("qr")
                    Text("Cookie").tag("cookie")
                    Text("Auto").tag("auto")
                }
                SecureField("Session token (optional)", text: $sessionToken)
            }

            Toggle("Ingest group chats", isOn: $ingestGroups)

            if let error {
                Text(error).font(.callout).foregroundStyle(.orange)
            }

            HStack {
                Spacer()
                Button("Cancel") { dismiss() }.keyboardShortcut(.cancelAction)
                Button("Connect") { submit() }
                    .buttonStyle(.appleProminent)
                    .keyboardShortcut(.defaultAction)
                    .disabled(!canSubmit)
            }
        }
        .textFieldStyle(.roundedBorder)
        .disabled(saving)
        .interactiveDismissDisabled(saving)
        .padding(24)
        .frame(width: 480)
    }

    private func submit() {
        guard canSubmit else { return }
        saving = true
        error = nil
        let payload: HerdrLine.CreateRequest
        switch mode {
        case .messagingApi:
            payload = .messagingApi(
                channelAccessToken: channelAccessToken,
                channelSecret: channelSecret,
                label: label,
                channelId: channelId,
                webhookUrl: webhookUrl,
                ingestGroups: ingestGroups
            )
        case .browserBridge:
            payload = .browserBridge(
                label: label,
                bridgeUrl: bridgeUrl,
                bridgeToken: bridgeToken,
                sessionMode: sessionMode,
                sessionToken: sessionToken,
                ingestGroups: ingestGroups
            )
        }
        Task {
            defer { saving = false }
            do {
                try await connect(payload)
                dismiss()
            } catch {
                self.error = error.localizedDescription
            }
        }
    }
}


private struct WeChatConnectSheet: View {
    let vaultReady: Bool
    let wecomReady: Bool
    let officialAccountReady: Bool
    let bridgeReady: Bool
    let bridgeHint: String?
    let connect: (HerdrWeChat.CreateRequest) async throws -> Void

    @Environment(\.dismiss) private var dismiss
    @State private var mode: HerdrWeChat.Mode = .wecom
    @State private var label = ""
    @State private var corpId = ""
    @State private var agentIdText = ""
    @State private var corpSecret = ""
    @State private var appId = ""
    @State private var appSecret = ""
    @State private var callbackToken = ""
    @State private var encodingAesKey = ""
    @State private var accountHandle = ""
    @State private var displayName = ""
    @State private var webhookUrl = ""
    @State private var bridgeUrl = ""
    @State private var bridgeToken = ""
    @State private var sessionMode = "browser_box"
    @State private var sessionToken = ""
    @State private var ingestGroups = true
    @State private var showAdvancedBridge = false
    @State private var saving = false
    @State private var error: String?

    private var parsedAgentId: Int64? {
        let trimmed = agentIdText.trimmingCharacters(in: .whitespacesAndNewlines)
        guard let value = Int64(trimmed), value > 0 else { return nil }
        return value
    }

    private var readiness: HerdrWeChat.ConnectReadiness {
        HerdrWeChat.ConnectReadiness.evaluate(
            mode: mode,
            bridgeReady: bridgeReady,
            bridgeHint: bridgeHint,
            corpId: corpId,
            agentIdText: agentIdText,
            corpSecret: corpSecret,
            appId: appId,
            appSecret: appSecret,
            bridgeUrl: bridgeUrl,
            saving: saving
        )
    }

    private var canSubmit: Bool { readiness.canSubmit }

    var body: some View {
        VStack(alignment: .leading, spacing: 14) {
            Text("Connect WeChat").font(.title2.weight(.semibold))
            Picker("Mode", selection: $mode) {
                ForEach(HerdrWeChat.Mode.allCases) { item in
                    Text(item.pickerTitle).tag(item)
                }
            }
            .pickerStyle(.segmented)
            .labelsHidden()

            if !vaultReady {
                Text("Vault isn’t configured on this workspace; WeChat credentials will be stored encrypted locally on the server.")
                    .font(.subheadline)
                    .foregroundStyle(.secondary)
                    .fixedSize(horizontal: false, vertical: true)
            }

            switch mode {
            case .wecom:
                Text("Recommended for overseas and team accounts. Connect a WeCom (Enterprise WeChat) application using its Corp ID, Agent ID, and Corp Secret.")
                    .font(.callout)
                    .foregroundStyle(.secondary)
                    .fixedSize(horizontal: false, vertical: true)
                if !wecomReady {
                    Text("WeCom setup isn’t reported ready on this workspace; check server configuration if connection fails.")
                        .font(.subheadline)
                        .foregroundStyle(.orange)
                        .fixedSize(horizontal: false, vertical: true)
                }
                TextField("Corp ID (e.g. ww…)", text: $corpId)
                TextField("Agent ID (e.g. 1000002)", text: $agentIdText)
                SecureField("Corp secret", text: $corpSecret)
                SecureField("Callback token (optional, for inbound webhooks)", text: $callbackToken)
                SecureField("EncodingAESKey (optional, 43-char key for encrypted callbacks)", text: $encodingAesKey)
                Text("For inbound WeCom messages, copy both Token and the 43-character EncodingAESKey from WeCom → App → Receive Messages → Set API Receive.")
                    .font(.subheadline)
                    .foregroundStyle(.secondary)
                    .fixedSize(horizontal: false, vertical: true)
                TextField("Label (optional)", text: $label)
                TextField("Public webhook URL (optional, https://…)", text: $webhookUrl)
            case .officialAccount:
                Text("Connect a WeChat Official Account using its AppID and AppSecret from the WeChat MP console.")
                    .font(.callout)
                    .foregroundStyle(.secondary)
                    .fixedSize(horizontal: false, vertical: true)
                if !officialAccountReady {
                    Text("Official Account setup isn’t reported ready on this workspace; check server configuration if connection fails.")
                        .font(.subheadline)
                        .foregroundStyle(.orange)
                        .fixedSize(horizontal: false, vertical: true)
                }
                TextField("AppID (e.g. wx…)", text: $appId)
                SecureField("AppSecret", text: $appSecret)
                SecureField("Callback token (optional, for inbound webhooks)", text: $callbackToken)
                SecureField("EncodingAESKey (optional, 43-char key for encrypted/compatible mode)", text: $encodingAesKey)
                TextField("Label (optional)", text: $label)
                TextField("Account handle (optional, e.g. gh_…)", text: $accountHandle)
                TextField("Display name (optional)", text: $displayName)
                TextField("Public webhook URL (optional, https://…)", text: $webhookUrl)
            case .browserBridge:
                HStack(alignment: .top, spacing: 8) {
                    Image(systemName: "exclamationmark.triangle")
                        .font(.callout)
                        .foregroundStyle(.orange)
                        .padding(.top, 1)
                    Text("Mainland China / older personal accounts only. Tencent blocks Web WeChat on most overseas and newer personal accounts — if your phone shows “Service is unavailable for your account”, use WeCom instead.")
                        .font(.subheadline)
                        .foregroundStyle(.secondary)
                        .fixedSize(horizontal: false, vertical: true)
                }
                .padding(10)
                .frame(maxWidth: .infinity, alignment: .leading)
                .background(.orange.opacity(0.08), in: RoundedRectangle(cornerRadius: 8))

                if readiness.collapsesAdvancedBridge {
                    Text("Connect a Personal (Legacy Web WeChat) account via QR code using SwarmHub’s built-in local bridge. Click Connect to generate a live QR code.")
                        .font(.callout)
                        .foregroundStyle(.secondary)
                        .fixedSize(horizontal: false, vertical: true)
                    TextField("Label (optional)", text: $label)
                    DisclosureGroup("Advanced (custom bridge)", isExpanded: $showAdvancedBridge) {
                        VStack(alignment: .leading, spacing: 10) {
                            TextField("Custom Bridge URL (optional, e.g. http://127.0.0.1:8792)", text: $bridgeUrl)
                            SecureField("Bridge token (optional)", text: $bridgeToken)
                            Picker("Session mode", selection: $sessionMode) {
                                Text("Legacy Web WeChat").tag("browser_box")
                                Text("QR code").tag("qr")
                                Text("Cookie").tag("cookie")
                                Text("Auto").tag("auto")
                            }
                            SecureField("Session token (optional)", text: $sessionToken)
                        }
                        .padding(.top, 6)
                    }
                    .font(.callout)
                } else {
                    Text("Connect a Personal (Legacy Web WeChat) account through a custom bridge service.")
                        .font(.callout)
                        .foregroundStyle(.secondary)
                        .fixedSize(horizontal: false, vertical: true)
                    if readiness.showsBridgeHint, let hint = bridgeHint, !hint.isEmpty {
                        Text(hint)
                            .font(.subheadline)
                            .foregroundStyle(.secondary)
                            .fixedSize(horizontal: false, vertical: true)
                            .padding(10)
                            .frame(maxWidth: .infinity, alignment: .leading)
                            .background(.primary.opacity(0.05), in: RoundedRectangle(cornerRadius: 8))
                            .textSelection(.enabled)
                    }
                    TextField("Label (optional)", text: $label)
                    TextField("Bridge URL (e.g. http://127.0.0.1:8792)", text: $bridgeUrl)
                    SecureField("Bridge token (optional)", text: $bridgeToken)
                    Picker("Session mode", selection: $sessionMode) {
                        Text("Legacy Web WeChat").tag("browser_box")
                        Text("QR code").tag("qr")
                        Text("Cookie").tag("cookie")
                        Text("Auto").tag("auto")
                    }
                    SecureField("Session token (optional)", text: $sessionToken)
                }
            }

            Toggle("Ingest group chats", isOn: $ingestGroups)

            if let error {
                Text(error)
                    .font(.callout)
                    .foregroundStyle(.orange)
                    .fixedSize(horizontal: false, vertical: true)
            }

            HStack {
                Spacer()
                Button("Cancel") { dismiss() }.keyboardShortcut(.cancelAction)
                Button("Connect") { submit() }
                    .buttonStyle(.appleProminent)
                    .keyboardShortcut(.defaultAction)
                    .disabled(!canSubmit)
            }
        }
        .textFieldStyle(.roundedBorder)
        .disabled(saving)
        .interactiveDismissDisabled(saving)
        .padding(24)
        .frame(width: 560)
    }

    private func submit() {
        guard canSubmit else { return }
        saving = true
        error = nil
        let payload: HerdrWeChat.CreateRequest
        switch mode {
        case .wecom:
            guard let agentId = parsedAgentId else {
                saving = false
                error = "Agent ID must be a positive integer."
                return
            }
            payload = .wecom(
                corpId: corpId,
                agentId: agentId,
                corpSecret: corpSecret,
                callbackToken: callbackToken,
                encodingAesKey: encodingAesKey,
                label: label,
                webhookUrl: webhookUrl,
                ingestGroups: ingestGroups
            )
        case .officialAccount:
            payload = .officialAccount(
                appId: appId,
                appSecret: appSecret,
                callbackToken: callbackToken,
                encodingAesKey: encodingAesKey,
                label: label,
                accountHandle: accountHandle,
                displayName: displayName,
                webhookUrl: webhookUrl,
                ingestGroups: ingestGroups
            )
        case .browserBridge:
            payload = .browserBridge(
                label: label,
                bridgeUrl: bridgeUrl,
                bridgeToken: bridgeToken,
                sessionMode: sessionMode,
                sessionToken: sessionToken,
                ingestGroups: ingestGroups
            )
        }
        Task {
            defer { saving = false }
            do {
                try await connect(payload)
                dismiss()
            } catch {
                self.error = error.localizedDescription
            }
        }
    }
}

private struct MessengerConnectSheet: View {
    struct BotChoice: Identifiable, Equatable {
        let id: String
        let name: String
        let isHolder: Bool
    }

    let bridgeReady: Bool
    let bridgeHint: String?
    let browserBots: [BotChoice]
    let defaultBrowserBotId: String?
    let connect: (HerdrMessenger.CreateRequest) async throws -> Void

    @Environment(\.dismiss) private var dismiss
    @State private var label = "Messenger Personal"
    @State private var selectedBrowserBotId = ""
    @State private var bridgeUrl = ""
    @State private var cdpUrl = ""
    @State private var bridgeToken = ""
    @State private var ingestGroups = true
    @State private var showAdvancedBridge = false
    @State private var saving = false
    @State private var error: String?

    private var readiness: HerdrMessenger.ConnectReadiness {
        HerdrMessenger.ConnectReadiness.evaluate(
            bridgeReady: bridgeReady,
            bridgeHint: bridgeHint,
            bridgeUrl: bridgeUrl,
            cdpUrl: cdpUrl,
            saving: saving
        )
    }

    private var canSubmit: Bool { readiness.canSubmit }

    var body: some View {
        VStack(alignment: .leading, spacing: 14) {
            Text("Connect Facebook Messenger").font(.title2.weight(.semibold))
            Text("Connects via Browser Box Chrome at facebook.com/messages. Sign in and enter your Messenger E2EE PIN once via Take Control; SwarmHub never stores your Facebook password.")
                .font(.callout)
                .foregroundStyle(.secondary)
                .fixedSize(horizontal: false, vertical: true)

            if readiness.showsBridgeHint, let hint = bridgeHint, !hint.isEmpty {
                Text(hint)
                    .font(.subheadline)
                    .foregroundStyle(.secondary)
                    .fixedSize(horizontal: false, vertical: true)
                    .padding(10)
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .background(.primary.opacity(0.05), in: RoundedRectangle(cornerRadius: 8))
                    .textSelection(.enabled)
            }

            TextField("Label", text: $label)

            Picker("Browser Box bot", selection: $selectedBrowserBotId) {
                Text("Auto (current Browser Box holder)").tag("")
                ForEach(browserBots) { bot in
                    Text(bot.isHolder ? "\(bot.name) (Browser Box)" : bot.name).tag(bot.id)
                }
            }

            Toggle("Ingest group chats", isOn: $ingestGroups)

            DisclosureGroup("Advanced (external bridge)", isExpanded: $showAdvancedBridge) {
                VStack(alignment: .leading, spacing: 10) {
                    TextField("External bridge URL (optional, e.g. http://127.0.0.1:8793)", text: $bridgeUrl)
                    TextField("CDP URL override (optional, e.g. http://127.0.0.1:9222)", text: $cdpUrl)
                    SecureField("Bridge token (optional)", text: $bridgeToken)
                }
                .padding(.top, 6)
            }
            .font(.callout)

            if let error {
                Text(error)
                    .font(.callout)
                    .foregroundStyle(.orange)
                    .fixedSize(horizontal: false, vertical: true)
            }

            HStack {
                Spacer()
                Button("Cancel") { dismiss() }.keyboardShortcut(.cancelAction)
                Button("Connect") { submit() }
                    .buttonStyle(.appleProminent)
                    .keyboardShortcut(.defaultAction)
                    .disabled(!canSubmit)
            }
        }
        .onAppear {
            if selectedBrowserBotId.isEmpty, let defaultBrowserBotId,
               browserBots.contains(where: { $0.id == defaultBrowserBotId }) {
                selectedBrowserBotId = defaultBrowserBotId
            }
            if !bridgeReady {
                showAdvancedBridge = true
            }
        }
        .textFieldStyle(.roundedBorder)
        .disabled(saving)
        .interactiveDismissDisabled(saving)
        .padding(24)
        .frame(width: 500)
    }

    private func submit() {
        guard canSubmit else { return }
        saving = true
        error = nil
        let payload = HerdrMessenger.CreateRequest.browserBridge(
            label: label,
            browserBotId: selectedBrowserBotId.isEmpty ? nil : selectedBrowserBotId,
            bridgeUrl: bridgeUrl,
            cdpUrl: cdpUrl,
            bridgeToken: bridgeToken,
            ingestGroups: ingestGroups
        )
        Task {
            defer { saving = false }
            do {
                try await connect(payload)
                dismiss()
            } catch {
                self.error = error.localizedDescription
            }
        }
    }
}
