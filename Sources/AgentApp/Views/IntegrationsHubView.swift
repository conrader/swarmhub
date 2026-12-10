import SwiftUI

struct IntegrationsHubView: View {
    @EnvironmentObject private var store: AppStore

    var body: some View {
        let server = store.herdrConfigured ? store.theHerdrServer : nil
        IntegrationsHubContent(server: server).id(server)
    }
}

private struct IntegrationsHubContent: View {
    let server: HerdrServer?

    @EnvironmentObject private var store: AppStore
    @Environment(\.dismiss) private var dismiss
    @Environment(\.openURL) private var openURL
    @State private var selected: IntegrationProvider?
    @State private var listings: [IntegrationProvider: IntegrationListing] = [:]
    @State private var loadIssues: [IntegrationProvider: String] = [:]
    @State private var notices: [IntegrationProvider: String] = [:]
    @State private var accountFeedback: [String: String] = [:]
    @State private var refreshing = true
    @State private var busy = false
    @State private var flow: ConnectFlow?
    @State private var showOAuthSetup = false
    @State private var disconnectCandidate: IntegrationAccount?

    private enum ConnectFlow: Equatable {
        case google(IntegrationProvider, baseline: [String: Int64])
        case pairing(accountID: String)

        var provider: IntegrationProvider {
            switch self {
            case .google(let provider, _): provider
            case .pairing: .whatsapp
            }
        }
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
        .confirmationDialog("Disconnect account?", isPresented: Binding(
            get: { disconnectCandidate != nil },
            set: { if !$0 { disconnectCandidate = nil } }
        ), titleVisibility: .visible, presenting: disconnectCandidate) { account in
            Button("Disconnect", role: .destructive) {
                guard let provider = selected else { return }
                perform(provider) { client in
                    try await client.disconnectIntegration(provider, id: account.id)
                    accountFeedback[account.id] = nil
                }
            }
        } message: { account in
            Text("Bots will lose access to \(account.name) until you connect it again.")
        }
    }

    private var header: some View {
        HStack(spacing: 10) {
            VStack(alignment: .leading, spacing: 5) {
                Text("Integrations").font(.title2.weight(.semibold))
                Text("Connect your accounts once and choose which bots can use them")
                    .font(.callout).foregroundStyle(.secondary)
            }
            Spacer()
            Button {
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
                }
                Spacer(minLength: 0)
            }
            if connected.isEmpty {
                cardStatus(provider)
            } else {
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
                        Button("Connect") { connect(provider, reusing: accounts.first?.whatsapp) }
                            .buttonStyle(.borderedProminent)
                            .disabled(server == nil || working)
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

    @ViewBuilder private func cardStatus(_ provider: IntegrationProvider) -> some View {
        if let issue = loadIssues[provider] {
            status(issue, color: .orange)
        } else if server == nil {
            status("Set up a workspace server to connect", color: .secondary)
        } else if listings[provider] == nil && refreshing {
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
                .disabled(server == nil || working)
            }
            if let notice = notices[provider] { Text(notice).foregroundStyle(.secondary) }
            if let issue = loadIssues[provider] { Text(issue).foregroundStyle(.secondary) }
            if case .google(let current, _) = flow, current == provider {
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
                    }
                }
                Spacer()
                Toggle("Enabled", isOn: Binding(get: { account.enabled }, set: { enabled in
                    perform(provider) { try await $0.setIntegrationEnabled(provider, id: account.id, enabled: enabled) }
                }))
                .toggleStyle(.switch).controlSize(.small)
                .disabled(working)
            }

            if let whatsapp = account.whatsapp, flow == .pairing(accountID: account.id) {
                pairingPanel(whatsapp)
            }

            VStack(alignment: .leading, spacing: 8) {
                Text("Bot Access").font(.subheadline.weight(.semibold))
                let names = botNames(bots, granted: Array(account.grants.keys))
                if names.isEmpty {
                    Text("No bots registered on this server yet.").font(.callout).foregroundStyle(.secondary)
                }
                ForEach(names, id: \.self) { bot in
                    botRow(bot, account: account, provider: provider)
                }
            }
            .disabled(working)

            if let whatsapp = account.whatsapp, !whatsapp.pendingDrafts.isEmpty {
                Divider()
                Text("Pending replies").font(.subheadline.weight(.semibold))
                ForEach(whatsapp.pendingDrafts) { draft in
                    draftRow(draft)
                }
            }

            if let feedback = accountFeedback[account.id] {
                Text(feedback).font(.caption).foregroundStyle(.secondary)
            }
            HStack {
                if let whatsapp = account.whatsapp, !whatsapp.isConnected {
                    Button("Pair device") { connect(provider, reusing: whatsapp) }
                } else {
                    Button("Test") {
                        perform(provider) { client in
                            accountFeedback[account.id] = try await client.testIntegration(provider, id: account.id)
                        }
                    }
                }
                if account.whatsapp == nil && !account.elevatedAccess {
                    Button(provider == .gmail ? "Authorize sending…" : "Authorize write access…") {
                        connect(provider, elevated: true)
                    }
                    .help("Choose \(account.name) when Google asks which account to authorize.")
                }
                Spacer()
                if account.whatsapp?.status != "logged_out" {
                    Button("Disconnect", role: .destructive) { disconnectCandidate = account }
                }
            }
            .disabled(working)
        }
        .padding(18)
        .modifier(IntegrationPanel())
    }

    private func botRow(_ bot: String, account: IntegrationAccount, provider: IntegrationProvider) -> some View {
        let access = account.access(for: bot)
        let elevated = provider.elevatedAccess
        let choices: [IntegrationAccess] = account.elevatedAccess || access == elevated ? [.none, .read, elevated] : [.none, .read]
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
                ForEach(choices) { choice in Text(choice.title).tag(choice) }
            }
            .labelsHidden()
            .fixedSize()
        }
    }

    private func draftRow(_ draft: HerdrWhatsApp.OutboundDraft) -> some View {
        VStack(alignment: .leading, spacing: 6) {
            Text("\(draft.botName) → \(draft.recipientName)").font(.callout.weight(.medium))
            Text(draft.body).font(.callout).textSelection(.enabled)
            HStack {
                Button("Approve & Send") {
                    perform(.whatsapp) { _ = try await $0.whatsappApproveDraft(draftId: draft.id) }
                }
                .buttonStyle(.borderedProminent)
                Button("Reject", role: .destructive) {
                    perform(.whatsapp) { _ = try await $0.whatsappRejectDraft(draftId: draft.id) }
                }
            }
            .disabled(working)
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
                ProgressView("Preparing QR code…").controlSize(.small)
            }
            Button("Stop waiting") { flow = nil }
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
        refreshing = true
        defer { refreshing = false }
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
                if let listing { record(listing, for: provider) }
                else { loadIssues[provider] = "Couldn’t load connection status" }
            }
        }
    }

    private func record(_ listing: IntegrationListing, for provider: IntegrationProvider) {
        listings[provider] = listing
        loadIssues[provider] = nil
        if let server, !listing.connectedAccounts.isEmpty {
            store.integrationStatusServer = server
        } else if listings.count == IntegrationProvider.allCases.count,
                  listings.values.allSatisfy({ $0.connectedAccounts.isEmpty }) {
            store.integrationStatusServer = nil
        }
    }

    private func connect(_ provider: IntegrationProvider, reusing: HerdrWhatsApp.Account? = nil, elevated: Bool = false) {
        guard !working else { return }
        busy = true
        notices[provider] = nil
        Task {
            defer { busy = false }
            do {
                let client = try client()
                var listing: IntegrationListing
                if let current = listings[provider], loadIssues[provider] == nil { listing = current }
                else { listing = try await client.integrationAccounts(provider) }
                guard isCurrentServer else { return }
                record(listing, for: provider)
                guard listing.ready else {
                    notices[provider] = provider == .whatsapp
                        ? "WhatsApp pairing is unavailable on this server."
                        : "Google OAuth isn’t enabled on this server yet."
                    return
                }
                if provider == .whatsapp {
                    let account: HerdrWhatsApp.Account
                    if let reusing, reusing.isPairing {
                        account = reusing
                    } else if let reusing {
                        if !reusing.enabled { _ = try await client.whatsappUpdateAccount(accountId: reusing.id, enabled: true) }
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
                    let url = try await client.integrationOAuthURL(provider, elevated: elevated)
                    guard isCurrentServer, url.scheme == "https", url.host != nil else {
                        throw HerdrClient.Failure.invalidURL
                    }
                    let baseline = Dictionary(listing.accounts.map { ($0.id, $0.updatedMs) }, uniquingKeysWith: max)
                    let attempt = ConnectFlow.google(provider, baseline: baseline)
                    flow = attempt
                    openURL(url) { accepted in
                        guard !accepted, flow == attempt else { return }
                        flow = nil
                        notices[provider] = "Couldn’t open your browser. Try Connect again."
                    }
                }
            } catch {
                guard isCurrentServer else { return }
                notices[provider] = provider == .whatsapp
                    ? "Couldn’t start pairing. Refresh and try again."
                    : "Couldn’t start Google authorization. Refresh and try again."
            }
        }
    }

    private func watch(_ attempt: ConnectFlow) async {
        let provider = attempt.provider
        guard let client = try? client() else { return }
        // Keep retrying brief network failures while the browser or linked device is completing.
        let deadline = ContinuousClock.now + .seconds(180)
        while ContinuousClock.now < deadline {
            guard !Task.isCancelled, isCurrentServer, attempt == flow else { return }
            if let listing = try? await client.integrationAccounts(provider) {
                guard !Task.isCancelled, isCurrentServer, attempt == flow else { return }
                record(listing, for: provider)
                switch attempt {
                case .google(_, let baseline):
                    if listing.accounts.contains(where: { baseline[$0.id] != $0.updatedMs }) {
                        flow = nil
                        return
                    }
                case .pairing(let id):
                    if let account = listing.accounts.first(where: { $0.id == id })?.whatsapp {
                        if account.isConnected {
                            flow = nil
                            return
                        }
                        if account.lastError != nil && !account.isPairing && !account.isReconnecting {
                            notices[provider] = "Pairing stopped. Choose Pair device to retry."
                            flow = nil
                            return
                        }
                    }
                }
            }
            do { try await Task.sleep(for: .seconds(2)) } catch { return }
        }
        guard !Task.isCancelled, isCurrentServer, attempt == flow else { return }
        notices[provider] = provider == .whatsapp
            ? "Pairing expired. Choose Pair device to try again."
            : "Still waiting for Google. Refresh after completing authorization in your browser."
        flow = nil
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
