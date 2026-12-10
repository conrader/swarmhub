import SwiftUI

struct ComposerContextUsageReading: Equatable {
    enum Level: Equatable {
        case normal, amber, caution
    }

    let percent: Int
    let contextTokens: Int64
    let windowTokens: Int64

    init?(usage: HerdrClient.SessionUsage?) {
        guard let usage, let percent = usage.contextPercent,
              let contextTokens = usage.contextTokens, let windowTokens = usage.windowTokens else { return nil }
        self.percent = percent
        self.contextTokens = contextTokens
        self.windowTokens = windowTokens
    }

    var progress: Double { Double(percent) / 100 }

    var level: Level {
        switch percent {
        case 90...: .caution
        case 75...: .amber
        default: .normal
        }
    }

    var details: String {
        "\(contextTokens.formatted()) / \(windowTokens.formatted()) tokens (\(percent)%)"
    }
}

struct ComposerContextUsage: View {
    let store: AppStore
    let bot: Bot
    @ObservedObject var usageEntry: BotUsageEntry

    var body: some View {
        let server = store.herdrServer(for: bot)
        let _ = (store.herdrPolling.botBox(for: bot.id).presenceRevision, store.herdrPolling.rosters.rostersByServer[server.id])
        let usage = usageEntry.usage ?? store.herdrPresence(for: bot)?.usage
        if let reading = ComposerContextUsageReading(usage: usage) {
            ComposerContextUsageButton(store: store, bot: bot, reading: reading)
                .id(bot.id)
                .fixedSize()
        }
    }
}

private struct ComposerContextUsageButton: View {
    let store: AppStore
    let bot: Bot
    let reading: ComposerContextUsageReading
    @State private var showsPopover = false
    @State private var notice = ""

    private var tint: Color {
        switch reading.level {
        case .normal: .secondary
        case .amber: AppColor.caution
        case .caution: AppColor.failure
        }
    }

    var body: some View {
        Button {
            showsPopover.toggle()
        } label: {
            ZStack {
                Circle().strokeBorder(.secondary.opacity(0.25), lineWidth: 2)
                Circle().inset(by: 1).trim(from: 0, to: reading.progress)
                    .stroke(tint, style: StrokeStyle(lineWidth: 2, lineCap: .round))
                    .rotationEffect(.degrees(-90))
            }
            .frame(width: 16, height: 16)
            .frame(width: ComposerMetrics.control, height: ComposerMetrics.control)
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .help(reading.details)
        .accessibilityLabel("Context window usage")
        .accessibilityValue(reading.details)
        .accessibilityIdentifier("composer.contextUsage")
        .popover(isPresented: $showsPopover, arrowEdge: .top) {
            BotStoreAware(bot: bot) { relay in
                VStack(alignment: .leading, spacing: 8) {
                    Text("Context window").font(.headline)
                    Text(reading.details).monospacedDigit()
                    SummarizeBotButtonBody(store: relay.store, bot: bot, compact: true) { notice = $0 }
                    if !notice.isEmpty {
                        Text(notice).font(.caption).textSelection(.enabled)
                    }
                }
                .padding()
                .frame(idealWidth: 250)
            }
        }
    }
}
