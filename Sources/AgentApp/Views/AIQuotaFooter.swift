import SwiftUI

/// The sidebar footer's line of AI usage limits: one short meter per account that reports one, the weekly
/// limit where there is one. A click shows each account's windows, when they reset and how old the reading is.
struct AIQuotaFooter: View {
    let quotas: [AIQuota]
    @State private var showing = false

    var body: some View {
        Button { showing.toggle() } label: {
            HStack(spacing: 10) {
                ForEach(quotas, id: \.provider) { quota in
                    if let window = quota.weekly ?? quota.shortWindow {
                        HStack(spacing: 4) {
                            Text(quota.provider)
                            AIQuotaMeter(percent: window.usedPercent).frame(width: 28)
                            Text("\(window.usedPercent)%").monospacedDigit()
                                .foregroundStyle(AIQuotaMeter.textColor(window.usedPercent))
                        }
                    }
                }
                Spacer(minLength: 0)
            }.contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .help("AI usage limits")
        .accessibilityLabel("AI usage limits")
        .accessibilityValue(quotas.compactMap { quota in
            (quota.weekly ?? quota.shortWindow).map { "\(quota.provider) \($0.usedPercent)%" }
        }.joined(separator: ", "))
        .popover(isPresented: $showing, arrowEdge: .top) { AIQuotaDetails(quotas: quotas) }
    }
}

struct AIQuotaDetails: View {
    let quotas: [AIQuota]

    var body: some View {
        VStack(alignment: .leading, spacing: 14) {
            Text("AI usage limits").font(.headline).accessibilityAddTraits(.isHeader)
            ForEach(quotas, id: \.provider) { quota in
                VStack(alignment: .leading, spacing: 5) {
                    HStack {
                        Text([quota.provider, quota.planLabel].compactMap { $0 }.joined(separator: " · ")).font(.callout.weight(.medium))
                        Spacer()
                        Text("as of \(quota.updated.formatted(.relative(presentation: .named)))").font(.caption).foregroundStyle(.secondary)
                    }
                    ForEach(Array([quota.weekly, quota.shortWindow].compactMap { $0 }.enumerated()), id: \.offset) { _, window in
                        row(window)
                    }
                }
            }
            Text("Shown for AIs that report their limits. Codex reports its own; others are not shown yet.")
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
