import SwiftUI

/// Fleet-wide Todos tab: live checklists, open promises, active hand-offs, goals, and scheduled check-ins.
struct FleetTodosView: View {
    enum Filter: String, CaseIterable, Identifiable {
        case all = "All"
        case live = "Live"
        case promises = "Promises"
        case handoffs = "Hand-offs"
        case goals = "Goals"
        case checkins = "Check-ins"

        var id: String { rawValue }
    }

    let connection: UUID
    var isActive = true
    let openBot: (String) -> Void

    @Environment(MobileStore.self) private var store
    @State private var filter: Filter = .all
    @State private var closingPromiseIDs: Set<Int> = []

    private var snapshot: FleetTodosSnapshot { store.fleetTodos }

    private var showsLive: Bool {
        (filter == .all || filter == .live) && !snapshot.liveChecklists.isEmpty
    }
    private var showsPromises: Bool {
        (filter == .all || filter == .promises) && !snapshot.promises.isEmpty
    }
    private var showsHandoffs: Bool {
        (filter == .all || filter == .handoffs) && !snapshot.handoffs.isEmpty
    }
    private var showsGoals: Bool {
        (filter == .all || filter == .goals) && !snapshot.goals.isEmpty
    }
    private var showsCheckins: Bool {
        (filter == .all || filter == .checkins) && !snapshot.checkins.isEmpty
    }

    private var isFilteredEmpty: Bool {
        !showsLive && !showsPromises && !showsHandoffs && !showsGoals && !showsCheckins
    }

    private func count(for item: Filter) -> Int {
        switch item {
        case .all:
            snapshot.liveChecklists.count + snapshot.promises.count + snapshot.handoffs.count + snapshot.goals.count + snapshot.checkins.count
        case .live: snapshot.liveChecklists.count
        case .promises: snapshot.promises.count
        case .handoffs: snapshot.handoffs.count
        case .goals: snapshot.goals.count
        case .checkins: snapshot.checkins.count
        }
    }

    private func markPromiseDone(_ promise: FleetTodosSnapshot.Promise) {
        guard !closingPromiseIDs.contains(promise.id) else { return }
        closingPromiseIDs.insert(promise.id)
        Task {
            await store.closePromise(promise, in: connection)
            closingPromiseIDs.remove(promise.id)
        }
    }

    private func preferredBotID(for handoff: FleetTodosSnapshot.Handoff) -> String {
        if store.bots.contains(where: { $0.id == handoff.receiverId }) {
            return handoff.receiverId
        }
        return handoff.senderId
    }

    var body: some View {
        NavigationStack {
            List {
                Section {
                    filterBar
                        .listRowInsets(EdgeInsets(top: 6, leading: 0, bottom: 6, trailing: 0))
                        .listRowBackground(Color.clear)
                        .listRowSeparator(.hidden)
                }

                if let problem = store.fleetTodosProblem {
                    Section {
                        Label(problem, systemImage: "exclamationmark.triangle")
                            .font(.footnote)
                            .foregroundStyle(.orange)
                    }
                }

                if showsLive {
                    Section("Live Checklists") {
                        ForEach(snapshot.liveChecklists) { checklist in
                            Button { openBot(checklist.botId) } label: {
                                LiveChecklistCardRow(checklist: checklist)
                            }
                            .buttonStyle(.plain)
                        }
                    }
                }

                if showsPromises {
                    Section("Promises") {
                        ForEach(snapshot.promises) { promise in
                            PromiseRow(
                                promise: promise,
                                closing: closingPromiseIDs.contains(promise.id),
                                onComplete: { markPromiseDone(promise) },
                                onOpenBot: { openBot(promise.botId) }
                            )
                            .swipeActions(edge: .trailing, allowsFullSwipe: true) {
                                Button("Done", systemImage: "checkmark.circle.fill") {
                                    markPromiseDone(promise)
                                }
                                .tint(.green)
                            }
                        }
                    }
                }

                if showsHandoffs {
                    Section("Hand-offs") {
                        ForEach(snapshot.handoffs) { handoff in
                            Button { openBot(preferredBotID(for: handoff)) } label: {
                                HandoffRow(handoff: handoff)
                            }
                            .buttonStyle(.plain)
                        }
                    }
                }

                if showsGoals {
                    Section("Goals") {
                        ForEach(snapshot.goals) { goal in
                            Button { openBot(goal.botId) } label: {
                                GoalRow(goal: goal)
                            }
                            .buttonStyle(.plain)
                        }
                    }
                }

                if showsCheckins {
                    Section("Check-ins") {
                        ForEach(snapshot.checkins) { checkin in
                            Button { openBot(checkin.botId) } label: {
                                CheckinRow(checkin: checkin)
                            }
                            .buttonStyle(.plain)
                        }
                    }
                }
            }
            .listStyle(.insetGrouped)
            .overlay {
                if isFilteredEmpty && store.fleetTodosProblem == nil {
                    EmptyDestination(
                        title: filter == .all ? "All caught up" : "No \(filter.rawValue.lowercased())",
                        symbol: "checklist",
                        description: filter == .all
                            ? "Live checklists, open promises, hand-offs, goals, and scheduled check-ins across your fleet appear here."
                            : "Nothing active under \(filter.rawValue) right now."
                    )
                }
            }
            .refreshable { await store.refreshFleetTodos(in: connection) }
            .navigationTitle("Todos")
            .task(id: isActive) {
                guard isActive else { return }
                while !Task.isCancelled {
                    await store.refreshFleetTodos(in: connection)
                    try? await Task.sleep(for: .seconds(10))
                }
            }
        }
    }

    private var filterBar: some View {
        ScrollView(.horizontal, showsIndicators: false) {
            HStack(spacing: 8) {
                ForEach(Filter.allCases) { item in
                    let selected = filter == item
                    let badge = count(for: item)
                    Button {
                        withAnimation(.snappy(duration: 0.2)) { filter = item }
                    } label: {
                        HStack(spacing: 5) {
                            Text(item.rawValue)
                                .font(.footnote.weight(selected ? .semibold : .medium))
                            if badge > 0 {
                                Text("\(badge)")
                                    .font(.caption2.weight(.semibold))
                                    .monospacedDigit()
                                    .padding(.horizontal, 5)
                                    .padding(.vertical, 1)
                                    .background(selected ? Color.white.opacity(0.24) : Color.secondary.opacity(0.16), in: Capsule())
                            }
                        }
                        .padding(.horizontal, 12)
                        .padding(.vertical, 6)
                        .background(selected ? Color.accentColor : Color.secondary.opacity(0.14), in: Capsule())
                        .foregroundStyle(selected ? Color.white : Color.primary)
                    }
                    .buttonStyle(.plain)
                    .accessibilityAddTraits(selected ? .isSelected : [])
                }
            }
            .padding(.horizontal, 16)
        }
    }
}

private struct LiveChecklistCardRow: View {
    let checklist: FleetTodosSnapshot.LiveChecklist

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            HStack(spacing: 6) {
                Text(checklist.botName)
                    .font(.subheadline.weight(.semibold))
                Spacer()
                Text("\(checklist.steps.completedCount)/\(checklist.steps.count)")
                    .font(.caption.weight(.semibold))
                    .monospacedDigit()
                    .foregroundStyle(.secondary)
            }
            VStack(alignment: .leading, spacing: 5) {
                ForEach(Array(checklist.steps.enumerated()), id: \.offset) { _, step in
                    TodoStepRow(step: step)
                }
            }
        }
        .padding(.vertical, 4)
        .contentShape(Rectangle())
    }
}

private struct PromiseRow: View {
    let promise: FleetTodosSnapshot.Promise
    let closing: Bool
    let onComplete: () -> Void
    let onOpenBot: () -> Void

    var body: some View {
        HStack(alignment: .top, spacing: 10) {
            Button(action: onComplete) {
                Image(systemName: closing ? "checkmark.circle.fill" : "circle")
                    .font(.title3)
                    .foregroundStyle(closing ? Color.green : (promise.overdue ? Color.red : Color.secondary))
            }
            .buttonStyle(.plain)
            .disabled(closing)
            .accessibilityLabel("Mark promise done")
            .padding(.top, 1)

            Button(action: onOpenBot) {
                VStack(alignment: .leading, spacing: 4) {
                    Text(promise.text)
                        .font(.body)
                        .foregroundStyle(closing ? Color.secondary : Color.primary)
                        .strikethrough(closing)
                        .frame(maxWidth: .infinity, alignment: .leading)
                    HStack(spacing: 6) {
                        Text(promise.botName)
                            .font(.caption.weight(.medium))
                            .foregroundStyle(.secondary)
                        if let dueMs = promise.dueMs {
                            Text("·")
                                .font(.caption)
                                .foregroundStyle(.tertiary)
                            Text("Due \(TodoTime.short(dueMs))")
                                .font(.caption)
                                .foregroundStyle(promise.overdue ? Color.red : Color.secondary)
                        }
                        if promise.overdue {
                            Text("Overdue")
                                .font(.caption2.weight(.semibold))
                                .padding(.horizontal, 6)
                                .padding(.vertical, 1)
                                .background(Color.red.opacity(0.15), in: Capsule())
                                .foregroundStyle(.red)
                        }
                    }
                }
                .contentShape(Rectangle())
            }
            .buttonStyle(.plain)
        }
        .padding(.vertical, 2)
    }
}

private struct HandoffRow: View {
    let handoff: FleetTodosSnapshot.Handoff

    var body: some View {
        VStack(alignment: .leading, spacing: 5) {
            HStack(spacing: 6) {
                Text("\(handoff.senderName) → \(handoff.receiverName)")
                    .font(.subheadline.weight(.semibold))
                    .lineLimit(1)
                Spacer()
                Text(handoff.state.capitalized)
                    .font(.caption2.weight(.semibold))
                    .padding(.horizontal, 7)
                    .padding(.vertical, 2)
                    .background(Color.accentColor.opacity(0.14), in: Capsule())
                    .foregroundStyle(Color.accentColor)
            }
            Text(handoff.text)
                .font(.body)
                .foregroundStyle(.primary)
                .lineLimit(3)
            HStack(spacing: 6) {
                Text(handoff.kind.capitalized)
                    .font(.caption)
                    .foregroundStyle(.secondary)
                if let deadlineMs = handoff.deadlineMs {
                    Text("·")
                        .font(.caption)
                        .foregroundStyle(.tertiary)
                    Text("Deadline \(TodoTime.short(deadlineMs))")
                        .font(.caption)
                        .foregroundStyle(.secondary)
                }
            }
        }
        .padding(.vertical, 3)
        .contentShape(Rectangle())
    }
}

private struct GoalRow: View {
    let goal: FleetTodosSnapshot.Goal

    private var stateColor: Color {
        switch goal.state.lowercased() {
        case "running", "active": .green
        case "paused": .orange
        case "failed", "blocked": .red
        default: .secondary
        }
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 5) {
            HStack(spacing: 6) {
                Text(goal.botName)
                    .font(.subheadline.weight(.semibold))
                Spacer()
                Text(goal.state.capitalized)
                    .font(.caption2.weight(.semibold))
                    .padding(.horizontal, 7)
                    .padding(.vertical, 2)
                    .background(stateColor.opacity(0.15), in: Capsule())
                    .foregroundStyle(stateColor)
            }
            Text(goal.objective)
                .font(.body)
                .foregroundStyle(.primary)
            if let pause = goal.pause, !pause.isEmpty {
                Label(pause, systemImage: "pause.circle")
                    .font(.caption)
                    .foregroundStyle(.orange)
            } else if !goal.detail.isEmpty {
                Text(goal.detail)
                    .font(.caption)
                    .foregroundStyle(.secondary)
                    .lineLimit(2)
            }
            Text("Updated \(TodoTime.short(goal.updatedMs))")
                .font(.caption2)
                .foregroundStyle(.tertiary)
        }
        .padding(.vertical, 3)
        .contentShape(Rectangle())
    }
}

private struct CheckinRow: View {
    let checkin: FleetTodosSnapshot.Checkin

    var body: some View {
        VStack(alignment: .leading, spacing: 4) {
            HStack(spacing: 6) {
                Text(checkin.botName)
                    .font(.subheadline.weight(.semibold))
                Spacer()
                if let nextMs = checkin.nextMs {
                    Text("Next \(TodoTime.short(nextMs))")
                        .font(.caption2)
                        .foregroundStyle(.secondary)
                }
            }
            Text(checkin.text)
                .font(.body)
                .foregroundStyle(.primary)
            Label(checkin.schedule, systemImage: "clock")
                .font(.caption)
                .foregroundStyle(.secondary)
        }
        .padding(.vertical, 3)
        .contentShape(Rectangle())
    }
}

private enum TodoTime {
    static func short(_ ms: Int64) -> String {
        Date(timeIntervalSince1970: Double(ms) / 1000)
            .formatted(date: .abbreviated, time: .shortened)
    }
}
