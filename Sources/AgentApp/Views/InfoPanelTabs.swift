import SwiftUI

extension AgentInfoTab {
    var symbol: String {
        switch self {
        case .approvals: "checkmark.shield"
        case .overview: "info.circle"
        case .team: "person.2"
        case .model: "cpu"
        case .routines: "clock.arrow.2.circlepath"
        case .skills: "puzzlepiece.extension"
        case .media: "photo.on.rectangle"
        case .desktop: "macwindow"
        }
    }

}

extension AppStore {
    func infoTabs(for bot: Bot) -> [AgentInfoTab] {
        if bot.sampleProfile != nil { return [.overview, .approvals, .routines, .model, .media] }
        guard bot.backend == .herdr else { return [.overview, .media] }
        return hasBrowserBox(bot) ? AgentInfoTab.allCases : AgentInfoTab.allCases.filter { $0 != .desktop }
    }

    /// Only one bot per server has the browser (and so the Desktop tab): the one the server names
    /// (`GET /api/browser-box/bot`); every bot on an older server, which gives each bot a box; the main bot
    /// until the server has answered.
    func hasBrowserBox(_ bot: Bot) -> Bool {
        switch browserBoxBots[herdrServer(for: bot).id] {
        case .bot(let holder): holder == bot.id.uuidString.lowercased()
        case .everyBot: true
        case nil: createsHerdrBots(bot)
        }
    }

    /// Asks the bot's server which bot has the browser (a cheap route: no container runtime is asked). Also after
    /// each of a bot's replies, so a browser given from the command line (whose notice the bot answers) shows.
    func refreshBrowserBoxBot(for bot: Bot) async {
        guard bot.backend == .herdr, bot.sampleProfile == nil else { return }
        let server = herdrServer(for: bot)
        guard let client = try? herdrClient(for: server), let holder = try? await client.browserBoxHolder() else { return }
        if browserBoxBots[server.id] != holder { browserBoxBots[server.id] = holder }
    }

    /// The tab the panel shows: the chosen one when this agent has it, else Overview (`infoTab` itself is left alone so
    /// the choice comes back on an agent that has the tab).
    func visibleInfoTab(for bot: Bot) -> AgentInfoTab { infoTabs(for: bot).contains(infoTab) ? infoTab : .overview }

    /// Opens the panel on `tab`.
    func openInfoTab(_ tab: AgentInfoTab, at width: CGFloat? = nil) { inspectorTerminal = nil; infoTab = tab; revealDetails(at: width) }
}

struct InfoTabBar: View {
    let tabs: [AgentInfoTab]
    let selection: AgentInfoTab
    let select: (AgentInfoTab) -> Void

    var body: some View {
        ViewThatFits(in: .horizontal) {
            HStack(spacing: 3) {
                primaryTabs
                MoreInfoSections(tabs: Array(tabs.dropFirst(3)), selection: selection, select: select)
            }.fixedSize()
            MoreInfoSections(tabs: tabs, selection: selection, select: select)
        }.frame(maxWidth: .infinity, alignment: .leading).padding(.horizontal, 6)
    }

    private var primaryTabs: some View {
        HStack(spacing: 2) {
            ForEach(tabs.prefix(3), id: \.self) { tab in
                let selected = selection == tab
                Button { select(tab) } label: {
                    Text(tab.rawValue).font(.system(size: 12, weight: selected ? .semibold : .medium))
                        .lineLimit(1).padding(.horizontal, 5).padding(.vertical, 5)
                        .foregroundStyle(selected ? Color.primary : AppColor.secondaryText)
                        .background {
                            if selected {
                                let segment = RoundedRectangle(cornerRadius: 4)
                                segment.fill(AppColor.raised).overlay { segment.strokeBorder(AppColor.outline) }
                            }
                        }
                        .contentShape(Rectangle())
                }.buttonStyle(.plain)
                    .accessibilityLabel(tab.rawValue).accessibilityAddTraits(selected ? .isSelected : [])
            }
        }
        .padding(2).background(AppColor.selection, in: RoundedRectangle(cornerRadius: 6))
        .overlay { RoundedRectangle(cornerRadius: 6).strokeBorder(AppColor.separator) }

    }
}

struct MoreInfoSections: View {
    let tabs: [AgentInfoTab]
    let selection: AgentInfoTab
    let select: (AgentInfoTab) -> Void
    @State private var open = false

    var body: some View {
        if !tabs.isEmpty {
            Button { open.toggle() } label: {
                HStack(spacing: 3) {
                    Text(tabs.contains(selection) ? selection.rawValue : "More")
                    Image(systemName: "chevron.down").font(.caption2)
                }.lineLimit(1)
            }
            .controlSize(.small).fixedSize()
            .help("Model, team, skills and media")
            .accessibilityLabel(tabs.contains(.overview) ? "Details section" : "More Details sections")
            .accessibilityAddTraits(tabs.contains(selection) ? .isSelected : [])
            .accessibilityValue(tabs.contains(selection) ? selection.rawValue : "")
            .popover(isPresented: $open, arrowEdge: .top) {
                VStack(alignment: .leading, spacing: 2) {
                    ForEach(tabs, id: \.self) { tab in
                        Button {
                            open = false
                            select(tab)
                        } label: {
                            HStack(spacing: 8) {
                                Image(systemName: tab.symbol).frame(width: 16)
                                Text(tab.rawValue)
                                Spacer()
                                if tab == selection { Image(systemName: "checkmark") }
                            }.padding(6).contentShape(Rectangle())
                        }.buttonStyle(.plain).accessibilityAddTraits(tab == selection ? .isSelected : [])
                    }
                }.padding(6).frame(width: 148)
            }
        }
    }
}
