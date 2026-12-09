import SwiftUI

extension AgentInfoTab {
    var symbol: String {
        switch self {
        case .approvals: "checkmark.shield"
        case .overview: "info.circle"
        case .todos: "checklist"
        case .team: "person.2"
        case .model: "cpu"
        case .skills: "puzzlepiece.extension"
        case .media: "photo.on.rectangle"
        case .desktop: "macwindow"
        }
    }

}

extension AppStore {
    func infoTabs(for bot: Bot) -> [AgentInfoTab] {
        if bot.sampleProfile != nil { return [.overview, .todos, .approvals, .model, .media] }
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
    /// each of a bot's replies, so a new main bot (which holds the browser by default) shows.
    func refreshBrowserBoxBot(for bot: Bot) async {
        guard bot.backend == .herdr, bot.sampleProfile == nil else { return }
        await refreshBrowserBoxHolder(on: herdrServer(for: bot), force: true)
    }

    /// The holder for the globe in the sidebar: read with the helpers' poll, at most once a minute per server.
    func refreshBrowserBoxHolder(on server: HerdrServer, force: Bool = false) async {
        if !force, let read = browserBoxHolderReads[server.id], Date.now.timeIntervalSince(read) < 60 { return }
        browserBoxHolderReads[server.id] = .now
        guard let client = try? herdrClient(for: server), let holder = try? await client.browserBoxHolder() else { return }
        if browserBoxBots[server.id] != holder { browserBoxBots[server.id] = holder }
    }

    /// The bot that holds its server's Browser Box, which wears the globe (`BrowserBotBadge`): the bot the server
    /// names, the main bot until it has answered, nobody on an older server (every bot has a box there).
    func isBrowserBot(_ bot: Bot) -> Bool {
        guard bot.backend == .herdr, bot.sampleProfile == nil else { return false }
        if case .everyBot = browserBoxBots[herdrServer(for: bot).id] { return false }
        return hasBrowserBox(bot)
    }

    /// The bot on `bot`'s server that holds the Browser Box (nil: nobody, or an older server).
    func browserBot(for bot: Bot) -> Bot? {
        let server = herdrServer(for: bot)
        return herdrBots(on: server).first { isBrowserBot($0) }
    }

    /// What a bot's Desktop tab shows: the box's controls on the holder; on every other bot one line that points to it.
    func browserBoxSection(for bot: Bot) -> BrowserBoxSection {
        if hasBrowserBox(bot) { return .controls }
        return browserBot(for: bot).map { .elsewhere($0.id) } ?? .nobody
    }

    /// "Go to Jarvis": the holder's chat, with its Desktop tab open.
    func goToBrowserBot(from bot: Bot) {
        guard let holder = browserBot(for: bot) else { return }
        openAndFocusComposer(.bot(holder))
        openInfoTab(.desktop)
    }

    /// The one screen connection of a bot's box, shared by its Desktop tab and its window, kept while the person reads
    /// other chats (`BrowserBoxModel.detach`).
    func browserBoxSession(bot: UUID, server: HerdrServer) -> BrowserBoxModel {
        let key = "\(server.id)/\(bot.uuidString)"
        if let session = browserBoxSessions[key], session.serverAddress == server.address { return session }
        // The server's address changed: the old connection ends after this view update, not during it.
        if let old = browserBoxSessions[key] { Task { @MainActor in old.close() } }
        let session = BrowserBoxModel(bot: bot, serverID: server.id, serverAddress: server.address)
        session.client = { [weak self, server] in
            guard let self else { throw HerdrClient.Failure.invalidURL }
            return try self.herdrClient(for: server)
        }
        session.onToggleExpand = { [weak self, server] in
            guard let self else { return }
            let resolvedServer = self.bots.first(where: { $0.id == bot }).map { self.herdrServer(for: $0) } ?? server
            let botName = self.bots.first(where: { $0.id == bot })?.name ?? "Agent"
            self.toggleExpandedBrowserBox(BrowserBoxWindowRequest(server: resolvedServer, bot: bot, botName: botName))
        }
        session.onClosed = { [weak self, weak session] in
            guard let self, let session, self.browserBoxSessions[key] === session else { return }
            self.browserBoxSessions[key] = nil
        }
        browserBoxSessions[key] = session
        return session
    }

    /// Expands a bot's Browser Box into the full-window overlay (ignored while its floating window is open).
    func expandBrowserBox(_ request: BrowserBoxWindowRequest) {
        guard !browserBoxWindows.contains(request.bot) else { return }
        if expandedBrowserBox != request { expandedBrowserBox = request }
    }

    /// Collapses the full-window Browser Box overlay back into the Details panel.
    func collapseBrowserBox() {
        if expandedBrowserBox != nil { expandedBrowserBox = nil }
    }

    /// Toggles the full-window Browser Box overlay for `request`.
    func toggleExpandedBrowserBox(_ request: BrowserBoxWindowRequest) {
        if expandedBrowserBox == request {
            expandedBrowserBox = nil
        } else {
            expandBrowserBox(request)
        }
    }

    /// Closes the connections of bots that no longer hold their server's browser, and those hidden too long.
    func dropBrowserBoxSessions(now: Date = .now) {
        if let expanded = expandedBrowserBox {
            let holder = browserBoxBots[expanded.server.id]
            let stillHolds = switch holder {
            case .bot(let id): id == expanded.bot.uuidString.lowercased()
            case .everyBot, nil: true
            }
            if !stillHolds { expandedBrowserBox = nil }
        }
        for (key, session) in browserBoxSessions {
            let holder = browserBoxBots[session.serverID]
            let stillHolds = switch holder {
            case .bot(let id): id == session.bot.uuidString.lowercased()
            case .everyBot, nil: true
            }
            if !stillHolds || session.closeIfIdle(now: now) && session.hidden {
                session.close()
                browserBoxSessions[key] = nil
            }
        }
    }

    /// The tab the panel shows: the chosen one when this agent has it, else Overview (`infoTab` itself is left alone so
    /// the choice comes back on an agent that has the tab).
    func visibleInfoTab(for bot: Bot) -> AgentInfoTab { visibleInfoTab(for: bot, requested: infoTab) }
    func visibleInfoTab(for bot: Bot, requested: AgentInfoTab) -> AgentInfoTab { infoTabs(for: bot).contains(requested) ? requested : .overview }

    /// Opens the panel on `tab`.
    func openInfoTab(_ tab: AgentInfoTab, at width: CGFloat? = nil) { inspectorTerminal = nil; infoTab = tab; revealDetails(at: width) }
}

struct InfoTabBar: View {
    let tabs: [AgentInfoTab]
    let selection: AgentInfoTab
    let select: (AgentInfoTab) -> Void

    var body: some View {
        ViewThatFits(in: .horizontal) {
            HStack(spacing: 6) {
                primaryTabs
                MoreInfoSections(tabs: Array(tabs.dropFirst(3)), selection: selection, select: select)
            }.fixedSize()
            MoreInfoSections(tabs: tabs, selection: selection, select: select)
        }.frame(maxWidth: .infinity, alignment: .leading).padding(.leading, 10).padding(.trailing, 6)
    }

    private var primaryTabs: some View {
        HStack(spacing: 2) {
            ForEach(tabs.prefix(3), id: \.self) { tab in
                let selected = selection == tab
                Button { select(tab) } label: {
                    Text(tab.rawValue).font(.system(size: 12, weight: selected ? .semibold : .medium))
                        .lineLimit(1).padding(.horizontal, 6).padding(.vertical, 4)
                        .foregroundStyle(selected ? Color.primary : AppColor.secondaryText)
                        .background {
                            if selected {
                                let segment = RoundedRectangle(cornerRadius: 5)
                                segment.fill(AppColor.raised).overlay { segment.strokeBorder(AppColor.outline) }
                            }
                        }
                        .contentShape(Rectangle())
                }.buttonStyle(.plain)
                    .accessibilityLabel(tab.rawValue).accessibilityAddTraits(selected ? .isSelected : [])
            }
        }
        .padding(2).background(AppColor.selection, in: RoundedRectangle(cornerRadius: 7))
        .overlay { RoundedRectangle(cornerRadius: 7).strokeBorder(AppColor.separator).allowsHitTesting(false) }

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
            .buttonStyle(.appleSecondary)
            .controlSize(.mini).fixedSize()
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
