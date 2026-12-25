import SwarmHubCore
import SwarmHubUI
import SwiftUI

/// Fleet-wide read-only Message board tab matching macOS `FleetMessageBoardView`.
/// Refreshes only while the tab is visible and active; performs zero work while hidden.
struct FleetMessageBoardView: View {
    let connection: UUID
    var isActive = true

    @Environment(MobileStore.self) private var store
    @State private var selectedEntry: FleetBoardEntry?

    private var entries: [FleetBoardEntry] {
        FleetBoardEntry.sorted(store.fleetBoard.entries)
    }

    private var effectiveNowMs: Int64 {
        let localNow = Int64(Date().timeIntervalSince1970 * 1_000)
        return max(store.fleetBoard.generatedMs, localNow)
    }

    private var loadState: SharedMessageBoardLoadState {
        if store.fleetBoardUnsupported { return .unsupported }
        if !store.fleetBoardLoaded && entries.isEmpty { return .loading }
        if let problem = store.fleetBoardProblem, entries.isEmpty {
            return .offline(problem)
        }
        return .ready
    }

    private var notices: [SharedMessageBoardNotice] {
        guard !entries.isEmpty, let problem = store.fleetBoardProblem else { return [] }
        return [
            SharedMessageBoardNotice(
                id: "board.problem",
                symbol: "wifi.exclamationmark",
                tone: .caution,
                text: problem
            )
        ]
    }

    var body: some View {
        NavigationStack {
            SharedMessageBoardListView(
                items: entries,
                entry: { $0 },
                nowMs: effectiveNowMs,
                loadState: loadState,
                notices: notices,
                useCardRows: false,
                onSelect: { entry in
                    selectedEntry = entry
                },
                onRefresh: {
                    Task { await store.refreshFleetBoard(in: connection) }
                }
            )
            .refreshable { await store.refreshFleetBoard(in: connection) }
            .navigationTitle(L10n.tr("Message board"))
            .navigationDestination(item: $selectedEntry) { entry in
                FleetMessageBoardDetailDestination(
                    entry: entry,
                    connection: connection,
                    fallbackNowMs: effectiveNowMs
                )
            }
            .task(id: isActive) {
                guard isActive else { return }
                while !Task.isCancelled {
                    await store.refreshFleetBoard(in: connection)
                    try? await Task.sleep(for: .seconds(15))
                }
            }
        }
    }
}

private struct FleetMessageBoardDetailDestination: View {
    let entry: FleetBoardEntry
    let connection: UUID
    let fallbackNowMs: Int64

    @Environment(MobileStore.self) private var store
    @State private var detailEntry: FleetBoardEntry?
    @State private var historyState: SharedMessageBoardHistoryState = .loading

    var body: some View {
        SharedMessageBoardDetailView(
            entry: detailEntry ?? entry,
            nowMs: max(fallbackNowMs, Int64(Date().timeIntervalSince1970 * 1_000)),
            historyState: historyState
        )
        .navigationTitle(entry.sender.isEmpty ? L10n.tr("Message board") : entry.sender)
        .navigationBarTitleDisplayMode(.inline)
        .task(id: entry.id) {
            await loadDetail()
        }
    }

    private func loadDetail() async {
        historyState = .loading
        do {
            let detail = try await store.fetchFleetBoardEntry(id: entry.id, in: connection)
            guard !Task.isCancelled else { return }
            detailEntry = detail.entry
            historyState = .loaded(detail.history)
        } catch WorkspaceAPI.Failure.http(404, _) {
            guard !Task.isCancelled else { return }
            historyState = .unsupported
        } catch is CancellationError {
            return
        } catch {
            guard !Task.isCancelled else { return }
            historyState = .failed(error.localizedDescription)
        }
    }
}
