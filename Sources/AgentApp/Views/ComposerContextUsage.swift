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
            ComposerContextUsageDetails(store: store, bot: bot, reading: reading)
                .id(bot.id)
                .fixedSize()
        } else {
            Text("Context usage unavailable").padding()
        }
    }
}

private struct ComposerContextUsageDetails: View {
    let store: AppStore
    let bot: Bot
    let reading: ComposerContextUsageReading
    @State private var notice = ""

    var body: some View {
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
