import SwiftUI

struct ServerLoadLabel: View {
    @Environment(\.locale) private var locale
    let server: HerdrServer
    let average: Double?
    /// Only for the tooltip, which says how much of the server the load is.
    var cores: Int? = nil
    var isLoading = false

    var body: some View {
        let value = average?.formatted(.number.locale(locale).precision(.fractionLength(2)))
        ViewThatFits(in: .horizontal) {
            Text("1m load \(value ?? "—")").fixedSize()
            Text("Load \(value ?? "—")").fixedSize()
        }
        .monospacedDigit()
        .help(HoverHelp.serverLoad(average: average, cores: cores, server: server.name, isLoading: isLoading, locale: locale))
        .accessibilityElement(children: .ignore)
        .accessibilityAddTraits(.isStaticText)
        .accessibilityLabel("One-minute load average for \(server.name)")
        .accessibilityValue(value.map { Text(verbatim: $0) } ?? (isLoading ? Text("Loading") : Text("Unavailable")))
    }
}

/// Who works on the server, beside its load: the total, and how many of them are bots and helpers where that fits.
struct WorkingAgentsLabel: View {
    let counts: WorkingAgentCounts

    var body: some View {
        HStack(spacing: 3) {
            Text(verbatim: "·").foregroundStyle(.tertiary)
            ViewThatFits(in: .horizontal) {
                Text(verbatim: counts.wideText(locale: L10n.renderLocale)).fixedSize()
                Text(verbatim: counts.narrowText).fixedSize()
            }
            .monospacedDigit()
            .foregroundStyle(counts.total == 0 ? .tertiary : .secondary)
        }
        .help(HoverHelp.workingAgents(counts, locale: L10n.renderLocale))
        .accessibilityElement(children: .ignore)
        .accessibilityAddTraits(.isStaticText)
        .accessibilityLabel(counts.summary(locale: L10n.renderLocale))
        .accessibilityValue(Text(verbatim: counts.summary(locale: L10n.renderLocale)))
    }
}

struct QuotaServerLoad: View {
    @EnvironmentObject private var store: AppStore
    @State private var load: ServerLoadSnapshot?
    let server: HerdrServer

    private func count(_ value: Int?, short: String, label: String, kind: HoverHelp.ServerCount) -> some View {
        let amount = value.map { String($0) } ?? "—"
        let description = "Working \(label) on \(server.name)"
        return Text("\(short) \(amount)")
            .monospacedDigit().fixedSize()
            .help(HoverHelp.serverCount(value, of: kind, server: server.name))
            .accessibilityLabel(description)
            .accessibilityValue(value == nil ? "Unavailable" : amount)
    }

    var body: some View {
        let activity = store.helperRosters[server.id]?.activity(for: server)
        HStack(spacing: 6) {
            if let load, let average = load.oneMinuteLoadAverage {
                ServerLoadLabel(server: server, average: average, cores: load.cpuCores).fixedSize()
            }
            count(activity?.agents, short: "A", label: "agents", kind: .agents)
            count(activity?.helpers, short: "H", label: "helpers", kind: .helpers)
        }.padding(.leading, 8).task {
            let clock = ContinuousClock()
            while !Task.isCancelled {
                let nextPoll = clock.now + .seconds(60)
                let reading = try? await store.herdrClient(for: server).serverLoad()
                guard !Task.isCancelled, store.theHerdrServer == server else { return }
                load = reading
                do { try await clock.sleep(until: nextPoll) }
                catch { return }
            }
        }
    }
}

/// The footer shows the selected bot's quota meter when available, else account meters when they fit.
/// Clicking always opens the popover with every workspace and account alongside its plan, windows and reset times.
struct AIQuotaFooter: View {
    let quotas: [AIQuota.Row]
    var selected: AIQuota.Selected? = nil
    var serverName: String? = nil
    var initialServerLoad: (@MainActor () -> ServerLoadSnapshot?)? = nil
    var fallbackActivity: (@MainActor () -> ServerActivity?)? = nil
    var workingAgents: (@MainActor () -> WorkingAgentCounts?)? = nil
    var refreshServerLoad: (@Sendable () async -> ServerLoadSnapshot?)? = nil
    @State private var showing = false

    private var accessibilityValueText: String {
        let all = quotas.compactMap { entry in
            (entry.quota.weekly ?? entry.quota.shortWindow).map { "\(entry.quota.provider), \(entry.sourceLabel), \($0.usedPercent)%" }
        }
        if let selected, let window = selected.row.quota.weekly ?? selected.row.quota.shortWindow {
            let active = "Selected \(selected.label): \(selected.row.quota.provider), \(selected.row.sourceLabel), \(window.usedPercent)%"
            return ([active] + all).joined(separator: "; ")
        }
        return all.joined(separator: ", ")
    }

    var body: some View {
        Button { showing.toggle() } label: {
            HStack(spacing: 10) {
                if let selected, let window = selected.row.quota.weekly ?? selected.row.quota.shortWindow {
                    ViewThatFits(in: .horizontal) {
                        HStack(spacing: 4) {
                            Text(selected.label).lineLimit(1).truncationMode(.tail)
                            AIQuotaMeter(percent: window.usedPercent).frame(width: 28).fixedSize().layoutPriority(1)
                            Text("\(window.usedPercent)%").monospacedDigit()
                                .foregroundStyle(AIQuotaMeter.textColor(window.usedPercent))
                                .fixedSize().layoutPriority(1)
                        }
                        HStack(spacing: 4) {
                            Text(selected.label).lineLimit(1).truncationMode(.tail)
                            Text("\(window.usedPercent)%").monospacedDigit()
                                .foregroundStyle(AIQuotaMeter.textColor(window.usedPercent))
                                .fixedSize().layoutPriority(1)
                        }
                        Text("\(window.usedPercent)%").monospacedDigit()
                            .foregroundStyle(AIQuotaMeter.textColor(window.usedPercent))
                            .fixedSize()
                    }
                } else {
                    ViewThatFits(in: .horizontal) {
                        HStack(spacing: 10) {
                            ForEach(quotas) { entry in
                                let quota = entry.quota
                                if let window = quota.weekly ?? quota.shortWindow {
                                    HStack(spacing: 4) {
                                        Text(quota.provider)
                                        AIQuotaMeter(percent: window.usedPercent).frame(width: 28)
                                        Text("\(window.usedPercent)%").monospacedDigit()
                                            .foregroundStyle(AIQuotaMeter.textColor(window.usedPercent))
                                    }
                                } else {
                                    Text(quota.provider)
                                }
                            }
                        }.fixedSize()
                        Text("AI usage limits (\(quotas.count))")
                    }
                }
                Spacer(minLength: 0)
            }.contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .help(HoverHelp.quotaFooter(quotas, selected: selected?.row))
        .accessibilityLabel("AI usage limits")
        .accessibilityValue(accessibilityValueText)
        .popover(isPresented: $showing, arrowEdge: .top) {
            AIQuotaDetails(
                quotas: quotas,
                activeRowID: selected?.row.id,
                serverName: serverName,
                initialServerLoad: initialServerLoad?(),
                fallbackActivity: fallbackActivity?(),
                workingAgents: workingAgents,
                refreshServerLoad: refreshServerLoad
            )
        }
    }
}

struct AIQuotaDetails: View {
    let quotas: [AIQuota.Row]
    var activeRowID: AIQuota.Row.ID? = nil
    var serverName: String? = nil
    var initialServerLoad: ServerLoadSnapshot? = nil
    var fallbackActivity: ServerActivity? = nil
    /// Asked while the popover is drawn, so its count follows the bots while it is open.
    var workingAgents: (@MainActor () -> WorkingAgentCounts?)? = nil
    var refreshServerLoad: (@Sendable () async -> ServerLoadSnapshot?)? = nil

    @AppStorage("accent") private var accent = AppTheme.defaultAccent
    @State private var liveServerLoad: ServerLoadSnapshot?

    private func hasMultipleAccounts(for entry: AIQuota.Row) -> Bool {
        let entryGroup = AIQuota.providerGroup(for: entry.quota.provider)
        let entryKey = AIQuota.distinctAccountKey(for: entry)
        return quotas.contains { other in
            other.id.server == entry.id.server
                && AIQuota.providerGroup(for: other.quota.provider) == entryGroup
                && AIQuota.distinctAccountKey(for: other) != entryKey
        }
    }

    private func hasMultipleDefaultAccounts(for entry: AIQuota.Row) -> Bool {
        let entryGroup = AIQuota.providerGroup(for: entry.quota.provider)
        let defaultKeys = Set(
            quotas.filter { other in
                other.id.server == entry.id.server
                    && AIQuota.providerGroup(for: other.quota.provider) == entryGroup
                    && !other.isManagedAccount
            }.map(AIQuota.distinctAccountKey(for:))
        )
        return defaultKeys.count > 1
    }

    var body: some View {
        let accountCount = AIQuota.distinctAccountCount(in: quotas)
        let loadDisplay = ServerLoadDisplay.project(
            snapshot: liveServerLoad ?? initialServerLoad,
            fallbackServerName: serverName,
            fallbackActiveBots: fallbackActivity?.agents,
            fallbackActiveHelpers: fallbackActivity?.helpers,
            working: workingAgents?(),
            locale: L10n.renderLocale
        )

        VStack(alignment: .leading, spacing: 12) {
            HStack {
                Text("AI usage limits").font(.headline).accessibilityAddTraits(.isHeader)
                Spacer()
                if accountCount > 1 {
                    Text("\(accountCount) accounts")
                        .font(.caption)
                        .foregroundStyle(.secondary)
                        .monospacedDigit()
                }
            }

            ViewThatFits(in: .vertical) {
                quotaList()
                ScrollView {
                    quotaList()
                        .padding(.trailing, 4)
                }
            }
            .frame(maxHeight: 340)

            Text(AIQuota.footnote)
                .font(.caption).foregroundStyle(.secondary).fixedSize(horizontal: false, vertical: true)

            if loadDisplay.isVisible {
                Divider()
                serverLoadSection(loadDisplay)
            }
        }
        .padding(16)
        .frame(width: 332)
        .task {
            guard let refreshServerLoad else { return }
            let clock = ContinuousClock()
            while !Task.isCancelled {
                let nextPoll = clock.now + .seconds(15)
                if let fresh = await refreshServerLoad(), !Task.isCancelled {
                    liveServerLoad = fresh
                }
                do { try await clock.sleep(until: nextPoll) }
                catch { return }
            }
        }
    }

    private func quotaList() -> some View {
        VStack(alignment: .leading, spacing: 10) {
            ForEach(quotas) { entry in
                let quota = entry.quota
                let isActive = activeRowID != nil && entry.id == activeRowID
                let windows = [quota.weekly, quota.shortWindow].compactMap { $0 }
                let source = entry.displaySourceLabel(
                    hasMultipleAccountsForProvider: hasMultipleAccounts(for: entry),
                    hasMultipleDefaultAccountsForProvider: hasMultipleDefaultAccounts(for: entry)
                )
                VStack(alignment: .leading, spacing: 5) {
                    HStack(alignment: .firstTextBaseline, spacing: 6) {
                        Text([quota.provider, quota.planLabel].compactMap { $0 }.joined(separator: " · "))
                            .font(.callout.weight(.medium))
                            .lineLimit(1)
                            .layoutPriority(1)
                        Spacer(minLength: 4)
                        if quota.updatedMs > 0 {
                            Text("as of \(quota.updated.formatted(.relative(presentation: .named)))")
                                .font(.caption2).foregroundStyle(.secondary)
                        } else {
                            Text("Awaiting reading")
                                .font(.caption2).foregroundStyle(.secondary)
                        }
                    }
                    HStack(spacing: 6) {
                        Text(source)
                            .font(.caption)
                            .foregroundStyle(isActive ? .primary : .secondary)
                            .textSelection(.enabled)
                        if isActive {
                            Text("Current bot")
                                .font(.caption2.weight(.semibold))
                                .foregroundStyle(AppTheme.accentColor(for: accent))
                                .padding(.horizontal, 6)
                                .padding(.vertical, 1)
                                .background(AppTheme.accentColor(for: accent).opacity(0.14), in: Capsule())
                                .fixedSize()
                        }
                    }
                    if windows.isEmpty {
                        Text("Connected — awaiting first usage reading")
                            .font(.caption2)
                            .foregroundStyle(.secondary)
                    } else {
                        ForEach(Array(windows.enumerated()), id: \.offset) { _, window in
                            row(window)
                        }
                    }
                }
                .padding(isActive ? 8 : 0)
                .background(
                    isActive
                        ? RoundedRectangle(cornerRadius: 8, style: .continuous)
                            .fill(AppTheme.accentColor(for: accent).opacity(0.08))
                        : nil
                )
                .overlay(
                    isActive
                        ? RoundedRectangle(cornerRadius: 8, style: .continuous)
                            .strokeBorder(AppTheme.accentColor(for: accent).opacity(0.28), lineWidth: 1)
                        : nil
                )
                .accessibilityElement(children: .contain)
                .accessibilityIdentifier(isActive ? "quota.popover.activeAccount" : "quota.popover.account")
            }
        }
    }

    private func row(_ window: AIQuota.Window) -> some View {
        VStack(alignment: .leading, spacing: 3) {
            HStack {
                Text(AIQuota.name(of: window)).font(.caption)
                Spacer()
                Text("\(window.usedPercent)% used").font(.caption).monospacedDigit()
                    .foregroundStyle(AIQuotaMeter.textColor(window.usedPercent))
            }
            AIQuotaMeter(percent: window.usedPercent)
            if let reset = window.resetDate {
                let resetAt = reset.formatted(.dateTime.weekday(.abbreviated).hour().minute())
                let countdown = AIQuota.resetCountdown(to: reset).map { " · \($0)" } ?? ""
                Text("Resets \(resetAt)\(countdown)")
                    .font(.caption2).foregroundStyle(.secondary)
            }
        }
        .contentShape(Rectangle())
        .help(HoverHelp.quotaWindow(window) + "\n" + HoverHelp.quotaMeaning)
    }

    private func serverLoadSection(_ display: ServerLoadDisplay) -> some View {
        VStack(alignment: .leading, spacing: 6) {
            HStack(alignment: .firstTextBaseline) {
                Text("Server Load")
                    .font(.subheadline.weight(.semibold))
                    .accessibilityAddTraits(.isHeader)
                Spacer()
                if let host = display.hostLabel {
                    Text(host)
                        .font(.caption)
                        .foregroundStyle(.secondary)
                        .lineLimit(1)
                        .truncationMode(.middle)
                        .textSelection(.enabled)
                }
            }
            if let cpu = display.cpuLine {
                serverLoadMetric(label: "CPU", value: cpu, help: HoverHelp.cpuLine)
            }
            if let memory = display.memoryLine {
                serverLoadMetric(label: "Memory", value: memory, help: HoverHelp.memoryLine)
            }
            if let activity = display.activityLine {
                serverLoadMetric(label: "Active", value: activity, help: HoverHelp.activityLine)
            }
            if let working = display.workingLine {
                serverLoadMetric(label: L10n.tr("Working"), value: working, help: HoverHelp.workingLine)
                    .accessibilityElement(children: .ignore)
                    .accessibilityAddTraits(.isStaticText)
                    .accessibilityLabel(L10n.tr("Working"))
                    .accessibilityValue(working)
                    .accessibilityIdentifier("quota.popover.workingAgents")
            }
        }
        .accessibilityElement(children: .contain)
        .accessibilityIdentifier("quota.popover.serverLoad")
    }

    private func serverLoadMetric(label: String, value: String, help: String) -> some View {
        HStack(alignment: .firstTextBaseline, spacing: 8) {
            Text(label)
                .font(.caption)
                .foregroundStyle(.secondary)
                .fixedSize()
                .frame(minWidth: 50, alignment: .leading)
            Text(value)
                .font(.caption)
                .monospacedDigit()
                .foregroundStyle(.primary)
                .frame(maxWidth: .infinity, alignment: .trailing)
                .lineLimit(1)
                .minimumScaleFactor(0.85)
        }
        .contentShape(Rectangle())
        .help(help)
    }
}

struct AIQuotaMeter: View {
    let percent: Int
    @AppStorage("accent") private var accent = AppTheme.defaultAccent

    static func fill(_ percent: Int, accent: String) -> Color {
        switch AIQuota.level(percent) {
        case .critical: .red
        case .high: AppColor.caution
        case .normal: AppTheme.accentColor(for: accent)
        }
    }

    static func textColor(_ percent: Int) -> Color {
        switch AIQuota.level(percent) {
        case .critical: .red
        case .high: AppColor.caution
        case .normal: .secondary
        }
    }

    var body: some View {
        GeometryReader { geometry in
            ZStack(alignment: .leading) {
                Capsule().fill(AppColor.selection)
                Capsule().fill(Self.fill(percent, accent: accent))
                    .frame(width: geometry.size.width * CGFloat(min(max(percent, 0), 100)) / 100)
            }
        }
        .frame(height: 4)
        .accessibilityElement(children: .ignore)
        .accessibilityLabel("Used").accessibilityValue("\(percent)%")
    }
}
