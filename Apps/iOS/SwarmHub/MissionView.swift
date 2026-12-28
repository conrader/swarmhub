import SwiftUI

/// A bot's mission: the lasting direction it works on in cycles, its numbers and its journal.
struct MissionStrip: View {
    let mission: Mission
    var body: some View {
        HStack(spacing: 8) {
            Image(systemName: "flag.fill").foregroundStyle(.tint)
            VStack(alignment: .leading, spacing: 1) {
                Text(MissionText.status(mission, now: .now)).font(.caption.weight(.semibold))
                Text(mission.objective).font(.caption).foregroundStyle(.secondary).lineLimit(1)
            }
            Spacer()
            Image(systemName: "chevron.right").font(.caption).foregroundStyle(.tertiary)
        }
        .padding(.horizontal, 14).padding(.vertical, 8)
        .background(.bar)
        .accessibilityElement(children: .combine).accessibilityLabel("Mission: \(mission.objective)")
    }
}

/// The bot's own timer, at the top of its mission screen: whether it wakes itself, and how often.
struct MobileHeartbeatSection: View {
    @Environment(MobileStore.self) private var store
    let bot: Bot
    let connection: UUID
    let setting: HeartbeatSetting
    let reload: () async -> Void
    /// What was chosen, shown until the server answers.
    @State private var chosen: (on: Bool, interval: Int)?
    @State private var problem: String?

    private var isOn: Bool { chosen?.on ?? setting.isOn }
    private var interval: Int { chosen?.interval ?? setting.intervalSeconds }
    /// The main bot has no switch above it that says what the interval is of.
    private var rhythmTitle: LocalizedStringKey { setting.isMainBot ? "Heartbeat" : "Interval" }

    var body: some View {
        Section {
            if !setting.isMainBot {
                Toggle("Heartbeat", isOn: Binding(get: { isOn }, set: { save(on: $0, interval: interval) }))
                    .accessibilityIdentifier("heartbeat.switch")
            }
            if isOn {
                Picker(rhythmTitle, selection: Binding(get: { interval }, set: { save(on: true, interval: $0) })) {
                    ForEach(setting.intervals, id: \.self) { Text(MissionPresentation.rhythm($0)).tag($0) }
                }
                .accessibilityIdentifier("heartbeat.interval")
            }
            if let problem { Label(problem, systemImage: "exclamationmark.triangle").foregroundStyle(.orange) }
        } footer: {
            Text(LocalizedStringKey(setting.captionKey))
        }
        .disabled(chosen != nil || setting.hold != nil)
    }

    private func save(on: Bool, interval: Int) {
        guard chosen == nil, on != setting.isOn || interval != setting.intervalSeconds else { return }
        chosen = (on, interval)
        Task {
            problem = await store.saveHeartbeat(on: on, intervalSeconds: interval, for: bot, in: connection)
            await reload()
            chosen = nil
        }
    }
}

struct MissionView: View {
    @Environment(MobileStore.self) private var store
    @Environment(\.dismiss) private var dismiss
    let bot: Bot
    let connection: UUID
    @State private var page: MissionPage?
    @State private var goal: ServerGoal?
    @State private var loaded = false
    @State private var problem: String?
    @State private var noteDraft = ""
    @State private var savingNote = false
    @State private var showsMissionEditor = false
    @State private var confirmingStopMission = false

    private var liveMission: Mission? {
        page?.mission.flatMap { $0.isLive ? $0 : nil }
    }

    private var heartbeat: HeartbeatSetting {
        let now = store.bots.first { $0.id == bot.id } ?? bot
        return HeartbeatSetting(mission: page?.mission, isMainBot: now.main, isSleeping: now.sleeping, takesInitiative: now.takesInitiative)
    }

    var body: some View {
        NavigationStack {
            List {
                if page != nil {
                    MobileHeartbeatSection(bot: bot, connection: connection, setting: heartbeat) { await reloadAll() }
                }
                if let mission = page?.mission {
                    Section {
                        Text(mission.objective)
                        LabeledContent("State", value: MissionText.status(mission, now: .now))
                        LabeledContent("Wake Mode", value: MissionPresentation.wakeMode(mission.effectiveWakeMode))
                        LabeledContent("Rhythm", value: MissionText.rhythm(mission))
                        if let budget = mission.dailyBudgetUsd {
                            let spent = MissionText.number(mission.spentTodayUsd)
                            let limit = MissionText.number(budget)
                            LabeledContent("Daily Budget", value: "$\(spent) / $\(limit) USD")
                        }
                        if !mission.nextStep.isEmpty { LabeledContent("Next", value: mission.nextStep) }
                    } header: { Text("Mission") }
                    if let metrics = mission.metrics, !metrics.isEmpty {
                        Section("Numbers") {
                            ForEach(metrics) { metric in
                                LabeledContent(metric.name, value: MissionText.metric(metric))
                            }
                        }
                    }
                    if mission.state != "stopped" {
                        Section {
                            Button {
                                showsMissionEditor = true
                            } label: {
                                Label("Edit Mission…", systemImage: "pencil")
                            }
                            .accessibilityIdentifier("mission.edit")
                            if mission.isOverBudget || (mission.state == "paused" && mission.pause == "budget") {
                                Text("Daily budget reached. Raise the budget in Edit Mission or wait until tomorrow UTC.")
                                    .font(.footnote)
                                    .foregroundStyle(.secondary)
                            } else if mission.state == "paused" {
                                Button("Resume") { act("resume") }
                            } else {
                                Button("Run a cycle now") { act("run") }.disabled(mission.running)
                            }
                            Button(role: .destructive) {
                                confirmingStopMission = true
                            } label: {
                                Label("Stop Mission", systemImage: "stop.circle")
                            }
                            .accessibilityIdentifier("mission.stop")
                        }
                    } else {
                        Section {
                            Button {
                                showsMissionEditor = true
                            } label: {
                                Label("Start New Mission…", systemImage: "flag.fill")
                            }
                            .accessibilityIdentifier("mission.start")
                        }
                    }
                    Section("Journal") {
                        if mission.isLive {
                            HStack(spacing: 8) {
                                TextField("Add a fact or decision to keep", text: $noteDraft)
                                    .accessibilityIdentifier("mission.noteInput")
                                Button(savingNote ? "Saving…" : "Keep") {
                                    Task { await keepNote() }
                                }
                                .disabled(noteDraft.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty || savingNote)
                                .accessibilityIdentifier("mission.noteSave")
                            }
                        }
                        if let journal = page?.journal, !journal.isEmpty {
                            ForEach(journal.reversed()) { entry in
                                VStack(alignment: .leading, spacing: 2) {
                                    Text("\(MissionText.kind(entry.kind)) · cycle \(entry.cycle) · \(Date(timeIntervalSince1970: Double(entry.atMs) / 1000).formatted(date: .abbreviated, time: .shortened))")
                                        .font(.caption).foregroundStyle(.secondary)
                                    Text(entry.text).font(.callout)
                                }
                            }
                        } else {
                            Text("No journal entries yet.")
                                .font(.footnote)
                                .foregroundStyle(.secondary)
                        }
                    }
                } else if loaded {
                    Section("Mission") {
                        Text("\(bot.name) has no lasting direction yet.")
                            .font(.footnote)
                            .foregroundStyle(.secondary)
                        Button {
                            showsMissionEditor = true
                        } label: {
                            Label("Start Mission…", systemImage: "flag.fill")
                        }
                        .accessibilityIdentifier("mission.start")
                    }
                }

                MobileGoalSection(bot: bot, connection: connection, goal: goal) {
                    Task { await reloadAll() }
                }

                if let problem { Label(problem, systemImage: "exclamationmark.triangle").foregroundStyle(.orange) }
            }
            .navigationTitle("\(bot.name)’s mission")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .topBarLeading) {
                    Button(liveMission != nil ? "Edit" : "Start") {
                        showsMissionEditor = true
                    }
                    .accessibilityIdentifier("mission.toolbarEdit")
                }
                ToolbarItem(placement: .confirmationAction) { Button("Done") { dismiss() } }
            }
            .sheet(isPresented: $showsMissionEditor) {
                MobileMissionEditorSheet(bot: bot, connection: connection, baseline: liveMission) {
                    Task { await reloadAll() }
                }
            }
            .confirmationDialog(
                "Stop Mission?",
                isPresented: $confirmingStopMission,
                titleVisibility: .visible
            ) {
                Button("Stop Mission", role: .destructive) { act("stop") }
                Button("Cancel", role: .cancel) {}
            } message: {
                Text("Stops recurring mission cycles for \(bot.name). Its journal stays available.")
            }
            .task { await reloadAll(); loaded = true }
            .refreshable { await reloadAll() }
        }
    }

    private func reloadAll() async {
        async let missionTask = store.missionPage(bot, in: connection)
        async let goalTask = store.loadGoal(for: bot, in: connection)
        page = await missionTask
        goal = await goalTask
    }

    private func act(_ action: String) {
        Task {
            problem = await store.changeMission(bot, action, in: connection)
            await reloadAll()
        }
    }

    private func keepNote() async {
        let text = noteDraft.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !text.isEmpty else { return }
        savingNote = true
        defer { savingNote = false }
        problem = await store.noteMission(text, for: bot, in: connection)
        if problem == nil {
            noteDraft = ""
            await reloadAll()
        }
    }
}

enum MissionText {
    static func span(_ seconds: Int) -> String {
        MissionPresentation.span(seconds, clampSubMinuteToOneMinute: true)
    }

    static func until(_ ms: Int64, now: Date) -> String {
        MissionPresentation.until(ms, now: now)
    }

    static func rhythm(_ mission: Mission) -> String {
        MissionPresentation.rhythm(mission)
    }

    static func status(_ mission: Mission, now: Date) -> String {
        switch (mission.state, mission.pause) {
        case ("stopped", _): return "Stopped"
        case ("paused", "budget"): return "Paused until tomorrow: budget used"
        case ("paused", "silent"): return "Paused: its agent gave no results"
        case ("paused", _): return "Paused"
        default: break
        }
        if mission.running { return "Working on cycle \(mission.cycle)" }
        if mission.isMainDirected {
            var parts = ["Main-directed", mission.cycle > 0 ? "cycle \(mission.cycle)" : "standing by"]
            if let untilMs = mission.backoffUntilMs, mission.isBackedOff(now: now) {
                parts.append("backoff \(until(untilMs, now: now))")
            }
            return parts.joined(separator: " · ")
        }
        if let untilMs = mission.backoffUntilMs, mission.isBackedOff(now: now) {
            return "Cycle \(mission.cycle) · backoff \(until(untilMs, now: now))"
        }
        if mission.cycle == 0 { return "Starting" }
        if mission.nextMs <= 0 { return "Cycle \(mission.cycle)" }
        return "Cycle \(mission.cycle) · next \(until(mission.nextMs, now: now))"
    }

    static func number(_ value: Double) -> String {
        MissionPresentation.number(value)
    }

    static func metric(_ metric: Mission.Metric) -> String {
        MissionPresentation.metricValue(metric, includeStartFallback: false)
    }

    static func kind(_ kind: String) -> String {
        MissionPresentation.kind(kind)
    }
}
