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
                Image(systemName: request.isProposal ? "key.fill" : "lock.shield.fill")
                    .foregroundStyle(.tint)
                    .accessibilityHidden(true)
                Text(request.isProposal ? "Vault Proposal" : "Vault Request")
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

            if !request.isProposal {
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
                        ForEach(listing.entries) { entry in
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

            if let grants = listing?.grants, !grants.isEmpty {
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
            Button("Delete Secret", role: .destructive) {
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
            .navigationTitle("Rename Secret")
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
