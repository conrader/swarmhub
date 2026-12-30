import SwarmHubUI
import SwiftUI

struct FleetTodosView: View {
    @EnvironmentObject private var store: AppStore
    @State private var loading = false
    @State private var loadedOnce = false
    private var unsupportedServers: Set<String> {
        store.fleetTodosUnsupported.intersection(servers.map(\.id))
    }

    private var serverErrors: [String: String] {
        store.fleetTodosErrors.filter { entry in servers.contains { $0.id == entry.key } }
    }
    @State private var updatingTodos: Set<String> = []
    @State private var actionError: String?
    @State private var query = ""
    @State private var showsWaiting = false

    private struct ScopedItem<Item: Identifiable & Sendable>: Identifiable, Sendable {
        let server: HerdrServer
        let item: Item
        var id: String { "\(server.id):\(item.id)" }
    }

    private var servers: [HerdrServer] { store.herdrServers }

    private var botTodos: [ScopedItem<FleetBotTodo>] {
        servers.flatMap { server in
            let todos = store.fleetTodosByServer[server.id]?.trackedTodos ?? []
            return AppStore.sortedBotTodos(todos.filter(\.isOpen)).map { ScopedItem(server: server, item: $0) }
        }
    }

    private var todoLookupByServer: [String: [Int: FleetBotTodo]] {
        Dictionary(uniqueKeysWithValues: servers.map { server in
            let todos = store.fleetTodosByServer[server.id]?.trackedTodos ?? []
            return (server.id, Dictionary(todos.map { ($0.id, $0) }, uniquingKeysWith: { first, _ in first }))
        })
    }

    var body: some View {
        AppFrame(title: L10n.tr("Todos"), subtitle: L10n.tr("Open todos across your fleet"), symbol: "checklist") {
            FrameRefreshButton(busy: loading) { Task { await refresh() } }
                .accessibilityIdentifier("todos.refresh")
        } bar: {
            FrameSearchField(prompt: L10n.tr("Search todos"), text: $query).frame(maxWidth: 320)
        } content: {
            content
        }
        .accessibilityElement(children: .contain)
        .accessibilityIdentifier("workspace.todos")
        .task {
            guard store.launchWorkEnabled else { return }
            while !Task.isCancelled {
                await refresh()
                try? await Task.sleep(for: .seconds(15))
            }
        }
    }

    @ViewBuilder private var content: some View {
        let all = botTodos
        let todos = Self.matching(query, in: all) { [$0.item.title, $0.item.botName] }
        if servers.isEmpty {
            emptyState(
                symbol: "server.rack",
                title: "No workspace server configured",
                detail: "Connect a workspace server to view todos across your bots."
            )
        } else if !loadedOnce && loading && all.isEmpty {
            FrameStateView(kind: .loading, title: "Loading fleet todos…")
        } else if unsupportedServers.count == servers.count && all.isEmpty {
            emptyState(
                symbol: "arrow.up.circle",
                title: "Fleet Todos not available on this workspace yet",
                detail: "Update your workspace server to enable GET /api/fleet/todos."
            )
        } else if todos.isEmpty, !all.isEmpty {
            FrameStateView(kind: .empty, symbol: "magnifyingglass", title: L10n.tr("No results"),
                           detail: L10n.tr("Nothing matches “%@”.", query),
                           actionTitle: L10n.tr("Clear search")) { query = "" }
        } else {
            ScrollView {
                VStack(alignment: .leading, spacing: 14) {
                    if let actionError {
                        FrameNotice(tone: .failure, text: actionError)
                    }
                    if !serverErrors.isEmpty {
                        ForEach(servers.filter { serverErrors[$0.id] != nil }) { server in
                            if let message = serverErrors[server.id] {
                                FrameNotice(
                                    tone: .caution,
                                    text: "\(server.name): \(message)"
                                )
                            }
                        }
                    }
                    if !unsupportedServers.isEmpty && unsupportedServers.count < servers.count {
                        let names = servers.filter { unsupportedServers.contains($0.id) }.map(\.name).joined(separator: ", ")
                        FrameNotice(
                            tone: .info,
                            text: "Older workspace server without Fleet Todos: \(names)."
                        )
                    }

                    if todos.isEmpty {
                        if !serverErrors.isEmpty {
                            emptyState(
                                symbol: "exclamationmark.triangle",
                                title: "Could not load all todos",
                                detail: "One or more workspace servers could not be reached. Refresh to try again."
                            )
                            .padding(.top, 44)
                        } else if !loadedOnce {
                            emptyState(
                                symbol: "arrow.clockwise",
                                title: "Todos not loaded yet",
                                detail: "Refresh to check for open todos across your fleet."
                            )
                            .padding(.top, 44)
                        } else if !unsupportedServers.isEmpty {
                            emptyState(
                                symbol: "info.circle",
                                title: "No open todos from supported servers",
                                detail: "Connected servers with Fleet Todos have no open todos."
                            )
                            .padding(.top, 44)
                        } else {
                            emptyState(
                                symbol: "checkmark.circle",
                                title: "All caught up",
                                detail: "No open todos across your fleet."
                            )
                            .padding(.top, 44)
                        }
                    } else {
                        let lookup = todoLookupByServer
                        let sections = FleetTodoGrouping.group(todos.filter(\.item.isActionable)) { $0.item }
                        // Sorted by next check within a server, and here across all of them.
                        let waiting = todos.filter(\.item.isWaiting).sorted { $0.item.nextCheckMs < $1.item.nextCheckMs }
                        ForEach(sections) { section in
                            sectionHeader(section.statusLabel, count: section.items.count, symbol: section.symbolName)
                            ForEach(section.items) { scoped in
                                let parent = scoped.item.parentID.flatMap { lookup[scoped.server.id]?[$0] }
                                botTodoRow(scoped, parent: parent)
                            }
                        }
                        if let first = waiting.first?.item {
                            // A search shows what it found, also when the section is folded.
                            DisclosureGroup(isExpanded: Binding(
                                get: { showsWaiting || !query.isEmpty }, set: { showsWaiting = $0 }
                            )) {
                                LazyVStack(alignment: .leading, spacing: 14) {
                                    ForEach(waiting) { scoped in
                                        botTodoRow(scoped, parent: scoped.item.parentID.flatMap { lookup[scoped.server.id]?[$0] })
                                    }
                                }
                                .padding(.top, 10)
                            } label: {
                                sectionHeader(first.statusLabel, count: waiting.count, symbol: first.symbolName)
                            }
                            .accessibilityIdentifier("todos.waiting")
                        }
                    }
                }
                .frame(maxWidth: FrameMetrics.placeWidth, alignment: .leading)
                .padding(FrameMetrics.contentPadding)
                .frame(maxWidth: .infinity)
            }
        }
    }

    /// A failure looks as in every other place; a list with nothing in it as on the iPhone.
    @ViewBuilder private func emptyState(symbol: String, title: String, detail: String) -> some View {
        if symbol == "exclamationmark.triangle" {
            FrameStateView(kind: .failed, title: title, detail: detail)
        } else {
            SharedEmptyTodosView(symbol: symbol, title: title, detail: detail).frame(maxWidth: .infinity, maxHeight: .infinity)
        }
    }

    /// Every word typed is somewhere in one of the item's texts, whatever its case or accents.
    static func matching<Item>(_ query: String, in items: [Item], texts: (Item) -> [String]) -> [Item] {
        let words = query.split(whereSeparator: \.isWhitespace).map(String.init)
        guard !words.isEmpty else { return items }
        return items.filter { item in
            let texts = texts(item)
            return words.allSatisfy { word in texts.contains { $0.localizedStandardContains(word) } }
        }
    }

    private func sectionHeader(_ title: String, count: Int, symbol: String) -> some View {
        SharedTodoSectionHeader(title: title, count: count, symbol: symbol)
            .padding(.top, 4)
    }

    private func botTodoRow(_ scoped: ScopedItem<FleetBotTodo>, parent: FleetBotTodo?) -> some View {
        SharedTodoRowView(
            todo: scoped.item,
            parent: parent,
            rowIdentifier: "todos.botTodo.\(scoped.id)",
            updating: updatingTodos.contains(scoped.id),
            highlightAllStatuses: false,
            showETA: true,
            showFailedDetail: false,
            onReopen: {
                Task { await transitionTodo(scoped, to: "in_progress") }
            },
            onContinue: {
                Task { await transitionTodo(scoped, to: "in_progress") }
            },
            onDismiss: {
                Task { await transitionTodo(scoped, to: "dismissed") }
            }
        )
        .padding(10)
        .background(AppColor.raised, in: RoundedRectangle(cornerRadius: FrameMetrics.cardCorner, style: .continuous))
    }

    private func transitionTodo(_ scoped: ScopedItem<FleetBotTodo>, to status: String) async {
        guard updatingTodos.insert(scoped.id).inserted else { return }
        actionError = nil
        defer { updatingTodos.remove(scoped.id) }
        do {
            try await store.updateTodo(scoped.item, status: status, on: scoped.server)
        } catch {
            actionError = error.localizedDescription
        }
    }

    private func refresh() async {
        guard !servers.isEmpty else { loadedOnce = true; return }
        loading = true
        defer { loading = false; loadedOnce = true }

        for server in servers {
            guard !Task.isCancelled else { return }
            _ = await store.refreshFleetTodos(for: server)
        }
    }
}
