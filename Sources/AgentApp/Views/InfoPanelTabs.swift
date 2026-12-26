import SwiftUI

protocol InspectorTabItem: Hashable {
    var stableKey: String { get }
    var title: String { get }
    var symbol: String { get }
}

extension AgentInfoTab: InspectorTabItem {
    var stableKey: String { rawValue.lowercased() }
    var title: String { L10n.tr(rawValue) }
    var symbol: String {
        switch self {
        case .approvals: "checkmark.shield"
        case .overview: "info.circle"
        case .todos: "checklist"
        case .team: "person.2"
        case .model: "cpu"
        case .skills: "puzzlepiece.extension"
        case .media: "photo.on.rectangle"
        case .routines: "clock.arrow.2.circlepath"
        case .desktop: "macwindow"
        }
    }
}

enum GroupInfoTab: String, CaseIterable, InspectorTabItem {
    case members, todos

    var stableKey: String { rawValue.lowercased() }

    var title: String {
        switch self {
        case .members: InspectorCopy.members
        case .todos: AgentInfoTab.todos.title
        }
    }

    var symbol: String {
        switch self {
        case .members: "person.2"
        case .todos: AgentInfoTab.todos.symbol
        }
    }
}

extension AppStore {
    func infoTabs(for bot: Bot) -> [AgentInfoTab] {
        if bot.sampleProfile != nil { return [.overview, .routines, .approvals, .model, .media] }
        guard bot.backend == .herdr else { return [.overview, .media] }
        return hasBrowserBox(bot) ? AgentInfoTab.allCases : AgentInfoTab.allCases.filter { $0 != .desktop }
    }

    /// Only one bot per server has the browser (and so the Desktop tab): the one the server names
    /// (`GET /api/browser-box/bot`); every bot on an older server, which gives each bot a box; the main bot
    /// until the server has answered, and while nobody has it: the server gives it to the main bot.
    func hasBrowserBox(_ bot: Bot) -> Bool {
        switch browserBoxBots[herdrServer(for: bot).id] {
        case .bot(let holder?): holder == bot.id.uuidString.lowercased()
        case .everyBot: true
        case .bot(nil), nil: createsHerdrBots(bot)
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
        switch browserBoxBots[herdrServer(for: bot).id] {
        case .everyBot, .bot(nil): return false
        default: return hasBrowserBox(bot)
        }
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
        if let session = browserBoxSessions[key], session.endpoint == server { return session }
        // The server's address changed: the old connection ends after this view update, not during it.
        if let old = browserBoxSessions[key] { Task { @MainActor in old.close() } }
        let session = BrowserBoxModel(bot: bot, endpoint: server)
        session.client = { [weak self, server] in
            guard let self else { throw HerdrClient.Failure.invalidURL }
            return try self.herdrClient(for: server)
        }
        session.onToggleExpand = { [weak self, server] in
            guard let self else { return }
            guard let current = self.bots.first(where: { $0.id == bot }) else { return }
            self.toggleExpandedBrowserBox(BrowserBoxWindowRequest(server: server, bot: bot, botName: current.name))
        }
        session.onClosed = { [weak self, weak session] in
            guard let self, let session, self.browserBoxSessions[key] === session else { return }
            self.browserBoxSessions[key] = nil
        }
        browserBoxSessions[key] = session
        return session
    }

    func canExpandBrowserBox(_ request: BrowserBoxWindowRequest) -> Bool {
        guard !browserBoxWindows.contains(request.bot),
              let bot = bots.first(where: { $0.id == request.bot }),
              herdrServer(for: bot) == request.server else { return false }
        return infoTabs(for: bot).contains(.desktop)
    }

    /// Window identity deliberately ignores endpoint edits. An overlay belongs to the exact endpoint it opened.
    func isExpandedBrowserBox(_ request: BrowserBoxWindowRequest) -> Bool {
        expandedBrowserBox?.bot == request.bot && expandedBrowserBox?.server == request.server
    }

    func expandBrowserBox(_ request: BrowserBoxWindowRequest) {
        guard canExpandBrowserBox(request), !isExpandedBrowserBox(request) else { return }
        expandedBrowserBox = request
    }

    func collapseBrowserBox(ifShowing request: BrowserBoxWindowRequest? = nil) {
        if let request, !isExpandedBrowserBox(request) { return }
        if expandedBrowserBox != nil { expandedBrowserBox = nil }
    }

    func toggleExpandedBrowserBox(_ request: BrowserBoxWindowRequest) {
        if isExpandedBrowserBox(request) {
            collapseBrowserBox()
        } else {
            expandBrowserBox(request)
        }
    }

    /// Recheck the current request when a discarded overlay's deferred cleanup runs.
    func dismissInvalidBrowserBoxOverlay() {
        if let expanded = expandedBrowserBox, !canExpandBrowserBox(expanded) { collapseBrowserBox() }
    }

    /// Closes the connections of bots that no longer hold their server's browser, and those hidden too long.
    func dropBrowserBoxSessions(now: Date = .now) {
        dismissInvalidBrowserBoxOverlay()
        for (key, session) in browserBoxSessions {
            let holder = browserBoxBots[session.serverID]
            let stillHolds = switch holder {
            case .bot(let id?): id == session.bot.uuidString.lowercased()
            case .bot(nil): bots.first { $0.id == session.bot }.map(createsHerdrBots) ?? false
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
    func openInfoTab(_ tab: AgentInfoTab, at width: CGFloat? = nil) {
        UIClickDiagnostics.shared.recordUIAction(
            action: "open_info_tab",
            source: "store_open_info_tab",
            botID: workspaceSelection.untrackedSelectedBot?.id,
            botName: workspaceSelection.untrackedSelectedBot?.name,
            target: tab.rawValue
        )
        inspectorTerminal = nil; infoTab = tab; revealDetails(at: width)
    }
}

/// Pure, deterministic width-packing planner for the adaptive Inspector tab bar (`256pt`–`680pt`).
struct AdaptiveTabBarPlanner {
    struct Plan<Tab: Equatable>: Equatable {
        let visibleTabs: [Tab]
        let overflowTabs: [Tab]
    }

    static let trackPadding: CGFloat = 4
    static let segmentSpacing: CGFloat = 2
    static let moreGap: CGFloat = 6

    /// Ordered candidate inline counts evaluated by `AdaptiveInfoTabBar` (`[n, n-1, ..., 2, 0]`).
    static func candidateVisibleCounts(for tabCount: Int) -> [Int] {
        guard tabCount > 0 else { return [] }
        if tabCount == 1 { return [1, 0] }
        return Array((2...tabCount).reversed()) + [0]
    }

    static func plan<Tab: Equatable>(
        tabs: [Tab],
        tabWidths: [CGFloat],
        moreWidth: CGFloat,
        availableWidth: CGFloat,
        trackPadding: CGFloat = trackPadding,
        segmentSpacing: CGFloat = segmentSpacing,
        moreGap: CGFloat = moreGap
    ) -> Plan<Tab> {
        let n = min(tabs.count, tabWidths.count)
        guard n > 0 else { return Plan(visibleTabs: [], overflowTabs: []) }
        let allTabs = Array(tabs.prefix(n))
        let widths = Array(tabWidths.prefix(n))

        // 1. All-Fit Check: hide "More" completely when all tabs fit inline.
        let totalAllTabs = widths.reduce(0, +) + segmentSpacing * CGFloat(max(0, n - 1)) + trackPadding
        if totalAllTabs <= availableWidth {
            return Plan(visibleTabs: allTabs, overflowTabs: [])
        }

        // 2. Partial-Fit Greedy Pack
        let budgetForTrack = availableWidth - moreGap - moreWidth - trackPadding
        var visible: [Tab] = []
        var used: CGFloat = 0
        for i in 0..<n {
            let needed = widths[i] + (visible.isEmpty ? 0 : segmentSpacing)
            if used + needed <= budgetForTrack {
                visible.append(allTabs[i])
                used += needed
            } else {
                break
            }
        }

        // 3. Minimum Fallback (ultra-narrow inspector where 0–1 tabs fit)
        if visible.count < 2 {
            return Plan(visibleTabs: [], overflowTabs: allTabs)
        }

        // 4. Overflow Partition
        let overflow = Array(allTabs.dropFirst(visible.count))
        return Plan(visibleTabs: visible, overflowTabs: overflow)
    }

    /// Two-pass convenience accounting for a wider `"<SelectedTab> ⌄"` button when `selection` lands in overflow.
    static func plan<Tab: Equatable>(
        tabs: [Tab],
        tabWidths: [CGFloat],
        moreLabelWidth: CGFloat,
        selectedOverflowWidth: CGFloat,
        selection: Tab,
        availableWidth: CGFloat,
        trackPadding: CGFloat = trackPadding,
        segmentSpacing: CGFloat = segmentSpacing,
        moreGap: CGFloat = moreGap
    ) -> Plan<Tab> {
        let first = plan(
            tabs: tabs,
            tabWidths: tabWidths,
            moreWidth: moreLabelWidth,
            availableWidth: availableWidth,
            trackPadding: trackPadding,
            segmentSpacing: segmentSpacing,
            moreGap: moreGap
        )
        guard first.overflowTabs.contains(selection), selectedOverflowWidth > moreLabelWidth else {
            return first
        }
        return plan(
            tabs: tabs,
            tabWidths: tabWidths,
            moreWidth: selectedOverflowWidth,
            availableWidth: availableWidth,
            trackPadding: trackPadding,
            segmentSpacing: segmentSpacing,
            moreGap: moreGap
        )
    }
}

/// Custom SwiftUI `Layout` for the adaptive tab bar: zero `GeometryReader` feedback loops, exact `28pt` height,
/// compact ideal width under `.fixedSize()`, and full adaptive packing at any finite inspector width.
private struct AdaptiveTabBarLayout: Layout {
    static let barHeight: CGFloat = 28
    static let compactIdealWidth: CGFloat = 240

    func sizeThatFits(proposal: ProposedViewSize, subviews: Subviews, cache: inout ()) -> CGSize {
        guard let child = subviews.first else { return CGSize(width: 0, height: Self.barHeight) }
        if let width = proposal.width {
            if width.isFinite {
                return CGSize(width: width, height: Self.barHeight)
            }
            let measured = child.sizeThatFits(ProposedViewSize(width: .infinity, height: Self.barHeight))
            return CGSize(width: measured.width, height: Self.barHeight)
        }
        let compact = child.sizeThatFits(ProposedViewSize(width: Self.compactIdealWidth, height: Self.barHeight))
        return CGSize(width: min(compact.width, Self.compactIdealWidth), height: Self.barHeight)
    }

    // The bar exports no alignment guides. The default implementation places
    // ViewThatFits to discover them, remeasuring overflow candidates on chat updates.
    func explicitAlignment(of guide: VerticalAlignment, in bounds: CGRect, proposal: ProposedViewSize,
                           subviews: Subviews, cache: inout ()) -> CGFloat? { nil }

    func explicitAlignment(of guide: HorizontalAlignment, in bounds: CGRect, proposal: ProposedViewSize,
                           subviews: Subviews, cache: inout ()) -> CGFloat? { nil }

    func placeSubviews(in bounds: CGRect, proposal: ProposedViewSize, subviews: Subviews, cache: inout ()) {
        guard let child = subviews.first else { return }
        child.place(
            at: CGPoint(x: bounds.minX, y: bounds.midY),
            anchor: .leading,
            proposal: ProposedViewSize(width: bounds.width, height: bounds.height)
        )
    }
}

/// Shared adaptive Inspector tab bar used by both bot `InfoPanel` and `GroupInfoPanel`.
struct AdaptiveInfoTabBar<Tab: InspectorTabItem>: View {
    let tabs: [Tab]
    let selection: Tab
    let select: (Tab) -> Void

    var body: some View {
        AdaptiveTabBarLayout {
            ViewThatFits(in: .horizontal) {
                ForEach(AdaptiveTabBarPlanner.candidateVisibleCounts(for: tabs.count), id: \.self) { count in
                    candidate(visibleCount: count)
                }
            }
        }
        .frame(maxWidth: .infinity, alignment: .leading)
        .frame(height: 28)
        .chromeProbe("details_tabs")
        .padding(.leading, 10)
        .padding(.trailing, 6)
    }

    @ViewBuilder
    private func candidate(visibleCount: Int) -> some View {
        if visibleCount == tabs.count {
            segmentedTrack(tabs)
                .fixedSize()
        } else if visibleCount == 0 {
            MoreInfoSections(tabs: tabs, selection: selection, isFullPicker: true, select: select)
                .fixedSize()
        } else {
            HStack(spacing: AdaptiveTabBarPlanner.moreGap) {
                segmentedTrack(Array(tabs.prefix(visibleCount)))
                MoreInfoSections(tabs: Array(tabs.dropFirst(visibleCount)), selection: selection, isFullPicker: false, select: select)
            }
            .fixedSize()
        }
    }

    private func segmentedTrack(_ visibleTabs: [Tab]) -> some View {
        let trackShape = RoundedRectangle(cornerRadius: 8, style: .continuous)
        return HStack(spacing: AdaptiveTabBarPlanner.segmentSpacing) {
            ForEach(visibleTabs, id: \.self) { tab in
                let selected = selection == tab
                Button { select(tab) } label: {
                    // Hidden semibold label locks width so selecting a tab never shifts siblings.
                    ZStack {
                        Text(tab.title)
                            .font(.system(size: 12, weight: .semibold))
                            .hidden()
                        Text(tab.title)
                            .font(.system(size: 12, weight: selected ? .semibold : .medium))
                    }
                    .lineLimit(1)
                    .padding(.horizontal, 8)
                    .frame(height: 24)
                    .foregroundStyle(selected ? Color.primary : AppColor.secondaryText)
                    .background {
                        if selected {
                            let segment = RoundedRectangle(cornerRadius: 6, style: .continuous)
                            segment.fill(AppColor.raised).overlay { segment.strokeBorder(AppColor.outline) }
                        }
                    }
                    .contentShape(Rectangle())
                }
                .buttonStyle(.plain)
                .accessibilityLabel(tab.title)
                .accessibilityAddTraits(selected ? .isSelected : [])
                .accessibilityIdentifier("inspector.tab.\(tab.stableKey)")
            }
        }
        .padding(2)
        .frame(height: 28)
        .background(AppColor.selection, in: trackShape)
        .overlay { trackShape.strokeBorder(AppColor.separator).allowsHitTesting(false) }
    }
}

struct InfoTabBar: View {
    let tabs: [AgentInfoTab]
    let selection: AgentInfoTab
    let select: (AgentInfoTab) -> Void

    var body: some View {
        AdaptiveInfoTabBar(tabs: tabs, selection: selection, select: select)
    }
}

struct MoreInfoSections<Tab: InspectorTabItem>: View {
    let tabs: [Tab]
    let selection: Tab
    var isFullPicker = false
    let select: (Tab) -> Void
    @State private var open = false

    private var isSelectedInOverflow: Bool { tabs.contains(selection) }

    var body: some View {
        if !tabs.isEmpty {
            Group {
                if isSelectedInOverflow {
                    let shape = RoundedRectangle(cornerRadius: 7, style: .continuous)
                    HoverButtonSurface { hovered in
                        Button { open.toggle() } label: {
                            HStack(spacing: 4) {
                                Text(selection.title)
                                    .font(.system(size: 12, weight: .semibold))
                                Image(systemName: "chevron.down")
                                    .font(.system(size: 9.5, weight: .semibold))
                            }
                            .foregroundStyle(.primary)
                            .lineLimit(1)
                            .padding(.horizontal, 9)
                            .frame(height: 28)
                            .background(hovered ? AppColor.selection : AppColor.raised, in: shape)
                            .overlay {
                                shape.strokeBorder(AppColor.outline, lineWidth: 1)
                            }
                            .contentShape(shape)
                        }
                        .buttonStyle(.plain)
                    }
                } else {
                    Button { open.toggle() } label: {
                        HStack(spacing: 4) {
                            Text(L10n.tr("More"))
                            Image(systemName: "chevron.down")
                                .font(.system(size: 9.5, weight: .semibold))
                                .foregroundStyle(.secondary)
                        }
                        .lineLimit(1)
                    }
                    .buttonStyle(.appleSecondary)
                }
            }
            .fixedSize()
            .help(tabs.map(\.title).joined(separator: ", "))
            .accessibilityLabel(isFullPicker ? L10n.tr("Details section") : L10n.tr("More Details sections"))
            .accessibilityAddTraits(isSelectedInOverflow ? .isSelected : [])
            .accessibilityValue(isSelectedInOverflow ? selection.title : "")
            .accessibilityIdentifier("inspector.tabs.more")
            .popover(isPresented: $open, arrowEdge: .top) {
                VStack(alignment: .leading, spacing: 2) {
                    ForEach(tabs, id: \.self) { tab in
                        Button {
                            open = false
                            select(tab)
                        } label: {
                            HStack(spacing: 8) {
                                Image(systemName: tab.symbol).frame(width: 16)
                                Text(tab.title)
                                Spacer()
                                if tab == selection { Image(systemName: "checkmark") }
                            }
                            .font(WorkspaceType.detail)
                            .padding(7)
                            .background(tab == selection ? AppColor.selection : Color.clear, in: RoundedRectangle(cornerRadius: 6))
                            .contentShape(Rectangle())
                        }.buttonStyle(.plain).accessibilityAddTraits(tab == selection ? .isSelected : [])
                    }
                }.padding(6).frame(width: 156)
            }
        }
    }
}
