import SwarmHubCore
import SwarmHubUI
import SwiftUI

struct FleetMessageBoardView: View {
    @EnvironmentObject private var store: AppStore
    @Environment(\.dismiss) private var dismiss
    @State private var loading = false
    @State private var loadedOnce = false
    @State private var selectedEntry: ScopedEntry?
    @State private var detailEntry: FleetBoardEntry?
    @State private var historyState: SharedMessageBoardHistoryState = .loading

    var initialSelection: ScopedEntry? = nil
    var initialHistoryState: SharedMessageBoardHistoryState? = nil
    var referenceNowMs: Int64? = nil

    struct ScopedEntry: Identifiable, Equatable, Sendable {
        let server: HerdrServer
        let entry: FleetBoardEntry
        var id: String { "\(server.id):\(entry.id)" }
    }

    private var servers: [HerdrServer] { store.herdrServers }

    private var unsupportedServers: Set<String> {
        store.fleetBoardUnsupported.intersection(servers.map(\.id))
    }

    private var serverErrors: [String: String] {
        store.fleetBoardErrors.filter { entry in servers.contains { $0.id == entry.key } }
    }

    private var entries: [ScopedEntry] {
        let all = servers.flatMap { server in
            (store.fleetBoardByServer[server.id]?.entries ?? []).map {
                ScopedEntry(server: server, entry: $0)
            }
        }
        return all.sorted { lhs, rhs in
            if lhs.entry.stateRank != rhs.entry.stateRank {
                return lhs.entry.stateRank < rhs.entry.stateRank
            }
            if lhs.entry.createdMs != rhs.entry.createdMs {
                return lhs.entry.createdMs > rhs.entry.createdMs
            }
            return lhs.entry.id > rhs.entry.id
        }
    }

    private var effectiveNowMs: Int64 {
        if let referenceNowMs { return referenceNowMs }
        let latestGenerated = servers.compactMap { store.fleetBoardByServer[$0.id]?.generatedMs }.max() ?? 0
        let localNow = Int64(Date().timeIntervalSince1970 * 1_000)
        return max(latestGenerated, localNow)
    }

    private var loadState: SharedMessageBoardLoadState {
        if servers.isEmpty { return .noServer }
        if !loadedOnce && loading && entries.isEmpty { return .loading }
        if unsupportedServers.count == servers.count && entries.isEmpty { return .unsupported }
        if !serverErrors.isEmpty && entries.isEmpty {
            let firstMessage = servers.compactMap { serverErrors[$0.id] }.first ?? ""
            return .offline(firstMessage)
        }
        return .ready
    }

    private var notices: [SharedMessageBoardNotice] {
        var result: [SharedMessageBoardNotice] = []
        if !entries.isEmpty {
            for server in servers where serverErrors[server.id] != nil {
                if let message = serverErrors[server.id] {
                    result.append(
                        SharedMessageBoardNotice(
                            id: "err:\(server.id)",
                            symbol: "wifi.exclamationmark",
                            tone: .caution,
                            text: "\(server.name): \(message)"
                        )
                    )
                }
            }
        }
        if !unsupportedServers.isEmpty && unsupportedServers.count < servers.count {
            let names = servers.filter { unsupportedServers.contains($0.id) }.map(\.name).joined(separator: ", ")
            result.append(
                SharedMessageBoardNotice(
                    id: "unsupported:\(names)",
                    symbol: "info.circle",
                    tone: .neutral,
                    text: L10n.tr("Older workspace server without Message board: %@.", names)
                )
            )
        }
        return result
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 0) {
            header
            Divider()
            if let active = selectedEntry ?? initialSelection {
                SharedMessageBoardDetailView(
                    entry: detailEntry ?? active.entry,
                    nowMs: effectiveNowMs,
                    historyState: initialHistoryState ?? historyState
                )
                .task(id: active.id) {
                    guard initialHistoryState == nil else { return }
                    await loadDetail(for: active)
                }
            } else {
                SharedMessageBoardListView(
                    items: entries,
                    entry: \.entry,
                    nowMs: effectiveNowMs,
                    loadState: loadState,
                    notices: notices,
                    useCardRows: true,
                    onSelect: { scoped in
                        detailEntry = scoped.entry
                        historyState = .loading
                        selectedEntry = scoped
                    },
                    onRefresh: {
                        Task { await refresh() }
                    }
                )
            }
        }
        .frame(minWidth: 560, idealWidth: 620, minHeight: 460, idealHeight: 540)
        .background(AppColor.chat)
        .accessibilityElement(children: .contain)
        .accessibilityIdentifier("workspace.messageBoard")
        .task {
            guard store.launchWorkEnabled else { return }
            while !Task.isCancelled {
                await refresh()
                try? await Task.sleep(for: .seconds(15))
            }
        }
    }

    private var header: some View {
        let activeSelection = selectedEntry ?? initialSelection
        return HStack(spacing: 10) {
            if activeSelection != nil {
                Button {
                    selectedEntry = nil
                    detailEntry = nil
                } label: {
                    Label(L10n.tr("Back"), systemImage: "chevron.left")
                }
                .buttonStyle(.appleSecondary)
                .controlSize(.small)
                .disabled(initialSelection != nil && selectedEntry == nil)
                .accessibilityIdentifier("board.back")
            } else {
                Image(systemName: "tray.full")
                    .font(.title3)
                    .foregroundStyle(.tint)
                    .accessibilityHidden(true)
            }

            VStack(alignment: .leading, spacing: 2) {
                Text(L10n.tr("Message board"))
                    .font(.title2.bold())
                    .accessibilityAddTraits(.isHeader)
                Text(L10n.tr("Unrouted messages across your fleet (read-only)"))
                    .font(.caption)
                    .foregroundStyle(.secondary)
            }

            Spacer()

            if loading {
                ProgressView()
                    .controlSize(.small)
                    .padding(.trailing, 2)
            }

            Button {
                Task {
                    if let active = selectedEntry {
                        await loadDetail(for: active)
                    } else {
                        await refresh()
                    }
                }
            } label: {
                Label(L10n.tr("Refresh"), systemImage: "arrow.clockwise")
            }
            .buttonStyle(.appleSecondary)
            .controlSize(.small)
            .disabled(loading)
            .help(L10n.tr("Refresh message board"))
            .accessibilityIdentifier("board.refresh")

            Button(L10n.tr("Done")) { dismiss() }
                .buttonStyle(.appleSecondary)
                .controlSize(.small)
                .keyboardShortcut(.cancelAction)
        }
        .padding(.horizontal, 18)
        .padding(.vertical, 14)
    }

    private func refresh() async {
        guard !servers.isEmpty else { loadedOnce = true; return }
        loading = true
        defer { loading = false; loadedOnce = true }

        for server in servers {
            guard !Task.isCancelled else { return }
            _ = await store.refreshFleetBoard(for: server)
        }
    }

    private func loadDetail(for scoped: ScopedEntry) async {
        historyState = .loading
        do {
            let detail = try await store.fetchFleetBoardEntry(id: scoped.entry.id, on: scoped.server)
            guard !Task.isCancelled, selectedEntry?.id == scoped.id else { return }
            detailEntry = detail.entry
            historyState = .loaded(detail.history)
        } catch HerdrClient.Failure.http(404, _) {
            guard !Task.isCancelled, selectedEntry?.id == scoped.id else { return }
            historyState = .unsupported
        } catch is CancellationError {
            return
        } catch {
            guard !Task.isCancelled, selectedEntry?.id == scoped.id else { return }
            historyState = .failed(error.localizedDescription)
        }
    }
}
