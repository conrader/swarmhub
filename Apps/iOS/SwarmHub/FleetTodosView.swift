import SwarmHubUI
import SwiftUI

/// Fleet-wide Todos tab: open tracked todos grouped by status (`Failed` → `In review` → `In progress` → `Queued`),
/// then the ones that wait, folded; matching macOS `FleetTodosView`.
struct FleetTodosView: View {
    let connection: UUID
    var isActive = true
    let openBot: (String) -> Void

    @Environment(MobileStore.self) private var store
    @State private var updatingTodoIDs: Set<Int> = []
    @State private var showsWaiting = false

    private var snapshot: FleetTodosSnapshot { store.fleetTodos }

    private var openTodos: [FleetBotTodo] { snapshot.openTrackedTodos }

    private var todoLookup: [Int: FleetBotTodo] { snapshot.todoLookup }

    private func transition(_ todo: FleetBotTodo, to status: String) {
        guard updatingTodoIDs.insert(todo.id).inserted else { return }
        Task {
            await store.updateTodo(todo, status: status, in: connection)
            updatingTodoIDs.remove(todo.id)
        }
    }

    private func row(_ todo: FleetBotTodo, lookup: [Int: FleetBotTodo]) -> some View {
        SharedTodoRowView(
            todo: todo,
            parent: todo.parentID.flatMap { lookup[$0] },
            rowIdentifier: "todos.botTodo.\(todo.id)",
            updating: updatingTodoIDs.contains(todo.id),
            highlightAllStatuses: true,
            showETA: true,
            showFailedDetail: true,
            onTap: { openBot(todo.botID) },
            onReopen: { transition(todo, to: "in_progress") },
            onContinue: { transition(todo, to: "in_progress") },
            onDismiss: { transition(todo, to: "dismissed") }
        )
        .padding(.vertical, 2)
    }

    var body: some View {
        let todos = openTodos
        let lookup = todoLookup
        let sections = snapshot.groupedOpenSections()
        let waiting = snapshot.waitingTodos

        NavigationStack {
            List {
                if let problem = store.fleetTodosProblem {
                    Section {
                        Label(problem, systemImage: "exclamationmark.triangle")
                            .font(.footnote)
                            .foregroundStyle(.orange)
                    }
                }

                ForEach(sections) { section in
                    Section {
                        ForEach(section.items) { row($0, lookup: lookup) }
                    } header: {
                        SharedTodoSectionHeader(
                            title: section.statusLabel,
                            count: section.items.count,
                            symbol: section.symbolName,
                            listSectionStyle: true
                        )
                    }
                }

                if let first = waiting.first {
                    Section {
                        DisclosureGroup(isExpanded: $showsWaiting) {
                            ForEach(waiting) { row($0, lookup: lookup) }
                        } label: {
                            SharedTodoSectionHeader(
                                title: first.statusLabel,
                                count: waiting.count,
                                symbol: first.symbolName,
                                listSectionStyle: true
                            )
                        }
                        .accessibilityIdentifier("todos.waiting")
                    }
                }
            }
            .listStyle(.insetGrouped)
            .overlay {
                if todos.isEmpty && store.fleetTodosProblem == nil {
                    SharedEmptyTodosView(
                        symbol: "checklist",
                        title: "All caught up",
                        detail: "No open todos across your fleet."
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
