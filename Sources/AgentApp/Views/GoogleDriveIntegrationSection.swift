import AppKit
import Foundation
import SwiftUI

// MARK: - Google Drive Integration Models

enum GDriveAccess: String, CaseIterable, Codable, Identifiable, Sendable {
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

struct GDriveBotSummary: Codable, Equatable, Identifiable, Sendable {
    let id: String
    let name: String
}

struct GDriveAccount: Codable, Equatable, Identifiable, Sendable {
    let id: String
    let email: String
    let label: String
    let scopes: String
    let rootFolderId: String?
    let enabled: Bool
    let lastSyncMs: Int64?
    let lastError: String?
    let createdMs: Int64
    let updatedMs: Int64
    let grants: [String: GDriveAccess]

    enum CodingKeys: String, CodingKey {
        case id, email, label, scopes, enabled, grants
        case rootFolderId = "root_folder_id"
        case lastSyncMs = "last_sync_ms"
        case lastError = "last_error"
        case createdMs = "created_ms"
        case updatedMs = "updated_ms"
    }

    var isReadWriteScope: Bool { scopes == "read_write" }

    var scopeBadgeLabel: String {
        isReadWriteScope ? "Read & Write" : "Read-only"
    }

    var displayTitle: String {
        label.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty ? email : label
    }

    var lastSyncDate: Date? {
        guard let lastSyncMs, lastSyncMs > 0 else { return nil }
        return Date(timeIntervalSince1970: Double(lastSyncMs) / 1000.0)
    }

    func access(for botName: String) -> GDriveAccess {
        if let exact = grants[botName] { return exact }
        if let matched = grants.first(where: { $0.key.caseInsensitiveCompare(botName) == .orderedSame })?.value {
            return matched
        }
        return .none
    }
}

struct GDriveAccountsResponse: Codable, Equatable, Sendable {
    let oauthConfigured: Bool
    let vaultConfigured: Bool
    let redirectUri: String
    let bots: [GDriveBotSummary]
    let accounts: [GDriveAccount]

    enum CodingKeys: String, CodingKey {
        case bots, accounts
        case oauthConfigured = "oauth_configured"
        case vaultConfigured = "vault_configured"
        case redirectUri = "redirect_uri"
    }
}

struct GDriveOAuthStartResponse: Codable, Equatable, Sendable {
    let url: String
    let redirectUri: String
    let scopes: String

    enum CodingKeys: String, CodingKey {
        case url, scopes
        case redirectUri = "redirect_uri"
    }
}

struct GDriveTestResponse: Codable, Equatable, Sendable {
    let ok: Bool
    let email: String?
    let displayName: String?
    let error: String?
    let lastSyncMs: Int64?

    enum CodingKeys: String, CodingKey {
        case ok, email, error
        case displayName = "display_name"
        case lastSyncMs = "last_sync_ms"
    }
}

struct GDriveDeleteResponse: Codable, Equatable, Sendable {
    let deleted: Bool
    let id: String
}

// MARK: - HerdrClient Google Drive Integration API

extension HerdrClient {
    func gdriveAccounts() async throws -> GDriveAccountsResponse {
        try await gdriveSend(request("/api/integrations/gdrive/accounts", method: "GET", body: nil, timeout: 15))
    }

    func gdriveOAuthStart(label: String, write: Bool, rootFolderId: String?) async throws -> GDriveOAuthStartResponse {
        var components = URLComponents()
        components.path = "/api/integrations/gdrive/oauth/start"
        var items = [URLQueryItem(name: "write", value: write ? "1" : "0")]
        let trimmedLabel = label.trimmingCharacters(in: .whitespacesAndNewlines)
        if !trimmedLabel.isEmpty {
            items.append(URLQueryItem(name: "label", value: trimmedLabel))
        }
        if let trimmedRoot = rootFolderId?.trimmingCharacters(in: .whitespacesAndNewlines), !trimmedRoot.isEmpty {
            items.append(URLQueryItem(name: "root_folder_id", value: trimmedRoot))
        }
        components.queryItems = items
        guard let path = components.string else { throw Failure.invalidURL }
        return try await gdriveSend(request(path, method: "GET", body: nil, timeout: 15))
    }

    func gdriveToggle(id: String, enabled: Bool? = nil) async throws -> GDriveAccount {
        let path = try Self.gdriveAccountPath(id, suffix: "/toggle")
        let body: Data? = try enabled.map { try JSONSerialization.data(withJSONObject: ["enabled": $0]) }
        return try await gdriveSend(request(path, method: "POST", body: body, timeout: 15))
    }

    func gdriveUpdate(id: String, label: String?, rootFolderId: String??) async throws -> GDriveAccount {
        let path = try Self.gdriveAccountPath(id)
        var payload: [String: Any] = [:]
        if let label { payload["label"] = label }
        if let rootFolderId {
            payload["root_folder_id"] = rootFolderId ?? NSNull()
        }
        let body = try JSONSerialization.data(withJSONObject: payload)
        return try await gdriveSend(request(path, method: "PATCH", body: body, timeout: 15))
    }

    func gdriveDelete(id: String) async throws -> GDriveDeleteResponse {
        let path = try Self.gdriveAccountPath(id)
        return try await gdriveSend(request(path, method: "DELETE", body: nil, timeout: 15))
    }

    func gdriveUpdateGrants(id: String, grants: [String: GDriveAccess]) async throws -> GDriveAccount {
        let path = try Self.gdriveAccountPath(id, suffix: "/grants")
        let encoded = grants.mapValues(\.rawValue)
        let body = try JSONSerialization.data(withJSONObject: ["grants": encoded])
        return try await gdriveSend(request(path, method: "PUT", body: body, timeout: 15))
    }

    func gdriveTest(id: String) async throws -> GDriveTestResponse {
        let path = try Self.gdriveAccountPath(id, suffix: "/test")
        return try await gdriveSend(request(path, method: "POST", body: nil, timeout: 25))
    }

    /// Uses explicit `CodingKeys` (without `.convertFromSnakeCase`) so bot names containing
    /// underscores in `grants` dictionaries are preserved verbatim.
    private func gdriveSend<T: Decodable>(_ request: URLRequest) async throws -> T {
        let (data, status) = try await raw(request)
        guard (200..<300).contains(status) else {
            throw Self.failure(status: status, body: data)
        }
        let decoder = JSONDecoder()
        return try decoder.decode(T.self, from: data.isEmpty ? Data("{}".utf8) : data)
    }

    static func gdriveAccountPath(_ id: String, suffix: String = "") throws -> String {
        guard !id.isEmpty, id.utf8.count <= 64,
              id.utf8.allSatisfy({
                  (48...57).contains($0) || (65...90).contains($0) || (97...122).contains($0) || $0 == 95 || $0 == 45
              }) else {
            throw Failure.invalidURL
        }
        return "/api/integrations/gdrive/accounts/\(id)\(suffix)"
    }
}

// MARK: - SwiftUI Integration Section

/// Self-contained Settings → Integrations section for Google Drive.
/// Rendered inside `SettingsIntegrationsPane`.
@MainActor
struct GoogleDriveIntegrationSection: View {
    @EnvironmentObject private var store: AppStore
    private let explicitServer: HerdrServer?

    @State private var loadState: LoadState = .loading
    @State private var reloadToken = 0
    @State private var connectLabel = ""
    @State private var connectRootFolderId = ""
    @State private var connectWriteScope = false
    @State private var connecting = false
    @State private var busyAccountIDs: Set<String> = []
    @State private var testFeedback: [String: TestBanner] = [:]
    @State private var actionError: String?
    @State private var copiedRedirectURI = false
    @State private var editingAccount: GDriveAccount?
    @State private var pendingDisconnect: GDriveAccount?

    init(server: HerdrServer? = nil) {
        self.explicitServer = server
    }

    private var server: HerdrServer? {
        explicitServer ?? store.theHerdrServer
    }

    private enum LoadState {
        case loading
        case loaded(GDriveAccountsResponse)
        case unsupported
        case failed(String)
    }

    private struct TestBanner: Equatable {
        let ok: Bool
        let message: String
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 14) {
            HStack(alignment: .firstTextBaseline) {
                GroupHeading(
                    title: "Google Drive",
                    detail: "Connect Google Drive accounts via OAuth2 PKCE and control per-bot Read or Read & Write access. Tokens stay encrypted in Vault."
                )
                Spacer(minLength: 8)
                Button {
                    reloadToken += 1
                } label: {
                    Label("Refresh", systemImage: "arrow.clockwise")
                }
                .disabled(server == nil)
            }

            if let server {
                switch loadState {
                case .loading:
                    StatusCard(kind: .working, title: "Loading Google Drive accounts…")
                case .unsupported:
                    StatusCard(kind: .info, title: "Update \(server.name) to use Google Drive integration.")
                    SettingsPaneButton(title: "Software Update…", pane: .updates)
                case .failed(let message):
                    StatusCard(kind: .warning, title: "Couldn’t load Google Drive integration.", detail: message)
                    Button("Retry") { reloadToken += 1 }
                case .loaded(let response):
                    loadedContent(server: server, response: response)
                }
            } else {
                StatusCard(kind: .info, title: "Connect a workspace server first.", detail: "Google Drive accounts are managed on your active workspace server.")
            }
        }
        .task(id: "\(server?.id ?? "none")-\(reloadToken)") {
            await load()
        }
        .sheet(item: $editingAccount) { account in
            if let server {
                GDriveEditAccountSheet(account: account) { newLabel, newRoot in
                    try await updateAccount(server: server, account: account, label: newLabel, rootFolderId: newRoot)
                }
            }
        }
        .alert(
            "Disconnect Google Drive?",
            isPresented: Binding(
                get: { pendingDisconnect != nil },
                set: { if !$0 { pendingDisconnect = nil } }
            ),
            presenting: pendingDisconnect
        ) { account in
            Button("Cancel", role: .cancel) { pendingDisconnect = nil }
            Button("Disconnect", role: .destructive) {
                if let server {
                    Task { await disconnect(server: server, account: account) }
                }
                pendingDisconnect = nil
            }
        } message: { account in
            Text("This removes \(account.email), deletes its OAuth tokens from Vault, and revokes all bot grants for this account.")
        }
    }

    @ViewBuilder
    private func loadedContent(server: HerdrServer, response: GDriveAccountsResponse) -> some View {
        if !response.vaultConfigured {
            StatusCard(
                kind: .warning,
                title: "SwarmHub Vault is not configured",
                detail: "Configure a Vault key on \(server.name) before connecting Google Drive accounts."
            )
            SettingsPaneButton(title: "Open Vault Settings…", pane: .vault)
        } else if !response.oauthConfigured {
            oauthSetupHint(redirectUri: response.redirectUri)
        } else {
            connectCard(server: server)
        }

        if let actionError {
            StatusCard(kind: .warning, title: actionError)
        }

        if response.accounts.isEmpty {
            Text("No Google Drive accounts connected yet.")
                .font(.callout)
                .foregroundStyle(.secondary)
                .padding(.vertical, 4)
        } else {
            VStack(alignment: .leading, spacing: 12) {
                ForEach(response.accounts) { account in
                    accountCard(server: server, account: account, bots: response.bots)
                }
            }
        }
    }

    private func oauthSetupHint(redirectUri: String) -> some View {
        VStack(alignment: .leading, spacing: 8) {
            StatusCard(
                kind: .info,
                title: "Google OAuth client credentials required",
                detail: "Save `google oauth client` (Google Cloud Console OAuth JSON) in Settings → Vault (or set SWARMHUB_GOOGLE_OAUTH_CLIENT_ID / SWARMHUB_GOOGLE_OAUTH_CLIENT_SECRET on the host). Add the redirect URI below to your Google Cloud OAuth 2.0 Client."
            )
            HStack(spacing: 8) {
                Text(verbatim: redirectUri)
                    .font(.caption.monospaced())
                    .textSelection(.enabled)
                    .padding(.horizontal, 8)
                    .padding(.vertical, 4)
                    .background(Color.secondary.opacity(0.1), in: RoundedRectangle(cornerRadius: 6))
                Button(copiedRedirectURI ? "Copied" : "Copy URI") {
                    NSPasteboard.general.clearContents()
                    NSPasteboard.general.setString(redirectUri, forType: .string)
                    copiedRedirectURI = true
                }
                .controlSize(.small)
                Spacer()
                SettingsPaneButton(title: "Open Vault…", pane: .vault)
                    .controlSize(.small)
            }
        }
    }

    private func connectCard(server: HerdrServer) -> some View {
        VStack(alignment: .leading, spacing: 10) {
            Text("Connect an account")
                .font(.subheadline.weight(.semibold))
            HStack(spacing: 10) {
                TextField("Label (optional, e.g. Work Drive)", text: $connectLabel)
                    .textFieldStyle(.roundedBorder)
                TextField("Default folder ID (optional)", text: $connectRootFolderId)
                    .textFieldStyle(.roundedBorder)
                    .frame(maxWidth: 210)
                    .help("Default starting folder for gdrive_list and new files (not a hard sandbox; bots with access can still specify another folder ID).")
            }
            HStack(spacing: 12) {
                Picker("Access scope", selection: $connectWriteScope) {
                    Text("Read-only").tag(false)
                    Text("Read & Write").tag(true)
                }
                .pickerStyle(.segmented)
                .frame(maxWidth: 230)

                Spacer()

                Button {
                    Task { await startOAuth(server: server) }
                } label: {
                    if connecting {
                        ProgressView().controlSize(.small)
                    } else {
                        Label("Connect Google Drive", systemImage: "folder.badge.plus")
                    }
                }
                .buttonStyle(.appleProminent)
                .disabled(connecting)
            }
            Text(connectWriteScope
                 ? "Requests full Drive read/write scope so granted bots can create files and folders."
                 : "Requests read-only Drive scope so bots can only list, search, and read files.")
                .font(.caption)
                .foregroundStyle(.secondary)
        }
        .padding(12)
        .background(Color.secondary.opacity(0.06), in: RoundedRectangle(cornerRadius: 10))
    }

    private func accountCard(server: HerdrServer, account: GDriveAccount, bots: [GDriveBotSummary]) -> some View {
        let busy = busyAccountIDs.contains(account.id)
        return VStack(alignment: .leading, spacing: 10) {
            HStack(alignment: .top, spacing: 10) {
                VStack(alignment: .leading, spacing: 4) {
                    HStack(spacing: 8) {
                        Text(verbatim: account.displayTitle)
                            .font(.headline)
                        scopeBadge(isReadWrite: account.isReadWriteScope, label: account.scopeBadgeLabel)
                        healthBadge(account: account)
                    }
                    if account.displayTitle != account.email {
                        Text(verbatim: account.email)
                            .font(.caption)
                            .foregroundStyle(.secondary)
                    }
                    HStack(spacing: 10) {
                        if let root = account.rootFolderId, !root.isEmpty {
                            Label("Root: \(root)", systemImage: "folder")
                                .font(.caption.monospaced())
                                .foregroundStyle(.secondary)
                        } else {
                            Label("Root: My Drive", systemImage: "folder")
                                .font(.caption)
                                .foregroundStyle(.secondary)
                        }
                        if let syncDate = account.lastSyncDate {
                            Text("Verified \(syncDate.formatted(.relative(presentation: .named)))")
                                .font(.caption)
                                .foregroundStyle(.secondary)
                        }
                    }
                }

                Spacer(minLength: 8)

                Toggle("Enabled", isOn: Binding(
                    get: { account.enabled },
                    set: { next in Task { await toggle(server: server, account: account, enabled: next) } }
                ))
                .labelsHidden()
                .toggleStyle(.switch)
                .disabled(busy)
            }

            if let lastError = account.lastError, !lastError.isEmpty {
                StatusCard(kind: .warning, title: "Last error", detail: lastError)
            }

            if let banner = testFeedback[account.id] {
                StatusCard(kind: banner.ok ? .info : .warning, title: banner.message)
            }

            HStack(spacing: 8) {
                Button("Test") {
                    Task { await test(server: server, account: account) }
                }
                .controlSize(.small)
                .disabled(busy)

                Button("Edit…") {
                    editingAccount = account
                }
                .controlSize(.small)
                .disabled(busy)

                Spacer()

                Button("Disconnect", role: .destructive) {
                    pendingDisconnect = account
                }
                .controlSize(.small)
                .disabled(busy)
            }

            Divider()

            VStack(alignment: .leading, spacing: 6) {
                Text("Bot access")
                    .font(.caption.weight(.semibold))
                    .foregroundStyle(.secondary)
                if bots.isEmpty {
                    Text("No bots registered on this workspace yet.")
                        .font(.caption)
                        .foregroundStyle(.secondary)
                } else {
                    ForEach(bots) { bot in
                        let currentAccess = account.access(for: bot.name)
                        HStack {
                            Text(verbatim: bot.name)
                                .font(.callout)
                            Spacer()
                            Picker(bot.name, selection: Binding(
                                get: { currentAccess },
                                set: { next in
                                    Task { await updateBotGrant(server: server, account: account, botName: bot.name, access: next) }
                                }
                            )) {
                                Text(GDriveAccess.none.label).tag(GDriveAccess.none)
                                Text(GDriveAccess.read.label).tag(GDriveAccess.read)
                                if account.isReadWriteScope || currentAccess == .readWrite {
                                    Text(GDriveAccess.readWrite.label).tag(GDriveAccess.readWrite)
                                }
                            }
                            .labelsHidden()
                            .pickerStyle(.segmented)
                            .frame(width: account.isReadWriteScope ? 230 : 150)
                            .disabled(busy || !account.enabled)
                        }
                    }
                    if !account.isReadWriteScope {
                        Text("Reconnect with Read & Write scope to allow bots to create files or folders.")
                            .font(.caption2)
                            .foregroundStyle(.secondary)
                    }
                }
            }
        }
        .padding(12)
        .background(Color.secondary.opacity(0.06), in: RoundedRectangle(cornerRadius: 10))
        .opacity(account.enabled ? 1.0 : 0.72)
    }

    private func scopeBadge(isReadWrite: Bool, label: String) -> some View {
        Text(label)
            .font(.caption2.weight(.medium))
            .padding(.horizontal, 6)
            .padding(.vertical, 2)
            .background(
                (isReadWrite ? Color.orange : Color.blue).opacity(0.16),
                in: Capsule()
            )
            .foregroundStyle(isReadWrite ? Color.orange : Color.blue)
    }

    @ViewBuilder
    private func healthBadge(account: GDriveAccount) -> some View {
        if !account.enabled {
            Text("Disabled")
                .font(.caption2.weight(.medium))
                .padding(.horizontal, 6)
                .padding(.vertical, 2)
                .background(Color.secondary.opacity(0.16), in: Capsule())
                .foregroundStyle(.secondary)
        } else if account.lastError != nil {
            Label("Attention", systemImage: "exclamationmark.triangle.fill")
                .font(.caption2.weight(.medium))
                .foregroundStyle(.orange)
        } else {
            Label("Connected", systemImage: "checkmark.circle.fill")
                .font(.caption2.weight(.medium))
                .foregroundStyle(.green)
        }
    }

    // MARK: - Actions

    private func load() async {
        guard let server else { return }
        if case .loaded = loadState {
            // Keep existing cards visible during refresh.
        } else {
            loadState = .loading
        }
        do {
            let client = try store.herdrClient(for: server)
            let response = try await client.gdriveAccounts()
            guard !Task.isCancelled, self.server == server else { return }
            loadState = .loaded(response)
            actionError = nil
        } catch {
            guard !Task.isCancelled, self.server == server else { return }
            if case .http(404, _)? = error as? HerdrClient.Failure {
                loadState = .unsupported
            } else {
                loadState = .failed(error.localizedDescription)
            }
        }
    }

    private func startOAuth(server: HerdrServer) async {
        guard !connecting else { return }
        connecting = true
        actionError = nil
        defer { connecting = false }
        do {
            let client = try store.herdrClient(for: server)
            let result = try await client.gdriveOAuthStart(
                label: connectLabel,
                write: connectWriteScope,
                rootFolderId: connectRootFolderId.isEmpty ? nil : connectRootFolderId
            )
            guard let url = URL(string: result.url) else {
                actionError = "Workspace returned an invalid Google OAuth URL."
                return
            }
            NSWorkspace.shared.open(url)
            connectLabel = ""
            connectRootFolderId = ""
        } catch {
            actionError = error.localizedDescription
        }
    }

    private func toggle(server: HerdrServer, account: GDriveAccount, enabled: Bool) async {
        await runAccountAction(account.id) {
            let client = try store.herdrClient(for: server)
            let updated = try await client.gdriveToggle(id: account.id, enabled: enabled)
            replaceAccount(updated)
        }
    }

    private func updateAccount(server: HerdrServer, account: GDriveAccount, label: String, rootFolderId: String?) async throws {
        let client = try store.herdrClient(for: server)
        let updated = try await client.gdriveUpdate(id: account.id, label: label, rootFolderId: .some(rootFolderId))
        replaceAccount(updated)
    }

    private func updateBotGrant(server: HerdrServer, account: GDriveAccount, botName: String, access: GDriveAccess) async {
        await runAccountAction(account.id) {
            let client = try store.herdrClient(for: server)
            let updated = try await client.gdriveUpdateGrants(id: account.id, grants: [botName: access])
            replaceAccount(updated)
        }
    }

    private func test(server: HerdrServer, account: GDriveAccount) async {
        await runAccountAction(account.id) {
            let client = try store.herdrClient(for: server)
            let result = try await client.gdriveTest(id: account.id)
            if result.ok {
                let who = result.displayName.map { "\($0) (\(result.email ?? account.email))" } ?? (result.email ?? account.email)
                testFeedback[account.id] = TestBanner(ok: true, message: "Connection verified for \(who).")
            } else {
                testFeedback[account.id] = TestBanner(ok: false, message: result.error ?? "Google Drive test failed.")
            }
            await load()
        }
    }

    private func disconnect(server: HerdrServer, account: GDriveAccount) async {
        await runAccountAction(account.id) {
            let client = try store.herdrClient(for: server)
            _ = try await client.gdriveDelete(id: account.id)
            testFeedback.removeValue(forKey: account.id)
            await load()
        }
    }

    private func runAccountAction(_ id: String, operation: () async throws -> Void) async {
        busyAccountIDs.insert(id)
        actionError = nil
        defer { busyAccountIDs.remove(id) }
        do {
            try await operation()
        } catch {
            actionError = error.localizedDescription
        }
    }

    private func replaceAccount(_ updated: GDriveAccount) {
        guard case .loaded(let current) = loadState else { return }
        let nextAccounts = current.accounts.map { $0.id == updated.id ? updated : $0 }
        loadState = .loaded(GDriveAccountsResponse(
            oauthConfigured: current.oauthConfigured,
            vaultConfigured: current.vaultConfigured,
            redirectUri: current.redirectUri,
            bots: current.bots,
            accounts: nextAccounts
        ))
    }
}

@MainActor
private struct GDriveEditAccountSheet: View {
    @Environment(\.dismiss) private var dismiss
    let account: GDriveAccount
    let onSave: (String, String?) async throws -> Void

    @State private var label: String
    @State private var rootFolderId: String
    @State private var saving = false
    @State private var error: String?

    init(account: GDriveAccount, onSave: @escaping (String, String?) async throws -> Void) {
        self.account = account
        self.onSave = onSave
        _label = State(initialValue: account.label)
        _rootFolderId = State(initialValue: account.rootFolderId ?? "")
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 12) {
            Text("Edit Google Drive account").font(.title3.weight(.semibold))
            Text(verbatim: account.email).font(.caption).foregroundStyle(.secondary)

            TextField("Label", text: $label).textFieldStyle(.roundedBorder)
            TextField("Default folder ID (leave blank for My Drive)", text: $rootFolderId)
                .textFieldStyle(.roundedBorder)
                .help("Default starting folder for gdrive_list and new files (not a hard sandbox).")

            if let error {
                Text(error).font(.caption).foregroundStyle(.red)
            }

            HStack {
                Spacer()
                Button("Cancel") { dismiss() }
                    .keyboardShortcut(.cancelAction)
                Button("Save") { save() }
                    .keyboardShortcut(.defaultAction)
                    .disabled(saving)
            }
        }
        .padding(20)
        .frame(width: 400)
    }

    private func save() {
        guard !saving else { return }
        saving = true
        error = nil
        let trimmedRoot = rootFolderId.trimmingCharacters(in: .whitespacesAndNewlines)
        Task {
            defer { saving = false }
            do {
                try await onSave(label.trimmingCharacters(in: .whitespacesAndNewlines), trimmedRoot.isEmpty ? nil : trimmedRoot)
                dismiss()
            } catch {
                self.error = error.localizedDescription
            }
        }
    }
}
