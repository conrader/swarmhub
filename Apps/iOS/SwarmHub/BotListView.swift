import SwiftUI
@preconcurrency import BotAvatarsKit

/// Where a row leads: a bot's chat, or a helper's conversation.
enum BotRoute: Hashable {
    case bot(String)
    case helper(SessionRef, title: String)
}

/// The bots as the Mac's sidebar shows them: Pinned, the Mac's sections in its order (folded ones folded), then
/// the rest, each bot with its running and recently finished helpers under it.
struct BotListView: View {
    @EnvironmentObject private var store: MobileStore
    @State private var search = ""
    @State private var path: [BotRoute] = []

    private var sections: [BotListSection] {
        let query = search.trimmingCharacters(in: .whitespaces)
        guard query.isEmpty else {
            let found = store.bots.filter { $0.name.localizedCaseInsensitiveContains(query) }
            return [BotListSection(id: "search", title: nil, kind: .rest, collapsed: false, bots: BotListModel.newestFirst(found))]
        }
        return BotListModel.sections(store.bots, layout: store.layout, folds: store.folds)
    }

    var body: some View {
        NavigationStack(path: $path) {
            List {
                ConnectionBanner()
                if let problem = store.problem {
                    Label(problem, systemImage: "exclamationmark.triangle").font(.footnote).foregroundStyle(.orange)
                }
                ForEach(sections) { section in
                    if let title = section.title {
                        Section {
                            if !section.collapsed { rows(section.bots) }
                        } header: {
                            SectionHeader(title: title, count: section.bots.count, collapsed: section.collapsed,
                                          unread: section.bots.contains { $0.unread > 0 }) {
                                withAnimation(.snappy) { store.folds[section.id] = !section.collapsed }
                            }
                        }
                    } else {
                        Section { rows(section.bots) }
                    }
                }
            }
            .listStyle(.plain)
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
                    path = [.bot(bot.id)]
                }
            }
            .navigationDestination(for: BotRoute.self) { route in
                switch route {
                case .bot(let id):
                    if let bot = store.bots.first(where: { $0.id == id }) { ChatView(bot: bot) }
                case .helper(let session, let title):
                    HelperTranscriptView(session: session, title: title)
                }
            }
        }
    }

    @ViewBuilder private func rows(_ bots: [Bot]) -> some View {
        ForEach(bots) { bot in
            NavigationLink(value: BotRoute.bot(bot.id)) {
                BotRow(bot: bot, main: bot.main || bot.id == store.mainBot, mission: store.missions[bot.id],
                       look: store.look(of: bot), activity: store.activity(of: bot))
            }
            ForEach(store.helperRows(of: bot)) { helper in
                if let session = helper.transcript {
                    NavigationLink(value: BotRoute.helper(session, title: helper.name)) { HelperRowView(helper: helper) }
                } else {
                    HelperRowView(helper: helper)
                }
            }
        }
    }
}

/// A section's name, the way the Mac's sidebar shows it, and a tap to fold or open it on this phone.
struct SectionHeader: View {
    let title: String
    let count: Int
    let collapsed: Bool
    let unread: Bool
    let toggle: () -> Void

    var body: some View {
        Button(action: toggle) {
            HStack(spacing: 6) {
                Image(systemName: "chevron.right").font(.caption2.weight(.semibold))
                    .rotationEffect(.degrees(collapsed ? 0 : 90))
                Text(title).font(.footnote.weight(.semibold))
                if collapsed {
                    Text("\(count)").font(.caption2).foregroundStyle(.secondary)
                    if unread { Circle().fill(.tint).frame(width: 6, height: 6).accessibilityLabel("Unread") }
                }
                Spacer()
            }
            .foregroundStyle(.secondary)
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .accessibilityLabel("\(title), \(collapsed ? "folded" : "open")")
        .accessibilityHint(collapsed ? "Shows its bots" : "Hides its bots")
    }
}

/// "Can't reach …" once a refresh has failed twice or the server has not answered for ten seconds, with when the
/// list was last updated; the Tailscale hint stays.
struct ConnectionBanner: View {
    @EnvironmentObject private var store: MobileStore

    var body: some View {
        TimelineView(.periodic(from: .now, by: 1)) { context in
            if case .unreachable(let updated) = store.health.banner(at: context.date) {
                VStack(alignment: .leading, spacing: 2) {
                    Label("Can't reach \(store.serverName)", systemImage: "wifi.exclamationmark").font(.footnote.weight(.semibold))
                    Text([updated.map { ConnectionHealth.updatedText($0) }, "Check that Tailscale is on."].compactMap { $0 }.joined(separator: " · "))
                        .font(.caption).foregroundStyle(.secondary)
                }
                .foregroundStyle(.orange)
                .accessibilityElement(children: .combine)
            }
        }
    }
}

struct BotRow: View {
    let bot: Bot
    let main: Bool
    let mission: Mission?
    let look: PhoneLayout.Look?
    let activity: BotActivity

    var body: some View {
        HStack(spacing: 12) {
            BotMark(bot: bot, look: look, size: 40, working: activity == .working)
            VStack(alignment: .leading, spacing: 2) {
                HStack(spacing: 5) {
                    Text(bot.name).font(.headline).lineLimit(1)
                    if main { Image(systemName: "star.fill").font(.caption2).foregroundStyle(.yellow).accessibilityLabel("Main bot") }
                    if let mission, mission.state != "stopped" {
                        Image(systemName: "flag.fill").font(.caption2).foregroundStyle(.secondary).accessibilityLabel("Mission: \(mission.objective)")
                    }
                    Spacer(minLength: 4)
                    if let at = bot.last?.atMs {
                        Text(BotListModel.listTime(at)).font(.caption)
                            .foregroundStyle(bot.unread > 0 ? AnyShapeStyle(.tint) : AnyShapeStyle(.secondary))
                    }
                }
                HStack(spacing: 6) {
                    if let label = activity.label {
                        ActivityLabel(activity: activity, label: label)
                    }
                    if let preview = BotListModel.preview(bot.last) {
                        Text(preview).font(.subheadline).foregroundStyle(.secondary).lineLimit(1)
                    } else if activity == .idle, !bot.model.isEmpty, bot.model != "@provider-default" {
                        Text(bot.model).font(.subheadline).foregroundStyle(.secondary).lineLimit(1)
                    }
                    Spacer(minLength: 4)
                    if bot.unread > 0 {
                        Text("\(bot.unread)").font(.caption.bold()).foregroundStyle(.white)
                            .padding(.horizontal, 7).padding(.vertical, 2).background(.tint, in: Capsule())
                            .accessibilityLabel("\(bot.unread) unread")
                    }
                }
            }
        }
        .padding(.vertical, 2)
    }

    static func colour(for id: String) -> String {
        ["blue", "orange", "green", "purple"][id.unicodeScalars.reduce(0) { $0 + Int($1.value) } % 4]
    }
}

/// Working (green) or waiting for you (orange), always with its word.
struct ActivityLabel: View {
    let activity: BotActivity
    let label: String

    var body: some View {
        let tint = activity == .working ? Color.green : Color.orange
        HStack(spacing: 4) {
            Circle().fill(tint).frame(width: 7, height: 7)
            Text(label).font(.caption.weight(.medium)).foregroundStyle(tint)
        }
        .fixedSize()
        .accessibilityElement(children: .combine)
    }
}

/// A helper under its bot: indented, with its state and model.
struct HelperRowView: View {
    let helper: HelperRow

    var body: some View {
        HStack(spacing: 8) {
            Image(systemName: "terminal").font(.caption).foregroundStyle(.secondary).frame(width: 18)
            VStack(alignment: .leading, spacing: 1) {
                Text(helper.name).font(.subheadline).lineLimit(1)
                HStack(spacing: 4) {
                    if helper.working { Circle().fill(.green).frame(width: 6, height: 6) }
                    Text([helper.state, helper.model].filter { !$0.isEmpty }.joined(separator: " · "))
                        .font(.caption).foregroundStyle(helper.working ? AnyShapeStyle(.green) : AnyShapeStyle(.secondary)).lineLimit(1)
                }
            }
        }
        .padding(.leading, 52 + CGFloat(helper.depth) * 14)
        .accessibilityElement(children: .combine)
        .accessibilityLabel("Helper \(helper.name), \(helper.state)\(helper.model.isEmpty ? "" : ", \(helper.model)")")
    }
}

/// The bot's avatar as the Mac draws it: its mark through BotAvatarsKit, moving only while it works. A bot without
/// a mark from the Mac (a classic avatar, or an older workspace) keeps the list's own mark.
struct BotMark: View {
    let bot: Bot
    let look: PhoneLayout.Look?
    var size: CGFloat = 40
    var working = false
    @Environment(\.colorScheme) private var scheme
    @Environment(\.accessibilityReduceMotion) private var reduceMotion

    var body: some View {
        if let mark = BotListModel.mark(look, botID: bot.id, dark: scheme == .dark) {
            BotAvatar(type: mark.type, state: working ? .working : .default, size: Double(size), color: BotColor(mark.hex),
                      brightness: 1, saturation: 1, paused: reduceMotion || !working, seed: mark.seed, shading: .flat, rim: 0,
                      interactive: false)
                .frame(width: size, height: size)
                .allowsHitTesting(false)
                .accessibilityHidden(true)
        } else {
            AgentMark(color: BotRow.colour(for: bot.id), size: size)
        }
    }
}

/// What a helper was asked and answered, read-only.
struct HelperTranscriptView: View {
    @EnvironmentObject private var store: MobileStore
    let session: SessionRef
    let title: String
    @State private var lines: [ChatLine] = []
    @State private var problem: String?
    @State private var loaded = false

    var body: some View {
        ScrollView {
            LazyVStack(alignment: .leading, spacing: 10) {
                if let problem {
                    Label(problem, systemImage: "exclamationmark.triangle").font(.footnote).foregroundStyle(.orange)
                }
                if loaded && lines.isEmpty && problem == nil {
                    EmptyDestination(title: "Nothing saved yet", symbol: "terminal", description: "The helper's task and answer appear here once the workspace has them.")
                }
                ForEach(ChatTimeline.entries(lines)) { entry in
                    if let day = entry.dayTitle {
                        DayLine(title: day)
                    } else if let line = entry.line {
                        LineView(line: line, time: entry.time) { _, _ in }
                    }
                }
            }
            .padding(.horizontal, 14).padding(.vertical, 10)
        }
        .navigationTitle(title)
        .navigationBarTitleDisplayMode(.inline)
        .task(id: session) {
            while !Task.isCancelled {
                do { lines = try await store.helperTranscript(session); problem = nil } catch { problem = error.localizedDescription }
                loaded = true
                try? await Task.sleep(for: .seconds(5))
            }
        }
    }
}
