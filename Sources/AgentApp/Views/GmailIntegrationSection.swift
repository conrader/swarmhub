import AppKit
import SwiftUI

/// Native Gmail integration section inside Settings → Integrations.
/// Manages connected Gmail accounts, OAuth2 PKCE onboarding, connection health, and per-bot access grants.
@MainActor
struct GmailIntegrationSection: View {
    @EnvironmentObject private var store: AppStore
    @State private var listing: HerdrGmail.Listing?
    @State private var error: String?
    @State private var connectLabel = ""
    @State private var connectSendScope = false
    @State private var connecting = false
    @State private var testingAccountIds: Set<String> = []
    @State private var testFeedback: [String: HerdrGmail.TestResult] = [:]
    @State private var disconnectCandidate: HerdrGmail.Account?
    @State private var busyAccountIds: Set<String> = []

    private var server: HerdrServer? { store.theHerdrServer }

    private var serverBotNames: [String] {
        guard let server else { return [] }
        return store.herdrBots(on: server)
            .map(\.name)
            .sorted { $0.localizedCaseInsensitiveCompare($1) == .orderedAscending }
    }

    var body: some View {
        Group {
            if let server, let listing {
                sharedGoogleOAuthSection(server: server, listing: listing)
            }

            Section {
            if server == nil {
                Text("Connect a SwarmHub server in Settings → Servers to manage Gmail accounts.")
                    .foregroundStyle(.secondary)
            } else if let listing {
                if !listing.vaultConfigured || !listing.oauthConfigured {
                    Text("Configure the shared Google Cloud App above to connect Gmail accounts.")
                        .font(.callout)
                        .foregroundStyle(.secondary)
                } else {
                    connectBar
                }

                if let error {
                    Label(error, systemImage: "exclamationmark.triangle.fill")
                        .font(.callout)
                        .foregroundStyle(.red)
                }
            } else if let error {
                VStack(alignment: .leading, spacing: 6) {
                    Text(error).foregroundStyle(.secondary)
                    Button("Retry") {
                        if let server { Task { await refresh(server) } }
                    }
                }
            } else {
                ProgressView()
            }
        } header: {
            HStack {
                Text("Gmail")
                Spacer()
                if server != nil {
                    Button("Refresh") {
                        if let server { Task { await refresh(server) } }
                    }
                    .buttonStyle(.borderless)
                    .font(.caption)
                }
            }
        } footer: {
            Text("OAuth tokens stay inside the SwarmHub Vault. Bots only access accounts you enable and explicitly grant below.")
        }

        if let listing, !listing.accounts.isEmpty {
            ForEach(listing.accounts) { account in
                Section {
                    accountHeaderRow(account)
                    botGrantMatrix(account)
                }
            }
        } else if let listing, listing.oauthConfigured, listing.accounts.isEmpty {
            Section {
                Text("No Gmail accounts connected yet. Use Connect Gmail above to authorize an account in your browser.")
                    .foregroundStyle(.secondary)
            }
        }
        }
        .task(id: server) {
            listing = nil
            error = nil
            testFeedback = [:]
            if let server { await refresh(server) }
        }
        .confirmationDialog(
            "Disconnect \(disconnectCandidate?.email ?? "Gmail account")?",
            isPresented: Binding(
                get: { disconnectCandidate != nil },
                set: { if !$0 { disconnectCandidate = nil } }
            ),
            titleVisibility: .visible
        ) {
            Button("Disconnect", role: .destructive) {
                if let account = disconnectCandidate, let server {
                    disconnectCandidate = nil
                    Task { await disconnect(server, account: account) }
                }
            }
            Button("Cancel", role: .cancel) { disconnectCandidate = nil }
        } message: {
            Text("This removes the account, revokes all bot grants for it, and deletes its OAuth token from the Vault.")
        }
    }

    private func sharedGoogleOAuthSection(server: HerdrServer, listing: HerdrGmail.Listing) -> some View {
        Section {
            VStack(alignment: .leading, spacing: 6) {
                HStack(spacing: 8) {
                    if !listing.vaultConfigured {
                        Label("Vault key required", systemImage: "lock.slash")
                            .font(.subheadline.weight(.medium))
                            .foregroundStyle(.orange)
                    } else if listing.oauthConfigured {
                        Label("Configured", systemImage: "checkmark.circle.fill")
                            .font(.subheadline.weight(.medium))
                            .foregroundStyle(.green)
                    } else {
                        Label("Not configured", systemImage: "key.fill")
                            .font(.subheadline.weight(.medium))
                            .foregroundStyle(.orange)
                    }
                    Spacer()
                    SettingsPaneButton(title: "Open Vault…", pane: .vault)
                    Button("Refresh") {
                        Task { await refresh(server) }
                    }
                }

                Text("Vault entry: \"\(listing.oauthVaultKey)\" · Shared by Gmail, Google Drive, and Google Calendar.")
                    .font(.caption)
                    .foregroundStyle(.secondary)

                if let redirect = listing.redirectUri, !redirect.isEmpty {
                    Text("Redirect URI: \(redirect)")
                        .font(.caption.monospaced())
                        .foregroundStyle(.secondary)
                        .textSelection(.enabled)
                }

                if listing.vaultConfigured && !listing.oauthConfigured {
                    Text(verbatim: "{\"client_id\": \"...apps.googleusercontent.com\", \"client_secret\": \"...\"}")
                        .font(.caption.monospaced())
                        .foregroundStyle(.secondary)
                        .textSelection(.enabled)
                }
            }
            .padding(.vertical, 2)
        } header: {
            Text("Google Cloud App (Shared OAuth)")
        }
    }

    private var connectBar: some View {
        VStack(alignment: .leading, spacing: 10) {
            HStack(spacing: 10) {
                TextField("Optional label (e.g. Work, Alerts)", text: $connectLabel)
                    .textFieldStyle(.roundedBorder)
                    .disabled(connecting)
                Button(connecting ? "Opening…" : "Connect Gmail") {
                    if let server { Task { await startConnect(server) } }
                }
                .disabled(connecting)
            }
            Toggle("Request send permission for operator-approved email drafts", isOn: $connectSendScope)
                .font(.callout)
                .disabled(connecting)
        }
        .padding(.vertical, 2)
    }

    private func accountHeaderRow(_ account: HerdrGmail.Account) -> some View {
        VStack(alignment: .leading, spacing: 8) {
            HStack(alignment: .center, spacing: 8) {
                VStack(alignment: .leading, spacing: 2) {
                    HStack(spacing: 6) {
                        Text(account.email).font(.headline)
                        if !account.label.isEmpty {
                            Text(account.label)
                                .font(.caption)
                                .padding(.horizontal, 6)
                                .padding(.vertical, 2)
                                .background(Color.secondary.opacity(0.14), in: Capsule())
                        }
                        Text(account.scopeBadge)
                            .font(.caption.weight(.medium))
                            .padding(.horizontal, 6)
                            .padding(.vertical, 2)
                            .background(
                                (account.canSend ? Color.orange : Color.accentColor).opacity(0.15),
                                in: Capsule()
                            )
                            .foregroundStyle(account.canSend ? .orange : .accentColor)
                    }
                    healthLine(account)
                }
                Spacer()
                Toggle(
                    "Enabled",
                    isOn: Binding(
                        get: { account.enabled },
                        set: { next in
                            if let server { Task { await toggle(server, account: account, enabled: next) } }
                        }
                    )
                )
                .labelsHidden()
                .disabled(busyAccountIds.contains(account.id))
            }

            HStack(spacing: 8) {
                Button(testingAccountIds.contains(account.id) ? "Testing…" : "Test") {
                    if let server { Task { await test(server, account: account) } }
                }
                .disabled(testingAccountIds.contains(account.id) || busyAccountIds.contains(account.id))

                Button("Disconnect", role: .destructive) {
                    disconnectCandidate = account
                }
                .disabled(busyAccountIds.contains(account.id))

                if let result = testFeedback[account.id] {
                    if result.ok {
                        Label("Connected", systemImage: "checkmark.circle.fill")
                            .font(.caption)
                            .foregroundStyle(.green)
                    } else if let msg = result.error {
                        Label(msg, systemImage: "exclamationmark.triangle.fill")
                            .font(.caption)
                            .foregroundStyle(.red)
                    }
                }
            }
        }
        .padding(.vertical, 2)
    }

    @ViewBuilder
    private func healthLine(_ account: HerdrGmail.Account) -> some View {
        if let lastError = account.lastError, !lastError.isEmpty {
            Label(lastError, systemImage: "exclamationmark.circle.fill")
                .font(.caption)
                .foregroundStyle(.red)
        } else if !account.enabled {
            Label("Disabled — bots cannot read or send from this account", systemImage: "pause.circle")
                .font(.caption)
                .foregroundStyle(.secondary)
        } else if let syncMs = account.lastSyncMs {
            let date = Date(timeIntervalSince1970: Double(syncMs) / 1000.0)
            Label("Healthy · Last verified \(date.formatted(date: .abbreviated, time: .shortened))", systemImage: "checkmark.circle.fill")
                .font(.caption)
                .foregroundStyle(.secondary)
        } else {
            Label("Connected · Not yet tested", systemImage: "circle.dashed")
                .font(.caption)
                .foregroundStyle(.secondary)
        }
    }

    private func botGrantMatrix(_ account: HerdrGmail.Account) -> some View {
        let names = mergedBotNames(for: account)
        return VStack(alignment: .leading, spacing: 6) {
            Text("Bot access")
                .font(.caption.weight(.semibold))
                .foregroundStyle(.secondary)
            if names.isEmpty {
                Text("No bots registered on this server yet.")
                    .font(.caption)
                    .foregroundStyle(.secondary)
            } else {
                ForEach(names, id: \.self) { botName in
                    HStack {
                        Text(botName)
                            .font(.callout)
                        Spacer()
                        Picker(
                            "",
                            selection: Binding(
                                get: { account.access(for: botName) },
                                set: { next in
                                    if let server {
                                        Task { await setGrant(server, account: account, botName: botName, access: next) }
                                    }
                                }
                            )
                        ) {
                            ForEach(HerdrGmail.Access.allCases) { level in
                                Text(level.label).tag(level)
                            }
                        }
                        .labelsHidden()
                        .pickerStyle(.segmented)
                        .frame(width: 280)
                        .disabled(busyAccountIds.contains(account.id))
                    }
                }
            }
        }
        .padding(.top, 2)
    }

    private func mergedBotNames(for account: HerdrGmail.Account) -> [String] {
        var seen = Set<String>()
        var result: [String] = []
        for name in serverBotNames + account.grants.map(\.botName) {
            let key = name.lowercased()
            if seen.insert(key).inserted {
                result.append(name)
            }
        }
        return result.sorted { $0.localizedCaseInsensitiveCompare($1) == .orderedAscending }
    }

    private func refresh(_ workspace: HerdrServer) async {
        do {
            let client = try store.herdrClient(for: workspace)
            let next = try await client.gmailAccounts()
            guard !Task.isCancelled, server == workspace else { return }
            listing = next
            error = nil
        } catch {
            guard !Task.isCancelled, server == workspace else { return }
            self.error = error.localizedDescription
        }
    }

    private func startConnect(_ workspace: HerdrServer) async {
        connecting = true
        error = nil
        defer { connecting = false }
        do {
            let client = try store.herdrClient(for: workspace)
            let url = try await client.gmailOAuthStart(label: connectLabel, send: connectSendScope)
            NSWorkspace.shared.open(url)
            connectLabel = ""
        } catch {
            self.error = error.localizedDescription
        }
    }

    private func toggle(_ workspace: HerdrServer, account: HerdrGmail.Account, enabled: Bool) async {
        busyAccountIds.insert(account.id)
        defer { busyAccountIds.remove(account.id) }
        do {
            let client = try store.herdrClient(for: workspace)
            _ = try await client.gmailToggleAccount(id: account.id, enabled: enabled)
            await refresh(workspace)
        } catch {
            self.error = error.localizedDescription
        }
    }

    private func setGrant(_ workspace: HerdrServer, account: HerdrGmail.Account, botName: String, access: HerdrGmail.Access) async {
        busyAccountIds.insert(account.id)
        defer { busyAccountIds.remove(account.id) }
        do {
            let client = try store.herdrClient(for: workspace)
            _ = try await client.gmailUpdateGrants(accountId: account.id, grants: [(botName: botName, access: access)])
            await refresh(workspace)
        } catch {
            self.error = error.localizedDescription
        }
    }

    private func test(_ workspace: HerdrServer, account: HerdrGmail.Account) async {
        testingAccountIds.insert(account.id)
        defer { testingAccountIds.remove(account.id) }
        do {
            let client = try store.herdrClient(for: workspace)
            let result = try await client.gmailTestAccount(id: account.id)
            testFeedback[account.id] = result
            await refresh(workspace)
        } catch {
            self.error = error.localizedDescription
        }
    }

    private func disconnect(_ workspace: HerdrServer, account: HerdrGmail.Account) async {
        busyAccountIds.insert(account.id)
        defer { busyAccountIds.remove(account.id) }
        do {
            let client = try store.herdrClient(for: workspace)
            try await client.gmailDeleteAccount(id: account.id)
            testFeedback.removeValue(forKey: account.id)
            await refresh(workspace)
        } catch {
            self.error = error.localizedDescription
        }
    }
}
