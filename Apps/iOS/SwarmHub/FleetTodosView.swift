import SwarmHubUI
import SwiftUI

/// Fleet-wide Todos tab: open tracked todos grouped by status (`Failed` → `In review` → `In progress` → `Queued`),
/// matching macOS `FleetTodosView`.
struct FleetTodosView: View {
    let connection: UUID
    var isActive = true
    let openBot: (String) -> Void

    @Environment(MobileStore.self) private var store
    @State private var updatingTodoIDs: Set<Int> = []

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

    var body: some View {
        let todos = openTodos
        let lookup = todoLookup
        let sections = snapshot.groupedOpenSections()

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
                        ForEach(section.items) { todo in
                            let parent = todo.parentID.flatMap { lookup[$0] }
                            SharedTodoRowView(
                                todo: todo,
                                parent: parent,
                                rowIdentifier: "todos.botTodo.\(todo.id)",
                                updating: updatingTodoIDs.contains(todo.id),
                                highlightAllStatuses: true,
                                showETA: true,
                                showFailedDetail: true,
                                onTap: { openBot(todo.botID) },
                                onReopen: { transition(todo, to: "in_progress") },
                                onDismiss: { transition(todo, to: "dismissed") }
                            )
                            .padding(.vertical, 2)
                        }
                    } header: {
                        SharedTodoSectionHeader(
                            title: section.statusLabel,
                            count: section.items.count,
                            symbol: section.symbolName,
                            listSectionStyle: true
                        )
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
