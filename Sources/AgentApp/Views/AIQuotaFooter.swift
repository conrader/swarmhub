import SwiftUI

struct QuotaServerLoad: View {
    @EnvironmentObject private var store: AppStore
    @State private var load: Double?
    let server: HerdrServer

    private func count(_ value: Int?, short: String, label: String) -> some View {
        let amount = value.map { String($0) } ?? "—"
        let description = "Working \(label) on \(server.name)"
        return Text("\(short) \(amount)")
            .monospacedDigit().fixedSize()
            .help("\(description): \(value == nil ? "unavailable" : amount)")
            .accessibilityLabel(description)
            .accessibilityValue(value == nil ? "Unavailable" : amount)
    }

    var body: some View {
        let activity = store.helperRosters[server.id]?.activity(for: server)
        HStack(spacing: 6) {
            if let load {
                let value = load.formatted(.number.precision(.fractionLength(2)))
                Text("1m load \(value)")
                    .monospacedDigit().fixedSize()
                    .help("One-minute load average for \(server.name)")
                    .accessibilityLabel("One-minute load average for \(server.name)")
                    .accessibilityValue(value)
            }
            count(activity?.agents, short: "A", label: "agents")
            count(activity?.helpers, short: "H", label: "helpers")
        }.padding(.leading, 8).task {
            let clock = ContinuousClock()
            while !Task.isCancelled {
                let nextPoll = clock.now + .seconds(60)
                let reading = try? await store.herdrClient(for: server).serverLoadAverage()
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
    @State private var showing = false

    private var helpText: String {
        if let selected, let window = selected.row.quota.weekly ?? selected.row.quota.shortWindow {
            return "\(selected.row.quota.provider) (\(selected.row.sourceLabel), \(AIQuota.name(of: window))): \(window.usedPercent)% used — Click for all AI usage limits"
        }
        return "AI usage limits"
    }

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
        .help(helpText)
        .accessibilityLabel("AI usage limits")
        .accessibilityValue(accessibilityValueText)
        .popover(isPresented: $showing, arrowEdge: .top) { AIQuotaDetails(quotas: quotas) }
    }
}

struct AIQuotaDetails: View {
    let quotas: [AIQuota.Row]

    var body: some View {
        VStack(alignment: .leading, spacing: 14) {
            Text("AI usage limits").font(.headline).accessibilityAddTraits(.isHeader)
            ForEach(quotas) { entry in
                let quota = entry.quota
                VStack(alignment: .leading, spacing: 5) {
                    HStack {
                        Text([quota.provider, quota.planLabel].compactMap { $0 }.joined(separator: " · ")).font(.callout.weight(.medium))
                        Spacer()
                        Text("as of \(quota.updated.formatted(.relative(presentation: .named)))").font(.caption).foregroundStyle(.secondary)
                    }
                    Text(entry.sourceLabel).font(.caption).textSelection(.enabled)
                    ForEach(Array([quota.weekly, quota.shortWindow].compactMap { $0 }.enumerated()), id: \.offset) { _, window in
                        row(window)
                    }
                }
            }
            Text(AIQuota.footnote)
                .font(.caption).foregroundStyle(.secondary).fixedSize(horizontal: false, vertical: true)
        }
        .padding(16).frame(width: 300)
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
                Text("Resets \(reset.formatted(.dateTime.weekday(.abbreviated).hour().minute()))")
                    .font(.caption2).foregroundStyle(.secondary)
            }
        }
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
