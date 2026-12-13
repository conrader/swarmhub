import SwiftUI

/// Compact, scannable right-panel Todos view for a single bot (used in `InfoPanel` for `.todos`).
struct BotTodosPanel: View {
    let bot: Bot

    var body: some View {
        BotStoreAware(bot: bot) { relay in
            InspectorTodosContent(store: relay.store, target: .bot(bot))
        }
    }
}

/// Compact, scannable right-panel Todos view for a group chat (used in `GroupInfoPanel`).
struct GroupTodosPanel: View {
    @ObservedObject var group: GroupChat

    var body: some View {
        StoreAware { relay in
            InspectorTodosContent(store: relay.store, target: .group(group))
        }
    }
}

enum GroupedTodoAction: String, Equatable {
    case start = "Start"
    case forceStart = "Start anyway"
    case markDone = "Mark Done"
    case rename = "Rename todo"
    case dismiss = "Dismiss"

    static func available(for todo: FleetBotTodo, isGroupParent: Bool) -> [Self] {
        guard todo.parsedSource != .helper, !todo.isDismissed,
              isGroupParent || todo.isQueued else { return [] }
        var actions: [Self] = []
        if todo.isQueued {
            actions.append(todo.isReady ? .start : .forceStart)
        }
        if todo.isOpen {
            actions.append(.markDone)
        }
        actions.append(contentsOf: [.rename, .dismiss])
        return actions
    }
}

private struct InspectorTodosContent: View {
    enum Target {
        case bot(Bot)
        case group(GroupChat)

        var conversationID: UUID {
            switch self {
            case .bot(let bot): bot.id
            case .group(let group): group.id
            }
        }

        var scopeLabel: String {
            switch self {
            case .bot: "This bot"
            case .group: "This group"
            }
        }

        var displayName: String {
            switch self {
            case .bot(let bot): bot.name
            case .group(let group): group.name
            }
        }
    }

    struct ScopedChecklist: Identifiable {
        let id: String
        let botID: String
        let botName: String
        let server: HerdrServer?
        let steps: [HerdrTodoStep]
        let isCurrentScope: Bool
    }

    struct ScopedItem<Item: Identifiable>: Identifiable {
        let server: HerdrServer
        let item: Item
        var id: String { "\(server.id):\(item.id)" }
    }

    let store: AppStore
    @Environment(\.pooledHostActiveBox) private var activeBox
    @Environment(\.pooledHostActive) private var hostActive
    @Environment(\.timeZone) private var timeZone
    @Environment(\.accessibilityReduceMotion) private var reduceMotion

    let target: Target

    @State private var loading = false
    @State private var closingPromises: Set<String> = []
    @State private var updatingTodos: Set<String> = []
    @State private var actionError: String?
    @State private var showCompletedToday = false
    @State private var showingQuickAdd = false
    @State private var quickAddParent: ScopedItem<FleetBotTodo>?
    @State private var expandedGroups: Set<String> = []
    @State private var collapsedGroups: Set<String> = []
    @State private var draftTitle = ""
    @State private var draftETA = ""
    @State private var addingTodo = false
    @State private var todoToRename: ScopedItem<FleetBotTodo>?
    @State private var renameTitle = ""

    private var scope: InspectorTodosScope { store.inspectorTodosScope }

    private var targetBots: [Bot] {
        switch target {
        case .bot(let bot): [bot]
        case .group(let group): store.members(of: group)
        }
    }

    private var quickAddTarget: (bot: Bot, server: HerdrServer)? {
        guard let bot = targetBots.first(where: { $0.backend == .herdr }) else { return nil }
        return (bot, store.herdrServer(for: bot))
    }

    private var primaryServers: [HerdrServer] {
        var seen: Set<String> = []
        return targetBots
            .filter { $0.backend == .herdr }
            .map { store.herdrServer(for: $0) }
            .filter { seen.insert($0.id).inserted }
    }

    private var activeServers: [HerdrServer] {
        if scope == .allFleet {
            let all = store.herdrServers
            return all.isEmpty ? primaryServers : all
        }
        return primaryServers
    }

    private var refreshTaskID: String? {
        // PooledHostActiveBox is observable. A hidden inspector should drop
        // its poll and immediately refresh when the same host is revealed.
        guard activeBox?.isActive ?? hostActive else { return nil }
        let serverIDs = activeServers.map { "\($0.id)-\($0.place)-\($0.address)" }.joined(separator: ",")
        return "\(target.conversationID.uuidString):\(scope.rawValue):\(serverIDs)"
    }

    private func matchesTarget(botID: String, botName: String) -> Bool {
        targetBots.contains { store.todoMatchesBot($0, botID: botID, botName: botName) }
    }

    private var scopedBotTodos: [ScopedItem<FleetBotTodo>] {
        let raw = activeServers.flatMap { server in
            (store.fleetTodosByServer[server.id]?.trackedTodos ?? [])
                .filter { todo in
                    scope == .allFleet || targetBots.contains {
                        $0.backend == .herdr && store.herdrServer(for: $0).id == server.id
                            && store.todoMatchesBot($0, botID: todo.botID, botName: todo.botName)
                    }
                }
                .map { ScopedItem(server: server, item: $0) }
        }
        return raw.sorted { lhs, rhs in
            let l = lhs.item
            let r = rhs.item
            if l.priorityRank != r.priorityRank { return l.priorityRank < r.priorityRank }
            if l.isQueued {
                if l.createdMs != r.createdMs { return l.createdMs < r.createdMs }
                return l.id < r.id
            }
            if l.isDone {
                let lDone = l.completedMs ?? l.updatedMs
                let rDone = r.completedMs ?? r.updatedMs
                if lDone != rDone { return lDone > rDone }
                return l.id > r.id
            }
            if l.updatedMs != r.updatedMs { return l.updatedMs > r.updatedMs }
            return l.id > r.id
        }
    }

    private struct TodoGroup: Identifiable {
        let server: HerdrServer
        let node: BotTodoTree.Node
        let tree: BotTodoTree
        var id: String { "\(server.id):\(node.id)" }
    }

    private struct TodoBuckets {
        var groups: [TodoGroup] = []
        var failed: [ScopedItem<FleetBotTodo>] = []
        var inReview: [ScopedItem<FleetBotTodo>] = []
        var inProgress: [ScopedItem<FleetBotTodo>] = []
        var queued: [ScopedItem<FleetBotTodo>] = []
        var done: [ScopedItem<FleetBotTodo>] = []
        let checklists: [ScopedChecklist]
        let promises: [ScopedItem<FleetPromiseTodo>]
        let goals: [ScopedItem<FleetGoalTodo>]
        let visibleCheckins: [ScopedItem<FleetCheckinTodo>]

        var inProgressSectionCount: Int {
            inProgress.count + checklists.reduce(0) { $0 + $1.steps.count } + goals.count
        }
        var queuedSectionCount: Int { queued.count + promises.count }
        var openCount: Int {
            let openSteps = checklists.reduce(0) { sum, list in
                sum + list.steps.filter { !$0.isDone && !$0.isSkipped }.count
            }
            let groupedOpen = groups.reduce(0) { count, group in
                count + ([group.node.todo] + group.node.descendants).filter(\.isOpen).count
            }
            return failed.count + inReview.count + inProgress.count + queued.count + openSteps + promises.count + goals.count + groupedOpen
        }
        var failedCount: Int {
            failed.count + groups.reduce(0) { $0 + $1.node.failedCount + ($1.node.todo.isFailed ? 1 : 0) }
        }
        var hasOpenQueue: Bool {
            !failed.isEmpty || !inReview.isEmpty || !inProgress.isEmpty || !queued.isEmpty
                || !checklists.isEmpty || !promises.isEmpty || !goals.isEmpty || !visibleCheckins.isEmpty || !groups.isEmpty
        }
        var isEmpty: Bool { !hasOpenQueue && done.isEmpty }
    }

    private var checklists: [ScopedChecklist] {
        var result: [ScopedChecklist] = []
        var coveredBotIDs: Set<UUID> = []

        if scope == .currentBot {
            for bot in targetBots {
                let steps = store.effectiveLiveSteps(for: bot)
                guard !steps.isEmpty else { continue }
                coveredBotIDs.insert(bot.id)
                result.append(ScopedChecklist(
                    id: "bot:\(bot.id.uuidString.lowercased())",
                    botID: bot.id.uuidString.lowercased(),
                    botName: bot.name,
                    server: bot.backend == .herdr ? store.herdrServer(for: bot) : nil,
                    steps: steps,
                    isCurrentScope: true
                ))
            }
            return result
        }

        // All fleet: prefer streamed liveSteps for any local bot, then append remaining server checklists.
        let _ = store.herdrPolling.todos.liveStepsRevision
        for bot in store.bots where !bot.isHidden {
            guard let steps = store.liveSteps[bot.id], !steps.isEmpty else { continue }
            coveredBotIDs.insert(bot.id)
            result.append(ScopedChecklist(
                id: "live:\(bot.id.uuidString.lowercased())",
                botID: bot.id.uuidString.lowercased(),
                botName: bot.name,
                server: bot.backend == .herdr ? store.herdrServer(for: bot) : nil,
                steps: steps,
                isCurrentScope: targetBots.contains(where: { $0.id == bot.id })
            ))
        }

        for server in activeServers {
            let serverChecklists = store.fleetTodosByServer[server.id]?.liveChecklists ?? []
            for checklist in serverChecklists where !checklist.steps.isEmpty {
                if let uuid = UUID(uuidString: checklist.botID), coveredBotIDs.contains(uuid) {
                    continue
                }
                result.append(ScopedChecklist(
                    id: "fleet:\(server.id):\(checklist.id)",
                    botID: checklist.botID,
                    botName: checklist.botName,
                    server: server,
                    steps: checklist.steps,
                    isCurrentScope: matchesTarget(botID: checklist.botID, botName: checklist.botName)
                ))
            }
        }
        return result
    }

    private var promises: [ScopedItem<FleetPromiseTodo>] {
        let items = activeServers.flatMap { server in
            (store.fleetTodosByServer[server.id]?.promises ?? [])
                .filter { scope == .allFleet || matchesTarget(botID: $0.botID, botName: $0.botName) }
                .map { ScopedItem(server: server, item: $0) }
        }
        return items.sorted { lhs, rhs in
            if lhs.item.overdue != rhs.item.overdue { return lhs.item.overdue }
            let lDue = lhs.item.dueMs ?? Int64.max
            let rDue = rhs.item.dueMs ?? Int64.max
            if lDue != rDue { return lDue < rDue }
            return lhs.item.createdMs > rhs.item.createdMs
        }
    }

    private var goals: [ScopedItem<FleetGoalTodo>] {
        activeServers.flatMap { server in
            (store.fleetTodosByServer[server.id]?.goals ?? [])
                .filter { scope == .allFleet || matchesTarget(botID: $0.botID, botName: $0.botName) }
                .map { ScopedItem(server: server, item: $0) }
        }
        .sorted { $0.item.updatedMs > $1.item.updatedMs }
    }

    private var checkins: [ScopedItem<FleetCheckinTodo>] {
        activeServers.flatMap { server in
            (store.fleetTodosByServer[server.id]?.checkins ?? [])
                .filter { scope == .allFleet || matchesTarget(botID: $0.botID, botName: $0.botName) }
                .map { ScopedItem(server: server, item: $0) }
        }
        .sorted { ($0.item.nextMs ?? Int64.max) < ($1.item.nextMs ?? Int64.max) }
    }

    private func buildTodoBuckets() -> TodoBuckets {
        var buckets = TodoBuckets(
            checklists: checklists,
            promises: promises,
            goals: goals,
            visibleCheckins: visibleCheckins
        )
        let items = scopedBotTodos
        let standaloneIDs: Set<String>?
        if items.contains(where: { $0.item.parentID != nil }) {
            let byBot = Dictionary(grouping: items) { "\($0.server.id):\($0.item.botID)" }
            var ids: Set<String> = []
            for key in byBot.keys.sorted() {
                guard let items = byBot[key], let server = items.first?.server else { continue }
                let tree = BotTodoTree(items.map(\.item))
                buckets.groups += tree.groups.map { TodoGroup(server: server, node: $0, tree: tree) }
                ids.formUnion(tree.standalone.map { "\(server.id):\($0.id)" })
            }
            standaloneIDs = ids
        } else {
            standaloneIDs = nil
        }
        for item in items where standaloneIDs?.contains(item.id) ?? true {
            if item.item.isFailed { buckets.failed.append(item) }
            else if item.item.isInReview { buckets.inReview.append(item) }
            else if item.item.isInProgress { buckets.inProgress.append(item) }
            else if item.item.isQueued { buckets.queued.append(item) }
            else if item.item.isDone { buckets.done.append(item) }
        }
        return buckets
    }

    /// Fleet-wide actual todo open count (excluding hand-offs) for the empty-state switch link.
    private var fleetActualTodoCount: Int {
        let servers = store.herdrServers.isEmpty ? primaryServers : store.herdrServers
        var coveredBotIDs: Set<UUID> = []
        var total = 0
        for bot in store.bots where !bot.isHidden {
            if let steps = store.liveSteps[bot.id], !steps.isEmpty {
                coveredBotIDs.insert(bot.id)
                total += steps.filter { !$0.isDone && !$0.isSkipped }.count
            }
        }
        for server in servers {
            guard let fleet = store.fleetTodosByServer[server.id] else { continue }
            total += fleet.todos.filter(\.isOpen).count
            for checklist in fleet.liveChecklists where !checklist.steps.isEmpty {
                if let uuid = UUID(uuidString: checklist.botID), coveredBotIDs.contains(uuid) { continue }
                total += checklist.steps.filter { !$0.isDone && !$0.isSkipped }.count
            }
            total += fleet.promises.count + fleet.goals.count
        }
        return total
    }

    /// In single-bot "This bot" scope, `HerdrRoutinesPanel` right below already lists this bot's check-ins
    /// with toggle controls, so avoid duplicating them above Routines. Keep them in "All fleet" and group views.
    private var showsCheckins: Bool {
        if scope == .allFleet { return true }
        if case .group = target { return true }
        return false
    }

    private var visibleCheckins: [ScopedItem<FleetCheckinTodo>] {
        showsCheckins ? checkins : []
    }

    private var showsBotTag: Bool {
        if scope == .allFleet { return true }
        if case .group = target { return true }
        return false
    }

    private var unsupportedNotice: String? {
        guard !activeServers.isEmpty else { return nil }
        let unsupported = activeServers.filter { store.fleetTodosUnsupported.contains($0.id) }
        guard unsupported.count == activeServers.count else { return nil }
        return "Workspace server doesn’t support Fleet Todos yet."
    }

    private var errorNotice: String? {
        for server in activeServers {
            if let message = store.fleetTodosErrors[server.id] {
                return "\(server.name): \(message)"
            }
        }
        return nil
    }

    var body: some View {
        let buckets = buildTodoBuckets()
        LazyVStack(alignment: .leading, spacing: 10) {
            header(buckets: buckets)
            scopePicker

            if showingQuickAdd, quickAddParent == nil, let addTarget = quickAddTarget {
                quickAddCard(botID: addTarget.bot.id.uuidString.lowercased(), name: addTarget.bot.name, server: addTarget.server)
            }

            if let actionError {
                noticeRow(symbol: "exclamationmark.triangle.fill", color: AppColor.failure, text: actionError)
            }
            if let errorNotice {
                noticeRow(symbol: "wifi.exclamationmark", color: AppColor.caution, text: errorNotice)
            }
            if let unsupportedNotice, buckets.isEmpty {
                noticeRow(symbol: "arrow.up.circle", color: .secondary, text: unsupportedNotice)
            }

            if !buckets.hasOpenQueue {
                if errorNotice == nil, unsupportedNotice == nil { emptyState }
            } else {
                if !buckets.groups.isEmpty {
                    GroupAttention(panel: self, groups: buckets.groups)
                }

                // 1. Failed / Needs Attention (sticky until resolved or dismissed)
                if !buckets.failed.isEmpty {
                    sectionHeader(
                        "Failed / Needs Attention",
                        count: buckets.failed.count,
                        symbol: "exclamationmark.triangle.fill",
                        tint: AppColor.failure
                    )
                    ForEach(buckets.failed) { scoped in
                        botTodoCard(scoped.item, on: scoped.server)
                    }
                }

                // 2. In Review (worktree helpers awaiting independent review sign-off)
                if !buckets.inReview.isEmpty {
                    sectionHeader(
                        "In Review",
                        count: buckets.inReview.count,
                        symbol: "checkmark.shield",
                        tint: AppColor.caution
                    )
                    ForEach(buckets.inReview) { scoped in
                        botTodoCard(scoped.item, on: scoped.server)
                    }
                }

                if !buckets.groups.isEmpty {
                    GroupedPlans(panel: self, groups: buckets.groups)
                }

                // 3. In Progress (auto-tracked helpers + active todos + live turn steps + active goals)
                if buckets.inProgressSectionCount > 0 {
                    sectionHeader("In Progress", count: buckets.inProgressSectionCount, symbol: "bolt.circle")
                    ForEach(buckets.inProgress) { scoped in
                        botTodoCard(scoped.item, on: scoped.server)
                    }
                    ForEach(buckets.checklists) { list in
                        liveChecklistCard(list)
                    }
                    ForEach(buckets.goals) { scoped in
                        goalCard(scoped.item, on: scoped.server)
                    }
                }

                // 3. Queued (pending queued todos + open promises)
                if buckets.queuedSectionCount > 0 {
                    sectionHeader("Queued", count: buckets.queuedSectionCount, symbol: "tray.full")
                    ForEach(buckets.queued) { scoped in
                        botTodoCard(scoped.item, on: scoped.server)
                    }
                    ForEach(buckets.promises) { scoped in
                        promiseCard(scoped.item, on: scoped.server)
                    }
                }

                // 4. Scheduled Check-ins (All fleet & group views only)
                if !buckets.visibleCheckins.isEmpty {
                    sectionHeader("Scheduled Check-ins", count: buckets.visibleCheckins.count, symbol: "clock")
                    ForEach(buckets.visibleCheckins) { scoped in
                        checkinCard(scoped.item, on: scoped.server)
                    }
                }
            }

            // 5. Recently Done (24h) — compact collapsed disclosure
            if !buckets.done.isEmpty {
                completedTodaySection(buckets.done)
            }
        }
        .accessibilityElement(children: .contain)
        .accessibilityIdentifier("inspector.todos")
        .alert("Rename todo", isPresented: Binding(
            get: { todoToRename != nil },
            set: { if !$0 { todoToRename = nil } }
        ), presenting: todoToRename) { scoped in
            TextField("Title", text: $renameTitle)
            Button("Save") {
                let title = renameTitle.trimmingCharacters(in: .whitespacesAndNewlines)
                Task { await renameTodo(scoped, title: title) }
            }
            .disabled(renameTitle.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
            Button("Cancel", role: .cancel) {}
        } message: { _ in
            EmptyView()
        }
        .task(id: refreshTaskID) {
            guard store.launchWorkEnabled, activeBox?.isActive ?? hostActive else { return }
            while !Task.isCancelled {
                await refresh()
                try? await Task.sleep(for: .seconds(5))
            }
        }
    }

    private func header(buckets: TodoBuckets) -> some View {
        HStack(spacing: 6) {
            Text("Todos")
                .font(.subheadline.weight(.semibold))
                .accessibilityAddTraits(.isHeader)
            if buckets.failedCount > 0 {
                Text("\(buckets.failedCount) failed")
                    .font(.caption2.monospacedDigit().weight(.semibold))
                    .foregroundStyle(AppColor.failure)
                    .padding(.horizontal, 6)
                    .padding(.vertical, 1)
                    .background(AppColor.failure.opacity(0.14), in: Capsule())
            }
            if buckets.openCount > 0 {
                Text("\(buckets.openCount) open")
                    .font(.caption2.monospacedDigit().weight(.semibold))
                    .foregroundStyle(Color.accentColor)
                    .padding(.horizontal, 6)
                    .padding(.vertical, 1)
                    .background(Color.accentColor.opacity(0.14), in: Capsule())
            }
            Spacer(minLength: 4)
            if quickAddTarget != nil {
                Button {
                    if quickAddParent != nil {
                        quickAddParent = nil
                        draftTitle = ""
                        draftETA = ""
                        showingQuickAdd = true
                    } else {
                        showingQuickAdd.toggle()
                    }
                    if !showingQuickAdd {
                        draftTitle = ""
                        draftETA = ""
                    }
                } label: {
                    HStack(spacing: 3) {
                        Image(systemName: "plus")
                            .font(.caption2.weight(.bold))
                        Text("Add todo")
                            .font(.caption2.weight(.medium))
                    }
                    .foregroundStyle(showingQuickAdd ? Color.accentColor : .secondary)
                    .padding(.horizontal, 6)
                    .frame(height: 20)
                    .background(Color.primary.opacity(0.06), in: RoundedRectangle(cornerRadius: 5))
                    .contentShape(Rectangle())
                }
                .buttonStyle(.plain)
                .help("Add a queued todo (0 LLM tokens)")
                .accessibilityLabel("Add todo")
                .disabled(addingTodo)
                .accessibilityIdentifier("inspector.todos.add")
            }
            if loading {
                ProgressView()
                    .controlSize(.mini)
            }
            Button {
                Task { await refresh() }
            } label: {
                Image(systemName: "arrow.clockwise")
                    .font(.caption.weight(.medium))
                    .frame(width: 22, height: 22)
                    .contentShape(Rectangle())
            }
            .buttonStyle(.plain)
            .foregroundStyle(.secondary)
            .disabled(loading)
            .help("Refresh todos")
            .accessibilityLabel("Refresh todos")
            .accessibilityIdentifier("inspector.todos.refresh")
        }
    }

    private func quickAddCard(botID: String, name: String, server: HerdrServer, parent: FleetBotTodo? = nil) -> some View {
        let trimmedTitle = draftTitle.trimmingCharacters(in: .whitespacesAndNewlines)
        return VStack(alignment: .leading, spacing: 6) {
            if let parent {
                Text(verbatim: "Add a step to \(parent.title)")
                    .font(.caption.weight(.medium))
            }
            TextField("Queue a task for \(name)…", text: $draftTitle)
                .textFieldStyle(.roundedBorder)
                .font(.caption)
                .disabled(addingTodo)
                .onSubmit {
                    guard !trimmedTitle.isEmpty, !addingTodo else { return }
                    Task { await submitQuickAdd(for: botID, parentID: parent?.id, on: server) }
                }
                .accessibilityIdentifier("inspector.todos.add.title")
            HStack(spacing: 6) {
                TextField("ETA (e.g. ~10m)", text: $draftETA)
                    .textFieldStyle(.roundedBorder)
                    .font(.caption2)
                    .frame(maxWidth: 110)
                    .disabled(addingTodo)
                    .onSubmit {
                        guard !trimmedTitle.isEmpty, !addingTodo else { return }
                        Task { await submitQuickAdd(for: botID, parentID: parent?.id, on: server) }
                    }
                    .accessibilityIdentifier("inspector.todos.add.eta")
                Spacer(minLength: 4)
                Button("Cancel") {
                    showingQuickAdd = false
                    quickAddParent = nil
                    draftTitle = ""
                    draftETA = ""
                }
                .buttonStyle(.plain)
                .font(.caption2)
                .foregroundStyle(.secondary)
                .disabled(addingTodo)
                Button {
                    Task { await submitQuickAdd(for: botID, parentID: parent?.id, on: server) }
                } label: {
                    if addingTodo {
                        ProgressView().controlSize(.mini)
                    } else {
                        Text("Queue")
                            .font(.caption2.weight(.semibold))
                    }
                }
                .buttonStyle(.borderedProminent)
                .controlSize(.mini)
                .disabled(trimmedTitle.isEmpty || addingTodo)
                .accessibilityIdentifier("inspector.todos.add.submit")
            }
        }
        .inspectorCard(padding: 8)
    }

    private func completedTodaySection(_ doneTodos: [ScopedItem<FleetBotTodo>]) -> some View {
        DisclosureGroup(isExpanded: $showCompletedToday) {
            VStack(alignment: .leading, spacing: 6) {
                ForEach(doneTodos) { scoped in
                    doneTodoRow(scoped.item, on: scoped.server)
                }
            }
            .padding(.top, 4)
        } label: {
            HStack(spacing: 5) {
                Image(systemName: "checkmark.circle.fill")
                    .font(.caption2)
                    .foregroundStyle(AppColor.good)
                    .accessibilityHidden(true)
                Text("Completed today (\(doneTodos.count))")
                    .font(.caption.weight(.medium))
                    .foregroundStyle(.secondary)
            }
        }
        .accessibilityIdentifier("inspector.todos.completedToday")
    }

    private var scopePicker: some View {
        Picker("Todo scope", selection: Binding(get: { store.inspectorTodosScope }, set: { store.inspectorTodosScope = $0 })) {
            Text(target.scopeLabel).tag(InspectorTodosScope.currentBot)
            Text("All fleet").tag(InspectorTodosScope.allFleet)
        }
        .pickerStyle(.segmented)
        .labelsHidden()
        .controlSize(.small)
        .accessibilityLabel("Todo scope")
        .accessibilityIdentifier("inspector.todos.scope")
    }

    private var emptyState: some View {
        VStack(alignment: .leading, spacing: 4) {
            Text(scope == .currentBot ? "No open todos for \(target.displayName)." : "No open todos across the fleet.")
                .font(.callout)
                .foregroundStyle(.secondary)
            if scope == .currentBot, fleetActualTodoCount > 0 {
                Button("Show all fleet todos (\(fleetActualTodoCount))") {
                    store.inspectorTodosScope = .allFleet
                }
                .buttonStyle(.link)
                .font(.caption)
            }
        }
        .padding(.vertical, 2)
    }

    private func noticeRow(symbol: String, color: Color, text: String) -> some View {
        HStack(alignment: .top, spacing: 6) {
            Image(systemName: symbol)
                .font(.caption)
                .foregroundStyle(color)
                .padding(.top, 1)
            Text(verbatim: text)
                .font(.caption)
                .foregroundStyle(.secondary)
                .fixedSize(horizontal: false, vertical: true)
        }
        .inspectorCard(padding: 8)
    }

    private func sectionHeader(_ title: String, count: Int, symbol: String, tint: Color = .secondary) -> some View {
        HStack(spacing: 5) {
            Image(systemName: symbol)
                .font(.caption2.weight(.semibold))
                .foregroundStyle(tint)
                .accessibilityHidden(true)
            Text(title)
                .font(.caption.weight(.semibold))
                .foregroundStyle(tint)
            Text("\(count)")
                .font(.caption2.monospacedDigit())
                .foregroundStyle(tint == .secondary ? AnyShapeStyle(.tertiary) : AnyShapeStyle(tint.opacity(0.8)))
        }
        .padding(.top, 2)
        .accessibilityElement(children: .combine)
        .accessibilityAddTraits(.isHeader)
    }

    private struct AttentionTodo: Identifiable {
        let scoped: ScopedItem<FleetBotTodo>
        let tree: BotTodoTree
        var id: String { scoped.id }
    }

    private struct GroupAttention: View {
        let panel: InspectorTodosContent
        let groups: [TodoGroup]

        var body: some View { panel.groupAttention(groups) }
    }

    @ViewBuilder private func groupAttention(_ groups: [TodoGroup]) -> some View {
        let attention = groups.flatMap { group in
            ([group.node.todo] + group.node.descendants)
                .filter { $0.isFailed || $0.isApprovalGate }
                .map { AttentionTodo(scoped: ScopedItem(server: group.server, item: $0), tree: group.tree) }
        }
        if !attention.isEmpty {
            sectionHeader("Failed / Needs Approval", count: attention.count,
                          symbol: "exclamationmark.circle", tint: AppColor.caution)
                .accessibilityIdentifier("inspector.todos.groupAttention")
            ForEach(attention.sorted { $0.scoped.item.priorityRank < $1.scoped.item.priorityRank }) { entry in
                botTodoCard(entry.scoped.item, on: entry.scoped.server, tree: entry.tree, inAttention: true)
            }
        }
    }

    private struct GroupedPlans: View {
        let panel: InspectorTodosContent
        let groups: [TodoGroup]

        var body: some View { panel.groupedPlans(groups) }
    }

    @ViewBuilder private func groupedPlans(_ groups: [TodoGroup]) -> some View {
        let firstOpen = Set(groups.filter { $0.node.hasOpenTodos }.prefix(3).map(\.id))
        sectionHeader("Plans / Groups", count: groups.count, symbol: "list.bullet.indent")
            .accessibilityIdentifier("inspector.todos.groups")
        ForEach(groups) { group in
            GroupCard(panel: self, group: group, defaultExpanded: group.node.hasActiveSteps || firstOpen.contains(group.id))
                .inspectorCard(padding: 9)
        }
    }

    private struct GroupCard: View {
        let panel: InspectorTodosContent
        let group: TodoGroup
        let defaultExpanded: Bool

        var body: some View { panel.groupCard(group, defaultExpanded: defaultExpanded) }
    }

    private func groupCard(_ group: TodoGroup, defaultExpanded: Bool) -> some View {
        let node = group.node
        let key = group.id
        let rowID = "inspector.todos.group.\(key)"
        let actions = GroupedTodoAction.available(for: node.todo, isGroupParent: true)
        let isBusy = updatingTodos.contains(key)
        let expanded = Binding(
            get: { expandedGroups.contains(key) || (defaultExpanded && !collapsedGroups.contains(key)) },
            set: { value in
                if value {
                    collapsedGroups.remove(key)
                    expandedGroups.insert(key)
                } else {
                    expandedGroups.remove(key)
                    collapsedGroups.insert(key)
                }
            }
        )
        return VStack(alignment: .leading, spacing: 5) {
            HStack(alignment: .top, spacing: 5) {
                DisclosureGroup(isExpanded: expanded) {
                    VStack(alignment: .leading, spacing: 6) {
                        if node.todo.isInProgress || node.todo.isBlocked || node.todo.isApprovalGate {
                            botTodoCard(node.todo, on: group.server, tree: group.tree)
                        }
                        ForEach(node.children) { child in
                            if child.children.isEmpty {
                                botTodoCard(child.todo, on: group.server, tree: group.tree)
                            } else {
                                GroupCard(panel: self,
                                          group: TodoGroup(server: group.server, node: child, tree: group.tree),
                                          defaultExpanded: child.hasActiveSteps)
                            }
                        }
                    }
                    .padding(.leading, 7)
                    .padding(.top, 5)
                    .overlay(alignment: .leading) {
                        Rectangle().fill(Color.secondary.opacity(0.2)).frame(width: 1)
                            .accessibilityHidden(true)
                    }
                } label: {
                    VStack(alignment: .leading, spacing: 4) {
                        HStack(spacing: 5) {
                            Text(verbatim: "#\(node.todo.id) \(node.todo.title)")
                                .font(.caption.weight(.semibold))
                                .frame(maxWidth: .infinity, alignment: .leading)
                            badge("\(node.doneLeafCount)/\(node.totalLeafCount)", color: Color.accentColor)
                                .accessibilityHidden(true)
                        }
                        if showsBotTag {
                            Text(verbatim: node.todo.botName)
                                .font(.caption2)
                                .foregroundStyle(.secondary)
                        }
                        ProgressView(value: Double(node.doneLeafCount), total: Double(node.totalLeafCount))
                            .progressViewStyle(.linear)
                            .controlSize(.mini)
                            .accessibilityHidden(true)
                    }
                    .accessibilityLabel(showsBotTag ? "\(node.todo.botName), \(node.todo.title)" : node.todo.title)
                    .accessibilityValue("\(node.doneLeafCount) of \(node.totalLeafCount) steps done")
                }
                .accessibilityIdentifier("\(rowID).disclosure")

                inlineActionButton(symbol: "plus", tint: .secondary, help: "Add step",
                                   accessibilityLabel: "Add a step to \(node.todo.title)") {
                    quickAddParent = ScopedItem(server: group.server, item: node.todo)
                    showingQuickAdd = true
                    draftTitle = ""
                    draftETA = ""
                }
                .disabled(addingTodo)
                .accessibilityIdentifier("\(rowID).add")

                if !actions.isEmpty {
                    groupedTodoMenu(actions, todo: node.todo, on: group.server, rowID: rowID, isBusy: isBusy)
                }
            }
            .contextMenu {
                groupedTodoButtons(actions, todo: node.todo, on: group.server, rowID: rowID, isBusy: isBusy)
            }
            if showingQuickAdd, quickAddParent?.id == key {
                quickAddCard(botID: node.todo.botID, name: node.todo.botName, server: group.server, parent: node.todo)
            }
        }
    }

    @ViewBuilder private func botTodoCard(
        _ todo: FleetBotTodo, on server: HerdrServer, tree: BotTodoTree? = nil, inAttention: Bool = false
    ) -> some View {
        let key = "\(server.id):\(todo.id)"
        let rowID = "inspector.todos.\(inAttention ? "attention" : tree == nil ? "flat" : "step").\(key)"
        let isBusy = updatingTodos.contains(key)
        let actions = tree == nil ? [] : GroupedTodoAction.available(for: todo, isGroupParent: false)
        let showBotTag = showsBotTag
        let mention = AppStore.makeTodoMention(
            todo,
            serverID: server.id,
            includeBotName: showBotTag,
            isCurrentBot: matchesTarget(botID: todo.botID, botName: todo.botName)
        )
        let accentColor: Color = switch todo.parsedStatus {
        case .failed: AppColor.failure
        case .inReview: AppColor.caution
        case .inProgress: Color.accentColor
        case .queued: .secondary
        case .done: AppColor.good
        case .dismissed: .secondary
        }

        let card = VStack(alignment: .leading, spacing: 5) {
            HStack(alignment: .top, spacing: 6) {
                todoIcon(todo)
                    .font(.caption)
                    .frame(width: 14, alignment: .center)
                    .padding(.top, 1)
                    .accessibilityHidden(true)

                VStack(alignment: .leading, spacing: 3) {
                    let title = inAttention ? [tree?.breadcrumb(for: todo), todo.title].compactMap { $0 }.joined(separator: " · ") : todo.title
                    Text(verbatim: "#\(todo.id) \(title)")
                        .font(todo.isFailed || todo.isInReview || todo.isInProgress ? .caption.weight(.medium) : .caption)
                        .foregroundStyle(todo.isFailed ? AppColor.failure : (todo.isDone ? .secondary : .primary))
                        .strikethrough(todo.isDone)
                        .accessibilityLabel("\(title), \(AppStore.todoStatusLabel(todo))")
                        .fixedSize(horizontal: false, vertical: true)
                        .frame(maxWidth: .infinity, alignment: .leading)

                    if let detail = todo.detail?.trimmingCharacters(in: .whitespacesAndNewlines), !detail.isEmpty {
                        Text(verbatim: detail)
                            .font(.caption2)
                            .foregroundStyle(
                                todo.isFailed
                                    ? AppColor.failure.opacity(0.9)
                                    : (todo.isInReview ? AppColor.caution : .secondary)
                            )
                            .fixedSize(horizontal: false, vertical: true)
                    }
                }

                HStack(spacing: 3) {
                    if isBusy {
                        ProgressView()
                            .controlSize(.mini)
                            .frame(width: 18, height: 18)
                    } else if todo.isOpen {
                        if todo.isApprovalGate, tree != nil {
                            if !inAttention {
                                todoAction(todo, on: server, rowID: rowID, title: "Approve",
                                           symbol: "checkmark", status: "done", tint: AppColor.good)
                                todoAction(todo, on: server, rowID: rowID, title: "Rework",
                                           symbol: "arrow.uturn.backward", status: "in_progress", tint: AppColor.caution)
                            }
                        } else {
                            if !todo.isInProgress && !todo.isBlocked {
                                todoAction(todo, on: server, rowID: rowID, title: "Start",
                                           symbol: "play", status: "in_progress", tint: .accentColor)
                            }
                            if tree == nil || !todo.isQueued {
                                todoAction(todo, on: server, rowID: rowID, title: "Done",
                                           symbol: "checkmark", status: "done", tint: AppColor.good)
                            }
                            if tree != nil && todo.isInProgress {
                                todoAction(todo, on: server, rowID: rowID, title: "Fail",
                                           symbol: "exclamationmark", status: "failed", tint: AppColor.failure)
                            } else if tree == nil || todo.isFailed {
                                todoAction(todo, on: server, rowID: rowID, title: "Dismiss",
                                           symbol: "xmark", status: "dismissed", tint: .secondary)
                            }
                        }
                    }
                    if !actions.isEmpty {
                        groupedTodoMenu(actions, todo: todo, on: server, rowID: rowID, isBusy: isBusy)
                    }
                    mentionButton(mention)
                        .accessibilityIdentifier("\(rowID).mention")
                }
            }

            if inAttention, todo.isApprovalGate {
                HStack(spacing: 6) {
                    approvalButton(todo, on: server, rowID: rowID, title: "Approve",
                                   symbol: "checkmark", status: "done")
                    approvalButton(todo, on: server, rowID: rowID, title: "Rework",
                                   symbol: "arrow.uturn.backward", status: "in_progress")
                }
                .disabled(isBusy)
            }

            if todo.isBlocked {
                let blockers = tree?.blockerTitles(for: todo) ?? todo.blockedBy.map { "#todo-\($0)" }
                let after = "After: " + blockers.joined(separator: ", ")
                badge(after, color: .secondary)
                    .lineLimit(1)
                    .help(after)
                    .accessibilityLabel("Blocked. \(after)")
                    .accessibilityIdentifier("\(rowID).blocked")
            } else if tree != nil && todo.isReady {
                badge("Ready", color: Color.accentColor)
                    .accessibilityIdentifier("\(rowID).ready")
            }

            HStack(spacing: 5) {
                if showBotTag {
                    botLink(name: todo.botName, bot: findBot(id: todo.botID, name: todo.botName, on: server))
                }
                if let helper = todo.helperName?.trimmingCharacters(in: .whitespacesAndNewlines), !helper.isEmpty {
                    badge(
                        "#helper-\(helper)",
                        color: todo.isFailed ? AppColor.failure : (todo.isInReview ? AppColor.caution : Color.accentColor)
                    )
                } else if todo.parsedSource == .helper {
                    badge("Helper", color: accentColor)
                }
                if let eta = todo.eta?.trimmingCharacters(in: .whitespacesAndNewlines), !eta.isEmpty, todo.isQueued {
                    badge("ETA \(eta)", color: .secondary)
                }
                Spacer(minLength: 2)
                if todo.isInProgress, todo.createdMs > 0 {
                    Text(elapsedLabel(since: todo.createdMs))
                        .font(.caption2.monospacedDigit())
                        .foregroundStyle(.secondary)
                } else if todo.isInReview, todo.updatedMs > 0 {
                    Text(formatDate(todo.updatedMs))
                        .font(.caption2)
                        .foregroundStyle(AppColor.caution.opacity(0.85))
                } else if todo.isFailed, todo.updatedMs > 0 {
                    Text(formatDate(todo.updatedMs))
                        .font(.caption2)
                        .foregroundStyle(AppColor.failure.opacity(0.8))
                }
            }
        }
        .contextMenu {
            if !actions.isEmpty {
                groupedTodoButtons(actions, todo: todo, on: server, rowID: rowID, isBusy: isBusy)
            } else {
                if todo.isBlocked && !todo.isInProgress {
                    Button("Start anyway") {
                        Task { await transitionTodo(todo, to: "in_progress", on: server, force: true) }
                    }
                    .disabled(isBusy)
                    .accessibilityIdentifier("\(rowID).forceStart")
                }
                Button("Rename todo") {
                    renameTitle = todo.title
                    todoToRename = ScopedItem(server: server, item: todo)
                }
                .disabled(isBusy)
            }
        }
        .inspectorCard(padding: tree == nil || inAttention ? 9 : 6)
        .overlay {
            if todo.isFailed {
                RoundedRectangle(cornerRadius: 8)
                    .strokeBorder(AppColor.failure.opacity(0.45), lineWidth: 1)
                    .allowsHitTesting(false)
            } else if todo.isInReview {
                RoundedRectangle(cornerRadius: 8)
                    .strokeBorder(AppColor.caution.opacity(0.35), lineWidth: 1)
                    .allowsHitTesting(false)
            }
        }

        if tree != nil {
            card.accessibilityElement(children: .contain)
                .accessibilityIdentifier(rowID)
        } else {
            card
        }
    }

    private func groupedTodoMenu(
        _ actions: [GroupedTodoAction], todo: FleetBotTodo, on server: HerdrServer,
        rowID: String, isBusy: Bool
    ) -> some View {
        Menu {
            groupedTodoButtons(actions, todo: todo, on: server, rowID: rowID, isBusy: isBusy)
        } label: {
            Image(systemName: "ellipsis")
                .font(.caption)
                .frame(width: 18, height: 18)
        }
        .menuIndicator(.hidden)
        .menuStyle(.borderlessButton)
        .fixedSize()
        .disabled(isBusy)
        .help("Todo actions")
        .accessibilityLabel("Actions for \(todo.title)")
        .accessibilityIdentifier("\(rowID).actions")
    }

    private func groupedTodoButtons(
        _ actions: [GroupedTodoAction], todo: FleetBotTodo, on server: HerdrServer,
        rowID: String, isBusy: Bool
    ) -> some View {
        ForEach(actions, id: \.self) { action in
            Button(action.rawValue, role: action == .dismiss ? .destructive : nil) {
                switch action {
                case .start, .forceStart:
                    Task {
                        await transitionTodo(todo, to: "in_progress", on: server,
                                             force: action == .forceStart ? true : nil)
                    }
                case .markDone:
                    Task { await transitionTodo(todo, to: "done", on: server) }
                case .rename:
                    renameTitle = todo.title
                    todoToRename = ScopedItem(server: server, item: todo)
                case .dismiss:
                    Task { await transitionTodo(todo, to: "dismissed", on: server) }
                }
            }
            .disabled(isBusy)
            .accessibilityIdentifier("\(rowID).\(action == .forceStart ? "forceStart" : action.rawValue)")
        }
    }

    private func todoAction(
        _ todo: FleetBotTodo, on server: HerdrServer, rowID: String, title: String,
        symbol: String, status: String, tint: Color
    ) -> some View {
        inlineActionButton(symbol: symbol, tint: tint, help: title, accessibilityLabel: "\(title) \(todo.title)") {
            Task { await transitionTodo(todo, to: status, on: server) }
        }
        .accessibilityIdentifier("\(rowID).\(title.lowercased())")
    }

    private func approvalButton(
        _ todo: FleetBotTodo, on server: HerdrServer, rowID: String,
        title: String, symbol: String, status: String
    ) -> some View {
        Button(title, systemImage: symbol) {
            Task { await transitionTodo(todo, to: status, on: server) }
        }
        .controlSize(.mini)
        .accessibilityLabel("\(title) \(todo.title)")
        .accessibilityIdentifier("\(rowID).\(title.lowercased())")
    }

    private func doneTodoRow(_ todo: FleetBotTodo, on server: HerdrServer) -> some View {
        let bot = findBot(id: todo.botID, name: todo.botName, on: server)
        return HStack(alignment: .firstTextBaseline, spacing: 6) {
            Image(systemName: "checkmark.circle.fill")
                .font(.caption2)
                .foregroundStyle(AppColor.good.opacity(0.85))
                .accessibilityHidden(true)
            VStack(alignment: .leading, spacing: 2) {
                Text(verbatim: "#\(todo.id) \(todo.title)")
                    .font(.caption)
                    .foregroundStyle(.secondary)
                    .lineLimit(2)
                HStack(spacing: 5) {
                    if showsBotTag {
                        botLink(name: todo.botName, bot: bot)
                    }
                    if let helper = todo.helperName, !helper.isEmpty {
                        Text("#helper-\(helper)")
                            .font(.caption2)
                            .foregroundStyle(.tertiary)
                    }
                    if let completed = todo.completedMs ?? (todo.updatedMs > 0 ? todo.updatedMs : nil) {
                        Text(formatDate(completed))
                            .font(.caption2)
                            .foregroundStyle(.tertiary)
                    }
                }
            }
            Spacer(minLength: 2)
        }
        .padding(.vertical, 2)
        .padding(.horizontal, 4)
    }

    private func inlineActionButton(
        symbol: String,
        tint: Color,
        help: String,
        accessibilityLabel: String,
        action: @escaping () -> Void
    ) -> some View {
        Button(action: action) {
            Image(systemName: symbol)
                .font(.system(size: 10, weight: .semibold))
                .foregroundStyle(tint)
                .frame(width: 20, height: 18)
                .background(Color.primary.opacity(0.06), in: RoundedRectangle(cornerRadius: 4))
                .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .help(help)
        .accessibilityLabel(accessibilityLabel)
    }

    @ViewBuilder private func todoIcon(_ todo: FleetBotTodo) -> some View {
        switch todo.parsedStatus {
        case .failed:
            Image(systemName: "exclamationmark.triangle.fill")
                .foregroundStyle(AppColor.failure)
        case .inReview:
            Image(systemName: "checkmark.shield.fill")
                .foregroundStyle(AppColor.caution)
        case .inProgress:
            if todo.parsedSource == .helper {
                Image(systemName: "bolt.circle.fill")
                    .foregroundStyle(Color.accentColor)
                    .symbolEffect(.pulse, options: .repeating, isActive: !reduceMotion)
            } else {
                Image(systemName: "circle.dotted")
                    .foregroundStyle(Color.accentColor)
                    .symbolEffect(.pulse, options: .repeating, isActive: !reduceMotion)
            }
        case .queued:
            Image(systemName: todo.isBlocked ? "lock.fill" : "circle")
                .foregroundStyle(.secondary)
        case .done:
            Image(systemName: "checkmark.circle.fill")
                .foregroundStyle(AppColor.good)
        case .dismissed:
            Image(systemName: "minus.circle")
                .foregroundStyle(.secondary)
        }
    }

    private func liveChecklistCard(_ list: ScopedChecklist) -> some View {
        let bot = list.server.flatMap { findBot(id: list.botID, name: list.botName, on: $0) }
        return VStack(alignment: .leading, spacing: 6) {
            HStack(spacing: 6) {
                if showsBotTag {
                    botLink(name: list.botName, bot: bot)
                }
                Text("\(list.steps.doneCount)/\(list.steps.totalCount) done")
                    .font(.caption2.monospacedDigit().weight(.semibold))
                    .foregroundStyle(Color.accentColor)
                Spacer(minLength: 4)
            }
            VStack(alignment: .leading, spacing: 5) {
                ForEach(Array(list.steps.enumerated()), id: \.offset) { index, step in
                    let number = index + 1
                    let mention = AppStore.makeStepMention(
                        step: step,
                        number: number,
                        scopeID: list.id,
                        botLabel: showsBotTag ? list.botName : nil,
                        isCurrentBot: list.isCurrentScope
                    )
                    HStack(alignment: .firstTextBaseline, spacing: 6) {
                        stepIcon(step)
                            .font(.caption)
                            .frame(width: 14, alignment: .center)
                            .accessibilityHidden(true)
                        Text("#\(number)")
                            .font(.caption2.monospacedDigit().weight(.semibold))
                            .foregroundStyle(.secondary)
                        Text(verbatim: step.title)
                            .font(step.isInProgress ? .caption.weight(.medium) : .caption)
                            .foregroundStyle(stepTitleColor(step))
                            .strikethrough(step.isSkipped, color: .secondary)
                            .fixedSize(horizontal: false, vertical: true)
                            .frame(maxWidth: .infinity, alignment: .leading)
                        mentionButton(mention)
                    }
                    .accessibilityElement(children: .contain)
                }
            }
        }
        .inspectorCard(padding: 10)
    }

    private func promiseCard(_ promise: FleetPromiseTodo, on server: HerdrServer) -> some View {
        let key = "\(server.id):\(promise.id)"
        let isClosing = closingPromises.contains(key)
        let bot = findBot(id: promise.botID, name: promise.botName, on: server)
        let mention = AppStore.makePromiseMention(
            promise,
            serverID: server.id,
            includeBotName: showsBotTag,
            isCurrentBot: matchesTarget(botID: promise.botID, botName: promise.botName)
        )
        return HStack(alignment: .top, spacing: 7) {
            Button {
                Task { await markPromiseDone(promise, on: server) }
            } label: {
                if isClosing {
                    ProgressView()
                        .controlSize(.mini)
                        .frame(width: 15, height: 15)
                } else {
                    Image(systemName: "circle")
                        .font(.system(size: 13))
                        .foregroundStyle(promise.overdue ? AppColor.failure : Color.accentColor)
                        .frame(width: 15, height: 15)
                }
            }
            .buttonStyle(.plain)
            .disabled(isClosing)
            .help("Mark promise done")
            .accessibilityLabel("Mark promise done")
            .padding(.top, 1)

            VStack(alignment: .leading, spacing: 4) {
                HStack(alignment: .top, spacing: 4) {
                    Text(verbatim: promise.text)
                        .font(.caption)
                        .fixedSize(horizontal: false, vertical: true)
                        .frame(maxWidth: .infinity, alignment: .leading)
                    mentionButton(mention)
                }
                HStack(spacing: 5) {
                    if showsBotTag {
                        botLink(name: promise.botName, bot: bot)
                    }
                    if promise.overdue {
                        badge("Overdue", color: AppColor.failure)
                    }
                    if let due = promise.dueMs {
                        Text("Due \(formatDate(due))")
                            .font(.caption2)
                            .foregroundStyle(promise.overdue ? AppColor.failure : .secondary)
                            .lineLimit(1)
                    }
                    Spacer(minLength: 2)
                    Button("Mark done") {
                        Task { await markPromiseDone(promise, on: server) }
                    }
                    .buttonStyle(.link)
                    .font(.caption2)
                    .disabled(isClosing)
                }
            }
        }
        .inspectorCard(padding: 10)
    }

    private func goalCard(_ goal: FleetGoalTodo, on server: HerdrServer) -> some View {
        let isPaused = goal.pause != nil || goal.state.lowercased() == "paused"
        let bot = findBot(id: goal.botID, name: goal.botName, on: server)
        let mention = AppStore.makeGoalMention(
            goal,
            serverID: server.id,
            includeBotName: showsBotTag,
            isCurrentBot: matchesTarget(botID: goal.botID, botName: goal.botName)
        )
        return VStack(alignment: .leading, spacing: 4) {
            HStack(alignment: .top, spacing: 4) {
                Text(verbatim: goal.objective)
                    .font(.caption.weight(.medium))
                    .fixedSize(horizontal: false, vertical: true)
                    .frame(maxWidth: .infinity, alignment: .leading)
                mentionButton(mention)
            }
            if !goal.detail.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
                Text(verbatim: goal.detail)
                    .font(.caption2)
                    .foregroundStyle(.secondary)
                    .lineLimit(2)
            }
            HStack(spacing: 5) {
                if showsBotTag {
                    botLink(name: goal.botName, bot: bot)
                }
                badge(isPaused ? "Paused" : goal.state.capitalized, color: isPaused ? AppColor.caution : AppColor.good)
                Spacer(minLength: 2)
                if goal.updatedMs > 0 {
                    Text(formatDate(goal.updatedMs))
                        .font(.caption2)
                        .foregroundStyle(.secondary)
                }
            }
        }
        .inspectorCard(padding: 10)
    }

    private func checkinCard(_ checkin: FleetCheckinTodo, on server: HerdrServer) -> some View {
        let bot = findBot(id: checkin.botID, name: checkin.botName, on: server)
        let mention = AppStore.makeCheckinMention(
            checkin,
            serverID: server.id,
            includeBotName: showsBotTag,
            isCurrentBot: matchesTarget(botID: checkin.botID, botName: checkin.botName)
        )
        return VStack(alignment: .leading, spacing: 4) {
            HStack(alignment: .top, spacing: 4) {
                Text(verbatim: checkin.text)
                    .font(.caption)
                    .fixedSize(horizontal: false, vertical: true)
                    .frame(maxWidth: .infinity, alignment: .leading)
                mentionButton(mention)
            }
            HStack(spacing: 5) {
                if showsBotTag {
                    botLink(name: checkin.botName, bot: bot)
                }
                if !checkin.schedule.isEmpty {
                    badge(checkin.schedule, color: .secondary)
                }
                Spacer(minLength: 2)
                if let next = checkin.nextMs {
                    Text("Next \(formatDate(next))")
                        .font(.caption2)
                        .foregroundStyle(.secondary)
                }
            }
        }
        .inspectorCard(padding: 10)
    }

    private func mentionButton(_ item: TodoMentionItem) -> some View {
        Button {
            store.insertTodoMention(item, into: target.conversationID)
        } label: {
            Text("#")
                .font(.caption2.monospaced().weight(.semibold))
                .foregroundStyle(.secondary)
                .frame(width: 20, height: 18)
                .background(Color.primary.opacity(0.06), in: RoundedRectangle(cornerRadius: 4))
                .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .help("Mention \(item.token) in message")
        .accessibilityLabel("Mention \(item.token) \(item.title)")
    }

    @ViewBuilder private func botLink(name: String, bot: Bot?) -> some View {
        if let bot {
            Button {
                store.open(bot)
            } label: {
                Text(verbatim: name)
                    .font(.caption2.weight(.semibold))
                    .foregroundStyle(.primary)
                    .lineLimit(1)
            }
            .buttonStyle(.plain)
            .help("Open chat with \(bot.name)")
        } else {
            Text(verbatim: name)
                .font(.caption2.weight(.semibold))
                .foregroundStyle(.secondary)
                .lineLimit(1)
        }
    }

    private func badge(_ text: String, color: Color) -> some View {
        Text(verbatim: text)
            .font(.caption2.weight(.semibold))
            .foregroundStyle(color)
            .padding(.horizontal, 5)
            .padding(.vertical, 1)
            .background(color.opacity(0.14), in: Capsule())
    }

    @ViewBuilder private func stepIcon(_ step: HerdrTodoStep) -> some View {
        switch step.parsedStatus {
        case .done:
            Image(systemName: "checkmark.circle.fill")
                .foregroundStyle(AppColor.good)
        case .inProgress:
            Image(systemName: "circle.dotted")
                .foregroundStyle(Color.accentColor)
                .symbolEffect(.pulse, options: .repeating, isActive: !reduceMotion)
        case .pending:
            Image(systemName: "circle")
                .foregroundStyle(.secondary)
        case .skipped:
            Image(systemName: "minus.circle")
                .foregroundStyle(.secondary)
        case .failed:
            Image(systemName: "xmark.circle.fill")
                .foregroundStyle(AppColor.failure)
        }
    }

    private func stepTitleColor(_ step: HerdrTodoStep) -> Color {
        switch step.parsedStatus {
        case .done, .skipped: .secondary
        case .inProgress, .pending: .primary
        case .failed: AppColor.failure
        }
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

    private func elapsedLabel(since ms: Int64) -> String {
        let elapsedSeconds = max(0, Int((Date().timeIntervalSince1970 * 1000 - Double(ms)) / 1000))
        if elapsedSeconds < 60 { return "<1m" }
        let minutes = elapsedSeconds / 60
        if minutes < 60 { return "\(minutes)m" }
        let hours = minutes / 60
        if hours < 24 {
            let rem = minutes % 60
            return rem == 0 ? "\(hours)h" : "\(hours)h \(rem)m"
        }
        return "\(hours / 24)d"
    }

    private func refresh() async {
        let servers = activeServers
        guard !servers.isEmpty else { return }
        loading = true
        defer { loading = false }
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

    private func transitionTodo(_ todo: FleetBotTodo, to status: String, on server: HerdrServer, force: Bool? = nil) async {
        let key = "\(server.id):\(todo.id)"
        guard !updatingTodos.contains(key) else { return }
        updatingTodos.insert(key)
        actionError = nil
        defer { updatingTodos.remove(key) }
        do {
            try await store.updateTodo(todo, status: status, force: force, on: server)
        } catch {
            actionError = error.localizedDescription
        }
    }

    private func renameTodo(_ scoped: ScopedItem<FleetBotTodo>, title: String) async {
        guard !title.isEmpty, updatingTodos.insert(scoped.id).inserted else { return }
        actionError = nil
        defer { updatingTodos.remove(scoped.id) }
        do {
            try await store.renameTodo(scoped.item, title: title, on: scoped.server)
        } catch {
            actionError = error.localizedDescription
        }
    }

    private func submitQuickAdd(for botID: String, parentID: Int?, on server: HerdrServer) async {
        let title = draftTitle.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !title.isEmpty, !addingTodo else { return }
        let eta = draftETA.trimmingCharacters(in: .whitespacesAndNewlines)
        addingTodo = true
        actionError = nil
        defer { addingTodo = false }
        do {
            try await store.createTodo(
                for: botID,
                title: title,
                status: "queued",
                eta: eta.isEmpty ? nil : eta,
                parentID: parentID,
                on: server
            )
            draftTitle = ""
            draftETA = ""
            showingQuickAdd = false
            quickAddParent = nil
        } catch {
            actionError = error.localizedDescription
        }
    }
}
