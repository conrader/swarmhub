import SwiftUI

struct VaultSessionSection: View {
    let store: AppStore
    let bot: Bot
    let server: HerdrServer
    @Environment(\.pooledHostActiveBox) private var host
    @State private var status = VaultSessionStatus.checking
    @State private var refresh = 0

    private struct Check: Equatable {
        let active: Bool
        let session: HerdrClient.AgentRef?
        let refresh: Int
    }

    var body: some View {
        let box = store.herdrPolling.botBox(for: bot.id)
        let _ = box.presenceRevision
        let _ = box.helpersRevision
        let check = Check(active: host?.isActive ?? true, session: store.herdrPresence(for: bot)?.session, refresh: refresh)
        let shown: VaultSessionStatus = box.recoveringVaultSession ? .recovering
            : status.canRecover && store.vaultSessionBusy(bot) ? .busy : status
        VaultSessionCard(status: shown, refresh: {
            status = .checking
            refresh += 1
        }, recover: {
            guard case let .stale(core, target) = shown else { return }
            status = .recovering
            Task {
                do {
                    try await store.recoverVaultSession(for: bot, server: server, core: core, target: target)
                    status = .recovered
                } catch { status = .failed }
            }
        })
        .task(id: check) {
            guard check.active, !box.recoveringVaultSession else {
                status = .unavailable
                return
            }
            guard store.launchWorkEnabled else { status = .unavailable; return }
            status = .checking
            let result = await store.vaultSessionStatus(for: bot, server: server)
            guard !Task.isCancelled, !box.recoveringVaultSession else { return }
            status = result
        }
    }
}

struct VaultSessionCard: View {
    let status: VaultSessionStatus
    let refresh: () -> Void
    let recover: () -> Void

    var body: some View {
        VStack(alignment: .leading, spacing: 7) {
            HStack {
                Text("Vault session").font(.headline)
                Spacer(minLength: 4)
                Button(status == .unavailable || status == .failed ? "Retry" : "Refresh", action: refresh)
                    .disabled(status == .checking || status == .recovering)
                    .accessibilityIdentifier("inspector.vault.refresh")
            }
            Text(status.detail).font(.callout).foregroundStyle(.secondary)
                .fixedSize(horizontal: false, vertical: true)
            Button("Recover Vault session", action: recover)
                .disabled(!status.canRecover)
                .accessibilityIdentifier("inspector.vault.recover")
        }
        .controlSize(.small)
        .inspectorCard()
    }
}
