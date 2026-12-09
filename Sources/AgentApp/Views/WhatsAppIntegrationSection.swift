import AppKit
import SwiftUI

/// Self-contained SwiftUI settings section for SwarmHub's native WhatsApp linked-device bridge.
/// Rendered inside `SettingsIntegrationsPane`.
@MainActor
struct WhatsAppIntegrationSection: View {
    @EnvironmentObject private var store: AppStore
    private let explicitServer: HerdrServer?

    init(server: HerdrServer? = nil) {
        self.explicitServer = server
    }

    private var server: HerdrServer {
        explicitServer ?? store.theHerdrServer
    }

    @State private var state: LoadState = .loading
    @State private var newAccountLabel = "Personal"
    @State private var busyAccountIDs: Set<String> = []
    @State private var busyDraftIDs: Set<String> = []
    @State private var creating = false
    @State private var actionError: String?

    private enum LoadState {
        case loading
        case loaded(HerdrWhatsApp.AccountsListing)
        case unsupported
        case failed(String)
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 14) {
            GroupHeading(
                title: "WhatsApp",
                detail: "Link a personal or work WhatsApp account via QR code. Bots only see chats you explicitly grant, and outbound messages require your approval."
            )

            switch state {
            case .loading:
                StatusCard(kind: .working, title: "Loading WhatsApp integration…")
            case .unsupported:
                StatusCard(kind: .info, title: "Update \(server.name) to use native WhatsApp integration.")
                SettingsPaneButton(title: "Software Update…", pane: .updates)
            case .failed(let message):
                StatusCard(kind: .warning, title: "Couldn’t load WhatsApp accounts.", detail: message)
                Button("Retry") { Task { await refresh() } }
            case .loaded(let listing):
                loadedBody(listing)
            }
        }
        .task(id: server) {
            state = .loading
            actionError = nil
            guard store.launchWorkEnabled else { return }
            await refresh()
            await pollWhilePairing()
        }
    }

    @ViewBuilder
    private func loadedBody(_ listing: HerdrWhatsApp.AccountsListing) -> some View {
        if !listing.bridgeReady, let hint = listing.bridgeHint {
            StatusCard(kind: .warning, title: "WhatsApp bridge setup needed", detail: hint)
        }

        if let actionError {
            StatusCard(kind: .warning, title: actionError)
        }

        ForEach(listing.accounts) { account in
            accountCard(account, botNames: mergedBotNames(listing: listing, account: account))
        }

        SettingBlock(
            title: listing.accounts.isEmpty ? "Link a WhatsApp account" : "Link another account",
            detail: "Open WhatsApp on your phone → Linked Devices → Link a Device, then scan the QR code."
        ) {
            HStack(spacing: 8) {
                TextField("Account label (e.g. Personal, Work)", text: $newAccountLabel)
                    .textFieldStyle(.roundedBorder)
                    .frame(maxWidth: 260)
                Button(creating ? "Starting…" : "Link WhatsApp") {
                    Task { await createAccount() }
                }
                .buttonStyle(.appleProminent)
                .disabled(creating || newAccountLabel.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
                Spacer()
                Button("Refresh") { Task { await refresh() } }
            }
        }
    }

    @ViewBuilder
    private func accountCard(_ account: HerdrWhatsApp.Account, botNames: [String]) -> some View {
        let busy = busyAccountIDs.contains(account.id)
        VStack(alignment: .leading, spacing: 12) {
            HStack(alignment: .center, spacing: 10) {
                VStack(alignment: .leading, spacing: 3) {
                    HStack(spacing: 8) {
                        Text(account.label).font(.headline)
                        statusPill(account)
                    }
                    HStack(spacing: 10) {
                        if let phone = account.phoneNumber, !phone.isEmpty {
                            Text(phone).font(.callout.monospaced())
                        }
                        Text("\(account.chatCount) chats · \(account.messageCount) messages")
                            .font(.caption)
                            .foregroundStyle(.secondary)
                    }
                }
                Spacer()
                HStack(spacing: 6) {
                    if account.isConnected || account.isPairing || account.isReconnecting {
                        Button("Disconnect") {
                            Task { await performAccountAction(account.id) { try await $0.whatsappDisconnect(accountId: account.id) } }
                        }
                        .disabled(busy)
                    } else {
                        Button(account.jid == nil ? "Connect" : "Reconnect") {
                            Task { await performAccountAction(account.id) { try await $0.whatsappConnect(accountId: account.id) } }
                        }
                        .buttonStyle(.appleProminent)
                        .disabled(busy)
                    }
                    Button("Unlink", role: .destructive) {
                        Task { await performAccountAction(account.id) { try await $0.whatsappLogout(accountId: account.id) } }
                    }
                    .disabled(busy)
                }
            }

            if let err = account.lastError, !err.isEmpty {
                Text(err)
                    .font(.caption)
                    .foregroundStyle(.orange)
                    .textSelection(.enabled)
                    .fixedSize(horizontal: false, vertical: true)
            }

            if account.isPairing {
                qrPairingBox(account)
            }

            Divider()

            VStack(alignment: .leading, spacing: 6) {
                Toggle(
                    "Ingest group chats",
                    isOn: Binding(
                        get: { account.ingestGroups },
                        set: { value in
                            Task {
                                await performAccountAction(account.id) {
                                    try await $0.whatsappUpdateAccount(accountId: account.id, ingestGroups: value)
                                }
                            }
                        }
                    )
                )
                .disabled(busy)

                Toggle(
                    "Allow self-chat draft previews",
                    isOn: Binding(
                        get: { account.selfChatDrafts },
                        set: { value in
                            Task {
                                await performAccountAction(account.id) {
                                    try await $0.whatsappUpdateAccount(accountId: account.id, selfChatDrafts: value)
                                }
                            }
                        }
                    )
                )
                .disabled(busy)
            }

            if !botNames.isEmpty {
                Divider()
                VStack(alignment: .leading, spacing: 8) {
                    Text("Bot access").font(.subheadline.weight(.semibold))
                    ForEach(botNames, id: \.self) { botName in
                        botGrantRow(account: account, botName: botName, disabled: busy)
                    }
                }
            }

            if !account.pendingDrafts.isEmpty {
                Divider()
                VStack(alignment: .leading, spacing: 8) {
                    Text("Pending outbound drafts (\(account.pendingDrafts.count))")
                        .font(.subheadline.weight(.semibold))
                    ForEach(account.pendingDrafts) { draft in
                        pendingDraftRow(draft)
                    }
                }
            }
        }
        .padding(14)
        .background(AppColor.raised, in: RoundedRectangle(cornerRadius: 10))
        .overlay(RoundedRectangle(cornerRadius: 10).strokeBorder(Color.primary.opacity(0.08), lineWidth: 1))
    }

    @ViewBuilder
    private func qrPairingBox(_ account: HerdrWhatsApp.Account) -> some View {
        HStack(alignment: .center, spacing: 16) {
            if let qr = account.qr, let image = HerdrWhatsApp.qrImage(from: qr, scale: 10) {
                Image(nsImage: image)
                    .interpolation(.none)
                    .resizable()
                    .frame(width: 176, height: 176)
                    .padding(10)
                    .background(Color.white, in: RoundedRectangle(cornerRadius: 10))
                    .overlay(RoundedRectangle(cornerRadius: 10).strokeBorder(Color.black.opacity(0.12), lineWidth: 1))
                    .accessibilityLabel("WhatsApp pairing QR code for \(account.label)")
            } else {
                VStack(spacing: 8) {
                    ProgressView()
                    Text("Waiting for QR code…").font(.caption).foregroundStyle(.secondary)
                }
                .frame(width: 196, height: 196)
                .background(AppColor.panel, in: RoundedRectangle(cornerRadius: 10))
            }

            VStack(alignment: .leading, spacing: 6) {
                Text("Scan with WhatsApp").font(.headline)
                Text("1. Open WhatsApp on your phone\n2. Tap Settings → Linked Devices → Link a Device\n3. Point your camera at this QR code")
                    .font(.callout)
                    .foregroundStyle(.secondary)
                    .fixedSize(horizontal: false, vertical: true)
                Text("Refreshes automatically until linked.")
                    .font(.caption)
                    .foregroundStyle(.secondary)
            }
            Spacer()
        }
        .padding(10)
        .background(AppColor.panel.opacity(0.6), in: RoundedRectangle(cornerRadius: 8))
    }

    @ViewBuilder
    private func botGrantRow(account: HerdrWhatsApp.Account, botName: String, disabled: Bool) -> some View {
        let grant = account.grant(for: botName)
        HStack(spacing: 10) {
            Text(botName)
                .font(.callout)
                .frame(minWidth: 110, alignment: .leading)
            Picker("", selection: Binding(
                get: { grant.access },
                set: { newAccess in
                    Task {
                        await performAccountAction(account.id) {
                            try await $0.whatsappSetGrant(
                                accountId: account.id,
                                botName: botName,
                                access: newAccess,
                                allowGroups: newAccess == .none ? false : grant.allowGroups
                            )
                        }
                    }
                }
            )) {
                ForEach(HerdrWhatsApp.Access.allCases) { access in
                    Text(access.title).tag(access)
                }
            }
            .labelsHidden()
            .frame(width: 145)
            .disabled(disabled)

            Toggle(
                "Groups",
                isOn: Binding(
                    get: { grant.allowGroups },
                    set: { allow in
                        Task {
                            await performAccountAction(account.id) {
                                try await $0.whatsappSetGrant(
                                    accountId: account.id,
                                    botName: botName,
                                    access: grant.access,
                                    allowGroups: allow
                                )
                            }
                        }
                    }
                )
            )
            .toggleStyle(.checkbox)
            .disabled(disabled || grant.access == .none)

            Spacer()
        }
    }

    @ViewBuilder
    private func pendingDraftRow(_ draft: HerdrWhatsApp.OutboundDraft) -> some View {
        let busy = busyDraftIDs.contains(draft.id)
        VStack(alignment: .leading, spacing: 6) {
            HStack {
                Text("\(draft.botName) → \(draft.recipientName.isEmpty ? draft.chatJid : draft.recipientName)")
                    .font(.callout.weight(.medium))
                Spacer()
                Text(draft.createdAt.formatted(.relative(presentation: .named)))
                    .font(.caption)
                    .foregroundStyle(.secondary)
            }
            Text(draft.body)
                .font(.callout)
                .textSelection(.enabled)
                .padding(8)
                .frame(maxWidth: .infinity, alignment: .leading)
                .background(AppColor.panel, in: RoundedRectangle(cornerRadius: 6))
            HStack(spacing: 8) {
                Spacer()
                Button("Reject", role: .destructive) {
                    Task { await rejectDraft(draft.id) }
                }
                .disabled(busy)
                Button(busy ? "Sending…" : "Approve & Send") {
                    Task { await approveDraft(draft.id) }
                }
                .buttonStyle(.appleProminent)
                .disabled(busy)
            }
        }
        .padding(10)
        .background(AppColor.panel.opacity(0.45), in: RoundedRectangle(cornerRadius: 8))
    }

    @ViewBuilder
    private func statusPill(_ account: HerdrWhatsApp.Account) -> some View {
        let color: Color = switch account.status {
        case "connected": .green
        case "pairing": .blue
        case "reconnecting": .orange
        default: .secondary
        }
        HStack(spacing: 5) {
            Circle().fill(color).frame(width: 7, height: 7)
            Text(account.statusLabel).font(.caption.weight(.medium))
        }
        .padding(.horizontal, 8)
        .padding(.vertical, 3)
        .background(color.opacity(0.14), in: Capsule())
    }

    private func mergedBotNames(listing: HerdrWhatsApp.AccountsListing, account: HerdrWhatsApp.Account) -> [String] {
        var seen: Set<String> = []
        var names: [String] = []
        for candidate in listing.bots + store.bots.map(\.name) + account.grants.map(\.botName) {
            let trimmed = candidate.trimmingCharacters(in: .whitespacesAndNewlines)
            guard !trimmed.isEmpty else { continue }
            let key = trimmed.lowercased()
            if seen.insert(key).inserted {
                names.append(trimmed)
            }
        }
        return names.sorted { $0.localizedCaseInsensitiveCompare($1) == .orderedAscending }
    }

    private func refresh() async {
        do {
            let listing = try await store.herdrClient(for: server).whatsappAccounts()
            guard !Task.isCancelled else { return }
            state = .loaded(listing)
        } catch {
            guard !Task.isCancelled else { return }
            if case .http(404, _)? = error as? HerdrClient.Failure {
                state = .unsupported
            } else {
                state = .failed(error.localizedDescription)
            }
        }
    }

    private func pollWhilePairing() async {
        while !Task.isCancelled {
            try? await Task.sleep(for: .seconds(2))
            guard !Task.isCancelled else { return }
            if case .loaded(let listing) = state,
               listing.accounts.contains(where: { $0.isPairing || $0.isReconnecting })
            {
                await refresh()
            }
        }
    }

    private func createAccount() async {
        guard !creating else { return }
        creating = true
        actionError = nil
        defer { creating = false }
        let label = newAccountLabel.trimmingCharacters(in: .whitespacesAndNewlines)
        do {
            _ = try await store.herdrClient(for: server).whatsappCreateAccount(label: label.isEmpty ? "Personal" : label)
            await refresh()
        } catch {
            actionError = error.localizedDescription
        }
    }

    private func performAccountAction(_ accountID: String, _ work: (HerdrClient) async throws -> HerdrWhatsApp.Account) async {
        guard !busyAccountIDs.contains(accountID) else { return }
        busyAccountIDs.insert(accountID)
        actionError = nil
        defer { busyAccountIDs.remove(accountID) }
        do {
            let client = try store.herdrClient(for: server)
            _ = try await work(client)
            await refresh()
        } catch {
            actionError = error.localizedDescription
        }
    }

    private func approveDraft(_ draftID: String) async {
        guard !busyDraftIDs.contains(draftID) else { return }
        busyDraftIDs.insert(draftID)
        actionError = nil
        defer { busyDraftIDs.remove(draftID) }
        do {
            _ = try await store.herdrClient(for: server).whatsappApproveDraft(draftId: draftID)
            await refresh()
        } catch {
            actionError = error.localizedDescription
            await refresh()
        }
    }

    private func rejectDraft(_ draftID: String) async {
        guard !busyDraftIDs.contains(draftID) else { return }
        busyDraftIDs.insert(draftID)
        actionError = nil
        defer { busyDraftIDs.remove(draftID) }
        do {
            _ = try await store.herdrClient(for: server).whatsappRejectDraft(draftId: draftID)
            await refresh()
        } catch {
            actionError = error.localizedDescription
            await refresh()
        }
    }
}
