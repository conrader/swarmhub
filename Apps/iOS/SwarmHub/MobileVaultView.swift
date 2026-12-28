import SwarmHubCore
import SwiftUI
#if canImport(UIKit)
import UIKit
#endif

// MARK: - Pending Vault Request / Proposal Card

/// Inline card for approving or denying a pending `vault request` or `vault propose`.
/// Reused in ApprovalsView, ChatView (for the requesting bot), and MobileVaultView.
/// Security hygiene: secret values are held only in local `@State` while typing, never logged or
/// persisted, never echoed in accessibility hints or errors, and cleared immediately on submit/dismiss.
struct VaultRequestCardView: View {
    let request: VaultRequest
    let connection: UUID
    var showBotName: Bool = true
    var onResolved: (() -> Void)? = nil

    @Environment(MobileStore.self) private var store
    @State private var secretValue = ""
    @State private var scope: VaultAccessScope = .once
    @State private var busy = false
    @State private var error: String?

    private var canApprove: Bool {
        if busy { return false }
        if request.isProposal { return true }
        if request.needsValue {
            return VaultValidation.isValidValue(secretValue)
        }
        return true
    }

    private var approveTitle: String {
        if request.purchase != nil { return "Approve purchase" }
        if request.isProposal { return "Save to Vault" }
        switch scope {
        case .once: return request.needsValue ? "Save & Allow Once" : "Allow Once"
        case .repeated: return request.needsValue ? "Save & Allow Repeated" : "Allow Repeated"
        case .permanent: return request.needsValue ? "Save & Allow Permanently" : "Allow Permanently"
        }
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 10) {
            HStack(alignment: .firstTextBaseline, spacing: 8) {
                Image(systemName: request.purchase != nil ? "creditcard.fill" : request.isProposal ? "key.fill" : "lock.shield.fill")
                    .foregroundStyle(.tint)
                    .accessibilityHidden(true)
                Text(request.purchase != nil ? "Purchase Approval" : request.isProposal ? "Vault Proposal" : "Vault Request")
                    .font(.caption.weight(.semibold))
                    .foregroundStyle(.tint)
                Spacer(minLength: 4)
                if showBotName {
                    Text(verbatim: request.bot)
                        .font(.caption)
                        .foregroundStyle(.secondary)
                        .lineLimit(1)
                }
            }

            VStack(alignment: .leading, spacing: 4) {
                if !request.label.isEmpty {
                    Text(verbatim: request.label)
                        .font(.headline)
                }
                Text(verbatim: request.name)
                    .font(.system(.subheadline, design: .monospaced).weight(.medium))
                    .padding(.horizontal, 8)
                    .padding(.vertical, 3)
                    .background(.quaternary.opacity(0.6), in: RoundedRectangle(cornerRadius: 6))
                if !request.description.isEmpty {
                    Text(verbatim: request.description)
                        .font(.footnote)
                        .foregroundStyle(.secondary)
                        .fixedSize(horizontal: false, vertical: true)
                }
            }

            if request.needsValue && !request.isProposal {
                VStack(alignment: .leading, spacing: 4) {
                    SecureField("Enter secret value", text: $secretValue)
                        .textContentType(.none)
                        .autocorrectionDisabled(true)
                        .textInputAutocapitalization(.never)
                        .padding(.horizontal, 10)
                        .padding(.vertical, 8)
                        .background(.quaternary.opacity(0.55), in: RoundedRectangle(cornerRadius: 10))
                        .disabled(busy)
                        .accessibilityLabel("Secret value for \(request.name)")
                        .accessibilityIdentifier("vault.request.secretField")
                    if !secretValue.isEmpty && !VaultValidation.isValidValue(secretValue) {
                        Text("Use 1–4096 bytes on a single line with no control characters.")
                            .font(.caption2)
                            .foregroundStyle(.orange)
                    }
                }
            }

            if let purchase = request.purchase {
                VStack(alignment: .leading, spacing: 4) {
                    Text(verbatim: purchase.total).font(.title3.bold())
                    Text("Amount reported by \(request.bot)").foregroundStyle(.secondary)
                    Text(verbatim: purchase.cardTitle)
                    Text("Page: \(purchase.pageOrigin)")
                    ForEach(purchase.frameOrigins, id: \.self) { origin in
                        Text("Payment form: \(origin)")
                    }
                    Text("Fills the card once within 10 minutes, for one press of Pay.").foregroundStyle(.secondary)
                }
                .font(.caption)
                .fixedSize(horizontal: false, vertical: true)
                .accessibilityIdentifier("vault.request.purchase")
            } else if !request.isProposal {
                Picker("Access duration", selection: $scope) {
                    ForEach(request.accessOptions, id: \.self) { option in
                        Text(option.title).tag(option)
                    }
                }
                .pickerStyle(.segmented)
                .disabled(busy)
                .accessibilityIdentifier("vault.request.scopePicker")

                Text(scope == .permanent
                     ? "Applies to future sessions for \(request.bot). Revoke anytime in Vault."
                     : scope.detail)
                    .font(.caption)
                    .foregroundStyle(.secondary)
                    .fixedSize(horizontal: false, vertical: true)
            } else {
                Text("Saves this secret to the Vault without granting access yet.")
                    .font(.caption)
                    .foregroundStyle(.secondary)
            }

            if let error {
                Label(error, systemImage: "exclamationmark.triangle")
                    .font(.caption)
                    .foregroundStyle(.orange)
                    .fixedSize(horizontal: false, vertical: true)
            }

            HStack(spacing: 10) {
                Button {
                    submitApproval()
                } label: {
                    if busy {
                        ProgressView().controlSize(.small)
                    } else {
                        Text(approveTitle)
                            .lineLimit(1)
                    }
                }
                .buttonStyle(.borderedProminent)
                .disabled(!canApprove)
                .accessibilityIdentifier("vault.request.approve")

                Button("Deny", role: .destructive) {
                    submit(.cancel)
                }
                .buttonStyle(.bordered)
                .disabled(busy)
                .accessibilityIdentifier("vault.request.deny")
            }
        }
        .padding(12)
        .background(.background.secondary, in: RoundedRectangle(cornerRadius: 14))
        .overlay(
            RoundedRectangle(cornerRadius: 14)
                .strokeBorder(.separator.opacity(0.5), lineWidth: 0.5)
        )
        .onDisappear {
            secretValue = ""
        }
    }

    private func submitApproval() {
        if request.purchase != nil {
            submit(.approvePurchase)
            return
        }
        if request.isProposal {
            submit(.acceptProposal)
            return
        }
        let supplied: String? = request.needsValue ? secretValue : nil
        switch scope {
        case .once: submit(.save(supplied))
        case .repeated: submit(.allowRepeated(supplied))
        case .permanent: submit(.allowPermanently(supplied))
        }
    }

    private func submit(_ decision: VaultDecision) {
        guard !busy else { return }
        secretValue = ""
        busy = true
        error = nil
        Task {
            defer { busy = false }
            do {
                try await store.decideVaultRequest(request, decision: decision, in: connection)
                onResolved?()
            } catch {
                self.error = error.localizedDescription
            }
        }
    }
}

// MARK: - Vault Manager Sheet & Screen

/// Sheet wrapper for presenting `MobileVaultView` from the Bot List toolbar.
struct MobileVaultSheet: View {
    let connection: UUID
    @Environment(\.dismiss) private var dismiss

    var body: some View {
        NavigationStack {
            MobileVaultView(connection: connection)
                .toolbar {
                    ToolbarItem(placement: .cancellationAction) {
                        Button("Done") { dismiss() }
                    }
                }
        }
    }
}

/// Full Vault manager: pending requests, session recovery, saved secrets, add/replace/rename/delete,
/// and per-bot permanent grants with one-tap revoke.
struct MobileVaultView: View {
    let connection: UUID
    @Environment(MobileStore.self) private var store
    @State private var listing: VaultListing?
    @State private var loading = false
    @State private var error: String?
    @State private var actionError: String?
    @State private var showsAddSheet = false
    @State private var showsAddCardSheet = false
    @State private var replacingCard: VaultEntry?
    @State private var changingCardGrant = false
    @State private var replacingEntry: VaultEntry?
    @State private var renamingEntry: VaultEntry?
    @State private var deletingEntry: VaultEntry?
    @State private var revokingGrantIDs: Set<String> = []
    @State private var recoveringBotIDs: Set<String> = []
    @State private var recoveryNotice: String?
    @State private var revealedValues: [String: String] = [:]
    @State private var revealedRevisions: [String: Int64] = [:]
    @State private var revealingIDs: Set<String> = []
    @State private var copiedIDs: Set<String> = []
    @State private var revealTasks: [String: Task<Void, Never>] = [:]
    @State private var copyTasks: [String: Task<Void, Never>] = [:]
    @State private var revealGeneration: UInt64 = 0

    private var staleSessions: [MobileStore.StaleVaultSession] {
        store.staleVaultSessions()
    }

    var body: some View {
        List {
            if let actionError {
                Section {
                    Label(actionError, systemImage: "exclamationmark.triangle")
                        .font(.footnote)
                        .foregroundStyle(.orange)
                }
            }
            if let recoveryNotice {
                Section {
                    Label(recoveryNotice, systemImage: "checkmark.circle.fill")
                        .font(.footnote)
                        .foregroundStyle(.green)
                }
            }

            if !store.vaultRequests.isEmpty {
                Section("Pending Requests (\(store.vaultRequests.count))") {
                    ForEach(store.vaultRequests) { request in
                        VaultRequestCardView(request: request, connection: connection) {
                            Task { await loadVault() }
                        }
                        .listRowInsets(EdgeInsets(top: 6, leading: 12, bottom: 6, trailing: 12))
                        .listRowSeparator(.hidden)
                        .listRowBackground(Color.clear)
                    }
                }
            }

            if !staleSessions.isEmpty {
                Section {
                    ForEach(staleSessions) { stale in
                        VStack(alignment: .leading, spacing: 6) {
                            HStack {
                                Label(stale.bot.name, systemImage: "exclamationmark.shield.fill")
                                    .font(.subheadline.weight(.semibold))
                                    .foregroundStyle(.orange)
                                Spacer()
                                Button {
                                    recover(stale.bot)
                                } label: {
                                    if recoveringBotIDs.contains(stale.bot.id) {
                                        ProgressView().controlSize(.small)
                                    } else {
                                        Text("Recover Session")
                                    }
                                }
                                .buttonStyle(.borderedProminent)
                                .controlSize(.small)
                                .disabled(stale.isBusy || recoveringBotIDs.contains(stale.bot.id))
                            }
                            Text(stale.isBusy
                                 ? "Vault session expired. Wait for this bot and its helpers to finish before recovering."
                                 : "Vault session expired. Recovering restarts the live session while keeping conversation history.")
                                .font(.caption)
                                .foregroundStyle(.secondary)
                        }
                        .padding(.vertical, 2)
                    }
                } header: {
                    Text("Session Health")
                }
            }

            Section {
                if let listing {
                    if !listing.configured {
                        ContentUnavailableView(
                            "Vault Not Configured",
                            systemImage: "lock.slash",
                            description: Text("Configure a Vault key on the workspace host to store secrets.")
                        )
                    } else if listing.entries.isEmpty {
                        ContentUnavailableView(
                            "No Secrets Saved",
                            systemImage: "lock.shield",
                            description: Text("Add a secret here or approve a bot's Vault request.")
                        )
                    } else {
                        ForEach(listing.entries.filter(\.isCard)) { entry in
                            VaultCardRow(
                                entry: entry,
                                bots: store.bots,
                                mayAsk: { listing.mayAsk(botID: $0.id, toUse: entry) },
                                changing: changingCardGrant,
                                onSetMayAsk: { bot, allowed in setMayAsk(bot, allowed, toUse: entry) },
                                onReplace: {
                                    clearAllRevealed()
                                    replacingCard = entry
                                },
                                onRename: {
                                    clearAllRevealed()
                                    renamingEntry = entry
                                },
                                onDelete: {
                                    clearAllRevealed()
                                    deletingEntry = entry
                                }
                            )
                        }
                        ForEach(listing.entries.filter { !$0.isCard }) { entry in
                            let entryGrants = listing.grants.filter {
                                $0.name.caseInsensitiveCompare(entry.name) == .orderedSame
                            }
                            let entryBindings = listing.bindings.filter {
                                $0.name.caseInsensitiveCompare(entry.name) == .orderedSame
                            }
                            VaultEntryRow(
                                entry: entry,
                                grants: entryGrants,
                                bindings: entryBindings,
                                revokingGrantIDs: revokingGrantIDs,
                                revealedValue: revealedValues[entry.id],
                                isRevealing: revealingIDs.contains(entry.id),
                                isCopied: copiedIDs.contains(entry.id),
                                onToggleReveal: { toggleReveal(entry) },
                                onCopy: { copySecret(entry) },
                                onReplace: {
                                    clearAllRevealed()
                                    replacingEntry = entry
                                },
                                onRename: {
                                    clearAllRevealed()
                                    renamingEntry = entry
                                },
                                onDelete: {
                                    clearAllRevealed()
                                    deletingEntry = entry
                                },
                                onRevokeGrant: { grant in revokeGrant(grant) }
                            )
                        }
                    }
                } else if let error {
                    VStack(alignment: .leading, spacing: 8) {
                        Label(error, systemImage: "lock.trianglebadge.exclamationmark")
                            .font(.footnote)
                            .foregroundStyle(.orange)
                        Button("Retry") {
                            Task { await loadVault() }
                        }
                        .buttonStyle(.bordered)
                        .controlSize(.small)
                    }
                    .padding(.vertical, 4)
                } else if loading {
                    HStack {
                        Spacer()
                        ProgressView("Loading Vault…")
                        Spacer()
                    }
                    .padding(.vertical, 12)
                }
            } header: {
                HStack {
                    Text("Saved Secrets")
                    if let count = listing?.entries.count, count > 0 {
                        Text("(\(count))")
                            .foregroundStyle(.secondary)
                    }
                }
            }

            if let grants = listing?.secretGrants, !grants.isEmpty {
                Section("Active Bot Grants (\(grants.count))") {
                    ForEach(grants) { grant in
                        HStack(spacing: 8) {
                            VStack(alignment: .leading, spacing: 2) {
                                Text(verbatim: grant.bot)
                                    .font(.subheadline.weight(.medium))
                                Text(verbatim: grant.name)
                                    .font(.system(.caption, design: .monospaced))
                                    .foregroundStyle(.secondary)
                            }
                            Spacer()
                            Button("Revoke", role: .destructive) {
                                revokeGrant(grant)
                            }
                            .buttonStyle(.bordered)
                            .controlSize(.small)
                            .disabled(revokingGrantIDs.contains(grant.id))
                        }
                    }
                }
            }
        }
        .navigationTitle("Vault")
        .navigationBarTitleDisplayMode(.inline)
        .toolbar {
            ToolbarItem(placement: .primaryAction) {
                Button {
                    showsAddSheet = true
                } label: {
                    Image(systemName: "plus")
                }
                .disabled(listing?.configured != true)
                .accessibilityLabel("Add Secret")
                .accessibilityIdentifier("vault.addSecret")
            }
            ToolbarItem(placement: .primaryAction) {
                Button {
                    clearAllRevealed()
                    showsAddCardSheet = true
                } label: {
                    Image(systemName: "creditcard")
                }
                .disabled(listing?.configured != true)
                .accessibilityLabel(L10n.tr("Add payment card"))
                .accessibilityIdentifier("vault.addCard")
            }
        }
        .refreshable {
            await loadVault()
        }
        .task(id: connection) {
            clearAllRevealed()
            await loadVault()
        }
        .onDisappear {
            clearAllRevealed()
        }
        .sheet(isPresented: $showsAddSheet) {
            VaultAddSecretSheet(connection: connection) {
                await loadVault()
            }
        }
        .sheet(isPresented: $showsAddCardSheet) {
            VaultCardSheet(replacing: nil, connection: connection) {
                await loadVault()
            }
        }
        .sheet(item: $replacingCard) { entry in
            VaultCardSheet(replacing: entry, connection: connection) {
                await loadVault()
            }
        }
        .sheet(item: $replacingEntry) { entry in
            VaultReplaceValueSheet(entry: entry, connection: connection) {
                await loadVault()
            }
        }
        .sheet(item: $renamingEntry) { entry in
            VaultRenameSecretSheet(entry: entry, connection: connection) {
                await loadVault()
            }
        }
        .confirmationDialog(
            deletingEntry.map { "Delete “\($0.name)”?" } ?? "Delete secret?",
            isPresented: Binding(get: { deletingEntry != nil }, set: { if !$0 { deletingEntry = nil } }),
            titleVisibility: .visible,
            presenting: deletingEntry
        ) { entry in
            Button(entry.isCard ? L10n.tr("Delete card") : L10n.tr("Delete Secret"), role: .destructive) {
                deletingEntry = nil
                deleteEntry(entry)
            }
            Button("Cancel", role: .cancel) {
                deletingEntry = nil
            }
        } message: { _ in
            Text("Removes this secret from the Vault and revokes all bot grants for it.")
        }
    }

    private func loadVault() async {
        guard connection == store.connectionID, let api = store.api else { return }
        loading = true
        defer { loading = false }
        async let requestsRefresh: Void = store.refreshVaultRequests(in: connection)
        do {
            let result = try await api.vaultListing()
            _ = await requestsRefresh
            guard connection == store.connectionID else { return }
            listing = result
            reconcileRevealed(with: result.entries)
            error = nil
        } catch {
            _ = await requestsRefresh
            guard connection == store.connectionID else { return }
            clearAllRevealed()
            self.error = error.localizedDescription
        }
    }

    private func hideRevealed(entryID: String) {
        revealTasks.removeValue(forKey: entryID)?.cancel()
        revealedValues.removeValue(forKey: entryID)
        revealedRevisions.removeValue(forKey: entryID)
    }

    private func clearAllRevealed() {
        revealGeneration &+= 1
        for task in revealTasks.values { task.cancel() }
        revealTasks.removeAll()
        for task in copyTasks.values { task.cancel() }
        copyTasks.removeAll()
        revealedValues.removeAll()
        revealedRevisions.removeAll()
        revealingIDs.removeAll()
        copiedIDs.removeAll()
    }

    private func reconcileRevealed(with entries: [VaultEntry]) {
        let byID = Dictionary(uniqueKeysWithValues: entries.map { ($0.id, $0.revision) })
        for id in Array(revealedValues.keys) {
            if byID[id] != revealedRevisions[id] {
                hideRevealed(entryID: id)
            }
        }
    }

    private func toggleReveal(_ entry: VaultEntry) {
        if revealedValues[entry.id] != nil {
            hideRevealed(entryID: entry.id)
            return
        }
        guard connection == store.connectionID, let api = store.api else { return }
        guard revealingIDs.insert(entry.id).inserted else { return }
        let startGen = revealGeneration
        actionError = nil
        Task {
            defer { revealingIDs.remove(entry.id) }
            do {
                let response = try await api.revealVaultSecret(name: entry.name)
                guard connection == store.connectionID, revealGeneration == startGen else { return }
                revealedValues[entry.id] = response.value
                revealedRevisions[entry.id] = entry.revision
                revealTasks.removeValue(forKey: entry.id)?.cancel()
                revealTasks[entry.id] = Task {
                    try? await Task.sleep(for: .seconds(30))
                    guard !Task.isCancelled else { return }
                    hideRevealed(entryID: entry.id)
                }
            } catch {
                if connection == store.connectionID {
                    actionError = error.localizedDescription
                }
            }
        }
    }

    private func copySecret(_ entry: VaultEntry) {
        guard connection == store.connectionID, let api = store.api else { return }
        let startGen = revealGeneration
        actionError = nil
        Task {
            do {
                let value: String
                if let existing = revealedValues[entry.id] {
                    value = existing
                } else {
                    guard revealingIDs.insert(entry.id).inserted else { return }
                    defer { revealingIDs.remove(entry.id) }
                    let response = try await api.revealVaultSecret(name: entry.name)
                    guard connection == store.connectionID, revealGeneration == startGen else { return }
                    value = response.value
                }
                #if canImport(UIKit)
                UIPasteboard.general.string = value
                #endif
                copiedIDs.insert(entry.id)
                copyTasks.removeValue(forKey: entry.id)?.cancel()
                copyTasks[entry.id] = Task {
                    try? await Task.sleep(for: .seconds(2))
                    guard !Task.isCancelled else { return }
                    copiedIDs.remove(entry.id)
                    copyTasks.removeValue(forKey: entry.id)
                }
            } catch {
                if connection == store.connectionID {
                    actionError = error.localizedDescription
                }
            }
        }
    }

    private func revokeGrant(_ grant: VaultGrant) {
        guard connection == store.connectionID, let api = store.api else { return }
        guard revokingGrantIDs.insert(grant.id).inserted else { return }
        actionError = nil
        Task {
            defer { revokingGrantIDs.remove(grant.id) }
            do {
                try await api.vaultRevokeGrant(id: grant.id)
                await loadVault()
            } catch {
                actionError = error.localizedDescription
            }
        }
    }

    private func setMayAsk(_ bot: Bot, _ allowed: Bool, toUse entry: VaultEntry) {
        guard !changingCardGrant, connection == store.connectionID, let api = store.api else { return }
        changingCardGrant = true
        actionError = nil
        Task {
            defer { changingCardGrant = false }
            do {
                try await api.vaultSetCardGrant(id: entry.id, revision: entry.revision, botID: bot.id, allowed: allowed)
                await loadVault()
            } catch {
                actionError = error.localizedDescription
            }
        }
    }

    private func deleteEntry(_ entry: VaultEntry) {
        guard connection == store.connectionID, let api = store.api else { return }
        actionError = nil
        Task {
            do {
                try await api.vaultRemove(id: entry.id, revision: entry.revision)
                await loadVault()
            } catch {
                actionError = error.localizedDescription
            }
        }
    }

    private func recover(_ bot: Bot) {
        guard recoveringBotIDs.insert(bot.id).inserted else { return }
        actionError = nil
        recoveryNotice = nil
        Task {
            defer { recoveringBotIDs.remove(bot.id) }
            do {
                try await store.recoverVaultSession(for: bot, in: connection)
                recoveryNotice = "Recovered Vault session for \(bot.name). Conversation kept."
                await loadVault()
            } catch {
                actionError = error.localizedDescription
            }
        }
    }
}

// MARK: - Vault Entry Row

private struct VaultEntryRow: View {
    let entry: VaultEntry
    let grants: [VaultGrant]
    let bindings: [VaultBinding]
    let revokingGrantIDs: Set<String>
    let revealedValue: String?
    let isRevealing: Bool
    let isCopied: Bool
    let onToggleReveal: () -> Void
    let onCopy: () -> Void
    let onReplace: () -> Void
    let onRename: () -> Void
    let onDelete: () -> Void
    let onRevokeGrant: (VaultGrant) -> Void

    private var updatedLabel: String? {
        guard let ms = entry.updatedMs, ms > 0 else { return nil }
        let date = Date(timeIntervalSince1970: Double(ms) / 1000)
        return "Updated " + date.formatted(date: .abbreviated, time: .shortened)
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            HStack(alignment: .center, spacing: 8) {
                VStack(alignment: .leading, spacing: 2) {
                    Text(verbatim: entry.name)
                        .font(.system(.body, design: .monospaced).weight(.medium))
                    HStack(spacing: 6) {
                        Text("rev \(entry.revision)")
                            .font(.caption2)
                            .foregroundStyle(.secondary)
                        if let updatedLabel {
                            Text("· \(updatedLabel)")
                                .font(.caption2)
                                .foregroundStyle(.secondary)
                        }
                    }
                }
                Spacer(minLength: 4)
                Button(action: onToggleReveal) {
                    if isRevealing {
                        ProgressView().controlSize(.small)
                    } else {
                        Image(systemName: revealedValue != nil ? "eye.slash" : "eye")
                            .font(.body)
                    }
                }
                .buttonStyle(.borderless)
                .disabled(isRevealing)
                .accessibilityLabel(revealedValue != nil ? L10n.tr("Hide") : L10n.tr("Reveal"))
                .accessibilityIdentifier("vault.secret.reveal.\(entry.name)")

                Button(action: onCopy) {
                    Image(systemName: isCopied ? "checkmark" : "doc.on.doc")
                        .font(.body)
                        .foregroundStyle(isCopied ? .green : .accentColor)
                }
                .buttonStyle(.borderless)
                .disabled(isRevealing)
                .accessibilityLabel(isCopied ? L10n.tr("Copied") : L10n.tr("Copy"))
                .accessibilityIdentifier("vault.secret.copy.\(entry.name)")

                Menu {
                    Button(
                        revealedValue != nil ? L10n.tr("Hide") : L10n.tr("Reveal"),
                        systemImage: revealedValue != nil ? "eye.slash" : "eye",
                        action: onToggleReveal
                    )
                    Button(L10n.tr("Copy"), systemImage: "doc.on.doc", action: onCopy)
                    Divider()
                    Button("Replace Value", systemImage: "key.horizontal", action: onReplace)
                    Button("Rename", systemImage: "pencil", action: onRename)
                    Divider()
                    Button("Delete", systemImage: "trash", role: .destructive, action: onDelete)
                } label: {
                    Image(systemName: "ellipsis.circle")
                        .font(.title3)
                        .foregroundStyle(.secondary)
                }
                .accessibilityLabel("Actions for \(entry.name)")
            }

            if let revealedValue {
                VStack(alignment: .leading, spacing: 4) {
                    Text(verbatim: revealedValue)
                        .font(.system(.callout, design: .monospaced))
                        .textSelection(.enabled)
                        .frame(maxWidth: .infinity, alignment: .leading)
                        .accessibilityIdentifier("vault.secret.value.\(entry.name)")
                    Text(L10n.tr("Auto-hides after 30s"))
                        .font(.caption2)
                        .foregroundStyle(.secondary)
                }
                .padding(.horizontal, 10)
                .padding(.vertical, 8)
                .background(.quaternary.opacity(0.55), in: RoundedRectangle(cornerRadius: 8))
            }

            if !bindings.isEmpty {
                let consumers = bindings.flatMap(\.usedBy)
                if !consumers.isEmpty {
                    Label("Used by \(consumers.joined(separator: ", "))", systemImage: "link")
                        .font(.caption2)
                        .foregroundStyle(.secondary)
                }
            }

            if !grants.isEmpty {
                VStack(alignment: .leading, spacing: 4) {
                    ForEach(grants) { grant in
                        HStack(spacing: 6) {
                            Image(systemName: "checkmark.seal.fill")
                                .font(.caption2)
                                .foregroundStyle(.green)
                                .accessibilityHidden(true)
                            Text(verbatim: grant.bot)
                                .font(.caption)
                                .foregroundStyle(.secondary)
                            Spacer()
                            Button("Revoke", role: .destructive) {
                                onRevokeGrant(grant)
                            }
                            .font(.caption.weight(.medium))
                            .buttonStyle(.borderless)
                            .disabled(revokingGrantIDs.contains(grant.id))
                        }
                    }
                }
                .padding(.top, 2)
            }
        }
        .padding(.vertical, 4)
        .swipeActions(edge: .trailing, allowsFullSwipe: false) {
            Button("Delete", role: .destructive, action: onDelete)
            Button("Replace", action: onReplace).tint(.orange)
        }
    }
}

// MARK: - Payment Card Row & Sheet

/// A payment card shows its brand, last four digits and expiry. There is nothing to reveal or copy.
private struct VaultCardRow: View {
    let entry: VaultEntry
    let bots: [Bot]
    let mayAsk: (Bot) -> Bool
    let changing: Bool
    let onSetMayAsk: (Bot, Bool) -> Void
    let onReplace: () -> Void
    let onRename: () -> Void
    let onDelete: () -> Void

    private var detail: String {
        guard let card = entry.card else { return L10n.tr("This card cannot be opened. Replace or delete it.") }
        let brand = card.brandTitle ?? L10n.tr("Payment card")
        return "\(brand) \(card.maskedNumber) · \(L10n.tr("Expires %@", card.expiryText))"
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            HStack(alignment: .center, spacing: 8) {
                Image(systemName: "creditcard.fill")
                    .foregroundStyle(.tint)
                    .accessibilityHidden(true)
                VStack(alignment: .leading, spacing: 2) {
                    Text(verbatim: entry.name)
                        .font(.system(.body, design: .monospaced).weight(.medium))
                    Text(verbatim: detail)
                        .font(.caption)
                        .foregroundStyle(.secondary)
                        .accessibilityIdentifier("vault.card.summary.\(entry.name)")
                }
                Spacer(minLength: 4)
                Menu {
                    Button(L10n.tr("Replace card"), systemImage: "creditcard", action: onReplace)
                    Button("Rename", systemImage: "pencil", action: onRename)
                    Divider()
                    Button("Delete", systemImage: "trash", role: .destructive, action: onDelete)
                } label: {
                    Image(systemName: "ellipsis.circle")
                        .font(.title3)
                        .foregroundStyle(.secondary)
                }
                .accessibilityLabel("Actions for \(entry.name)")
            }
            if entry.card != nil, !bots.isEmpty {
                DisclosureGroup(L10n.tr("Bots that may ask to use this card")) {
                    Text(L10n.tr("A bot that is turned on can ask you to use this card. It can never read the number."))
                        .font(.caption)
                        .foregroundStyle(.secondary)
                        .fixedSize(horizontal: false, vertical: true)
                    ForEach(bots) { bot in
                        Toggle(isOn: Binding(get: { mayAsk(bot) }, set: { onSetMayAsk(bot, $0) })) {
                            Text(verbatim: bot.name)
                        }
                        .disabled(changing)
                    }
                }
                .font(.subheadline)
            }
        }
        .padding(.vertical, 4)
        .swipeActions(edge: .trailing, allowsFullSwipe: false) {
            Button("Delete", role: .destructive, action: onDelete)
            Button("Replace", action: onReplace).tint(.orange)
        }
    }
}

/// Enters a payment card, new or in place of a saved one. What was typed is dropped on submit and on close.
private struct VaultCardSheet: View {
    let replacing: VaultEntry?
    let connection: UUID
    let onSaved: () async -> Void
    @Environment(MobileStore.self) private var store
    @Environment(\.dismiss) private var dismiss
    @State private var name = ""
    @State private var number = ""
    @State private var expiry = ""
    @State private var cvc = ""
    @State private var holder = ""
    @State private var busy = false
    @State private var error: String?

    private var card: VaultCardInput? {
        VaultCardInput(number: number, expiry: expiry, cvc: cvc, name: holder)
    }

    private var entryName: String {
        replacing?.name ?? name.trimmingCharacters(in: .whitespacesAndNewlines)
    }

    var body: some View {
        NavigationStack {
            Form {
                Section {
                    if let replacing {
                        Text(verbatim: replacing.name)
                            .font(.system(.body, design: .monospaced))
                    } else {
                        TextField(L10n.tr("Name in Vault (e.g. Company Visa)"), text: $name)
                            .accessibilityIdentifier("vault.card.name")
                    }
                }
                Section {
                    TextField(L10n.tr("Card number"), text: $number)
                        .textContentType(.creditCardNumber)
                        .keyboardType(.numberPad)
                        .accessibilityIdentifier("vault.card.number")
                    TextField(L10n.tr("Expires (MM/YY)"), text: $expiry)
                        .keyboardType(.numbersAndPunctuation)
                        .accessibilityIdentifier("vault.card.expiry")
                    SecureField(L10n.tr("Security code (optional)"), text: $cvc)
                        .keyboardType(.numberPad)
                        .accessibilityIdentifier("vault.card.cvc")
                    TextField(L10n.tr("Name on card"), text: $holder)
                        .textContentType(.name)
                        .accessibilityIdentifier("vault.card.holder")
                } footer: {
                    VStack(alignment: .leading, spacing: 6) {
                        Text(L10n.tr("The number and security code are encrypted on the workspace host and never shown again. To change a card, enter it again."))
                        if replacing != nil {
                            Text(L10n.tr("Replacing this card turns off every bot’s permission to ask for it."))
                        }
                    }
                }
                if let error {
                    Section {
                        Label(error, systemImage: "exclamationmark.triangle")
                            .font(.footnote)
                            .foregroundStyle(.orange)
                    }
                }
            }
            .autocorrectionDisabled(true)
            .privacySensitive()
            .disabled(busy)
            .navigationTitle(replacing == nil ? L10n.tr("Add payment card") : L10n.tr("Replace card"))
            .navigationBarTitleDisplayMode(.inline)
            .interactiveDismissDisabled(busy)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button("Cancel") { dismiss() }
                        .disabled(busy)
                }
                ToolbarItem(placement: .confirmationAction) {
                    Button("Save") { save() }
                        .disabled(busy || card == nil || !VaultValidation.isValidName(entryName))
                        .accessibilityIdentifier("vault.card.save")
                }
            }
            .onDisappear { clear() }
        }
    }

    private func clear() {
        number = ""
        cvc = ""
    }

    private func save() {
        guard !busy, let card, connection == store.connectionID, let api = store.api else { return }
        let submittedName = entryName
        busy = true
        error = nil
        Task {
            defer { busy = false }
            do {
                if let replacing {
                    try await api.vaultReplaceCard(id: replacing.id, revision: replacing.revision, card: card)
                } else {
                    try await api.vaultCreateCard(name: submittedName, card: card)
                }
                clear()
                await onSaved()
                dismiss()
            } catch {
                self.error = error.localizedDescription
            }
        }
    }
}

// MARK: - Add / Replace / Rename Sheets

private struct VaultAddSecretSheet: View {
    let connection: UUID
    let onSaved: () async -> Void
    @Environment(MobileStore.self) private var store
    @Environment(\.dismiss) private var dismiss
    @State private var name = ""
    @State private var value = ""
    @State private var busy = false
    @State private var error: String?

    private var trimmedName: String {
        name.trimmingCharacters(in: .whitespacesAndNewlines)
    }

    private var canSave: Bool {
        !busy && VaultValidation.isValidName(trimmedName) && VaultValidation.isValidValue(value)
    }

    var body: some View {
        NavigationStack {
            Form {
                Section {
                    TextField("Secret name (e.g. OPENAI_API_KEY)", text: $name)
                        .autocorrectionDisabled(true)
                        .textInputAutocapitalization(.never)
                        .disabled(busy)
                        .accessibilityIdentifier("vault.add.name")
                    SecureField("Secret value", text: $value)
                        .textContentType(.none)
                        .autocorrectionDisabled(true)
                        .textInputAutocapitalization(.never)
                        .disabled(busy)
                        .accessibilityIdentifier("vault.add.value")
                } footer: {
                    Text("Names may use 1–80 ASCII letters, numbers, spaces, dots, dashes, or underscores. Values stay encrypted on the workspace host.")
                }
                if let error {
                    Section {
                        Label(error, systemImage: "exclamationmark.triangle")
                            .font(.footnote)
                            .foregroundStyle(.orange)
                    }
                }
            }
            .navigationTitle("Add Secret")
            .navigationBarTitleDisplayMode(.inline)
            .interactiveDismissDisabled(busy)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button("Cancel") {
                        value = ""
                        dismiss()
                    }
                    .disabled(busy)
                }
                ToolbarItem(placement: .confirmationAction) {
                    Button("Save") { save() }
                        .disabled(!canSave)
                }
            }
            .onDisappear { value = "" }
        }
    }

    private func save() {
        guard canSave, connection == store.connectionID, let api = store.api else { return }
        let submittedName = trimmedName
        let submittedValue = value
        value = ""
        busy = true
        error = nil
        Task {
            defer { busy = false }
            do {
                _ = try await api.vaultCreate(name: submittedName, value: submittedValue)
                await onSaved()
                dismiss()
            } catch {
                self.error = error.localizedDescription
            }
        }
    }
}

private struct VaultReplaceValueSheet: View {
    let entry: VaultEntry
    let connection: UUID
    let onSaved: () async -> Void
    @Environment(MobileStore.self) private var store
    @Environment(\.dismiss) private var dismiss
    @State private var value = ""
    @State private var busy = false
    @State private var error: String?

    private var canSave: Bool {
        !busy && VaultValidation.isValidValue(value)
    }

    var body: some View {
        NavigationStack {
            Form {
                Section {
                    LabeledContent("Secret", value: entry.name)
                    SecureField("New secret value", text: $value)
                        .textContentType(.none)
                        .autocorrectionDisabled(true)
                        .textInputAutocapitalization(.never)
                        .disabled(busy)
                        .accessibilityIdentifier("vault.replace.value")
                } footer: {
                    Text("Replacing the value invalidates active approvals and permanent bot grants for this secret.")
                }
                if let error {
                    Section {
                        Label(error, systemImage: "exclamationmark.triangle")
                            .font(.footnote)
                            .foregroundStyle(.orange)
                    }
                }
            }
            .navigationTitle("Replace Value")
            .navigationBarTitleDisplayMode(.inline)
            .interactiveDismissDisabled(busy)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button("Cancel") {
                        value = ""
                        dismiss()
                    }
                    .disabled(busy)
                }
                ToolbarItem(placement: .confirmationAction) {
                    Button("Replace") { replace() }
                        .disabled(!canSave)
                }
            }
            .onDisappear { value = "" }
        }
    }

    private func replace() {
        guard canSave, connection == store.connectionID, let api = store.api else { return }
        let submittedValue = value
        value = ""
        busy = true
        error = nil
        Task {
            defer { busy = false }
            do {
                _ = try await api.vaultReplace(id: entry.id, revision: entry.revision, value: submittedValue)
                await onSaved()
                dismiss()
            } catch {
                self.error = error.localizedDescription
            }
        }
    }
}

private struct VaultRenameSecretSheet: View {
    let entry: VaultEntry
    let connection: UUID
    let onSaved: () async -> Void
    @Environment(MobileStore.self) private var store
    @Environment(\.dismiss) private var dismiss
    @State private var name: String
    @State private var busy = false
    @State private var error: String?

    init(entry: VaultEntry, connection: UUID, onSaved: @escaping () async -> Void) {
        self.entry = entry
        self.connection = connection
        self.onSaved = onSaved
        self._name = State(initialValue: entry.name)
    }

    private var trimmedName: String {
        name.trimmingCharacters(in: .whitespacesAndNewlines)
    }

    private var canSave: Bool {
        !busy && VaultValidation.isValidName(trimmedName) && trimmedName != entry.name
    }

    var body: some View {
        NavigationStack {
            Form {
                Section {
                    TextField("Secret name", text: $name)
                        .autocorrectionDisabled(true)
                        .textInputAutocapitalization(.never)
                        .disabled(busy)
                        .accessibilityIdentifier("vault.rename.name")
                } footer: {
                    Text("Renaming revokes existing permanent bot grants for this entry.")
                }
                if let error {
                    Section {
                        Label(error, systemImage: "exclamationmark.triangle")
                            .font(.footnote)
                            .foregroundStyle(.orange)
                    }
                }
            }
            .navigationTitle(entry.isCard ? L10n.tr("Rename card") : L10n.tr("Rename Secret"))
            .navigationBarTitleDisplayMode(.inline)
            .interactiveDismissDisabled(busy)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button("Cancel") { dismiss() }
                        .disabled(busy)
                }
                ToolbarItem(placement: .confirmationAction) {
                    Button("Rename") { rename() }
                        .disabled(!canSave)
                }
            }
        }
    }

    private func rename() {
        guard canSave, connection == store.connectionID, let api = store.api else { return }
        let submittedName = trimmedName
        busy = true
        error = nil
        Task {
            defer { busy = false }
            do {
                _ = try await api.vaultRename(id: entry.id, revision: entry.revision, name: submittedName)
                await onSaved()
                dismiss()
            } catch {
                self.error = error.localizedDescription
            }
        }
    }
}
