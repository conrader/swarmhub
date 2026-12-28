import AppKit
import SwarmHubCore
import SwiftUI

@MainActor
struct HerdrVaultPrompts: ViewModifier {
    @EnvironmentObject private var store: AppStore
    @State private var window = WindowReference()
    @State private var pending: [String: [Prompt]] = [:]
    @State private var resolved: [String: Set<String>] = [:]
    @State private var active: Prompt?
    @State private var presentedID: String?
    let anotherSheet: Bool

    init(anotherSheet: Bool) { self.anotherSheet = anotherSheet }

    private struct Prompt: Identifiable, Sendable {
        let server: HerdrServer
        let request: HerdrVault.Request
        var id: String { server.id + "/" + request.id }
    }

    private final class WindowReference {
        weak var value: NSWindow?
    }

    func body(content: Content) -> some View {
        content
            .background(VaultWindowReader { window.value = $0 })
            .task {
                while !Task.isCancelled {
                    await refresh()
                    try? await Task.sleep(for: .seconds(5))
                }
            }
            .onReceive(NotificationCenter.default.publisher(for: NSWindow.didEndSheetNotification)) { notification in
                guard notification.object as? NSWindow === window.value else { return }
                // A second SwiftUI sheet can claim the window before our sheet appears.
                // Keep the request queued so the next refresh can present it.
                if let active, presentedID != active.id {
                    self.active = nil
                } else {
                    presentPending()
                }
            }
            .onChange(of: anotherSheet) { _, _ in presentPending() }
            .sheet(item: $active, onDismiss: {
                presentedID = nil
                presentPending()
            }) { prompt in
                HerdrVaultRequestSheet(server: prompt.server, request: prompt.request) {
                    resolved[prompt.server.id, default: []].insert(prompt.id)
                    pending[prompt.server.id]?.removeAll { $0.id == prompt.id }
                    if active?.id == prompt.id { active = nil }
                }
                .onAppear { presentedID = prompt.id }
            }
    }

    private func presentPending() {
        guard !anotherSheet, active == nil, let window = window.value, window.isMainWindow,
              window.attachedSheet == nil else { return }
        active = store.herdrServers.compactMap { server in
            pending[server.id]?.first { $0.server == server }
        }.first
    }

    private func refresh() async {
        guard !store.isSetupPreview, store.herdrConfigured else { return }
        guard window.value?.isMainWindow == true || active != nil else {
            pending = [:]
            return
        }
        let servers = store.herdrServers
        await withTaskGroup(of: (HerdrServer, [HerdrVault.Request])?.self) { group in
            for server in servers {
                guard let client = try? store.herdrClient(for: server) else { continue }
                group.addTask {
                    guard let requests = try? await client.vaultRequests() else { return nil }
                    return (server, requests)
                }
            }
            for await result in group {
                guard let (server, requests) = result, !Task.isCancelled,
                      store.herdrServer(id: server.id) == server else { continue }
                store.notifyVaultRequestsIfNew(requests, serverID: server.id)
                let prompts = requests.map { Prompt(server: server, request: $0) }
                let seen = Set(prompts.map(\.id))
                resolved[server.id]?.formIntersection(seen)
                pending[server.id] = prompts.filter { resolved[server.id]?.contains($0.id) != true }
                if let active, active.server.id == server.id, !prompts.contains(where: { $0.id == active.id }) {
                    self.active = nil
                }
            }
        }
        if let active, store.herdrServer(id: active.server.id) != active.server { self.active = nil }
        presentPending()
    }
}

@MainActor
private struct VaultWindowReader: NSViewRepresentable {
    let changed: @MainActor (NSWindow?) -> Void

    func makeNSView(context: Context) -> Reader {
        let view = Reader()
        view.changed = changed
        return view
    }

    func updateNSView(_ view: Reader, context: Context) { view.changed = changed }

    final class Reader: NSView {
        var changed: (@MainActor (NSWindow?) -> Void)?
        override func viewDidMoveToWindow() {
            super.viewDidMoveToWindow()
            changed?(window)
        }
    }
}

@MainActor
struct HerdrVaultRequestSheet: View {
    @EnvironmentObject private var store: AppStore
    @FocusState private var focused: Bool
    @State private var value = ""
    @State private var saving = false
    @State private var access = HerdrVault.Access.once
    @State private var error: String?
    let server: HerdrServer
    let request: HerdrVault.Request
    let done: () -> Void

    var body: some View {
        VStack(alignment: .leading, spacing: 12) {
            Text("Vault request").font(.title2)
            Text(verbatim: request.purchase != nil
                 ? "\(request.bot) asks to pay with a card on \(server.name)."
                 : request.isProposal
                 ? "\(request.bot) proposes saving a new secret on \(server.name)."
                 : "\(request.bot) requests access on \(server.name).")
            Text(verbatim: request.label).font(.headline)
            Text(verbatim: request.name).font(.system(.body, design: .monospaced))
            Text(verbatim: request.description).foregroundStyle(.secondary)
            if request.needsValue {
                SecureField("Secret value", text: $value)
                    .focused($focused)
                    .disabled(saving)
            }
            if let purchase = request.purchase {
                Text(verbatim: "\(purchase.amount) \(purchase.currency)").font(.title3.bold())
                Text("Amount reported by \(request.bot)").font(.callout).foregroundStyle(.secondary)
                Text(verbatim: "\(purchase.brand.capitalized) •••• \(purchase.last4)")
                Text("Page: \(purchase.pageOrigin)").textSelection(.enabled)
                ForEach(purchase.frameOrigins, id: \.self) { origin in
                    Text("Payment form: \(origin)").textSelection(.enabled)
                }
                Text("Fills the card once within 10 minutes, for one press of Pay.")
                    .font(.callout).foregroundStyle(.secondary)
            } else if !request.isProposal {
                Picker("Access", selection: $access) {
                    ForEach(request.accessOptions, id: \.self) { option in
                        Text(verbatim: option.rawValue).tag(option)
                    }
                }
                .pickerStyle(.radioGroup)
                .disabled(saving)
                if request.canAllowPermanently == true {
                    Text("Approving or denying sends the bot a notice with the secret name and your decision.")
                        .font(.callout).foregroundStyle(.secondary)
                }
                if access == .permanent {
                    Text("Applies to future sessions. Revoke anytime in Settings → Vault.")
                        .font(.callout).foregroundStyle(.secondary)
                }
            }
            if let error { Text(error).foregroundStyle(.secondary) }
            HStack {
                Spacer()
                Button("Deny") { decide(.cancel) }.keyboardShortcut(.cancelAction)
                Button(request.purchase != nil ? "Approve purchase" : request.isProposal ? "Save to Vault" : approvalLabel) {
                    if request.purchase != nil {
                        decide(.approvePurchase)
                        return
                    }
                    if request.isProposal {
                        decide(.acceptProposal)
                        return
                    }
                    let secret = request.needsValue ? value : nil
                    switch access {
                    case .once: decide(.save(secret))
                    case .repeated: decide(.allowRepeated(secret))
                    case .permanent: decide(.allowPermanently(secret))
                    }
                }
                .keyboardShortcut(request.purchase == nil ? .defaultAction : nil)
                .disabled(request.needsValue && value.isEmpty)
            }
            .disabled(saving)
        }
        .padding(24)
        .frame(width: 440)
        .fixedSize(horizontal: false, vertical: true)
        .interactiveDismissDisabled()
        .onAppear { focused = request.needsValue }
        .onDisappear { value = "" }
    }

    private var approvalLabel: String {
        switch access {
        case .once: request.needsValue ? "Save and allow once" : "Allow once"
        case .repeated: request.needsValue ? "Save and allow repeated use" : "Allow repeated use"
        case .permanent: request.needsValue ? "Save and allow permanently" : "Allow permanently"
        }
    }

    private func decide(_ decision: HerdrVault.Decision) {
        guard !saving else { return }
        value = ""
        saving = true
        error = nil
        Task {
            defer { saving = false }
            do {
                guard store.herdrServer(id: server.id) == server else { done(); return }
                let client = try store.herdrClient(for: server)
                try await client.vaultDecide(request, decision)
                done()
            } catch let failure as HerdrClient.Failure {
                error = failure.localizedDescription
                focused = request.needsValue
            } catch {
                self.error = "Could not reach the workspace Vault."
                focused = request.needsValue
            }
        }
    }
}

@MainActor
struct HerdrVaultGrantRow: View {
    let grant: HerdrVault.Grant
    let revoke: () -> Void

    var body: some View {
        HStack(spacing: 10) {
            VStack(alignment: .leading, spacing: 2) {
                Text(verbatim: grant.bot)
                    .font(.body.weight(.medium))
                Text(verbatim: grant.name)
                    .font(.system(.caption, design: .monospaced))
                    .foregroundStyle(AppColor.secondaryText)
            }
            Spacer(minLength: 8)
            Button("Revoke", role: .destructive, action: revoke)
                .buttonStyle(.appleDestructive)
                .controlSize(.small)
        }
    }
}

/// Ephemeral in-memory state for revealed Vault secret values in macOS Settings.
/// Never persists values to UserDefaults, AppStore, or disk; auto-hides after 30 seconds.
@MainActor
final class VaultRevealController: ObservableObject {
    @Published private(set) var revealedValues: [String: String] = [:]
    @Published private(set) var revealingIDs: Set<String> = []
    @Published private(set) var copiedIDs: Set<String> = []

    private var revealedRevisions: [String: Int64] = [:]
    private var hideTasks: [String: Task<Void, Never>] = [:]
    private var copyTasks: [String: Task<Void, Never>] = [:]
    private var generation: UInt64 = 0
    let autoHideDelay: Duration
    let copyConfirmationDelay: Duration

    init(autoHideDelay: Duration = .seconds(30), copyConfirmationDelay: Duration = .seconds(2)) {
        self.autoHideDelay = autoHideDelay
        self.copyConfirmationDelay = copyConfirmationDelay
    }

    func revealedValue(for entryID: String) -> String? {
        revealedValues[entryID]
    }

    func hide(entryID: String) {
        hideTasks.removeValue(forKey: entryID)?.cancel()
        revealedValues.removeValue(forKey: entryID)
        revealedRevisions.removeValue(forKey: entryID)
    }

    func clearAll() {
        generation &+= 1
        for task in hideTasks.values { task.cancel() }
        hideTasks.removeAll()
        for task in copyTasks.values { task.cancel() }
        copyTasks.removeAll()
        revealedValues.removeAll()
        revealedRevisions.removeAll()
        revealingIDs.removeAll()
        copiedIDs.removeAll()
    }

    func reconcile(entries: [HerdrVault.Entry]) {
        let byID = Dictionary(uniqueKeysWithValues: entries.map { ($0.id, $0.revision) })
        for id in Array(revealedValues.keys) {
            if byID[id] != revealedRevisions[id] {
                hide(entryID: id)
            }
        }
    }

    func toggleReveal(
        entry: HerdrVault.Entry,
        fetch: @escaping @MainActor () async throws -> String
    ) async throws {
        if revealedValues[entry.id] != nil {
            hide(entryID: entry.id)
            return
        }
        guard revealingIDs.insert(entry.id).inserted else { return }
        let startGen = generation
        defer { revealingIDs.remove(entry.id) }
        let value = try await fetch()
        guard generation == startGen, !Task.isCancelled else { return }
        revealedValues[entry.id] = value
        revealedRevisions[entry.id] = entry.revision
        scheduleAutoHide(for: entry.id)
    }

    func copy(
        entry: HerdrVault.Entry,
        fetch: @escaping @MainActor () async throws -> String,
        writePasteboard: @MainActor (String) -> Void
    ) async throws {
        let startGen = generation
        let value: String
        if let existing = revealedValues[entry.id] {
            value = existing
        } else {
            guard revealingIDs.insert(entry.id).inserted else { return }
            defer { revealingIDs.remove(entry.id) }
            value = try await fetch()
            guard generation == startGen, !Task.isCancelled else { return }
        }
        writePasteboard(value)
        copiedIDs.insert(entry.id)
        copyTasks.removeValue(forKey: entry.id)?.cancel()
        let delay = copyConfirmationDelay
        copyTasks[entry.id] = Task { [weak self] in
            try? await Task.sleep(for: delay)
            guard !Task.isCancelled else { return }
            self?.copiedIDs.remove(entry.id)
            self?.copyTasks.removeValue(forKey: entry.id)
        }
    }

    private func scheduleAutoHide(for entryID: String) {
        hideTasks.removeValue(forKey: entryID)?.cancel()
        let delay = autoHideDelay
        hideTasks[entryID] = Task { [weak self] in
            try? await Task.sleep(for: delay)
            guard !Task.isCancelled else { return }
            self?.hide(entryID: entryID)
        }
    }
}

@MainActor
struct HerdrVaultSettings: View {
    @EnvironmentObject private var store: AppStore
    @StateObject private var revealController = VaultRevealController()
    @State private var listing: HerdrVault.Listing?
    @State private var error: String?
    @State private var edit: Edit?
    @State private var revoking = false
    @State private var changingCardGrant = false
    @State private var grantQuery = ""
    @State private var bulkRevokeTarget: BulkRevokeTarget?

    private struct BulkRevokeTarget: Identifiable {
        let id = UUID()
        let title: String
        let grants: [HerdrVault.Grant]
    }

    private enum Edit: Identifiable {
        case add, addCard, replaceCard(HerdrVault.Entry), rename(HerdrVault.Entry), remove(HerdrVault.Entry)

        var id: String {
            switch self {
            case .add: "add"
            case .addCard: "add-card"
            case .replaceCard(let entry): "replace-card/" + entry.id
            case .rename(let entry): "rename/" + entry.id
            case .remove(let entry): "remove/" + entry.id
            }
        }
    }

    /// One server: THE server's Vault.
    private var server: HerdrServer? { store.theHerdrServer }

    var body: some View {
        SettingsPageContainer(
            title: SettingsLayout.Pane.vault.title,
            subtitle: "Encrypted secrets stored on your workspace server and permanent bot access grants."
        ) {
            SettingsSectionCard(title: "Saved secrets") {
                HStack(spacing: 8) {
                    if let listing, listing.configured {
                        Button("Add secret") { edit = .add }
                            .buttonStyle(.appleProminent)
                            .controlSize(.small)
                        Button(L10n.tr("Add payment card")) { edit = .addCard }
                            .buttonStyle(.appleSecondary)
                            .controlSize(.small)
                            .accessibilityIdentifier("vault.addCard")
                    }
                    Button("Refresh") {
                        if let server { Task { await refresh(server) } }
                    }
                    .buttonStyle(.appleSecondary)
                    .controlSize(.small)
                }
            } content: {
                VStack(alignment: .leading, spacing: 0) {
                    if let listing {
                        if !listing.configured {
                            StatusCard(kind: .info, title: "Vault is not configured", detail: "Configure a Vault key on this workspace host.")
                        } else if listing.entries.isEmpty {
                            EmptyNote(
                                symbol: "key.fill",
                                title: "No secrets saved.",
                                detail: "Add a secret to let bots request approved access without exposing values in chat.",
                                colour: AppColor.sky
                            )
                        } else {
                            ForEach(Array(listing.entries.enumerated()), id: \.element.id) { index, entry in
                                if index > 0 { SettingsRowDivider() }
                                if entry.isCard {
                                    cardRow(entry, grants: listing.grants ?? [])
                                } else {
                                    let revealedValue = revealController.revealedValue(for: entry.id)
                                    let isRevealing = revealController.revealingIDs.contains(entry.id)
                                    let isCopied = revealController.copiedIDs.contains(entry.id)
                                    VStack(alignment: .leading, spacing: 8) {
                                        HStack(spacing: 10) {
                                            Image(systemName: "key.fill")
                                                .font(.system(size: 13))
                                                .foregroundStyle(AppColor.sky)
                                                .frame(width: 22)
                                                .accessibilityHidden(true)
                                            Text(verbatim: entry.name)
                                                .font(.system(.body, design: .monospaced).weight(.medium))
                                                .textSelection(.enabled)
                                            Spacer(minLength: 8)
                                            HStack(spacing: 6) {
                                                Button {
                                                    toggleReveal(entry)
                                                } label: {
                                                    if isRevealing {
                                                        ProgressView().controlSize(.mini)
                                                    } else {
                                                        Label(
                                                            revealedValue != nil ? L10n.tr("Hide") : L10n.tr("Reveal"),
                                                            systemImage: revealedValue != nil ? "eye.slash" : "eye"
                                                        )
                                                    }
                                                }
                                                .buttonStyle(.appleSecondary)
                                                .controlSize(.small)
                                                .disabled(isRevealing)
                                                .accessibilityIdentifier("vault.secret.reveal.\(entry.name)")

                                                Button {
                                                    copySecret(entry)
                                                } label: {
                                                    Label(
                                                        isCopied ? L10n.tr("Copied") : L10n.tr("Copy"),
                                                        systemImage: isCopied ? "checkmark" : "doc.on.doc"
                                                    )
                                                }
                                                .buttonStyle(.appleSecondary)
                                                .controlSize(.small)
                                                .disabled(isRevealing)
                                                .accessibilityIdentifier("vault.secret.copy.\(entry.name)")

                                                Button("Rename") {
                                                    revealController.clearAll()
                                                    edit = .rename(entry)
                                                }
                                                .buttonStyle(.appleSecondary)
                                                .controlSize(.small)

                                                Button("Delete", role: .destructive) {
                                                    revealController.clearAll()
                                                    edit = .remove(entry)
                                                }
                                                .buttonStyle(.appleDestructive)
                                                .controlSize(.small)
                                            }
                                        }
                                        if let revealedValue {
                                            HStack(alignment: .center, spacing: 10) {
                                                Text(verbatim: revealedValue)
                                                    .font(.system(.callout, design: .monospaced))
                                                    .textSelection(.enabled)
                                                    .frame(maxWidth: .infinity, alignment: .leading)
                                                    .accessibilityIdentifier("vault.secret.value.\(entry.name)")
                                                Text(L10n.tr("Auto-hides after 30s"))
                                                    .font(.caption2)
                                                    .foregroundStyle(AppColor.secondaryText)
                                                    .fixedSize()
                                            }
                                            .padding(.horizontal, 10)
                                            .padding(.vertical, 7)
                                            .background(AppColor.raised, in: RoundedRectangle(cornerRadius: 8, style: .continuous))
                                            .overlay {
                                                RoundedRectangle(cornerRadius: 8, style: .continuous)
                                                    .strokeBorder(AppColor.outline.opacity(0.45), lineWidth: 1)
                                            }
                                            .padding(.leading, 32)
                                        }
                                    }
                                }
                            }
                        }
                    } else if error == nil {
                        StatusCard(kind: .working, title: "Loading Vault…")
                    }
                    if let error {
                        StatusCard(kind: .warning, title: "Vault notice", detail: error)
                            .padding(.top, listing != nil ? 12 : 0)
                    }
                }
            }

            if let grants = listing?.grants?.filter({ !$0.isForCard }), let server {
                let trimmedQuery = grantQuery.trimmingCharacters(in: .whitespacesAndNewlines)
                let visibleGrants = trimmedQuery.isEmpty ? grants : grants.filter {
                    $0.bot.localizedCaseInsensitiveContains(trimmedQuery)
                        || $0.name.localizedCaseInsensitiveContains(trimmedQuery)
                }
                let secretsWithMultiple = Dictionary(grouping: visibleGrants, by: \.name)
                    .filter { $0.value.count > 1 }
                    .sorted { $0.key.localizedCaseInsensitiveCompare($1.key) == .orderedAscending }
                SettingsSectionCard(title: "Permanent access") {
                    HStack(spacing: 8) {
                        if !grants.isEmpty {
                            FactChip(
                                text: trimmedQuery.isEmpty ? "\(grants.count)" : "\(visibleGrants.count) of \(grants.count)",
                                tone: .neutral
                            )
                        }
                        if revoking { ProgressView().controlSize(.mini) }
                        if visibleGrants.count > 1 {
                            Menu {
                                Button(
                                    trimmedQuery.isEmpty
                                        ? "Revoke all (\(visibleGrants.count))…"
                                        : "Revoke matching (\(visibleGrants.count))…",
                                    role: .destructive
                                ) {
                                    bulkRevokeTarget = BulkRevokeTarget(
                                        title: trimmedQuery.isEmpty
                                            ? "Revoke all \(visibleGrants.count) permanent grants?"
                                            : "Revoke \(visibleGrants.count) matching grants?",
                                        grants: visibleGrants
                                    )
                                }
                                if !secretsWithMultiple.isEmpty {
                                    Divider()
                                    ForEach(secretsWithMultiple, id: \.key) { secretName, matching in
                                        Button("Revoke all for \(secretName) (\(matching.count))…", role: .destructive) {
                                            bulkRevokeTarget = BulkRevokeTarget(
                                                title: "Revoke \(matching.count) grants for “\(secretName)”?",
                                                grants: matching
                                            )
                                        }
                                    }
                                }
                            } label: {
                                Text(trimmedQuery.isEmpty ? "Revoke all" : "Revoke matching")
                            }
                            .controlSize(.small)
                            .fixedSize()
                            .disabled(revoking)
                        }
                    }
                } content: {
                    VStack(alignment: .leading, spacing: 0) {
                        if grants.count > 8 || !trimmedQuery.isEmpty {
                            HStack(spacing: 6) {
                                Image(systemName: "magnifyingglass").foregroundStyle(.secondary).accessibilityHidden(true)
                                TextField("Filter \(grants.count) grants by bot or secret", text: $grantQuery)
                                    .textFieldStyle(.plain)
                                if !trimmedQuery.isEmpty {
                                    Button { grantQuery = "" } label: {
                                        Image(systemName: "xmark.circle.fill").foregroundStyle(.secondary)
                                    }
                                    .buttonStyle(.plain)
                                    .accessibilityLabel("Clear grant filter")
                                }
                            }
                            .padding(.horizontal, 10)
                            .padding(.vertical, 7)
                            .background(AppColor.raised, in: RoundedRectangle(cornerRadius: 8, style: .continuous))
                            .overlay { RoundedRectangle(cornerRadius: 8, style: .continuous).strokeBorder(AppColor.outline.opacity(0.45), lineWidth: 1) }
                            .padding(.bottom, 12)
                        }
                        if grants.isEmpty {
                            EmptyNote(
                                symbol: "checkmark.shield",
                                title: "No permanent access granted.",
                                detail: "When you permanently approve a bot's Vault request, it appears here for review or revocation.",
                                colour: AppColor.sage
                            )
                        } else if visibleGrants.isEmpty {
                            Text("No grants match “\(trimmedQuery)”.").font(.callout).foregroundStyle(AppColor.secondaryText)
                        } else {
                            ForEach(Array(visibleGrants.enumerated()), id: \.element.id) { index, grant in
                                if index > 0 { SettingsRowDivider() }
                                HerdrVaultGrantRow(grant: grant) {
                                    revoking = true
                                    Task {
                                        defer { revoking = false }
                                        do {
                                            try await mutate(server) { try await $0.vaultRevoke(grant) }
                                        } catch {
                                            if self.server == server { self.error = error.localizedDescription }
                                        }
                                    }
                                }
                                .disabled(revoking)
                            }
                        }
                    }
                }
            }
        }
        .task(id: server) {
            revealController.clearAll()
            listing = nil
            error = nil
            grantQuery = ""
            bulkRevokeTarget = nil
            if let server {
                async let vaultLoad: Void = refresh(server)
                async let holderLoad: Void = store.refreshBrowserBoxHolder(on: server)
                _ = await (vaultLoad, holderLoad)
            }
        }
        .onDisappear {
            revealController.clearAll()
        }
        .sheet(item: $edit) { edit in
            if let server {
                switch edit {
                case .add:
                    HerdrVaultEntrySheet(
                        title: "Add secret",
                        action: "Save",
                        name: "",
                        enterValue: true,
                        browserBoxHolder: browserBoxHolder(for: server),
                        saveBrowserBox: { botID, login in
                            guard self.server == server else { throw HerdrClient.Failure.invalidURL }
                            let client = try store.herdrClient(for: server)
                            return try await client.importBrowserPasswords(bot: botID, logins: [login])
                        }
                    ) { name, value in
                        try await mutate(server) { try await $0.vaultAdd(name: name, value: value) }
                    }
                case .addCard:
                    HerdrVaultCardSheet(replacing: nil) { name, card in
                        try await mutate(server) { try await $0.vaultAddCard(name: name, card: card) }
                    }
                case .replaceCard(let entry):
                    HerdrVaultCardSheet(replacing: entry.name) { _, card in
                        try await mutate(server) { try await $0.vaultReplaceCard(entry, card: card) }
                    }
                case .rename(let entry):
                    HerdrVaultEntrySheet(title: entry.isCard ? L10n.tr("Rename card") : "Rename secret", action: "Rename", name: entry.name) { name, _ in
                        try await mutate(server) { try await $0.vaultRename(entry, name: name) }
                    }
                case .remove(let entry):
                    HerdrVaultEntrySheet(title: entry.isCard ? L10n.tr("Delete card") : "Delete secret", action: "Delete", name: entry.name, deleting: true) { _, _ in
                        try await mutate(server) { try await $0.vaultRemove(entry) }
                    }
                }
            }
        }
        .confirmationDialog(
            bulkRevokeTarget?.title ?? "Revoke permanent grants?",
            isPresented: Binding(get: { bulkRevokeTarget != nil }, set: { if !$0 { bulkRevokeTarget = nil } }),
            titleVisibility: .visible,
            presenting: bulkRevokeTarget
        ) { target in
            Button("Revoke \(target.grants.count) grants", role: .destructive) {
                guard let server else { return }
                revoking = true
                Task {
                    defer { revoking = false }
                    do {
                        guard self.server == server else { return }
                        let client = try store.herdrClient(for: server)
                        let result = try await client.vaultRevokeBulk(target.grants)
                        await refresh(server)
                        if let summary = result.summaryMessage, self.server == server {
                            self.error = summary
                        }
                    } catch {
                        await refresh(server)
                        if self.server == server { self.error = error.localizedDescription }
                    }
                }
            }
        } message: { target in
            Text("Bots will need your approval again before using these secrets (\(target.grants.count) permanent grants).")
        }
    }

    /// A payment card shows its brand, last four digits and expiry. There is nothing to reveal or copy.
    private func cardRow(_ entry: HerdrVault.Entry, grants: [HerdrVault.Grant]) -> some View {
        VStack(alignment: .leading, spacing: 8) {
            HStack(spacing: 10) {
                Image(systemName: "creditcard.fill")
                    .font(.system(size: 13))
                    .foregroundStyle(AppColor.sky)
                    .frame(width: 22)
                    .accessibilityHidden(true)
                VStack(alignment: .leading, spacing: 2) {
                    Text(verbatim: entry.name)
                        .font(.system(.body, design: .monospaced).weight(.medium))
                        .textSelection(.enabled)
                    Text(verbatim: cardDetail(entry))
                        .font(.caption)
                        .foregroundStyle(AppColor.secondaryText)
                        .accessibilityIdentifier("vault.card.summary.\(entry.name)")
                }
                Spacer(minLength: 8)
                HStack(spacing: 6) {
                    Button(L10n.tr("Replace card")) {
                        revealController.clearAll()
                        edit = .replaceCard(entry)
                    }
                    .buttonStyle(.appleSecondary)
                    .accessibilityIdentifier("vault.card.replace.\(entry.name)")
                    Button("Rename") {
                        revealController.clearAll()
                        edit = .rename(entry)
                    }
                    .buttonStyle(.appleSecondary)
                    Button("Delete", role: .destructive) {
                        revealController.clearAll()
                        edit = .remove(entry)
                    }
                    .buttonStyle(.appleDestructive)
                }
                .controlSize(.small)
            }
            if entry.card != nil, let server {
                DisclosureGroup(L10n.tr("Bots that may ask to use this card")) {
                    VStack(alignment: .leading, spacing: 6) {
                        Text(L10n.tr("A bot that is turned on can ask you to use this card. It can never read the number."))
                            .font(.caption)
                            .foregroundStyle(AppColor.secondaryText)
                            .fixedSize(horizontal: false, vertical: true)
                        ForEach(store.herdrBots(on: server).filter { !$0.isReadOnlyArchive && !$0.isDemo }) { bot in
                            Toggle(isOn: mayAsk(entry, bot: bot, grants: grants, on: server)) {
                                Text(verbatim: bot.name)
                            }
                            .toggleStyle(.switch)
                            .controlSize(.mini)
                            .disabled(changingCardGrant)
                        }
                    }
                    .padding(.top, 4)
                }
                .font(.callout)
                .padding(.leading, 32)
            }
        }
    }

    private func cardDetail(_ entry: HerdrVault.Entry) -> String {
        guard let card = entry.card else { return L10n.tr("This card cannot be opened. Replace or delete it.") }
        let brand = card.brandTitle ?? L10n.tr("Payment card")
        return "\(brand) \(card.maskedNumber) · \(L10n.tr("Expires %@", card.expiryText))"
    }

    private func mayAsk(
        _ entry: HerdrVault.Entry, bot: Bot, grants: [HerdrVault.Grant], on workspace: HerdrServer
    ) -> Binding<Bool> {
        let botID = bot.id
        let id = botID.uuidString.lowercased()
        return Binding {
            grants.contains { $0.isForCard && $0.name == entry.name && $0.botId?.lowercased() == id }
        } set: { allowed in
            guard !changingCardGrant else { return }
            changingCardGrant = true
            error = nil
            Task {
                defer { changingCardGrant = false }
                do {
                    try await mutate(workspace) { try await $0.vaultSetCardGrant(entry, bot: botID, allowed: allowed) }
                } catch {
                    if self.server == workspace { self.error = error.localizedDescription }
                }
            }
        }
    }

    private func toggleReveal(_ entry: HerdrVault.Entry) {
        guard let workspace = server else { return }
        error = nil
        Task {
            do {
                try await revealController.toggleReveal(entry: entry) {
                    guard self.server == workspace else { throw HerdrClient.Failure.invalidURL }
                    let client = try store.herdrClient(for: workspace)
                    return try await client.revealVaultSecret(name: entry.name).value
                }
            } catch let failure as HerdrClient.Failure {
                if self.server == workspace { self.error = failure.localizedDescription }
            } catch {
                if self.server == workspace { self.error = L10n.tr("Could not reveal secret.") }
            }
        }
    }

    private func copySecret(_ entry: HerdrVault.Entry) {
        guard let workspace = server else { return }
        error = nil
        Task {
            do {
                try await revealController.copy(
                    entry: entry,
                    fetch: {
                        guard self.server == workspace else { throw HerdrClient.Failure.invalidURL }
                        let client = try store.herdrClient(for: workspace)
                        return try await client.revealVaultSecret(name: entry.name).value
                    },
                    writePasteboard: { value in
                        NSPasteboard.general.clearContents()
                        NSPasteboard.general.setString(value, forType: .string)
                    }
                )
            } catch let failure as HerdrClient.Failure {
                if self.server == workspace { self.error = failure.localizedDescription }
            } catch {
                if self.server == workspace { self.error = L10n.tr("Could not reveal secret.") }
            }
        }
    }

    private func refresh(_ workspace: HerdrServer) async {
        do {
            let client = try store.herdrClient(for: workspace)
            let result = try await client.vaultListing()
            guard !Task.isCancelled, server == workspace else { return }
            listing = result
            revealController.reconcile(entries: result.entries)
            error = nil
        } catch {
            guard !Task.isCancelled, server == workspace else { return }
            revealController.clearAll()
            listing = nil
            self.error = error.localizedDescription
        }
    }

    private func mutate(_ workspace: HerdrServer, action: (HerdrClient) async throws -> Void) async throws {
        guard server == workspace else { throw HerdrClient.Failure.invalidURL }
        revealController.clearAll()
        try await action(store.herdrClient(for: workspace))
        await refresh(workspace)
    }

    private func browserBoxHolder(for workspace: HerdrServer) -> BrowserBoxHolderTarget? {
        BrowserBoxHolderTarget.resolve(
            holder: store.browserBoxBots[workspace.id],
            bots: store.herdrBots(on: workspace),
            isMain: { store.createsHerdrBots($0) }
        )
    }
}

/// Identifies the bot holding a workspace's Browser Box so Vault secret entry can optionally bridge a login to it.
struct BrowserBoxHolderTarget: Equatable, Sendable {
    let botID: UUID
    let botName: String

    static func resolve(
        holder: BrowserBoxHolder?,
        bots: [Bot],
        isMain: (Bot) -> Bool
    ) -> BrowserBoxHolderTarget? {
        let liveBots = bots.filter { $0.backend == .herdr && $0.sampleProfile == nil && !$0.isReadOnlyArchive && !$0.isDemo }
        switch holder {
        case .bot(let id?):
            let lowered = id.lowercased()
            if let matched = liveBots.first(where: { $0.id.uuidString.lowercased() == lowered }) {
                return BrowserBoxHolderTarget(botID: matched.id, botName: matched.name)
            }
            if let uuid = UUID(uuidString: id) {
                return BrowserBoxHolderTarget(botID: uuid, botName: "Browser Box")
            }
            return nil
        case .bot(nil), nil:
            return nil
        case .everyBot:
            if let main = liveBots.first(where: isMain) {
                return BrowserBoxHolderTarget(botID: main.id, botName: main.name)
            }
            return nil
        }
    }
}

/// Opt-in state for additionally saving a Vault secret into Browser Box Chrome.
struct VaultBrowserBoxOptions: Equatable, Sendable {
    var alsoSaveToBrowserBox: Bool = false
    var websiteURL: String = ""
    var username: String = ""

    /// Builds a single Browser Box login row only when explicitly opted in.
    /// Returns `nil` when `alsoSaveToBrowserBox` is `false` (never auto-pushes generic Vault secrets).
    func browserBoxLogin(password: String) throws -> ChromePasswordExport.Row? {
        guard alsoSaveToBrowserBox else { return nil }
        return try BrowserBoxPasswordEntry.validatedRow(
            url: websiteURL,
            username: username,
            password: password
        )
    }

    var canSubmitBrowserBoxFields: Bool {
        guard alsoSaveToBrowserBox else { return true }
        return !websiteURL.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
            && !username.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
    }
}

/// Outcome of committing a Vault secret with an optional Browser Box Chrome save.
enum VaultBrowserBoxCommitResult: Equatable, Sendable {
    case saved
    case vaultFailed(String)
    case browserBoxFailed(vaultSecretName: String, reason: String)
}

/// Coordinates saving to Vault first and then optionally pushing the single login to the Browser Box holder.
@MainActor
enum VaultBrowserBoxBridge {
    static func commit(
        name: String,
        value: String,
        options: VaultBrowserBoxOptions,
        browserBoxHolder: BrowserBoxHolderTarget?,
        saveVault: (String, String) async throws -> Void,
        saveBrowserBox: (UUID, ChromePasswordExport.Row) async throws -> Int
    ) async -> VaultBrowserBoxCommitResult {
        let login: ChromePasswordExport.Row?
        if browserBoxHolder != nil, options.alsoSaveToBrowserBox {
            do {
                login = try options.browserBoxLogin(password: value)
            } catch {
                return .vaultFailed(error.localizedDescription)
            }
        } else {
            login = nil
        }

        do {
            try await saveVault(name, value)
        } catch let failure as HerdrClient.Failure {
            return .vaultFailed(failure.localizedDescription)
        } catch {
            return .vaultFailed("Could not reach the workspace Vault.")
        }

        if let login, let holder = browserBoxHolder {
            do {
                _ = try await saveBrowserBox(holder.botID, login)
            } catch {
                return .browserBoxFailed(vaultSecretName: name, reason: error.localizedDescription)
            }
        }

        return .saved
    }
}

/// Enters a payment card, new or in place of a saved one. What was typed is dropped on submit and on close.
@MainActor
private struct HerdrVaultCardSheet: View {
    @Environment(\.dismiss) private var dismiss
    @State private var name = ""
    @State private var number = ""
    @State private var expiry = ""
    @State private var cvc = ""
    @State private var holder = ""
    @State private var busy = false
    @State private var error: String?
    /// The name of the entry whose card is replaced.
    let replacing: String?
    let commit: (String, VaultCardInput) async throws -> Void

    private var card: VaultCardInput? {
        VaultCardInput(number: number, expiry: expiry, cvc: cvc, name: holder)
    }

    private var entryName: String {
        replacing ?? name.trimmingCharacters(in: .whitespacesAndNewlines)
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 12) {
            Text(replacing == nil ? L10n.tr("Add payment card") : L10n.tr("Replace card")).font(.title2)
            Group {
                if let replacing {
                    Text(verbatim: replacing).font(.system(.body, design: .monospaced))
                } else {
                    TextField(L10n.tr("Name in Vault (e.g. Company Visa)"), text: $name)
                        .accessibilityIdentifier("vault.card.name")
                }
                TextField(L10n.tr("Card number"), text: $number)
                    .accessibilityIdentifier("vault.card.number")
                HStack(spacing: 8) {
                    TextField(L10n.tr("Expires (MM/YY)"), text: $expiry)
                        .accessibilityIdentifier("vault.card.expiry")
                    SecureField(L10n.tr("Security code (optional)"), text: $cvc)
                        .accessibilityIdentifier("vault.card.cvc")
                }
                TextField(L10n.tr("Name on card"), text: $holder)
                    .accessibilityIdentifier("vault.card.holder")
            }
            .disabled(busy)
            .autocorrectionDisabled(true)
            .privacySensitive()
            Text(L10n.tr("The number and security code are encrypted on the workspace host and never shown again. To change a card, enter it again."))
                .font(.caption)
                .foregroundStyle(.secondary)
                .fixedSize(horizontal: false, vertical: true)
            if replacing != nil {
                Text(L10n.tr("Replacing this card turns off every bot’s permission to ask for it."))
                    .font(.caption)
                    .foregroundStyle(.secondary)
                    .fixedSize(horizontal: false, vertical: true)
            }
            if let error {
                Text(error)
                    .font(.caption)
                    .foregroundStyle(.red)
                    .fixedSize(horizontal: false, vertical: true)
            }
            HStack(spacing: 8) {
                if busy { ProgressView().controlSize(.small) }
                Spacer()
                Button("Cancel") { dismiss() }
                    .keyboardShortcut(.cancelAction)
                Button(replacing == nil ? "Save" : L10n.tr("Replace card")) { save() }
                    .keyboardShortcut(.defaultAction)
                    .disabled(card == nil || !VaultValidation.isValidName(entryName))
            }
            .disabled(busy)
        }
        .padding(24)
        .frame(width: 440)
        .fixedSize(horizontal: false, vertical: true)
        .interactiveDismissDisabled(busy)
        .onDisappear { clear() }
    }

    private func clear() {
        number = ""
        cvc = ""
    }

    private func save() {
        guard !busy, let card else { return }
        busy = true
        error = nil
        Task {
            defer { busy = false }
            do {
                try await commit(entryName, card)
                clear()
                dismiss()
            } catch let failure as HerdrClient.Failure {
                error = failure.localizedDescription
            } catch {
                self.error = "Could not reach the workspace Vault."
            }
        }
    }
}

@MainActor
private struct HerdrVaultEntrySheet: View {
    @Environment(\.dismiss) private var dismiss
    @State var name: String
    @State private var value = ""
    @State private var browserBoxOptions = VaultBrowserBoxOptions()
    @State private var busy = false
    @State private var error: String?
    @State private var partialFailure: String?
    let title: String
    let action: String
    let enterValue: Bool
    let deleting: Bool
    let browserBoxHolder: BrowserBoxHolderTarget?
    let saveBrowserBox: ((UUID, ChromePasswordExport.Row) async throws -> Int)?
    let commit: (String, String) async throws -> Void

    init(
        title: String,
        action: String,
        name: String,
        enterValue: Bool = false,
        deleting: Bool = false,
        browserBoxHolder: BrowserBoxHolderTarget? = nil,
        saveBrowserBox: ((UUID, ChromePasswordExport.Row) async throws -> Int)? = nil,
        commit: @escaping (String, String) async throws -> Void
    ) {
        self.title = title
        self.action = action
        self._name = State(initialValue: name)
        self.enterValue = enterValue
        self.deleting = deleting
        self.browserBoxHolder = browserBoxHolder
        self.saveBrowserBox = saveBrowserBox
        self.commit = commit
    }

    private var canSave: Bool {
        guard !name.trimmingCharacters(in: .whitespaces).isEmpty else { return false }
        if enterValue {
            guard !value.isEmpty else { return false }
            if browserBoxHolder != nil, !browserBoxOptions.canSubmitBrowserBoxFields {
                return false
            }
        }
        return true
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 12) {
            Text(title).font(.title2)
            if let partialFailure {
                HStack(alignment: .top, spacing: 10) {
                    Image(systemName: "exclamationmark.triangle.fill")
                        .foregroundStyle(.orange)
                    VStack(alignment: .leading, spacing: 6) {
                        Text(partialFailure)
                            .fixedSize(horizontal: false, vertical: true)
                        Text("The secret is saved in Vault. Once Browser Box is ready, you can add the login directly via Browser Box → Add password…")
                            .font(.caption)
                            .foregroundStyle(.secondary)
                            .fixedSize(horizontal: false, vertical: true)
                    }
                }
                HStack {
                    Spacer()
                    Button("Done") { dismiss() }
                        .keyboardShortcut(.defaultAction)
                }
            } else {
                if deleting {
                    Text(verbatim: name)
                    Text("This removes the secret and revokes any unused approvals for it.")
                } else {
                    TextField("Name", text: $name).disabled(busy)
                    if enterValue {
                        SecureField("Secret value", text: $value).disabled(busy)
                        if let holder = browserBoxHolder {
                            Divider()
                            Toggle("Also save into Browser Box Chrome", isOn: $browserBoxOptions.alsoSaveToBrowserBox)
                                .disabled(busy)
                            if browserBoxOptions.alsoSaveToBrowserBox {
                                TextField("Website URL (e.g. https://example.com)", text: $browserBoxOptions.websiteURL)
                                    .disabled(busy)
                                TextField("Username / Email", text: $browserBoxOptions.username)
                                    .disabled(busy)
                                Text("Saves this login into \(holder.botName)’s Browser Box Chrome profile (masked from bot output).")
                                    .font(.caption)
                                    .foregroundStyle(.secondary)
                                    .fixedSize(horizontal: false, vertical: true)
                            }
                        }
                    }
                }
                if let error {
                    Text(error)
                        .font(.caption)
                        .foregroundStyle(.red)
                        .fixedSize(horizontal: false, vertical: true)
                }
                HStack(spacing: 8) {
                    if busy, enterValue, browserBoxHolder != nil, browserBoxOptions.alsoSaveToBrowserBox {
                        ProgressView().controlSize(.small)
                        Text("Saving to Vault & Browser Box…")
                            .font(.caption)
                            .foregroundStyle(.secondary)
                    }
                    Spacer()
                    Button("Cancel") {
                        value = ""
                        dismiss()
                    }
                    .keyboardShortcut(.cancelAction)
                    if deleting {
                        Button(action, role: .destructive) { save() }
                    } else {
                        Button(action) { save() }
                            .keyboardShortcut(.defaultAction)
                            .disabled(!canSave)
                    }
                }
                .disabled(busy)
            }
        }
        .padding(24)
        .frame(width: 440)
        .fixedSize(horizontal: false, vertical: true)
        .interactiveDismissDisabled(busy)
        .onDisappear { value = "" }
    }

    private enum SaveError: LocalizedError {
        case browserBoxUnavailable
        var errorDescription: String? {
            "Browser Box password saving is unavailable."
        }
    }

    private func save() {
        guard !busy else { return }
        let submittedName = name
        let submittedValue = value
        let submittedOptions = browserBoxOptions
        let holder = enterValue ? browserBoxHolder : nil

        if holder != nil, submittedOptions.alsoSaveToBrowserBox {
            do {
                _ = try submittedOptions.browserBoxLogin(password: submittedValue)
            } catch {
                self.error = error.localizedDescription
                return
            }
        }

        value = ""
        busy = true
        error = nil
        partialFailure = nil
        Task {
            defer { busy = false }
            let result = await VaultBrowserBoxBridge.commit(
                name: submittedName,
                value: submittedValue,
                options: submittedOptions,
                browserBoxHolder: holder,
                saveVault: commit,
                saveBrowserBox: { botID, login in
                    guard let saveBrowserBox else { throw SaveError.browserBoxUnavailable }
                    return try await saveBrowserBox(botID, login)
                }
            )
            switch result {
            case .saved:
                dismiss()
            case .vaultFailed(let message):
                error = message
            case .browserBoxFailed(let secretName, let reason):
                partialFailure = "Saved “\(secretName)” in Vault, but could not save into Browser Box Chrome: \(reason)"
            }
        }
    }
}
