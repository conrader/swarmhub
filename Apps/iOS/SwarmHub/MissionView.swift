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

struct MissionView: View {
    @Environment(MobileStore.self) private var store
    @Environment(\.dismiss) private var dismiss
    let bot: Bot
    let connection: UUID
    @State private var page: MissionPage?
    @State private var loaded = false
    @State private var problem: String?

    var body: some View {
        NavigationStack {
            List {
                if let mission = page?.mission {
                    Section {
                        Text(mission.objective)
                        LabeledContent("State", value: MissionText.status(mission, now: .now))
                        LabeledContent("Rhythm", value: MissionText.rhythm(mission))
                        if !mission.nextStep.isEmpty { LabeledContent("Next", value: mission.nextStep) }
                    } header: { Text("Mission") }
                    if let metrics = mission.metrics, !metrics.isEmpty {
                        Section("Numbers") {
                            ForEach(metrics) { metric in
                                LabeledContent(metric.name, value: MissionText.metric(metric))
                            }
                        }
                    }
                    if let journal = page?.journal, !journal.isEmpty {
                        Section("Journal") {
                            ForEach(journal.reversed()) { entry in
                                VStack(alignment: .leading, spacing: 2) {
                                    Text("\(MissionText.kind(entry.kind)) · cycle \(entry.cycle) · \(Date(timeIntervalSince1970: Double(entry.atMs) / 1000).formatted(date: .abbreviated, time: .shortened))")
                                        .font(.caption).foregroundStyle(.secondary)
                                    Text(entry.text).font(.callout)
                                }
                            }
                        }
                    }
                    if mission.state != "stopped" {
                        Section {
                            if mission.state == "paused" && mission.pause == "budget" {
                                Text("It goes on by itself tomorrow, or when the daily budget is raised on the Mac.").font(.footnote).foregroundStyle(.secondary)
                            } else if mission.state == "paused" {
                                Button("Resume") { act("resume") }
                            } else {
                                Button("Run a cycle now") { act("run") }.disabled(mission.running)
                                Button("Pause") { act("pause") }
                            }
                        } footer: { Text("Set or change a mission in SwarmHub for Mac, or with /mission in the bot's chat there.") }
                    }
                } else if loaded {
                    EmptyDestination(title: "No mission", symbol: "flag", description: "\(bot.name) has no lasting direction yet. Set one in SwarmHub for Mac.")
                }
                if let problem { Label(problem, systemImage: "exclamationmark.triangle").foregroundStyle(.orange) }
            }
            .navigationTitle("\(bot.name)’s mission")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar { ToolbarItem(placement: .confirmationAction) { Button("Done") { dismiss() } } }
            .task { page = await store.missionPage(bot, in: connection); loaded = true }
            .refreshable { page = await store.missionPage(bot, in: connection) }
        }
    }

    private func act(_ action: String) {
        Task {
            problem = await store.changeMission(bot, action, in: connection)
            page = await store.missionPage(bot, in: connection)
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
