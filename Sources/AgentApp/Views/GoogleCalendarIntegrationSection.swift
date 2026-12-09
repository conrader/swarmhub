import AppKit
import Foundation
import SwiftUI

// MARK: - Models

enum GcalAccess: String, Codable, Sendable, CaseIterable, Identifiable {
    case none = "none"
    case read = "read"
    case readWrite = "read_write"

    var id: String { rawValue }

    var label: String {
        switch self {
        case .none: "Off"
        case .read: "Read"
        case .readWrite: "Read & Write"
        }
    }
}

enum GcalScope: String, Codable, Sendable, CaseIterable, Identifiable {
    case readonly = "readonly"
    case readWrite = "read_write"

    var id: String { rawValue }

    var label: String {
        switch self {
        case .readonly: "Read-only"
        case .readWrite: "Read & Write"
        }
    }

    var allowsWrite: Bool { self == .readWrite }
}

struct GcalBotSummary: Codable, Sendable, Equatable, Identifiable {
    let id: String
    let name: String
}

struct GcalAccount: Codable, Sendable, Equatable, Identifiable {
    let id: String
    let email: String
    let label: String
    let scopes: String
    let defaultCalendarId: String
    let timezone: String
    let enabled: Bool
    let lastSyncMs: Int64?
    let lastError: String?
    let createdMs: Int64
    let updatedMs: Int64
    let grants: [String: String]

    var scopeKind: GcalScope {
        GcalScope(rawValue: scopes) ?? .readonly
    }

    var lastSyncDate: Date? {
        lastSyncMs.map { Date(timeIntervalSince1970: Double($0) / 1_000) }
    }

    func grant(for botName: String) -> GcalAccess {
        if let exact = grants[botName], let level = GcalAccess(rawValue: exact) {
            return level
        }
        if let match = grants.first(where: { $0.key.caseInsensitiveCompare(botName) == .orderedSame }),
           let level = GcalAccess(rawValue: match.value) {
            return level
        }
        return .none
    }
}

struct GcalAccountsResponse: Codable, Sendable, Equatable {
    let oauthConfigured: Bool
    let oauthSource: String?
    let vaultConfigured: Bool
    let redirectUri: String
    let bots: [GcalBotSummary]
    let accounts: [GcalAccount]
}

struct GcalOAuthStartResponse: Codable, Sendable, Equatable {
    let url: String
    let scopes: String
    let redirectUri: String
}

struct GcalTestResponse: Codable, Sendable, Equatable {
    let ok: Bool
    let calendarId: String?
    let summary: String?
    let timezone: String?
    let error: String?
    let account: GcalAccount
}

struct GcalDeleteResponse: Codable, Sendable, Equatable {
    let deleted: Bool
    let id: String
}

// MARK: - HerdrClient API Methods

extension HerdrClient {
    nonisolated static func gcalAccountPath(_ id: String, suffix: String = "") throws -> String {
        let valid = !id.isEmpty && id.utf8.count <= 64 && id.utf8.allSatisfy {
            (48...57).contains($0) || (65...90).contains($0) || (97...122).contains($0) || $0 == 45 || $0 == 95
        }
        guard valid else { throw Failure.invalidURL }
        return "/api/integrations/gcal/accounts/\(id)\(suffix)"
    }

    nonisolated static func gcalOAuthStartPath(label: String, write: Bool) -> String {
        var components = URLComponents()
        components.path = "/api/integrations/gcal/oauth/start"
        var items = [URLQueryItem(name: "write", value: write ? "1" : "0")]
        let trimmed = label.trimmingCharacters(in: .whitespacesAndNewlines)
        if !trimmed.isEmpty {
            items.insert(URLQueryItem(name: "label", value: trimmed), at: 0)
        }
        components.queryItems = items
        return components.string ?? "/api/integrations/gcal/oauth/start?write=\(write ? "1" : "0")"
    }

    nonisolated static func gcalGrantsBody(_ grants: [String: GcalAccess]) -> [String: Any] {
        ["grants": grants.mapValues(\.rawValue)]
    }

    nonisolated static func gcalPatchBody(
        label: String? = nil,
        defaultCalendarId: String? = nil,
        timezone: String? = nil
    ) -> [String: Any] {
        var body: [String: Any] = [:]
        if let label { body["label"] = label }
        if let defaultCalendarId { body["default_calendar_id"] = defaultCalendarId }
        if let timezone { body["timezone"] = timezone }
        return body
    }

    func gcalAccounts() async throws -> GcalAccountsResponse {
        try await get("/api/integrations/gcal/accounts", timeout: 15)
    }

    func gcalStartOAuth(label: String, write: Bool) async throws -> GcalOAuthStartResponse {
        try await get(Self.gcalOAuthStartPath(label: label, write: write), timeout: 15)
    }

    func gcalToggleAccount(id: String, enabled: Bool) async throws -> GcalAccount {
        let path = try Self.gcalAccountPath(id, suffix: "/toggle")
        return try await post(path, ["enabled": enabled], timeout: 15)
    }

    func gcalUpdateAccount(
        id: String,
        label: String? = nil,
        defaultCalendarId: String? = nil,
        timezone: String? = nil
    ) async throws -> GcalAccount {
        let path = try Self.gcalAccountPath(id)
        let body = try JSONSerialization.data(withJSONObject: Self.gcalPatchBody(
            label: label,
            defaultCalendarId: defaultCalendarId,
            timezone: timezone
        ))
        return try await send(request(path, method: "PATCH", body: body, timeout: 15))
    }

    func gcalDeleteAccount(id: String) async throws -> GcalDeleteResponse {
        let path = try Self.gcalAccountPath(id)
        return try await send(request(path, method: "DELETE", body: nil, timeout: 15))
    }

    func gcalUpdateGrants(id: String, grants: [String: GcalAccess]) async throws -> GcalAccount {
        let path = try Self.gcalAccountPath(id, suffix: "/grants")
        let body = try JSONSerialization.data(withJSONObject: Self.gcalGrantsBody(grants))
        return try await send(request(path, method: "PUT", body: body, timeout: 15))
    }

    func gcalTestAccount(id: String) async throws -> GcalTestResponse {
        let path = try Self.gcalAccountPath(id, suffix: "/test")
        return try await send(request(path, method: "POST", body: nil, timeout: 30))
    }
}

// MARK: - SwiftUI Section (Settings -> Integrations)

@MainActor
struct GoogleCalendarIntegrationSection: View {
    @EnvironmentObject private var store: AppStore
    private let explicitServer: HerdrServer?

    @State private var state = LoadState.loading
    @State private var attempt = 0
    @State private var connectLabel = ""
    @State private var connectScope: GcalScope = .readonly
    @State private var connecting = false
    @State private var awaitingCallback = false
    @State private var busyAccounts: Set<String> = []
    @State private var testFeedback: [String: (ok: Bool, message: String)] = [:]
    @State private var actionError: String?
    @State private var editingAccount: GcalAccount?
    @State private var disconnectingAccount: GcalAccount?

    init(server: HerdrServer? = nil) {
        self.explicitServer = server
    }

    private var server: HerdrServer? {
        explicitServer ?? store.theHerdrServer
    }

    private enum LoadState {
        case loading
        case loaded(GcalAccountsResponse)
        case unsupported
        case failed(String)
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 14) {
            HStack(alignment: .firstTextBaseline) {
                GroupHeading(
                    title: "Google Calendar",
                    detail: server.map {
                        "Connect Google Calendar accounts on \($0.name) and control which bots may read or edit events. Tokens stay sealed in Vault."
                    } ?? "Connect Google Calendar accounts and control which bots may read or edit events. Tokens stay sealed in Vault."
                )
                Button("Refresh") { attempt += 1 }
                    .disabled(connecting || server == nil)
            }

            if let server {
                switch state {
                case .loading:
                    StatusCard(kind: .working, title: "Loading Google Calendar accounts…")
                case .unsupported:
                    StatusCard(kind: .info, title: "Update \(server.name) to use Google Calendar integration.")
                    SettingsPaneButton(title: "Software Update…", pane: .updates)
                case .failed(let problem):
                    StatusCard(kind: .warning, title: "Couldn’t load Google Calendar accounts.", detail: problem)
                    Button("Retry") { attempt += 1 }
                case .loaded(let listing):
                    loadedContent(listing)
                }
            } else {
                StatusCard(kind: .info, title: "Connect a workspace server first.", detail: "Google Calendar accounts are managed on your active workspace server.")
            }
        }
        .task(id: "\(server?.id ?? "none")-\(attempt)") {
            if store.launchWorkEnabled { await load() }
        }
        .sheet(item: $editingAccount) { account in
            GcalAccountEditSheet(account: account) { label, calendarId, timezone in
                try await updateAccount(account.id, label: label, defaultCalendarId: calendarId, timezone: timezone)
            }
        }
        .alert(
            "Disconnect Google Calendar?",
            isPresented: Binding(
                get: { disconnectingAccount != nil },
                set: { if !$0 { disconnectingAccount = nil } }
            ),
            presenting: disconnectingAccount
        ) { account in
            Button("Cancel", role: .cancel) { disconnectingAccount = nil }
            Button("Disconnect", role: .destructive) {
                let target = account.id
                disconnectingAccount = nil
                Task { await disconnect(target) }
            }
        } message: { account in
            Text("This removes \(account.email), deletes its OAuth token from Vault, and revokes all bot grants for it.")
        }
    }

    @ViewBuilder
    private func loadedContent(_ listing: GcalAccountsResponse) -> some View {
        if !listing.vaultConfigured {
            StatusCard(
                kind: .warning,
                title: "Configure Vault before connecting Google Calendar.",
                detail: "OAuth refresh tokens are stored only in SwarmHub Vault so bots can never read them."
            )
            SettingsPaneButton(title: "Open Vault…", pane: .vault)
        } else if !listing.oauthConfigured {
            StatusCard(
                kind: .info,
                title: "Google OAuth client credentials needed",
                detail: "Configure the shared Google Cloud App above (`google oauth client` in Settings → Vault, or `google_oauth_client_id` / `google_oauth_client_secret`). Gmail, Google Drive, and Google Calendar all share this single Redirect URI:"
            ) {
                VStack(alignment: .leading, spacing: 8) {
                    CopyBox(text: listing.redirectUri)
                    SettingsPaneButton(title: "Open Vault…", pane: .vault)
                }
                .padding(.top, 4)
            }
        } else {
            connectBar
        }

        if awaitingCallback {
            StatusCard(
                kind: .info,
                title: "Finish connecting in your browser",
                detail: "Complete Google sign-in in the browser window, then click Refresh to load the connected calendar."
            )
        }

        if let actionError {
            StatusCard(kind: .warning, title: actionError)
        }

        if listing.accounts.isEmpty {
            Text("No Google Calendar accounts connected yet.")
                .font(.callout)
                .foregroundStyle(.secondary)
        } else {
            let botNames = resolvedBotNames(from: listing)
            ForEach(listing.accounts) { account in
                accountCard(account, botNames: botNames)
            }
        }
    }

    private var connectBar: some View {
        VStack(alignment: .leading, spacing: 8) {
            HStack(spacing: 8) {
                TextField("Label (optional, e.g. Work)", text: $connectLabel)
                    .textFieldStyle(.roundedBorder)
                    .frame(maxWidth: 210)
                    .disabled(connecting)
                Picker("Access scope", selection: $connectScope) {
                    ForEach(GcalScope.allCases) { scope in
                        Text(scope.label).tag(scope)
                    }
                }
                .labelsHidden()
                .pickerStyle(.segmented)
                .frame(width: 210)
                .disabled(connecting)
                Spacer(minLength: 4)
                Button {
                    Task { await startConnect() }
                } label: {
                    if connecting {
                        ProgressView().controlSize(.small)
                    } else {
                        Text("Connect Google Calendar")
                    }
                }
                .buttonStyle(.appleProminent)
                .disabled(connecting)
            }
            Text(connectScope.allowsWrite
                 ? "Requests read + event write scopes (`calendar.readonly`, `calendar.events`). You still decide which bots get Read vs Read & Write."
                 : "Requests read-only calendar scope (`calendar.readonly`). Bots cannot create, edit, or delete events.")
                .font(.caption)
                .foregroundStyle(.secondary)
        }
        .padding(12)
        .background(
            RoundedRectangle(cornerRadius: AppleMetrics.corner, style: .continuous)
                .fill(Color.secondary.opacity(0.07))
        )
    }

    private func accountCard(_ account: GcalAccount, botNames: [String]) -> some View {
        let isBusy = busyAccounts.contains(account.id)
        return VStack(alignment: .leading, spacing: 10) {
            HStack(alignment: .top, spacing: 10) {
                VStack(alignment: .leading, spacing: 4) {
                    HStack(spacing: 8) {
                        Text(account.email).font(.headline).textSelection(.enabled)
                        if !account.label.isEmpty {
                            FactChip(text: account.label, tone: .neutral)
                        }
                        FactChip(
                            text: account.scopeKind.label,
                            symbol: account.scopeKind.allowsWrite ? "pencil" : "eye",
                            tone: account.scopeKind.allowsWrite ? .update : .olive
                        )
                        if !account.enabled {
                            FactChip(text: "Disabled", tone: .caution)
                        }
                    }
                    HStack(spacing: 10) {
                        Text("Default calendar: \(account.defaultCalendarId)")
                        Text("·")
                        Text("Timezone: \(account.timezone)")
                    }
                    .font(.caption)
                    .foregroundStyle(.secondary)

                    healthRow(for: account)
                }
                Spacer(minLength: 8)
                Toggle("Enabled", isOn: Binding(
                    get: { account.enabled },
                    set: { enabled in Task { await toggleAccount(account.id, enabled: enabled) } }
                ))
                .labelsHidden()
                .toggleStyle(.switch)
                .controlSize(.small)
                .disabled(isBusy)
                .accessibilityLabel("Enable Google Calendar \(account.email)")
            }

            HStack(spacing: 8) {
                Button("Test") { Task { await testAccount(account.id) } }
                    .disabled(isBusy)
                Button("Edit…") { editingAccount = account }
                    .disabled(isBusy)
                Button("Disconnect", role: .destructive) { disconnectingAccount = account }
                    .disabled(isBusy)
                if isBusy {
                    ProgressView().controlSize(.small)
                }
            }

            if let feedback = testFeedback[account.id] {
                StatusCard(kind: feedback.ok ? .good : .warning, title: feedback.message)
            }

            Divider()

            VStack(alignment: .leading, spacing: 6) {
                Text("Bot access").font(.subheadline.weight(.semibold))
                if botNames.isEmpty {
                    Text("No bots registered on this server yet.")
                        .font(.caption)
                        .foregroundStyle(.secondary)
                } else {
                    ForEach(botNames, id: \.self) { botName in
                        botGrantRow(account: account, botName: botName, disabled: isBusy)
                    }
                    if !account.scopeKind.allowsWrite {
                        Text("This account was connected read-only. Reconnect with Read & Write to allow bots to create or modify events.")
                            .font(.caption)
                            .foregroundStyle(.secondary)
                    }
                }
            }
        }
        .padding(14)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(
            RoundedRectangle(cornerRadius: AppleMetrics.corner, style: .continuous)
                .fill(Color.secondary.opacity(0.06))
        )
    }

    @ViewBuilder
    private func healthRow(for account: GcalAccount) -> some View {
        if let err = account.lastError, !err.isEmpty {
            HStack(spacing: 5) {
                Image(systemName: "exclamationmark.triangle.fill")
                    .foregroundStyle(AppColor.caution)
                Text(err)
                    .foregroundStyle(AppColor.caution)
                    .fixedSize(horizontal: false, vertical: true)
            }
            .font(.caption)
        } else if let synced = account.lastSyncDate {
            HStack(spacing: 5) {
                Image(systemName: "checkmark.circle.fill")
                    .foregroundStyle(AppColor.good)
                Text("Healthy · last verified \(synced.formatted(.relative(presentation: .named)))")
                    .foregroundStyle(.secondary)
            }
            .font(.caption)
        } else {
            Text("Not tested yet")
                .font(.caption)
                .foregroundStyle(.secondary)
        }
    }

    private func botGrantRow(account: GcalAccount, botName: String, disabled: Bool) -> some View {
        let current = account.grant(for: botName)
        return HStack(spacing: 10) {
            Text(botName)
                .font(.callout)
                .frame(minWidth: 110, alignment: .leading)
            Spacer(minLength: 8)
            Picker("Access for \(botName)", selection: Binding(
                get: { current },
                set: { next in
                    guard next != current else { return }
                    Task { await setGrant(account: account, botName: botName, access: next) }
                }
            )) {
                Text(GcalAccess.none.label).tag(GcalAccess.none)
                Text(GcalAccess.read.label).tag(GcalAccess.read)
                if account.scopeKind.allowsWrite || current == .readWrite {
                    Text(GcalAccess.readWrite.label).tag(GcalAccess.readWrite)
                }
            }
            .labelsHidden()
            .pickerStyle(.segmented)
            .frame(width: account.scopeKind.allowsWrite || current == .readWrite ? 240 : 150)
            .disabled(disabled)
        }
    }

    private func resolvedBotNames(from listing: GcalAccountsResponse) -> [String] {
        var names = listing.bots.map(\.name)
        var seen = Set(names.map { $0.lowercased() })
        for bot in store.bots where !seen.contains(bot.name.lowercased()) {
            names.append(bot.name)
            seen.insert(bot.name.lowercased())
        }
        for account in listing.accounts {
            for grantedName in account.grants.keys where !seen.contains(grantedName.lowercased()) {
                names.append(grantedName)
                seen.insert(grantedName.lowercased())
            }
        }
        return names
    }

    private func isCurrent(_ target: HerdrServer) -> Bool {
        !Task.isCancelled && server == target
    }

    private func load() async {
        guard let server, isCurrent(server) else { return }
        if case .loaded = state {} else { state = .loading }
        do {
            let listing = try await store.herdrClient(for: server).gcalAccounts()
            guard isCurrent(server) else { return }
            state = .loaded(listing)
            actionError = nil
            awaitingCallback = false
        } catch {
            guard isCurrent(server) else { return }
            if case .http(404, _)? = error as? HerdrClient.Failure {
                state = .unsupported
            } else {
                state = .failed(error.localizedDescription)
            }
        }
    }

    private func startConnect() async {
        guard !connecting, let server, isCurrent(server) else { return }
        connecting = true
        actionError = nil
        defer { connecting = false }
        do {
            let resp = try await store.herdrClient(for: server).gcalStartOAuth(
                label: connectLabel,
                write: connectScope.allowsWrite
            )
            guard isCurrent(server) else { return }
            guard let url = URL(string: resp.url) else {
                actionError = "Server returned an invalid Google OAuth URL."
                return
            }
            NSWorkspace.shared.open(url)
            connectLabel = ""
            awaitingCallback = true
        } catch {
            guard isCurrent(server) else { return }
            actionError = error.localizedDescription
        }
    }

    private func toggleAccount(_ id: String, enabled: Bool) async {
        guard let server, isCurrent(server) else { return }
        busyAccounts.insert(id)
        actionError = nil
        defer { busyAccounts.remove(id) }
        do {
            let updated = try await store.herdrClient(for: server).gcalToggleAccount(id: id, enabled: enabled)
            guard isCurrent(server) else { return }
            replaceAccount(updated)
        } catch {
            guard isCurrent(server) else { return }
            actionError = error.localizedDescription
        }
    }

    private func updateAccount(
        _ id: String,
        label: String,
        defaultCalendarId: String,
        timezone: String
    ) async throws {
        guard let server, isCurrent(server) else { throw HerdrClient.Failure.invalidURL }
        let updated = try await store.herdrClient(for: server).gcalUpdateAccount(
            id: id,
            label: label,
            defaultCalendarId: defaultCalendarId,
            timezone: timezone
        )
        guard isCurrent(server) else { return }
        replaceAccount(updated)
    }

    private func setGrant(account: GcalAccount, botName: String, access: GcalAccess) async {
        guard let server, isCurrent(server) else { return }
        busyAccounts.insert(account.id)
        actionError = nil
        defer { busyAccounts.remove(account.id) }
        do {
            let updated = try await store.herdrClient(for: server).gcalUpdateGrants(
                id: account.id,
                grants: [botName: access]
            )
            guard isCurrent(server) else { return }
            replaceAccount(updated)
        } catch {
            guard isCurrent(server) else { return }
            actionError = error.localizedDescription
        }
    }

    private func testAccount(_ id: String) async {
        guard let server, isCurrent(server) else { return }
        busyAccounts.insert(id)
        actionError = nil
        defer { busyAccounts.remove(id) }
        do {
            let result = try await store.herdrClient(for: server).gcalTestAccount(id: id)
            guard isCurrent(server) else { return }
            replaceAccount(result.account)
            if result.ok {
                let calName = result.summary ?? result.calendarId ?? "primary"
                let tz = result.timezone ?? result.account.timezone
                testFeedback[id] = (true, "Verified \(calName) (\(tz)).")
            } else {
                testFeedback[id] = (false, result.error ?? "Google Calendar connection test failed.")
            }
        } catch {
            guard isCurrent(server) else { return }
            testFeedback[id] = (false, error.localizedDescription)
        }
    }

    private func disconnect(_ id: String) async {
        guard let server, isCurrent(server) else { return }
        busyAccounts.insert(id)
        actionError = nil
        defer { busyAccounts.remove(id) }
        do {
            _ = try await store.herdrClient(for: server).gcalDeleteAccount(id: id)
            guard isCurrent(server) else { return }
            testFeedback.removeValue(forKey: id)
            removeAccount(id)
        } catch {
            guard isCurrent(server) else { return }
            actionError = error.localizedDescription
        }
    }

    private func replaceAccount(_ updated: GcalAccount) {
        guard case .loaded(let current) = state else { return }
        var accounts = current.accounts
        if let idx = accounts.firstIndex(where: { $0.id == updated.id }) {
            accounts[idx] = updated
        } else {
            accounts.append(updated)
        }
        state = .loaded(GcalAccountsResponse(
            oauthConfigured: current.oauthConfigured,
            oauthSource: current.oauthSource,
            vaultConfigured: current.vaultConfigured,
            redirectUri: current.redirectUri,
            bots: current.bots,
            accounts: accounts
        ))
    }

    private func removeAccount(_ id: String) {
        guard case .loaded(let current) = state else { return }
        state = .loaded(GcalAccountsResponse(
            oauthConfigured: current.oauthConfigured,
            oauthSource: current.oauthSource,
            vaultConfigured: current.vaultConfigured,
            redirectUri: current.redirectUri,
            bots: current.bots,
            accounts: current.accounts.filter { $0.id != id }
        ))
    }
}

@MainActor
private struct GcalAccountEditSheet: View {
    @Environment(\.dismiss) private var dismiss
    let account: GcalAccount
    let save: (String, String, String) async throws -> Void

    @State private var label: String
    @State private var defaultCalendarId: String
    @State private var timezone: String
    @State private var saving = false
    @State private var error: String?

    init(account: GcalAccount, save: @escaping (String, String, String) async throws -> Void) {
        self.account = account
        self.save = save
        self._label = State(initialValue: account.label)
        self._defaultCalendarId = State(initialValue: account.defaultCalendarId)
        self._timezone = State(initialValue: account.timezone)
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 12) {
            Text("Edit Google Calendar").font(.title2)
            Text(account.email).font(.callout).foregroundStyle(.secondary)
            TextField("Label", text: $label).textFieldStyle(.roundedBorder).disabled(saving)
            TextField("Default calendar ID", text: $defaultCalendarId).textFieldStyle(.roundedBorder).disabled(saving)
            TextField("IANA timezone (e.g. UTC, Europe/Warsaw)", text: $timezone).textFieldStyle(.roundedBorder).disabled(saving)
            if let error { Text(error).font(.callout).foregroundStyle(AppColor.caution) }
            HStack {
                Spacer()
                Button("Cancel") { dismiss() }.keyboardShortcut(.cancelAction)
                Button("Save") { submit() }
                    .buttonStyle(.appleProminent)
                    .keyboardShortcut(.defaultAction)
                    .disabled(defaultCalendarId.trimmingCharacters(in: .whitespaces).isEmpty
                              || timezone.trimmingCharacters(in: .whitespaces).isEmpty)
            }
            .disabled(saving)
        }
        .padding(24)
        .frame(width: 420)
        .interactiveDismissDisabled(saving)
    }

    private func submit() {
        guard !saving else { return }
        saving = true
        error = nil
        Task {
            defer { saving = false }
            do {
                try await save(
                    label.trimmingCharacters(in: .whitespacesAndNewlines),
                    defaultCalendarId.trimmingCharacters(in: .whitespacesAndNewlines),
                    timezone.trimmingCharacters(in: .whitespacesAndNewlines)
                )
                dismiss()
            } catch {
                self.error = error.localizedDescription
            }
        }
    }
}
