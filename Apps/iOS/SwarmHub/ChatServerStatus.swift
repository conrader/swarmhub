import SwiftUI

/// The usage limits and the load of the phone's server, as its last answer gave them.
struct ServerStatus: Equatable, Sendable {
    /// How often an open chat reads the whole server's agents and helpers for the counts beside its model.
    static let chatRefresh: Duration = .seconds(13)

    var quotas: [AIQuota.Row] = []
    var load: ServerLoadSnapshot?

    init() {}

    init(_ answer: Workspace, server: String) {
        quotas = AIQuota.rows(answer.aiQuota ?? [], serverID: server, serverName: server, core: answer.core, templates: answer.templates.map {
            .init(name: $0.name, displayName: $0.runtime?.displayName, managedAccountId: $0.runtime?.managedAccountId)
        })
        load = answer.serverLoad
    }

    /// The limits of the account and model `bot` runs on; nil when its program reports none.
    func quota(for bot: Bot, workspace: Workspace?) -> AIQuota.Row? {
        guard let server = quotas.first?.id.server else { return nil }
        let runtime = workspace?.templates.first { $0.name == bot.template }?.runtime
        return AIQuota.matching(in: quotas, serverID: server, program: runtime?.displayName, harness: runtime?.harness, template: bot.template,
                                modelID: bot.model, modelLabel: MobileModelChoice.pillLabel(bot: bot, workspace: workspace))
    }

    /// "0.42", the one-minute load average.
    var loadText: String? { load?.oneMinuteLoadAverage.map { String(format: "%.2f", $0) } }

    /// "Weekly", "5-hour": how long a limit's window is.
    static func windowName(_ window: AIQuota.Window, locale: String? = nil) -> String {
        guard let mins = window.windowMins, mins > 0 else { return L10n.tr("Limit", locale: locale) }
        let day = 24 * 60
        if mins == AIQuota.week { return L10n.tr("Weekly", locale: locale) }
        if mins % AIQuota.week == 0 { return L10n.tr("%lld-week", Int64(mins / AIQuota.week), locale: locale) }
        if mins % day == 0 { return L10n.tr("%lld-day", Int64(mins / day), locale: locale) }
        if mins % 60 == 0 { return L10n.tr("%lld-hour", Int64(mins / 60), locale: locale) }
        return L10n.tr("%lld-minute", Int64(mins), locale: locale)
    }
}

extension AIQuota.Level {
    var colour: Color {
        switch self {
        case .normal: .green
        case .high: .orange
        case .critical: .red
        }
    }
}

/// Beside the model: how much of its limit is used, the server's load, and who works there. Where the room is short, only
/// the total of those who work stays. A tap opens the whole of it.
struct ChatServerStatusButton: View {
    let bot: Bot
    let action: () -> Void
    @Environment(MobileStore.self) private var store

    var body: some View {
        let status = store.serverStatus
        let used = status.quota(for: bot, workspace: store.workspace)?.quota.leadingWindow?.usedPercent
        let counts = store.listSnapshot.workingAgents
        if used != nil || status.loadText != nil || counts != nil {
            Button(action: action) {
                ViewThatFits(in: .horizontal) {
                    line(used: used, load: status.loadText, counts: counts?.wideText())
                    line(used: used, load: status.loadText, counts: counts?.narrowText)
                    line(used: nil, load: nil, counts: counts?.narrowText ?? used.map { "\($0)%" } ?? status.loadText)
                }
                .font(.caption.monospacedDigit())
                .foregroundStyle(.secondary)
                .padding(.vertical, 4)
                .contentShape(Rectangle())
            }
            .buttonStyle(.plain)
            .accessibilityElement(children: .ignore)
            .accessibilityAddTraits(.isButton)
            .accessibilityLabel(L10n.tr("Server status"))
            .accessibilityValue(Self.spoken(used: used, load: status.loadText, counts: counts))
            .accessibilityIdentifier("chat.serverStatus")
        }
    }

    static func spoken(used: Int?, load: String?, counts: WorkingAgentCounts?, locale: String? = nil) -> String {
        [used.map { L10n.tr("%lld%% used", Int64($0), locale: locale) },
         load.map { L10n.tr("Server load", locale: locale) + " " + $0 },
         counts?.summary(locale: locale)].compactMap { $0 }.joined(separator: ", ")
    }

    private func line(used: Int?, load: String?, counts: String?) -> some View {
        HStack(spacing: 4) {
            if let used {
                Circle().fill(AIQuota.level(used).colour).frame(width: 6, height: 6)
                Text(verbatim: "\(used)%")
            }
            if let load { Text(verbatim: used == nil ? load : "· " + load) }
            if let counts { Text(verbatim: (used == nil && load == nil) ? counts : "· " + counts) }
        }
        .lineLimit(1).fixedSize()
    }
}

/// The whole of it: every account's limits, the server's load, and the bots and helpers that work now.
struct ChatServerStatusSheet: View {
    let bot: Bot
    let connection: UUID
    @Environment(MobileStore.self) private var store
    @Environment(\.dismiss) private var dismiss

    var body: some View {
        let status = store.serverStatus, active = status.quota(for: bot, workspace: store.workspace)?.id
        let display = ServerLoadDisplay.project(snapshot: status.load, fallbackServerName: store.serverName, working: store.listSnapshot.workingAgents)
        NavigationStack {
            List {
                if connection == store.connectionID {
                    Section(L10n.tr("Usage limits")) {
                        if status.quotas.isEmpty {
                            Text(L10n.tr("No usage limits reported")).foregroundStyle(.secondary)
                        }
                        ForEach(status.quotas) { quotaRow($0, active: $0.id == active, among: status.quotas) }
                    }
                    Section(L10n.tr("Server load")) {
                        if display.cpuLine == nil && display.memoryLine == nil {
                            Text(L10n.tr("Not read yet")).foregroundStyle(.secondary)
                        }
                        if let host = display.hostLabel { LabeledContent(L10n.tr("Server"), value: host) }
                        if let cpu = display.cpuLine { LabeledContent(L10n.tr("Processor"), value: cpu) }
                        if let memory = display.memoryLine { LabeledContent(L10n.tr("Memory"), value: memory) }
                    }
                    Section(L10n.tr("Working now")) {
                        let agentIndex = BotListModel.AgentIndex(workspace: store.workspace)
                        Text(display.workingLine ?? L10n.tr("Not read yet")).foregroundStyle(.secondary)
                        ForEach(store.bots.filter { works($0, in: agentIndex) }) { workingRow($0) }
                    }
                }
            }
            .navigationTitle(L10n.tr("Server status"))
            .navigationBarTitleDisplayMode(.inline)
            .toolbar { ToolbarItem(placement: .confirmationAction) { Button(L10n.tr("Done")) { dismiss() } } }
        }
        .presentationDetents([.medium, .large])
        .accessibilityIdentifier("chat.serverStatusSheet")
    }

    private func works(_ bot: Bot, in index: BotListModel.AgentIndex) -> Bool {
        index.liveAgent(of: bot)?.isInTurn == true || store.helperRows(of: bot).contains(where: \.working)
    }

    private func workingRow(_ bot: Bot) -> some View {
        HStack(alignment: .top, spacing: 10) {
            BotMark(botID: bot.id, avatar: store.avatar(of: bot), size: 26, motion: .still)
            VStack(alignment: .leading, spacing: 3) {
                Text(verbatim: bot.name)
                ForEach(store.helperRows(of: bot).filter(\.working)) { helper in
                    HStack(spacing: 6) {
                        Text(verbatim: helper.name).font(.caption).foregroundStyle(.secondary).lineLimit(1)
                        Spacer(minLength: 4)
                        HelperTime(helper: helper)
                    }
                }
            }
        }
        .accessibilityElement(children: .combine)
    }

    private func quotaRow(_ row: AIQuota.Row, active: Bool, among all: [AIQuota.Row]) -> some View {
        let group = AIQuota.providerGroup(for: row.quota.provider), key = AIQuota.distinctAccountKey(for: row)
        let others = all.contains { AIQuota.providerGroup(for: $0.quota.provider) == group && AIQuota.distinctAccountKey(for: $0) != key }
        return VStack(alignment: .leading, spacing: 6) {
            HStack(spacing: 6) {
                Text(verbatim: [row.quota.provider, row.quota.planLabel].compactMap { $0 }.joined(separator: " · ")).font(.subheadline.weight(.semibold))
                if active { Image(systemName: "checkmark.circle.fill").font(.caption).foregroundStyle(.tint).accessibilityLabel(L10n.tr("This chat’s model")) }
            }
            Text(verbatim: row.displaySourceLabel(hasMultipleAccountsForProvider: others)).font(.caption).foregroundStyle(.secondary).lineLimit(2)
            if let short = row.quota.shortWindow { meter(short) }
            if let weekly = row.quota.weekly { meter(weekly) }
        }
        .padding(.vertical, 2)
        .accessibilityElement(children: .combine)
    }

    private func meter(_ window: AIQuota.Window) -> some View {
        VStack(alignment: .leading, spacing: 2) {
            HStack {
                Text(verbatim: ServerStatus.windowName(window))
                Spacer(minLength: 8)
                Text(verbatim: L10n.tr("%lld%% used", Int64(window.usedPercent))).monospacedDigit()
            }
            .font(.caption)
            ProgressView(value: Double(min(100, max(0, window.usedPercent))), total: 100)
                .tint(AIQuota.level(window.usedPercent).colour).accessibilityHidden(true)
            if let reset = window.resetDate, reset > .now {
                Text(verbatim: L10n.tr("Resets %@", reset.formatted(.relative(presentation: .numeric)))).font(.caption2).foregroundStyle(.secondary)
            }
        }
    }
}
