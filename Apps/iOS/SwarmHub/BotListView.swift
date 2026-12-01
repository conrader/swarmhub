import SwiftUI

struct BotListView: View {
    @EnvironmentObject private var store: MobileStore
    @State private var search = ""
    @State private var path: [String] = []

    private var shown: [Bot] {
        let query = search.trimmingCharacters(in: .whitespaces)
        return query.isEmpty ? store.bots : store.bots.filter { $0.name.localizedCaseInsensitiveContains(query) }
    }

    var body: some View {
        NavigationStack(path: $path) {
            List {
                if let problem = store.problem {
                    Label(problem, systemImage: "wifi.exclamationmark").font(.footnote).foregroundStyle(.orange)
                }
                ForEach(shown) { bot in
                    NavigationLink(value: bot.id) { BotRow(bot: bot, main: bot.id == store.mainBot, mission: store.missions[bot.id]) }
                }
            }
            .overlay {
                if store.bots.isEmpty && !store.refreshing && store.problem == nil {
                    EmptyDestination(title: "No bots yet", symbol: "person.2", description: "Bots you create in SwarmHub for Mac appear here.")
                }
            }
            .searchable(text: $search, prompt: "Bots")
            .refreshable { await store.refresh() }
            .navigationTitle("Bots")
            .onChange(of: store.bots) { _, bots in
                if let name = store.openAtLaunch, let bot = bots.first(where: { $0.name == name }) {
                    store.openAtLaunch = nil
                    path = [bot.id]
                }
            }
            .navigationDestination(for: String.self) { id in
                if let bot = store.bots.first(where: { $0.id == id }) { ChatView(bot: bot) }
            }
        }
    }
}

struct BotRow: View {
    let bot: Bot
    let main: Bool
    let mission: Mission?

    var body: some View {
        HStack(spacing: 12) {
            AgentMark(color: Self.colour(for: bot.id), size: 40)
            VStack(alignment: .leading, spacing: 2) {
                HStack(spacing: 5) {
                    Text(bot.name).font(.headline)
                    if main { Image(systemName: "star.fill").font(.caption2).foregroundStyle(.yellow).accessibilityLabel("Main bot") }
                }
                if let mission, mission.state != "stopped" {
                    Label(mission.objective, systemImage: "flag").font(.footnote).foregroundStyle(.secondary).lineLimit(1)
                } else if !bot.model.isEmpty, bot.model != "@provider-default" {
                    Text(bot.model).font(.footnote).foregroundStyle(.secondary).lineLimit(1)
                }
            }
            Spacer()
            if bot.unread > 0 {
                Text("\(bot.unread)").font(.caption.bold()).foregroundStyle(.white)
                    .padding(.horizontal, 7).padding(.vertical, 2).background(.tint, in: Capsule())
                    .accessibilityLabel("\(bot.unread) unread")
            }
        }
        .padding(.vertical, 2)
    }

    static func colour(for id: String) -> String {
        ["blue", "orange", "green", "purple"][id.unicodeScalars.reduce(0) { $0 + Int($1.value) } % 4]
    }
}
