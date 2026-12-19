import SwiftUI

/// Fleet-wide Todos tab: open tracked todos grouped by status (`Failed` → `In review` → `In progress` → `Queued`),
/// matching macOS `FleetTodosView`.
struct FleetTodosView: View {
    let connection: UUID
    var isActive = true
    let openBot: (String) -> Void

    @Environment(MobileStore.self) private var store
    @State private var approvingTodoIDs: Set<Int> = []

    private var snapshot: FleetTodosSnapshot { store.fleetTodos }

    private var openTodos: [FleetBotTodo] { snapshot.openTrackedTodos }

    private var todoLookup: [Int: FleetBotTodo] {
        Dictionary(snapshot.trackedTodos.map { ($0.id, $0) }, uniquingKeysWith: { first, _ in first })
    }

    private func approve(_ todo: FleetBotTodo) {
        guard approvingTodoIDs.insert(todo.id).inserted else { return }
        Task {
            await store.updateTodo(todo, status: "done", in: connection)
            approvingTodoIDs.remove(todo.id)
        }
    }

    var body: some View {
        let todos = openTodos
        let lookup = todoLookup
        let grouped = Dictionary(grouping: todos, by: \.priorityRank)

        NavigationStack {
            List {
                if let problem = store.fleetTodosProblem {
                    Section {
                        Label(problem, systemImage: "exclamationmark.triangle")
                            .font(.footnote)
                            .foregroundStyle(.orange)
                    }
                }

                ForEach(grouped.keys.sorted(), id: \.self) { rank in
                    if let rows = grouped[rank], let first = rows.first {
                        Section {
                            ForEach(rows) { todo in
                                let parent = todo.parentID.flatMap { lookup[$0] }
                                BotTodoRow(
                                    todo: todo,
                                    parent: parent,
                                    approving: approvingTodoIDs.contains(todo.id),
                                    onOpenBot: { openBot(todo.botID) },
                                    onApprove: { approve(todo) }
                                )
                            }
                        } header: {
                            HStack(spacing: 6) {
                                Image(systemName: first.symbolName)
                                    .accessibilityHidden(true)
                                Text(first.statusLabel)
                                Text("\(rows.count)")
                                    .monospacedDigit()
                                    .foregroundStyle(.secondary)
                            }
                            .accessibilityElement(children: .combine)
                            .accessibilityAddTraits(.isHeader)
                        }
                    }
                }
            }
            .listStyle(.insetGrouped)
            .overlay {
                if todos.isEmpty && store.fleetTodosProblem == nil {
                    EmptyDestination(
                        title: "All caught up",
                        symbol: "checklist",
                        description: "No open todos across your fleet."
                    )
                }
            }
            .refreshable { await store.refreshFleetTodos(in: connection) }
            .navigationTitle("Todos")
            .task(id: isActive) {
                guard isActive else { return }
                while !Task.isCancelled {
                    await store.refreshFleetTodos(in: connection)
                    try? await Task.sleep(for: .seconds(15))
                }
            }
        }
    }
}

private struct BotTodoRow: View {
    let todo: FleetBotTodo
    let parent: FleetBotTodo?
    let approving: Bool
    let onOpenBot: () -> Void
    let onApprove: () -> Void

    private var displayTitle: String {
        parent.map { "\($0.title) · \(todo.title)" } ?? todo.title
    }

    private var iconColor: Color {
        if todo.isBlocked { return .secondary }
        if todo.isFailed { return .red }
        if todo.isApprovalGate { return .orange }
        if todo.isInProgress { return .accentColor }
        return .secondary
    }

    var body: some View {
        let rowID = "todos.botTodo.\(todo.id)"
        HStack(alignment: .top, spacing: 10) {
            Image(systemName: todo.isBlocked ? "lock.fill" : todo.symbolName)
                .font(.body)
                .foregroundStyle(iconColor)
                .frame(width: 20, alignment: .center)
                .padding(.top, 2)
                .accessibilityHidden(true)

            Button(action: onOpenBot) {
                VStack(alignment: .leading, spacing: 4) {
                    Text(verbatim: displayTitle)
                        .font(.subheadline.weight(.medium))
                        .foregroundStyle(.primary)
                        .frame(maxWidth: .infinity, alignment: .leading)
                        .accessibilityLabel("\(displayTitle), \(todo.statusLabel)")

                    HStack(spacing: 6) {
                        Text(verbatim: todo.botName)
                            .font(.caption)
                            .foregroundStyle(.secondary)
                        if todo.isQueued, let eta = todo.eta?.trimmingCharacters(in: .whitespacesAndNewlines), !eta.isEmpty {
                            Text("·")
                                .font(.caption)
                                .foregroundStyle(.tertiary)
                            Text("ETA \(eta)")
                                .font(.caption)
                                .foregroundStyle(.secondary)
                        }
                    }

                    if todo.isBlocked {
                        let references = todo.blockedBy.map { "#todo-\($0)" }.joined(separator: ", ")
                        Text("Blocked · After \(references)")
                            .font(.caption2.weight(.semibold))
                            .foregroundStyle(.secondary)
                            .padding(.horizontal, 7)
                            .padding(.vertical, 2)
                            .background(Color.secondary.opacity(0.14), in: Capsule())
                            .lineLimit(1)
                            .accessibilityIdentifier("\(rowID).blocked")
                    }

                    if (todo.isApprovalGate || todo.isFailed), let detail = todo.detail, !detail.isEmpty {
                        Text(verbatim: detail)
                            .font(.caption)
                            .foregroundStyle(.secondary)
                            .lineLimit(3)
                    }
                }
                .contentShape(Rectangle())
            }
            .buttonStyle(.plain)

            if todo.isApprovalGate {
                Button("Approve", systemImage: "checkmark", action: onApprove)
                    .buttonStyle(.bordered)
                    .controlSize(.small)
                    .tint(.orange)
                    .disabled(approving)
                    .accessibilityLabel("Approve \(displayTitle)")
                    .accessibilityIdentifier("\(rowID).approve")
            }
        }
        .padding(.vertical, 2)
        .accessibilityElement(children: .contain)
        .accessibilityIdentifier(rowID)
    }
}
