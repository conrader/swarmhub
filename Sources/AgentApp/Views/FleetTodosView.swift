import SwiftUI

enum FleetTodoFilter: String, CaseIterable, Identifiable {
    case all = "All"
    case liveSteps = "Live Steps"
    case promises = "Promises"
    case handoffs = "Hand-offs"
    case goals = "Goals"
    case checkins = "Check-ins"

    var id: String { rawValue }
}

/// Global Fleet Todo view (`GET /api/fleet/todos`) showing live checklists, promises, hand-offs,
/// active goals, and scheduled check-ins across all bots.
struct FleetTodosView: View {
    @EnvironmentObject private var store: AppStore
    @Environment(\.dismiss) private var dismiss
    @Environment(\.timeZone) private var timeZone
    @Environment(\.accessibilityReduceMotion) private var reduceMotion

    @State private var filter: FleetTodoFilter = .all
    @State private var loading = false
    @State private var loadedOnce = false
    private var unsupportedServers: Set<String> {
        store.fleetTodosUnsupported.intersection(servers.map(\.id))
    }

    private var serverErrors: [String: String] {
        store.fleetTodosErrors.filter { entry in servers.contains { $0.id == entry.key } }
    }
    @State private var approvingTodos: Set<String> = []
    @State private var closingPromises: Set<String> = []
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

    private var liveChecklists: [ScopedItem<FleetLiveChecklist>] {
        servers.flatMap { server in
            (store.fleetTodosByServer[server.id]?.liveChecklists ?? [])
                .filter { !$0.steps.isEmpty }
                .map { ScopedItem(server: server, item: $0) }
        }
    }

    private var promises: [ScopedItem<FleetPromiseTodo>] {
        servers.flatMap { server in
            (store.fleetTodosByServer[server.id]?.promises ?? [])
                .map { ScopedItem(server: server, item: $0) }
        }
        .sorted { lhs, rhs in
            if lhs.item.overdue != rhs.item.overdue { return lhs.item.overdue }
            let lDue = lhs.item.dueMs ?? Int64.max
            let rDue = rhs.item.dueMs ?? Int64.max
            if lDue != rDue { return lDue < rDue }
            return lhs.item.createdMs > rhs.item.createdMs
        }
    }

    private var handoffs: [ScopedItem<FleetHandoffTodo>] {
        servers.flatMap { server in
            (store.fleetTodosByServer[server.id]?.handoffs ?? [])
                .map { ScopedItem(server: server, item: $0) }
        }
        .sorted { $0.item.createdMs > $1.item.createdMs }
    }

    private var goals: [ScopedItem<FleetGoalTodo>] {
        servers.flatMap { server in
            (store.fleetTodosByServer[server.id]?.goals ?? [])
                .map { ScopedItem(server: server, item: $0) }
        }
        .sorted { $0.item.updatedMs > $1.item.updatedMs }
    }

    private var checkins: [ScopedItem<FleetCheckinTodo>] {
        servers.flatMap { server in
            (store.fleetTodosByServer[server.id]?.checkins ?? [])
                .map { ScopedItem(server: server, item: $0) }
        }
        .sorted { ($0.item.nextMs ?? Int64.max) < ($1.item.nextMs ?? Int64.max) }
    }

    private var allVisibleEmpty: Bool {
        switch filter {
        case .all:
            botTodos.isEmpty && liveChecklists.isEmpty && promises.isEmpty && handoffs.isEmpty && goals.isEmpty && checkins.isEmpty
        case .liveSteps: liveChecklists.isEmpty
        case .promises: promises.isEmpty
        case .handoffs: handoffs.isEmpty
        case .goals: goals.isEmpty
        case .checkins: checkins.isEmpty
        }
    }

    private func count(for tab: FleetTodoFilter) -> Int {
        switch tab {
        case .all: botTodos.count + liveChecklists.count + promises.count + handoffs.count + goals.count + checkins.count
        case .liveSteps: liveChecklists.count
        case .promises: promises.count
        case .handoffs: handoffs.count
        case .goals: goals.count
        case .checkins: checkins.count
        }
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 0) {
            header
            Divider()
            filterBar
            Divider()
            content
        }
        .frame(minWidth: 560, idealWidth: 620, minHeight: 460, idealHeight: 540)
        .background(AppColor.chat)
        .accessibilityElement(children: .contain)
        .accessibilityIdentifier("workspace.todos")
        .task {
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
                Text("Live checklists, promises, hand-offs, active goals and check-ins across your fleet")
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

    private var filterBar: some View {
        ScrollView(.horizontal, showsIndicators: false) {
            HStack(spacing: 6) {
                ForEach(FleetTodoFilter.allCases) { tab in
                    let selected = filter == tab
                    let total = count(for: tab)
                    Button {
                        filter = tab
                    } label: {
                        HStack(spacing: 5) {
                            Text(tab.rawValue)
                                .font(.callout.weight(selected ? .semibold : .medium))
                            if total > 0 {
                                Text("\(total)")
                                    .font(.caption2.monospacedDigit().weight(.semibold))
                                    .padding(.horizontal, 5)
                                    .padding(.vertical, 1)
                                    .background(
                                        selected ? Color.white.opacity(0.22) : Color.primary.opacity(0.08),
                                        in: Capsule()
                                    )
                            }
                        }
                        .padding(.horizontal, 10)
                        .padding(.vertical, 5)
                        .foregroundStyle(selected ? AppColor.onAccent : Color.primary)
                        .background(
                            selected ? Color.accentColor : AppColor.raised,
                            in: Capsule()
                        )
                        .overlay {
                            Capsule().strokeBorder(selected ? Color.clear : AppColor.separator)
                        }
                    }
                    .buttonStyle(.plain)
                    .accessibilityIdentifier("todos.filter.\(tab.rawValue)")
                }
            }
            .padding(.horizontal, 18)
            .padding(.vertical, 10)
        }
    }

    @ViewBuilder private var content: some View {
        if servers.isEmpty {
            emptyState(
                symbol: "server.rack",
                title: "No workspace server configured",
                detail: "Connect a workspace server to view todos across your bots."
            )
        } else if !loadedOnce && loading && allVisibleEmpty {
            VStack(spacing: 10) {
                ProgressView()
                Text("Loading fleet todos…")
                    .font(.callout)
                    .foregroundStyle(.secondary)
            }
            .frame(maxWidth: .infinity, maxHeight: .infinity)
        } else if unsupportedServers.count == servers.count && allVisibleEmpty {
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

                    if allVisibleEmpty {
                        emptyState(
                            symbol: "checkmark.circle",
                            title: filter == .all ? "All caught up" : "No \(filter.rawValue.lowercased())",
                            detail: filter == .all
                                ? "No open todos, promises, active hand-offs, goals, check-ins or live checklists right now."
                                : "There are no items in \(filter.rawValue) right now."
                        )
                        .padding(.top, 44)
                    } else {
                        if filter == .all, !botTodos.isEmpty {
                            let lookup = todoLookupByServer
                            sectionHeader("Bot Todos", count: botTodos.count, symbol: "checklist")
                            ForEach(botTodos) { scoped in
                                let parent = scoped.item.parentID.flatMap { lookup[scoped.server.id]?[$0] }
                                botTodoRow(scoped, parent: parent)
                            }
                        }
                        if (filter == .all || filter == .liveSteps), !liveChecklists.isEmpty {
                            sectionHeader("Live Steps", count: liveChecklists.count, symbol: "checklist")
                            ForEach(liveChecklists) { scoped in
                                liveChecklistCard(scoped.item, on: scoped.server)
                            }
                        }
                        if (filter == .all || filter == .promises), !promises.isEmpty {
                            sectionHeader("Promises", count: promises.count, symbol: "checkmark.circle")
                            ForEach(promises) { scoped in
                                promiseCard(scoped.item, on: scoped.server)
                            }
                        }
                        if (filter == .all || filter == .handoffs), !handoffs.isEmpty {
                            sectionHeader("Hand-offs", count: handoffs.count, symbol: "arrow.left.arrow.right")
                            ForEach(handoffs) { scoped in
                                handoffCard(scoped.item, on: scoped.server)
                            }
                        }
                        if (filter == .all || filter == .goals), !goals.isEmpty {
                            sectionHeader("Goals", count: goals.count, symbol: "flag")
                            ForEach(goals) { scoped in
                                goalCard(scoped.item, on: scoped.server)
                            }
                        }
                        if (filter == .all || filter == .checkins), !checkins.isEmpty {
                            sectionHeader("Check-ins", count: checkins.count, symbol: "clock")
                            ForEach(checkins) { scoped in
                                checkinCard(scoped.item, on: scoped.server)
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

    private func liveChecklistCard(_ checklist: FleetLiveChecklist, on server: HerdrServer) -> some View {
        let bot = findBot(id: checklist.botID, name: checklist.botName, on: server)
        return VStack(alignment: .leading, spacing: 8) {
            HStack(spacing: 8) {
                botNameButton(name: checklist.botName, bot: bot)
                badge("\(checklist.doneCount)/\(checklist.totalCount)", color: Color.accentColor)
                Spacer(minLength: 4)
                openChatButton(bot: bot)
            }
            VStack(alignment: .leading, spacing: 5) {
                ForEach(Array(checklist.steps.enumerated()), id: \.offset) { _, step in
                    LiveChecklistStepRow(step: step, reduceMotion: reduceMotion)
                }
            }
        }
        .padding(12)
        .background(AppColor.card, in: RoundedRectangle(cornerRadius: 10))
        .overlay { RoundedRectangle(cornerRadius: 10).strokeBorder(AppColor.separator) }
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

    private func promiseCard(_ promise: FleetPromiseTodo, on server: HerdrServer) -> some View {
        let bot = findBot(id: promise.botID, name: promise.botName, on: server)
        let key = "\(server.id):\(promise.id)"
        let isClosing = closingPromises.contains(key)
        return HStack(alignment: .top, spacing: 10) {
            Button {
                Task { await markPromiseDone(promise, on: server) }
            } label: {
                if isClosing {
                    ProgressView()
                        .controlSize(.small)
                        .frame(width: 18, height: 18)
                } else {
                    Image(systemName: "circle")
                        .font(.system(size: 16))
                        .foregroundStyle(promise.overdue ? AppColor.failure : Color.accentColor)
                        .frame(width: 18, height: 18)
                }
            }
            .buttonStyle(.plain)
            .disabled(isClosing)
            .help("Mark promise done")
            .accessibilityLabel("Mark promise done")
            .padding(.top, 1)

            VStack(alignment: .leading, spacing: 5) {
                HStack(spacing: 8) {
                    botNameButton(name: promise.botName, bot: bot)
                    if promise.overdue {
                        badge("Overdue", color: AppColor.failure)
                    }
                    if let due = promise.dueMs {
                        Text("Due \(formatDate(due))")
                            .font(.caption)
                            .foregroundStyle(promise.overdue ? AppColor.failure : .secondary)
                    }
                    Spacer(minLength: 4)
                    Button("Done") {
                        Task { await markPromiseDone(promise, on: server) }
                    }
                    .buttonStyle(.appleSecondary)
                    .controlSize(.small)
                    .disabled(isClosing)
                    openChatButton(bot: bot)
                }
                Text(verbatim: promise.text)
                    .font(.callout)
                    .textSelection(.enabled)
            }
        }
        .padding(12)
        .background(AppColor.card, in: RoundedRectangle(cornerRadius: 10))
        .overlay { RoundedRectangle(cornerRadius: 10).strokeBorder(promise.overdue ? AppColor.failure.opacity(0.45) : AppColor.separator) }
    }

    private func handoffCard(_ handoff: FleetHandoffTodo, on server: HerdrServer) -> some View {
        let senderBot = findBot(id: handoff.senderID, name: handoff.senderName, on: server)
        let receiverBot = findBot(id: handoff.receiverID, name: handoff.receiverName, on: server)
        let targetBot = receiverBot ?? senderBot
        return VStack(alignment: .leading, spacing: 6) {
            HStack(spacing: 6) {
                botNameButton(name: handoff.senderName, bot: senderBot)
                Image(systemName: "arrow.right")
                    .font(.caption2)
                    .foregroundStyle(.secondary)
                    .accessibilityHidden(true)
                botNameButton(name: handoff.receiverName, bot: receiverBot)
                badge(handoff.state.capitalized, color: handoff.state == "accepted" ? AppColor.good : Color.accentColor)
                Spacer(minLength: 4)
                if let deadline = handoff.deadlineMs {
                    Text("Due \(formatDate(deadline))")
                        .font(.caption)
                        .foregroundStyle(.secondary)
                } else if handoff.createdMs > 0 {
                    Text(formatDate(handoff.createdMs))
                        .font(.caption)
                        .foregroundStyle(.secondary)
                }
                openChatButton(bot: targetBot)
            }
            Text(verbatim: handoff.text)
                .font(.callout)
                .textSelection(.enabled)
        }
        .padding(12)
        .background(AppColor.card, in: RoundedRectangle(cornerRadius: 10))
        .overlay { RoundedRectangle(cornerRadius: 10).strokeBorder(AppColor.separator) }
    }

    private func goalCard(_ goal: FleetGoalTodo, on server: HerdrServer) -> some View {
        let bot = findBot(id: goal.botID, name: goal.botName, on: server)
        let isPaused = goal.pause != nil || goal.state.lowercased() == "paused"
        return VStack(alignment: .leading, spacing: 6) {
            HStack(spacing: 8) {
                botNameButton(name: goal.botName, bot: bot)
                badge(isPaused ? "Paused" : goal.state.capitalized, color: isPaused ? AppColor.caution : AppColor.good)
                Spacer(minLength: 4)
                if goal.updatedMs > 0 {
                    Text(formatDate(goal.updatedMs))
                        .font(.caption)
                        .foregroundStyle(.secondary)
                }
                openChatButton(bot: bot)
            }
            Text(verbatim: goal.objective)
                .font(.callout.weight(.medium))
                .textSelection(.enabled)
            if !goal.detail.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
                Text(verbatim: goal.detail)
                    .font(.caption)
                    .foregroundStyle(.secondary)
                    .lineLimit(3)
            }
        }
        .padding(12)
        .background(AppColor.card, in: RoundedRectangle(cornerRadius: 10))
        .overlay { RoundedRectangle(cornerRadius: 10).strokeBorder(AppColor.separator) }
    }

    private func checkinCard(_ checkin: FleetCheckinTodo, on server: HerdrServer) -> some View {
        let bot = findBot(id: checkin.botID, name: checkin.botName, on: server)
        return VStack(alignment: .leading, spacing: 6) {
            HStack(spacing: 8) {
                botNameButton(name: checkin.botName, bot: bot)
                if !checkin.schedule.isEmpty {
                    badge(checkin.schedule, color: .secondary)
                }
                Spacer(minLength: 4)
                if let next = checkin.nextMs {
                    Text("Next \(formatDate(next))")
                        .font(.caption)
                        .foregroundStyle(.secondary)
                }
                openChatButton(bot: bot)
            }
            Text(verbatim: checkin.text)
                .font(.callout)
                .textSelection(.enabled)
        }
        .padding(12)
        .background(AppColor.card, in: RoundedRectangle(cornerRadius: 10))
        .overlay { RoundedRectangle(cornerRadius: 10).strokeBorder(AppColor.separator) }
    }

    @ViewBuilder private func botNameButton(name: String, bot: Bot?) -> some View {
        if let bot {
            Button {
                openChat(bot)
            } label: {
                Text(verbatim: name)
                    .font(.callout.weight(.semibold))
                    .foregroundStyle(.primary)
            }
            .buttonStyle(.plain)
            .help("Open chat with \(bot.name)")
        } else {
            Text(verbatim: name)
                .font(.callout.weight(.semibold))
                .foregroundStyle(.primary)
        }
    }

    @ViewBuilder private func openChatButton(bot: Bot?) -> some View {
        if let bot {
            Button("Open chat") {
                openChat(bot)
            }
            .buttonStyle(.appleSecondary)
            .controlSize(.small)
        }
    }

    private func badge(_ text: String, color: Color) -> some View {
        Text(verbatim: text)
            .font(.caption2.weight(.semibold))
            .foregroundStyle(color)
            .padding(.horizontal, 6)
            .padding(.vertical, 2)
            .background(color.opacity(0.14), in: Capsule())
    }

    private func openChat(_ bot: Bot) {
        store.open(bot)
        dismiss()
    }

    private func findBot(id: String, name: String, on server: HerdrServer) -> Bot? {
        if let uuid = UUID(uuidString: id),
           let exact = store.bots.first(where: { $0.id == uuid && $0.backend == .herdr && store.herdrServer(for: $0) == server }) {
            return exact
        }
        if let uuid = UUID(uuidString: id),
           let byID = store.bots.first(where: { $0.id == uuid }) {
            return byID
        }
        return store.bots.first { $0.name.caseInsensitiveCompare(name) == .orderedSame && $0.backend == .herdr && store.herdrServer(for: $0) == server }
            ?? store.bots.first { $0.name.caseInsensitiveCompare(name) == .orderedSame }
    }

    private func formatDate(_ ms: Int64) -> String {
        Date(timeIntervalSince1970: Double(ms) / 1000)
            .formatted(Date.FormatStyle(date: .abbreviated, time: .shortened, timeZone: timeZone))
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

    private func markPromiseDone(_ promise: FleetPromiseTodo, on server: HerdrServer) async {
        let key = "\(server.id):\(promise.id)"
        guard !closingPromises.contains(key) else { return }
        closingPromises.insert(key)
        actionError = nil
        defer { closingPromises.remove(key) }
        do {
            try await store.closePromise(promise, on: server)
        } catch {
            actionError = error.localizedDescription
        }
    }
}
