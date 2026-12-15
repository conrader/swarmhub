import SwiftUI

struct FleetTodosView: View {
    @EnvironmentObject private var store: AppStore
    @Environment(\.dismiss) private var dismiss
    @State private var loading = false
    @State private var loadedOnce = false
    private var unsupportedServers: Set<String> {
        store.fleetTodosUnsupported.intersection(servers.map(\.id))
    }

    private var serverErrors: [String: String] {
        store.fleetTodosErrors.filter { entry in servers.contains { $0.id == entry.key } }
    }
    @State private var approvingTodos: Set<String> = []
    @State private var actionError: String?

    private struct ScopedItem<Item: Identifiable>: Identifiable {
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
        VStack(alignment: .leading, spacing: 0) {
            header
            Divider()
            content
        }
        .frame(minWidth: 560, idealWidth: 620, minHeight: 460, idealHeight: 540)
        .background(AppColor.chat)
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

    private var header: some View {
        HStack(spacing: 10) {
            Image(systemName: "checklist")
                .font(.title3)
                .foregroundStyle(.tint)
                .accessibilityHidden(true)
            VStack(alignment: .leading, spacing: 2) {
                Text("Todos")
                    .font(.title2.bold())
                    .accessibilityAddTraits(.isHeader)
                Text("Open todos across your fleet")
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
                Task { await refresh() }
            } label: {
                Label("Refresh", systemImage: "arrow.clockwise")
            }
            .buttonStyle(.appleSecondary)
            .controlSize(.small)
            .disabled(loading)
            .help("Refresh fleet todos")
            .accessibilityIdentifier("todos.refresh")

            Button("Done") { dismiss() }
                .buttonStyle(.appleSecondary)
                .controlSize(.small)
                .keyboardShortcut(.cancelAction)
        }
        .padding(.horizontal, 18)
        .padding(.vertical, 14)
    }

    @ViewBuilder private var content: some View {
        let todos = botTodos
        if servers.isEmpty {
            emptyState(
                symbol: "server.rack",
                title: "No workspace server configured",
                detail: "Connect a workspace server to view todos across your bots."
            )
        } else if !loadedOnce && loading && todos.isEmpty {
            VStack(spacing: 10) {
                ProgressView()
                Text("Loading fleet todos…")
                    .font(.callout)
                    .foregroundStyle(.secondary)
            }
            .frame(maxWidth: .infinity, maxHeight: .infinity)
        } else if unsupportedServers.count == servers.count && todos.isEmpty {
            emptyState(
                symbol: "arrow.up.circle",
                title: "Fleet Todos not available on this workspace yet",
                detail: "Update your workspace server to enable GET /api/fleet/todos."
            )
        } else {
            ScrollView {
                VStack(alignment: .leading, spacing: 14) {
                    if let actionError {
                        noticeBanner(icon: "exclamationmark.triangle.fill", color: AppColor.failure, text: actionError)
                    }
                    if !serverErrors.isEmpty {
                        ForEach(servers.filter { serverErrors[$0.id] != nil }) { server in
                            if let message = serverErrors[server.id] {
                                noticeBanner(
                                    icon: "wifi.exclamationmark",
                                    color: AppColor.caution,
                                    text: "\(server.name): \(message)"
                                )
                            }
                        }
                    }
                    if !unsupportedServers.isEmpty && unsupportedServers.count < servers.count {
                        let names = servers.filter { unsupportedServers.contains($0.id) }.map(\.name).joined(separator: ", ")
                        noticeBanner(
                            icon: "info.circle",
                            color: .secondary,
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
                        let sections = Dictionary(grouping: todos) { $0.item.priorityRank }
                        ForEach(sections.keys.sorted(), id: \.self) { rank in
                            if let rows = sections[rank], let first = rows.first?.item {
                                sectionHeader(AppStore.todoStatusLabel(first), count: rows.count, symbol: AppStore.todoSymbol(first))
                                ForEach(rows) { scoped in
                                    let parent = scoped.item.parentID.flatMap { lookup[scoped.server.id]?[$0] }
                                    botTodoRow(scoped, parent: parent)
                                }
                            }
                        }
                    }
                }
                .padding(18)
            }
            .frame(maxWidth: .infinity, maxHeight: .infinity)
        }
    }

    private func noticeBanner(icon: String, color: Color, text: String) -> some View {
        HStack(spacing: 8) {
            Image(systemName: icon)
                .foregroundStyle(color)
            Text(text)
                .font(.callout)
                .foregroundStyle(.secondary)
                .frame(maxWidth: .infinity, alignment: .leading)
        }
        .padding(10)
        .background(AppColor.raised, in: RoundedRectangle(cornerRadius: 8))
        .overlay { RoundedRectangle(cornerRadius: 8).strokeBorder(AppColor.separator) }
    }

    private func emptyState(symbol: String, title: String, detail: String) -> some View {
        VStack(spacing: 8) {
            Image(systemName: symbol)
                .font(.system(size: 28))
                .foregroundStyle(.secondary)
            Text(title)
                .font(.headline)
            Text(detail)
                .font(.callout)
                .foregroundStyle(.secondary)
                .multilineTextAlignment(.center)
                .frame(maxWidth: 360)
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity)
        .padding(24)
    }

    private func sectionHeader(_ title: String, count: Int, symbol: String) -> some View {
        HStack(spacing: 6) {
            Image(systemName: symbol)
                .font(.callout.weight(.semibold))
                .foregroundStyle(.secondary)
                .accessibilityHidden(true)
            Text(title)
                .font(.headline)
            Text("\(count)")
                .font(.callout.monospacedDigit())
                .foregroundStyle(.secondary)
        }
        .padding(.top, 4)
        .accessibilityElement(children: .combine)
        .accessibilityAddTraits(.isHeader)
    }

    private func botTodoRow(_ scoped: ScopedItem<FleetBotTodo>, parent: FleetBotTodo?) -> some View {
        let todo = scoped.item
        let title = parent.map { "\($0.title) · \(todo.title)" } ?? todo.title
        let rowID = "todos.botTodo.\(scoped.id)"
        return HStack(alignment: .top, spacing: 8) {
            Image(systemName: todo.isBlocked ? "lock.fill" : AppStore.todoSymbol(todo))
                .foregroundStyle(todo.isApprovalGate ? AppColor.caution : .secondary)
                .accessibilityHidden(true)
            VStack(alignment: .leading, spacing: 4) {
                Text(verbatim: title)
                    .font(.subheadline.weight(.medium))
                    .accessibilityLabel("\(title), \(AppStore.todoStatusLabel(todo))")
                Text(verbatim: todo.botName)
                    .font(.caption)
                    .foregroundStyle(.secondary)
                if todo.isBlocked {
                    let references = todo.blockedBy.map { "#todo-\($0)" }.joined(separator: ", ")
                    Text("Blocked · After \(references)")
                        .font(.caption2.weight(.semibold))
                        .padding(.horizontal, 6)
                        .padding(.vertical, 2)
                        .background(Color.secondary.opacity(0.12), in: Capsule())
                        .lineLimit(1)
                        .help("Blocked. After \(references)")
                        .accessibilityIdentifier("\(rowID).blocked")
                }
                if todo.isApprovalGate, let detail = todo.detail, !detail.isEmpty {
                    Text(verbatim: detail)
                        .font(.caption)
                        .foregroundStyle(.secondary)
                }
            }
            Spacer(minLength: 4)
            if todo.isApprovalGate {
                Button("Approve", systemImage: "checkmark") {
                    Task { await approveTodo(scoped) }
                }
                .controlSize(.small)
                .disabled(approvingTodos.contains(scoped.id))
                .accessibilityLabel("Approve \(title)")
                .accessibilityIdentifier("\(rowID).approve")
            }
        }
        .padding(10)
        .background(AppColor.raised, in: RoundedRectangle(cornerRadius: 8))
        .accessibilityElement(children: .contain)
        .accessibilityIdentifier(rowID)
    }

    private func approveTodo(_ scoped: ScopedItem<FleetBotTodo>) async {
        guard approvingTodos.insert(scoped.id).inserted else { return }
        actionError = nil
        defer { approvingTodos.remove(scoped.id) }
        do {
            try await store.updateTodo(scoped.item, status: "done", on: scoped.server)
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
