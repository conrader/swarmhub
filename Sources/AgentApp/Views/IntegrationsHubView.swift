import SwiftUI

struct IntegrationsHubView: View {
    var openBrowser: @MainActor (URL) -> Bool = { ExternalLink.open($0) }
    @EnvironmentObject private var store: AppStore

    var body: some View {
        let server = store.herdrConfigured ? store.theHerdrServer : nil
        IntegrationsHubContent(server: server, openBrowser: openBrowser).id(server)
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
    @Environment(\.dismiss) private var dismiss
    @State private var selected: IntegrationProvider?
    @State private var listings: [IntegrationProvider: IntegrationListing] = [:]
    @State private var loadIssues: [IntegrationProvider: String] = [:]
    @State private var notices: [IntegrationProvider: String] = [:]
    @State private var accountFeedback: [String: String] = [:]
    @State private var pendingRefresh = Set(IntegrationProvider.allCases)
    @State private var starting: IntegrationProvider?
    @State private var connectTask: Task<Void, Never>?
    @State private var busy = false
    @State private var flow: ConnectFlow?
    @State private var showOAuthSetup = false
    @State private var disconnectCandidate: IntegrationAccount?
    @State private var defaultsAccount: IntegrationAccount?
    @State private var draftDecisions = IntegrationDraftDecisions()

    private enum ConnectFlow: Equatable {
        case google(IntegrationProvider, goal: IntegrationOAuthGoal, attemptID: UUID)
        case pairing(accountID: String)

        var provider: IntegrationProvider {
            switch self {
            case .google(let provider, _, _): provider
            case .pairing: .whatsapp
            }
        }
    }

    private var refreshing: Bool { !pendingRefresh.isEmpty }

    private func canConnect(_ provider: IntegrationProvider) -> Bool {
        guard server != nil, !busy, flow == nil else { return false }
        return provider == .gmail ? !pendingRefresh.contains(.gmail) : !refreshing
    }

    private var working: Bool { refreshing || busy || flow != nil }

    var body: some View {
        VStack(spacing: 0) {
            header.padding(.horizontal, 28).padding(.vertical, 22)
            Divider()
            ScrollView {
                Group {
                    if let selected { detail(selected) }
                    else { grid }
                }
                .padding(28)
                .frame(maxWidth: .infinity, alignment: .leading)
            }
        }
        .frame(width: 700, height: 560)
        .task { await refresh() }
        .onDisappear {
            connectTask?.cancel()
            if case .pairing(let accountID) = flow,
               let account = listings[.whatsapp]?.accounts.first(where: { $0.id == accountID })?.whatsapp,
               account.jid == nil,
               let client = try? client() {
                Task { _ = try? await client.whatsappLogout(accountId: accountID) }
            }
        }
        .task(id: flow) {
            if let flow { await watch(flow) }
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
        .confirmationDialog(
            disconnectCandidate?.whatsapp?.jid == nil && disconnectCandidate?.whatsapp != nil
                ? "Remove WhatsApp pairing?"
                : disconnectCandidate?.whatsapp?.isConnected == false && disconnectCandidate?.whatsapp != nil
                    ? "Log out WhatsApp account?"
                    : "Disconnect account?",
            isPresented: Binding(
                get: { disconnectCandidate != nil },
                set: { if !$0 { disconnectCandidate = nil } }
            ),
            titleVisibility: .visible,
            presenting: disconnectCandidate
        ) { account in
            if let whatsapp = account.whatsapp {
                if whatsapp.jid == nil {
                    Button("Remove", role: .destructive) {
                        logoutWhatsApp(account.id)
                    }
                } else {
                    if whatsapp.isConnected || whatsapp.isReconnecting || whatsapp.isPairing {
                        Button("Pause") {
                            perform(.whatsapp) { client in
                                try await client.disconnectIntegration(.whatsapp, id: account.id)
                                accountFeedback[account.id] = nil
                            }
                        }
                    }
                    Button("Log Out & Remove", role: .destructive) {
                        logoutWhatsApp(account.id)
                    }
                }
            } else {
                Button("Disconnect", role: .destructive) {
                    guard let provider = selected else { return }
                    perform(provider) { client in
                        try await client.disconnectIntegration(provider, id: account.id)
                        accountFeedback[account.id] = nil
                    }
                }
            }
        } message: { account in
            if let whatsapp = account.whatsapp {
                if whatsapp.jid == nil {
                    Text("Remove this unlinked WhatsApp pairing session?")
                } else if whatsapp.isConnected || whatsapp.isReconnecting || whatsapp.isPairing {
                    Text("Pause disconnects temporarily while keeping the linked session so you can reconnect without scanning a QR code. Log Out & Remove unlinks this device, deletes local credentials, and removes the session from SwarmHub.")
                } else {
                    Text("Unlink this device, delete local credentials, and remove this WhatsApp session from SwarmHub.")
                }
            } else {
                Text("Bots will lose access to \(account.name) until you connect it again.")
            }
        }
    }

    private var header: some View {
        HStack(spacing: 10) {
            VStack(alignment: .leading, spacing: 5) {
                Text("Integrations").font(.title2.weight(.semibold))
                if let starting {
                    HStack {
                        ProgressView("Starting \(starting.name) connection…").controlSize(.small)
                        if starting == .gmail {
                            Button("Cancel") { connectTask?.cancel() }
                        }
                    }
                } else if case .google(let provider, _, _) = flow, selected != provider {
                    HStack {
                        Text("Finish \(provider.name) authorization in your browser.").font(.callout)
                        Button("Cancel") { flow = nil }
                    }
                } else if refreshing, server != nil {
                    ProgressView("Checking connections…").controlSize(.small)
                } else {
                    Text("Connect your accounts once and choose which bots can use them")
                        .font(.callout).foregroundStyle(.secondary)
                }
            }
            Spacer()
            Button {
                guard !working else { return }
                pendingRefresh = Set(IntegrationProvider.allCases)
                Task { await refresh() }
            } label: {
                Label("Refresh", systemImage: "arrow.clockwise")
            }
            .disabled(server == nil || working)
            Menu {
                Button("Use custom Google OAuth…") { showOAuthSetup = true }
            } label: {
                Image(systemName: "ellipsis").frame(width: 18)
            }
            .menuIndicator(.hidden)
            .disabled(server == nil || working)
            .accessibilityLabel("Advanced integration options")
            Button("Done") { dismiss() }
                .keyboardShortcut(.cancelAction)
        }
    }

    private var grid: some View {
        LazyVGrid(columns: [GridItem(.flexible(), spacing: 16), GridItem(.flexible(), spacing: 16)], spacing: 16) {
            ForEach(IntegrationProvider.allCases) { provider in card(provider) }
        }
    }

    private func card(_ provider: IntegrationProvider) -> some View {
        let accounts = listings[provider]?.accounts ?? []
        let connected = accounts.filter(\.isConnected)
        return VStack(alignment: .leading, spacing: 12) {
            HStack(spacing: 12) {
                IntegrationLogo(provider: provider)
                VStack(alignment: .leading, spacing: 4) {
                    Text(provider.name).font(.headline)
                    Text(provider.summary).font(.callout).foregroundStyle(.secondary)
                    if let mode = listings[provider]?.oauthMode, mode == "custom" || mode == "broker" {
                        Text(mode == "custom" ? "Custom Google OAuth" : "One-click with SwarmHub")
                            .font(.caption).foregroundStyle(.secondary)
                    }
                }
                Spacer(minLength: 0)
            }
            switch IntegrationCardStatus(accounts: accounts, loadIssue: loadIssues[provider]) {
            case .loadIssue(let issue):
                status(issue, color: .orange)
            case .needsAttention:
                status("Needs attention", color: .orange)
            case .disconnected:
                disconnectedStatus(provider)
            case .connected:
                status("Connected", color: .green)
                ForEach(connected.prefix(2)) { account in
                    Text(account.name)
                        .font(.caption.weight(.medium))
                        .lineLimit(1)
                        .padding(.horizontal, 8).padding(.vertical, 4)
                        .background(.primary.opacity(0.06), in: Capsule())
                        .help(account.name)
                }
                if connected.count > 2 {
                    Text("+\(connected.count - 2) more").font(.caption).foregroundStyle(.secondary)
                }
            }
            if let notice = notices[provider] {
                Text(notice).font(.caption).foregroundStyle(.secondary)
            }
            Spacer(minLength: 0)
            HStack {
                if connected.isEmpty {
                    if flow?.provider == provider {
                        Button(provider == .whatsapp ? "View pairing" : "Cancel") {
                            if provider == .whatsapp { selected = provider }
                            else { flow = nil }
                        }
                    } else {
                        Button("Connect") { connect(provider, reusing: listings[provider]?.resumableWhatsAppAccount) }
                            .buttonStyle(.borderedProminent)
                            .disabled(!canConnect(provider))
                            .accessibilityIdentifier("integrations.connect.\(provider.rawValue)")
                    }
                }
                if !accounts.isEmpty {
                    Button("Manage") { selected = provider }
                        .accessibilityLabel("Manage \(provider.name)")
                }
            }
        }
        .padding(16)
        .frame(maxWidth: .infinity, minHeight: 178, alignment: .leading)
        .modifier(IntegrationPanel())
    }

    @ViewBuilder private func disconnectedStatus(_ provider: IntegrationProvider) -> some View {
        if server == nil {
            status("Set up a workspace server to connect", color: .secondary)
        } else if pendingRefresh.contains(provider) {
            status("Checking connection…", color: .secondary)
        } else if flow?.provider == provider {
            status(provider == .whatsapp ? "Pairing" : "Waiting for Google authorization", color: .blue)
        } else {
            status("Not connected", color: .secondary)
        }
    }

    private func status(_ text: String, color: Color) -> some View {
        HStack(spacing: 6) {
            Circle().fill(color).frame(width: 6, height: 6).accessibilityHidden(true)
            Text(text).font(.caption.weight(.medium)).foregroundStyle(.secondary)
        }
    }

    private func detail(_ provider: IntegrationProvider) -> some View {
        let listing = listings[provider]
        return VStack(alignment: .leading, spacing: 16) {
            Button {
                selected = nil
            } label: {
                Label("All integrations", systemImage: "chevron.left")
            }
            .buttonStyle(.plain)
            HStack(spacing: 12) {
                IntegrationLogo(provider: provider)
                Text(provider.name).font(.title2.weight(.semibold))
                Spacer()
                Button {
                    connect(provider)
                } label: {
                    Label("Connect another account", systemImage: "plus")
                }
                .buttonStyle(.borderedProminent)
                .disabled(!canConnect(provider))
            }
            if let notice = notices[provider] { Text(notice).foregroundStyle(.secondary) }
            if let issue = loadIssues[provider] { Text(issue).foregroundStyle(.secondary) }
            if case .google(let current, _, _) = flow, current == provider {
                HStack {
                    status("Waiting for Google authorization in your browser", color: .blue)
                    Button("Cancel") { flow = nil }
                }
            }
            if let listing {
                ForEach(listing.accounts) { account in accountPanel(account, provider: provider, bots: listing.bots) }
            }
        }
    }

    private func accountPanel(_ account: IntegrationAccount, provider: IntegrationProvider, bots: [String]) -> some View {
        VStack(alignment: .leading, spacing: 14) {
            HStack {
                VStack(alignment: .leading, spacing: 4) {
                    Text(account.name).font(.headline).textSelection(.enabled)
                    if let whatsapp = account.whatsapp {
                        status(whatsapp.statusLabel, color: whatsapp.isConnected ? .green : .secondary)
                        if let error = whatsapp.lastError {
                            Text(error).font(.caption).foregroundStyle(.orange)
                        }
                    } else if let issue = account.connectionIssue {
                        status("Needs attention", color: .orange)
                        Text(issue).font(.caption).foregroundStyle(.secondary)
                    } else if let scopeBadge = account.scopeBadge {
                        Text(scopeBadge).font(.caption).foregroundStyle(.secondary)
                    }
                }
                Spacer()
                Toggle("Enabled", isOn: Binding(get: { account.enabled }, set: { enabled in
                    perform(provider) { try await $0.setIntegrationEnabled(provider, id: account.id, enabled: enabled) }
                }))
                .toggleStyle(.switch).controlSize(.small)
                .disabled(working || account.whatsapp?.isLoggedOut == true)
            }

            if let whatsapp = account.whatsapp, flow == .pairing(accountID: account.id) {
                pairingPanel(whatsapp)
            }

            if let whatsapp = account.whatsapp, !whatsapp.isLoggedOut {
                whatsappSettings(whatsapp)
                    .disabled(working)
            }

            VStack(alignment: .leading, spacing: 8) {
                let names = botNames(bots, granted: Array(account.grants.keys))
                HStack {
                    Text("Bot Access").font(.subheadline.weight(.semibold))
                    Spacer()
                    if provider == .gmail && account.elevatedAccess && !names.isEmpty {
                        let draftUpdates = HerdrGmail.bulkDraftOnlyUpdates(bots: names) { account.access(for: $0) }
                        let sendUpdates = HerdrGmail.bulkSendOnlyUpdates(bots: names) { account.access(for: $0) }
                        HStack(spacing: 6) {
                            Button("All bots: Draft only") {
                                perform(.gmail) { client in
                                    _ = try await client.gmailUpdateGrants(accountId: account.id, grants: draftUpdates)
                                }
                            }
                            .controlSize(.small)
                            .disabled(draftUpdates.isEmpty)
                            .help("Set every bot currently Off to Draft only (1-click human-approved send, no inbox read). Existing grants stay unchanged.")

                            Button("All other bots: Send only") {
                                perform(.gmail) { client in
                                    _ = try await client.gmailUpdateGrants(accountId: account.id, grants: sendUpdates)
                                }
                            }
                            .controlSize(.small)
                            .disabled(sendUpdates.isEmpty)
                            .help("Set every non-reader bot (Off or Draft only) to Send only (autonomous direct send, no inbox read). Bots with Read, Read & Draft, or Read & Send stay unchanged.")
                        }
                    }
                }
                if names.isEmpty {
                    Text("No bots registered on this server yet.").font(.callout).foregroundStyle(.secondary)
                }
                ForEach(names, id: \.self) { bot in
                    botRow(bot, account: account, provider: provider)
                }
            }
            .disabled(working || account.whatsapp?.isConnected == false)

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

            if let feedback = accountFeedback[account.id] {
                Text(feedback).font(.caption).foregroundStyle(.secondary)
            }
            HStack {
                if let whatsapp = account.whatsapp, whatsapp.isLoggedOut {
                    Text("Local session cleanup failed. Retry logout to remove this session.").font(.caption)
                    if whatsapp.cleanupFailed ?? (whatsapp.lastError != nil) {
                        Button("Retry logout") {
                            logoutWhatsApp(whatsapp.id)
                        }
                    }
                } else if let whatsapp = account.whatsapp, !whatsapp.isConnected {
                    Button(whatsapp.jid == nil ? "Pair device" : "Reconnect") { connect(provider, reusing: whatsapp) }
                } else {
                    Button("Test") {
                        perform(provider) { client in
                            accountFeedback[account.id] = try await client.testIntegration(provider, id: account.id)
                        }
                    }
                }
                if account.defaults != nil {
                    Button("Edit defaults…") { defaultsAccount = account }
                }
                if account.whatsapp == nil && !account.elevatedAccess {
                    Button(provider == .gmail ? "Authorize sending…" : "Authorize write access…") {
                        connect(provider, upgrading: account.id)
                    }
                    .help("Choose \(account.name) when Google asks which account to authorize.")
                }
                Spacer()
                if let whatsapp = account.whatsapp {
                    if !whatsapp.isLoggedOut {
                        if whatsapp.jid == nil {
                            Button("Remove", role: .destructive) {
                                logoutWhatsApp(whatsapp.id)
                            }
                        } else if !whatsapp.isConnected && !whatsapp.isReconnecting && !whatsapp.isPairing {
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
        }
        .padding(18)
        .modifier(IntegrationPanel())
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

    private func botRow(_ bot: String, account: IntegrationAccount, provider: IntegrationProvider) -> some View {
        let access = account.access(for: bot)
        let choices = provider.accessChoices(for: account, current: access)
        let allowGroups = account.whatsapp?.grant(for: bot).allowGroups ?? false
        return HStack(spacing: 12) {
            Text(bot).font(.callout)
            Spacer()
            if let whatsapp = account.whatsapp, whatsapp.ingestGroups && access != .none {
                Toggle("Group chats", isOn: Binding(get: { allowGroups }, set: { allowed in
                    perform(provider) {
                        try await $0.setIntegrationGrant(provider, id: account.id, bot: bot, access: access, allowGroups: allowed)
                    }
                }))
                .controlSize(.small)
                .accessibilityLabel("Allow group chats for \(bot)")
            }
            Picker("Access for \(bot)", selection: Binding(get: { access }, set: { next in
                guard next != access else { return }
                perform(provider) {
                    try await $0.setIntegrationGrant(provider, id: account.id, bot: bot, access: next, allowGroups: allowGroups)
                }
            })) {
                ForEach(choices) { choice in Text(choice.title(for: provider)).tag(choice) }
            }
            .labelsHidden()
            .fixedSize()
        }
    }

    private func draftRow(_ draft: HerdrWhatsApp.OutboundDraft, sender: String?) -> some View {
        VStack(alignment: .leading, spacing: 6) {
            Text("From \(sender ?? "Unknown account")").textSelection(.enabled)
            Text("To \(draft.recipientLabel)").font(.callout.weight(.semibold))
                .fixedSize(horizontal: false, vertical: true).textSelection(.enabled)
            Text("Draft by \(draft.botName)").font(.caption)
            if !draft.recipientName.isEmpty && draft.recipientName != draft.chatJid {
                Text("Label \(draft.recipientName)").font(.caption).foregroundStyle(.secondary)
            }
            Text(draft.body).font(.callout).textSelection(.enabled)
            if draft.canApprove {
                HStack {
                    Button("Approve & Send") { decideDraft(draft.id, action: .approve) }
                        .buttonStyle(.borderedProminent)
                        .disabled(sender?.isEmpty != false)
                    Button("Reject", role: .destructive) { decideDraft(draft.id, action: .reject) }
                }
                .disabled(working || !draftDecisions.canDecide(draft.id))
            } else if draft.canDismiss {
                Text("Delivery unconfirmed. Check WhatsApp before sending another message.")
                    .foregroundStyle(.orange)
                Button("Dismiss") { decideDraft(draft.id, action: .dismiss) }
                    .disabled(working || !draftDecisions.canDecide(draft.id))
            }
        }
        .frame(maxWidth: .infinity, alignment: .leading)
        .padding(10)
        .background(.primary.opacity(0.04), in: RoundedRectangle(cornerRadius: 8))
    }

    private func pairingPanel(_ account: HerdrWhatsApp.Account) -> some View {
        VStack(alignment: .leading, spacing: 10) {
            Text("Scan with WhatsApp").font(.headline)
            Text("On your phone, open WhatsApp → Linked devices → Link a device.")
                .font(.callout).foregroundStyle(.secondary)
            if let qr = account.qr, let image = HerdrWhatsApp.qrImage(from: qr) {
                Image(nsImage: image)
                    .interpolation(.none)
                    .resizable().scaledToFit()
                    .frame(width: 176, height: 176)
                    .padding(14).background(.white, in: RoundedRectangle(cornerRadius: 8))
                    .accessibilityLabel("WhatsApp pairing QR code")
            } else {
                ProgressView(listings[.whatsapp]?.bridgeHint ?? "Preparing QR code…").controlSize(.small)
            }
            Button(account.jid == nil ? "Cancel pairing" : "Stop waiting") {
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
        if provider == .whatsapp { draftDecisions.reconcile() }
        if let server, !listing.connectedAccounts.isEmpty {
            store.integrationStatusServer = server
        } else if listings.count == IntegrationProvider.allCases.count,
                  listings.values.allSatisfy({ $0.connectedAccounts.isEmpty }) {
            store.integrationStatusServer = nil
        }
    }

    private func connect(_ provider: IntegrationProvider, reusing: HerdrWhatsApp.Account? = nil, upgrading accountID: String? = nil) {
        guard canConnect(provider) else { return }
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
                    let account: HerdrWhatsApp.Account
                    if let reusing, reusing.isPairing {
                        account = reusing
                    } else if let reusing {
                        account = try await client.whatsappConnect(accountId: reusing.id)
                    } else {
                        account = try await client.whatsappCreateAccount(label: "WhatsApp")
                    }
                    guard isCurrentServer else { return }
                    listing.accounts.removeAll { $0.id == account.id }
                    listing.accounts.insert(IntegrationAccount(whatsapp: account), at: 0)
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
                    let url = try await client.integrationOAuthURL(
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

    private func watch(_ attempt: ConnectFlow) async {
        let provider = attempt.provider
        guard let client = try? client() else {
            if attempt == flow {
                flow = nil
                notices[provider] = "Check the workspace connection, then refresh and retry."
            }
            return
        }
        // Keep retrying brief network failures while the browser or linked device is completing.
        let deadline = ContinuousClock.now + .seconds(180)
        while ContinuousClock.now < deadline {
            guard !Task.isCancelled, isCurrentServer, attempt == flow else { return }
            if let listing = try? await client.integrationAccounts(provider) {
                guard !Task.isCancelled, isCurrentServer, attempt == flow else { return }
                record(listing, for: provider)
                switch attempt {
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
                            if account.jid == nil {
                                _ = try? await client.whatsappLogout(accountId: id)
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
           listings[.whatsapp]?.accounts.first(where: { $0.id == id })?.whatsapp?.jid == nil {
            _ = try? await client.whatsappLogout(accountId: id)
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
        guard account.jid == nil else { return }
        logoutWhatsApp(account.id)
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
            .background(AppColor.raised, in: RoundedRectangle(cornerRadius: 14))
            .overlay {
                RoundedRectangle(cornerRadius: 14)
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
                .buttonStyle(.borderedProminent)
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
                    .buttonStyle(.borderedProminent)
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
