import SwiftUI

/// Compact, scannable right-panel Todos view for a single bot (used in `InfoPanel` for `.todos`).
struct BotTodosPanel: View {
    @ObservedObject var bot: Bot

    var body: some View {
        InspectorTodosContent(target: .bot(bot))
    }
}

/// Compact, scannable right-panel Todos view for a group chat (used in `GroupInfoPanel`).
struct GroupTodosPanel: View {
    @ObservedObject var group: GroupChat

    var body: some View {
        InspectorTodosContent(target: .group(group))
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

    @EnvironmentObject private var store: AppStore
    @Environment(\.timeZone) private var timeZone
    @Environment(\.accessibilityReduceMotion) private var reduceMotion

    let target: Target

    @State private var loading = false
    @State private var closingPromises: Set<String> = []
    @State private var actionError: String?

    private var scope: InspectorTodosScope { store.inspectorTodosScope }

    private var targetBots: [Bot] {
        switch target {
        case .bot(let bot): [bot]
        case .group(let group): store.members(of: group)
        }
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

    private var refreshTaskID: String {
        let serverIDs = activeServers.map { "\($0.id)-\($0.place)-\($0.address)" }.joined(separator: ",")
        return "\(target.conversationID.uuidString):\(scope.rawValue):\(serverIDs)"
    }

    private func matchesTarget(botID: String, botName: String) -> Bool {
        targetBots.contains { store.todoMatchesBot($0, botID: botID, botName: botName) }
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

    private var handoffs: [ScopedItem<FleetHandoffTodo>] {
        activeServers.flatMap { server in
            (store.fleetTodosByServer[server.id]?.handoffs ?? [])
                .filter {
                    scope == .allFleet
                        || matchesTarget(botID: $0.senderID, botName: $0.senderName)
                        || matchesTarget(botID: $0.receiverID, botName: $0.receiverName)
                }
                .map { ScopedItem(server: server, item: $0) }
        }
        .sorted { $0.item.createdMs > $1.item.createdMs }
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

    private var openCount: Int {
        let openSteps = checklists.reduce(0) { sum, list in
            sum + list.steps.filter { !$0.isDone && !$0.isSkipped }.count
        }
        return openSteps + promises.count + handoffs.count + goals.count
    }

    private var isEmpty: Bool {
        checklists.isEmpty && promises.isEmpty && handoffs.isEmpty && goals.isEmpty && checkins.isEmpty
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
        VStack(alignment: .leading, spacing: 10) {
            header
            scopePicker

            if let actionError {
                noticeRow(symbol: "exclamationmark.triangle.fill", color: AppColor.failure, text: actionError)
            }
            if let errorNotice {
                noticeRow(symbol: "wifi.exclamationmark", color: AppColor.caution, text: errorNotice)
            }
            if let unsupportedNotice, isEmpty {
                noticeRow(symbol: "arrow.up.circle", color: .secondary, text: unsupportedNotice)
            }

            if isEmpty {
                emptyState
            } else {
                if !checklists.isEmpty {
                    sectionHeader("Live Steps", count: checklists.reduce(0) { $0 + $1.steps.count }, symbol: "checklist")
                    ForEach(checklists) { list in
                        liveChecklistCard(list)
                    }
                }
                if !promises.isEmpty {
                    sectionHeader("Open Promises", count: promises.count, symbol: "checkmark.circle")
                    ForEach(promises) { scoped in
                        promiseCard(scoped.item, on: scoped.server)
                    }
                }
                if !handoffs.isEmpty {
                    sectionHeader("Hand-offs & Asks", count: handoffs.count, symbol: "arrow.left.arrow.right")
                    ForEach(handoffs) { scoped in
                        handoffCard(scoped.item, on: scoped.server)
                    }
                }
                if !goals.isEmpty {
                    sectionHeader("Active Goals", count: goals.count, symbol: "flag")
                    ForEach(goals) { scoped in
                        goalCard(scoped.item, on: scoped.server)
                    }
                }
                if !checkins.isEmpty {
                    sectionHeader("Scheduled Check-ins", count: checkins.count, symbol: "clock")
                    ForEach(checkins) { scoped in
                        checkinCard(scoped.item, on: scoped.server)
                    }
                }
            }
        }
        .accessibilityElement(children: .contain)
        .accessibilityIdentifier("inspector.todos")
        .task(id: refreshTaskID) {
            guard store.launchWorkEnabled else { return }
            while !Task.isCancelled {
                await refresh()
                try? await Task.sleep(for: .seconds(15))
            }
        }
    }

    private var header: some View {
        HStack(spacing: 6) {
            Text("Todos")
                .font(.caption.weight(.semibold))
                .foregroundStyle(.secondary)
                .accessibilityAddTraits(.isHeader)
            if openCount > 0 {
                Text("\(openCount) open")
                    .font(.caption2.monospacedDigit().weight(.semibold))
                    .foregroundStyle(Color.accentColor)
                    .padding(.horizontal, 6)
                    .padding(.vertical, 1)
                    .background(Color.accentColor.opacity(0.14), in: Capsule())
            }
            Spacer(minLength: 4)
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

    private var scopePicker: some View {
        Picker("Todo scope", selection: $store.inspectorTodosScope) {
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
        VStack(alignment: .leading, spacing: 6) {
            Label(
                scope == .currentBot ? "No open todos for \(target.displayName)" : "All caught up",
                systemImage: "checkmark.circle"
            )
            .font(.callout.weight(.medium))
            Text("Type # in the message box anytime to reference an item from a todo list.")
                .font(.caption)
                .foregroundStyle(.secondary)
                .fixedSize(horizontal: false, vertical: true)
            if scope == .currentBot, store.fleetTodoOpenCount > 0 {
                Button("Show all fleet todos (\(store.fleetTodoOpenCount))") {
                    store.inspectorTodosScope = .allFleet
                }
                .buttonStyle(.link)
                .font(.caption)
                .padding(.top, 2)
            }
        }
        .inspectorCard(padding: 10)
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

    private func sectionHeader(_ title: String, count: Int, symbol: String) -> some View {
        HStack(spacing: 5) {
            Image(systemName: symbol)
                .font(.caption2.weight(.semibold))
                .foregroundStyle(.secondary)
                .accessibilityHidden(true)
            Text(title)
                .font(.caption.weight(.semibold))
                .foregroundStyle(.secondary)
            Text("\(count)")
                .font(.caption2.monospacedDigit())
                .foregroundStyle(.tertiary)
        }
        .padding(.top, 2)
        .accessibilityElement(children: .combine)
        .accessibilityAddTraits(.isHeader)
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

    private func handoffCard(_ handoff: FleetHandoffTodo, on server: HerdrServer) -> some View {
        let senderBot = findBot(id: handoff.senderID, name: handoff.senderName, on: server)
        let receiverBot = findBot(id: handoff.receiverID, name: handoff.receiverName, on: server)
        let mention = AppStore.makeHandoffMention(
            handoff,
            serverID: server.id,
            isCurrentBot: matchesTarget(botID: handoff.senderID, botName: handoff.senderName)
                || matchesTarget(botID: handoff.receiverID, botName: handoff.receiverName)
        )
        return VStack(alignment: .leading, spacing: 4) {
            HStack(spacing: 4) {
                botLink(name: handoff.senderName, bot: senderBot)
                Image(systemName: "arrow.right")
                    .font(.caption2)
                    .foregroundStyle(.secondary)
                    .accessibilityHidden(true)
                botLink(name: handoff.receiverName, bot: receiverBot)
                Spacer(minLength: 2)
                badge(handoff.state.capitalized, color: handoff.state == "accepted" ? AppColor.good : Color.accentColor)
                mentionButton(mention)
            }
            Text(verbatim: handoff.text)
                .font(.caption)
                .fixedSize(horizontal: false, vertical: true)
            if let deadline = handoff.deadlineMs {
                Text("Due \(formatDate(deadline))")
                    .font(.caption2)
                    .foregroundStyle(.secondary)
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
}
