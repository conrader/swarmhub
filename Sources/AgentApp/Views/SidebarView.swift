import SwiftUI

/// Primary navigation stays fixed above the conversation list.
struct SidebarView: View {
    @Environment(\.openSettings) private var openSettings
    private enum WorkspacePopover: Int, Identifiable {
        case recordings, usage
        var id: Int { rawValue }
    }
    @State private var popover: WorkspacePopover?
    @EnvironmentObject private var store: AppStore
    @Environment(\.openWindow) private var openWindow
    @Binding var selection: Bot?
    var belowWorkflowBar = false
    var isVisible = true
    @State private var botToDelete: Bot?; @State private var groupToDelete: GroupChat?
    @State private var sectionPrompt: SidebarSectionPrompt?; @State private var sectionToDelete: UUID?

    private var newMenu: some View {
        Menu {
            Button(L10n.tr("New Bot"), systemImage: "plus") { store.showingNewBot = true }
            Button(L10n.tr("New Group"), systemImage: "person.3") { store.showingNewGroup = true }
            Button(L10n.tr("New Section…"), systemImage: "folder.badge.plus") { sectionPrompt = .new(nil) }
            if store.grokBotPresent {
                Button(L10n.tr("Import from Grok Bot…"), systemImage: "tray.and.arrow.down") { store.openSetup(openWindow: openWindow, forGrok: true) }
            }
        } label: { RoundSidebarLabel(symbol: "plus") }
            .menuStyle(.button).buttonStyle(.plain).menuIndicator(.hidden).fixedSize()
            .help(L10n.tr("New bot or group (%@)", AppCommand.newAgent.shortcutText)).accessibilityLabel(L10n.tr("New")).chromeProbe("new_bot")
    }

    private var search: some View {
        Button {
            UIClickDiagnostics.shared.recordUIAction(action: "open_command_palette", source: "sidebar_search")
            store.showingCommandPalette = true
        } label: {
            HStack {
                Image(systemName: "magnifyingglass")
                Text(L10n.tr("Search"))
                Spacer()
                Text(AppCommand.quickSwitcher.shortcutText).font(.caption.monospaced())
            }.font(.callout).foregroundStyle(.secondary).padding(.horizontal, 9).frame(height: 28)
                .contentShape(Rectangle())
        }.buttonStyle(.plain).accessibilityLabel(L10n.tr("Search")).chromeProbe("search")
    }

    var body: some View {
        let _ = (ChatScrollProfiler.sidebarViewBodyCount &+= 1)
        let archives = store.bots.filter { $0.grokHistoryCount > 0 }.map(\.id) + store.groups.filter { $0.grokHistoryCount > 0 }.map(\.id)
        VStack(spacing: 0) {
            if !belowWorkflowBar {
                HStack(spacing: 6) {
                    Spacer(minLength: ChromeMetrics.lightsClearance)
                    CollapsedSidebarRecordingPill(recorder: store.meetingRecorder, store: store)
                    HideSidebarButton()
                    newMenu
                }.padding(.trailing, SidebarMetrics.listInset)
                    .frame(height: SidebarMetrics.topRow).windowDragStrip(probe: "sidebar_row")
            }
            VStack(spacing: 6) {
                if belowWorkflowBar {
                    HStack(spacing: 4) {
                        search
                        HideSidebarButton()
                        newMenu
                    }
                } else { search }
                SidebarAttentionButton()
                    .task(id: archives) {
                        var changed = false
                        for id in archives {
                            guard !Task.isCancelled else { return }
                            if await store.grokHistory.prepareNewest(for: id) { changed = true }
                        }
                        if changed { store.objectWillChange.send() }
                    }
                SidebarTodosButton(store: store)
                SidebarMessageBoardButton(store: store)
                SidebarIntegrationsButton(store: store)
            }.padding(.horizontal, SidebarMetrics.listInset).padding(.vertical, 4)
            ReviewUpdatesButton()
            let layout = store.sidebarLayout
            SidebarSessionScrollView {
                LazyVStack(alignment: .leading, spacing: 0) {
                    if !layout.pinned.isEmpty {
                        SidebarPinnedSection(
                            store: store,
                            pinned: layout.pinned,
                            botToDelete: $botToDelete,
                            askNewSection: { sectionPrompt = .new($0) },
                            requestDelete: requestDelete
                        )
                    }
                    ForEach(layout.sections) { bucket in
                        if bucket.showsHeader {
                            SidebarSectionHeader(bucket: bucket, askRename: { sectionPrompt = .rename($0) }, askDelete: askDeleteSection)
                        }
                        if !bucket.isCollapsed {
                            if bucket.showsHeader && bucket.chats.isEmpty { SidebarEmptySectionLine() }
                            ForEach(bucket.chats) { chat in
                                switch chat {
                                case .bot(let bot): row(bot)
                                case .group(let group): GroupRow(group: group, drafts: store.drafts, botToDelete: $groupToDelete, askNewSection: { sectionPrompt = .new($0) })
                                }
                            }
                        }
                    }
                    // Nothing hidden, nothing to unfold.
                    if !store.hiddenChatBots.isEmpty || store.groups.contains(where: \.isHidden) {
                        Button {
                            store.showingHiddenBots.toggle()
                            UIClickDiagnostics.shared.recordUIAction(action: "toggle_hidden_chats", source: "sidebar_hidden_chats")
                        } label: {
                            HStack(spacing: 6) {
                                Image(systemName: store.showingHiddenBots ? "chevron.down" : "chevron.right").font(.system(size: 9, weight: .semibold))
                                Text(L10n.tr("Hidden chats")).font(.system(size: 12))
                            }.foregroundStyle(.tertiary).padding(.horizontal, SidebarMetrics.rowPadding).frame(height: SidebarMetrics.sectionHeader).contentShape(Rectangle())
                        }.buttonStyle(.plain).padding(.top, 6)
                    }
                    if store.showingHiddenBots {
                        ForEach(store.hiddenChatBots) { bot in row(bot) }
                        ForEach(store.groups.filter(\.isHidden)) { group in GroupRow(group: group, drafts: store.drafts, botToDelete: $groupToDelete, askNewSection: { sectionPrompt = .new($0) }) }
                    }
                }.padding(.horizontal, SidebarMetrics.listInset).padding(.top, 4)
            }.chromeProbe("sidebar_list")
            bottomBar.layoutPriority(1)
        }.background(AppColor.sidebar)
        .modifier(SidebarSectionPrompts(prompt: $sectionPrompt, sectionToDelete: $sectionToDelete))
        .alert(BotRemovalCopy.title(botToDelete?.name ?? L10n.tr("bot")), isPresented: Binding(get: { botToDelete != nil }, set: { if !$0 { botToDelete = nil } })) {
            Button(L10n.tr("Cancel"), role: .cancel) { botToDelete = nil }
            Button(L10n.tr("Delete"), role: .destructive) { if let botToDelete { store.delete(botToDelete) }; botToDelete = nil }
        } message: { Text(BotRemovalCopy.message(server: botToDelete.flatMap(store.herdrEndingPlace(for:)))) }
        .alert(L10n.tr("Delete group %@?", groupToDelete?.name ?? ""), isPresented: Binding(get: { groupToDelete != nil }, set: { if !$0 { groupToDelete = nil } })) {
            Button(L10n.tr("Cancel"), role: .cancel) { groupToDelete = nil }
            Button(L10n.tr("Delete"), role: .destructive) { if let groupToDelete { store.deleteGroup(groupToDelete) }; groupToDelete = nil }
        } message: { Text(L10n.tr("The group chat is removed from this Mac. Its bots and their own chats stay.")) }
    }

    /// Opens the delete confirmation for a chat from a pinned tile.
    private func requestDelete(_ chat: SidebarChat) {
        switch chat { case .bot(let bot): botToDelete = bot; case .group(let group): groupToDelete = group }
    }

    /// An empty section goes at once; one with chats asks first (its chats only move to Unsectioned).
    private func askDeleteSection(_ id: UUID) {
        if store.sidebar.section(id)?.chats.isEmpty ?? true { store.deleteSidebarSection(id) } else { sectionToDelete = id }
    }

    private var integrationServer: HerdrServer? { store.herdrConfigured ? store.theHerdrServer : nil }

    private var bottomBar: some View {
        Menu {
            SettingsLink { Label(L10n.tr("Settings…"), systemImage: "gearshape") }
            Button(L10n.tr("Activity"), systemImage: AppCommand.activity.icon) {
                AppCommand.activity.performWorkspaceAction(in: store)
            }
            Button(L10n.tr("Usage"), systemImage: "chart.bar") { popover = .usage }
            Button(L10n.tr("Meeting & Recordings…"), systemImage: "waveform") { popover = .recordings }
                .accessibilityIdentifier("meeting.recorder.button")
            Button(L10n.tr("Updates…"), systemImage: "arrow.down.to.line") {
                store.settingsDestination = .pane(.updates)
                openSettings()
            }
        } label: {
            HStack {
                Label(L10n.tr("Workspace"), systemImage: "square.grid.2x2")
                Spacer()
                Image(systemName: "chevron.down").font(.caption)
            }
            .padding(.horizontal, 9)
            .frame(height: 32)
            .contentShape(Rectangle())
        }
        .menuStyle(.button).buttonStyle(.plain).menuIndicator(.hidden)
        .accessibilityLabel(L10n.tr("Workspace"))
        .accessibilityIdentifier("sidebar.workspace")
        .chromeProbe("sidebar_workspace")
        .padding(.horizontal, SidebarMetrics.listInset).frame(height: SidebarMetrics.bottomBar)
        .task(id: integrationServer) {
            guard store.launchWorkEnabled, let server = integrationServer, let client = try? store.herdrClient(for: server) else { return }
            guard let connected = await client.integrationConnectionStatus(),
                  !Task.isCancelled, self.integrationServer == server, store.place != .integrations else { return }
            if connected {
                store.integrationStatusServer = server
            } else if store.integrationStatusServer == server {
                store.integrationStatusServer = nil
            }
        }
        .popover(item: $popover) { item in
            switch item {
            case .recordings:
                MeetingRecorderPopoverView(recorder: store.meetingRecorder, store: store)
            case .usage:
                usageSummary
            }
        }
    }

    private var usageSummary: some View {
        VStack(spacing: 0) {
            SidebarQuotaFooter(store: store, isVisible: isVisible)
            HStack {
                let endpoints = Set(store.herdrServers.filter { $0.kind == .ssh }.compactMap(\.sshEndpoint)
                    .map { "\($0.host.lowercased()):\($0.port ?? 22)" })
                let sampleHosts = endpoints.isEmpty && store.showsSampleTeam
                let count = sampleHosts ? SampleWorkspace.hosts.count : endpoints.count
                Text(count == 1 ? "1 SSH host" : "\(count) SSH hosts")
                    .help(sampleHosts ? "Sample SSH hosts: " + SampleWorkspace.hosts.joined(separator: ", ") : "Configured SSH hosts")
                    .accessibilityLabel(sampleHosts ? "\(count) sample SSH hosts" : "\(count) SSH hosts")
                Spacer()
                Text(AppStore.botCount(store.bots.filter { !$0.isReadOnlyArchive }.count))
                    .help("Bots in this workspace, including hidden bots")
            }.font(.caption).foregroundStyle(.secondary)
                .padding(.horizontal, SidebarMetrics.listInset + 6).padding(.top, 6)
        }
        .padding().frame(width: 300)
    }

    /// The bot's row; under it, while its Herdr agent has helper agents, one row for each. With a helper open the
    /// helper's row is the selected one.
    @ViewBuilder private func row(_ bot: Bot) -> some View {
        SidebarBotSessions(bot: bot) { headerInset in
            BotRow(bot: bot, drafts: store.drafts, botToDelete: $botToDelete, askNewSection: { sectionPrompt = .new($0) }, headerInset: headerInset)
        }
    }
}

/// Pinned strip + pinned bots with unfolded helper sessions. Subscribes only to each pinned bot's
/// `hasSidebarHelperSessions` flag so polling ticks on unpinned bots (or helper status ticks on pinned bots)
/// never invalidate `SidebarView`.
private struct SidebarPinnedSection: View {
    let store: AppStore
    let pinned: [SidebarChat]
    @Binding var botToDelete: Bot?
    let askNewSection: (UUID?) -> Void
    let requestDelete: (SidebarChat) -> Void

    var body: some View {
        let attentionOnly = store.workspaceSelection.showOnlyAttention
        let partition: (tiles: [SidebarChat], parents: [Bot]) = {
            var pinnedParents: [Bot] = []
            var tiles: [SidebarChat] = []
            for chat in pinned {
                if case .bot(let bot) = chat {
                    let box = store.herdrPolling.botBox(for: bot.id)
                    if box.hasSidebarHelperSessions {
                        let _ = box.helpersRevision
                        let groups = store.sidebarSessionGroups(for: bot, roots: store.sidebarRoots(for: bot))
                        if !groups.isEmpty {
                            pinnedParents.append(bot)
                            continue
                        }
                    }
                    _ = attentionOnly
                }
                tiles.append(chat)
            }
            return (tiles, pinnedParents)
        }()
        if !partition.tiles.isEmpty {
            SidebarPinnedStrip(chats: partition.tiles, askNewSection: askNewSection, requestDelete: requestDelete)
        }
        ForEach(partition.parents) { bot in
            SidebarBotSessions(bot: bot) { headerInset in
                BotRow(bot: bot, drafts: store.drafts, botToDelete: $botToDelete, askNewSection: askNewSection, headerInset: headerInset)
            }
        }
    }
}

/// The accounts the bots may use: a fixed row like Todos and Message board, which also says when something is connected.
private struct SidebarIntegrationsButton: View {
    @ObservedObject var store: AppStore

    private var server: HerdrServer? { store.herdrConfigured ? store.theHerdrServer : nil }
    private var connected: Bool { server != nil && store.integrationStatusServer == server }

    var body: some View {
        Button {
            UIClickDiagnostics.shared.recordUIAction(action: "open_integrations", source: "sidebar_integrations_button")
            store.place = .integrations
        } label: {
            HStack(spacing: 7) {
                Image(systemName: AppCommand.integrations.icon).foregroundStyle(.secondary)
                Text(L10n.tr("Integrations")).font(.callout.weight(.medium)).lineLimit(1).layoutPriority(1)
                Spacer(minLength: 4)
                if connected { Text(L10n.tr("Connected")).font(.caption).foregroundStyle(.secondary).lineLimit(1) }
            }
            .modifier(SidebarPlaceRow(selected: store.workspaceSelection.place == .integrations))
        }.buttonStyle(.plain)
        .accessibilityAddTraits(store.workspaceSelection.place == .integrations ? .isSelected : [])
        .accessibilityLabel(L10n.tr("Integrations"))
        .accessibilityValue(connected ? L10n.tr("Connected") : "")
        .accessibilityIdentifier("sidebar.integrations")
        .help(L10n.tr("Integrations") + " (" + AppCommand.integrations.shortcutText + ")")
    }
}

/// Scoped Todos button observing only `herdrPolling.todos.openBadgeCount` so 15s todo polls
/// and live checklist step updates never invalidate `SidebarView`.
private struct SidebarTodosButton: View {
    let store: AppStore

    var body: some View {
        let todoCount = store.herdrPolling.todos.openBadgeCount
        Button {
            UIClickDiagnostics.shared.recordUIAction(action: "open_fleet_todos", source: "sidebar_todos_button")
            store.place = .todos
        } label: {
            HStack(spacing: 7) {
                Image(systemName: "checklist").foregroundStyle(.secondary)
                Text("Todos").font(.callout.weight(.medium))
                Spacer()
                if todoCount > 0 { Text("\(todoCount)").font(.caption.monospacedDigit()) }
            }
            .modifier(SidebarPlaceRow(selected: store.workspaceSelection.place == .todos))
        }.buttonStyle(.plain).accessibilityAddTraits(store.workspaceSelection.place == .todos ? .isSelected : []).accessibilityLabel("Todos")
            .accessibilityValue(todoCount == 0 ? "None" : "\(todoCount) open")
            .help("Fleet todos across all bots")
            .accessibilityIdentifier("sidebar.todos")
    }
}

/// Entry point to the read-only fleet Message board (no badge or background polling).
private struct SidebarMessageBoardButton: View {
    let store: AppStore

    var body: some View {
        Button {
            UIClickDiagnostics.shared.recordUIAction(action: "open_message_board", source: "sidebar_message_board_button")
            store.place = .messageBoard
        } label: {
            HStack(spacing: 7) {
                Image(systemName: "tray.full").foregroundStyle(.secondary)
                Text(L10n.tr("Message board")).font(.callout.weight(.medium))
                Spacer()
            }
            .modifier(SidebarPlaceRow(selected: store.workspaceSelection.place == .messageBoard))
        }.buttonStyle(.plain).accessibilityAddTraits(store.workspaceSelection.place == .messageBoard ? .isSelected : [])
            .accessibilityLabel(L10n.tr("Message board"))
            .help(L10n.tr("Unrouted messages across your fleet (read-only)"))
            .accessibilityIdentifier("sidebar.messageBoard")
    }
}

/// Scoped AI quota footer observing only `herdrPolling.quotas`, `workspaceSelection`, and the selected bot's box
/// so 3s/5s quota ticks never invalidate `SidebarView` or any `BotRowBody`.
private struct SidebarQuotaFooter: View {
    let store: AppStore
    let isVisible: Bool

    var body: some View {
        let quotasByServer = store.herdrPolling.quotas.quotasByServer
        let quotas = store.herdrServers.flatMap { quotasByServer[$0.id] ?? [] }
        if !quotas.isEmpty {
            let selection = store.workspaceSelection
            let _ = (selection.showOnlyAttention, selection.selectedGroup, selection.openHerdrHelper)
            let _ = selection.selectedBot.map { bot -> (UInt64, HerdrAgentReading?) in
                let box = store.herdrPolling.botBox(for: bot.id)
                return (box.presenceRevision, box.reading)
            }
            let server = store.theHerdrServer
            HStack(spacing: 0) {
                AIQuotaFooter(
                    quotas: quotas,
                    selected: store.selectedBotQuota(in: quotas),
                    serverName: server.name,
                    initialServerLoad: { [store, server] in
                        store.herdrPolling.serverLoad(for: server).snapshot
                    },
                    fallbackActivity: { [store, server] in
                        store.herdrPolling.rosters.rostersByServer[server.id]?.activity(for: server)
                    },
                    refreshServerLoad: { [store, server] in
                        guard let client = await MainActor.run(body: { try? store.herdrClient(for: server) }) else { return nil }
                        return try? await client.serverLoad()
                    }
                )
                if isVisible {
                    QuotaServerLoad(server: server).id(server)
                }
            }.font(.caption).foregroundStyle(.secondary)
                .padding(.horizontal, SidebarMetrics.listInset + 6).padding(.top, 6)
        }
    }
}

/// Scroll only on explicit navigation. Polling and opening a terminal preview preserve the reading position.
private struct SidebarSessionScrollView<Content: View>: View {
    @EnvironmentObject private var store: AppStore
    @ViewBuilder let content: () -> Content

    var body: some View {
        // Isolate ScrollView from VStack's sizeThatFits probes so StackLayout gives it the exact remaining frame.
        Color.clear.overlay {
            ScrollViewReader { proxy in
                ScrollView { content() }
                    .onChange(of: store.sidebarReveal?.request) {
                        guard let reveal = store.sidebarReveal else { return }
                        // LazyVStack may not have built the nested row yet. Materialize its bot first.
                        proxy.scrollTo(reveal.target.parent.botID)
                        DispatchQueue.main.async {
                            guard store.openHerdrHelper != nil, store.sidebarReveal?.request == reveal.request else { return }
                            proxy.scrollTo(reveal.target)
                        }
                    }
            }
        }
    }
}

/// Inbox, Todos, Message board and Integrations mark the open one the same way.
private struct SidebarPlaceRow: ViewModifier {
    let selected: Bool
    func body(content: Content) -> some View {
        content.padding(.horizontal, 9).frame(height: 28)
            .background(selected ? Color.accentColor.opacity(0.12) : Color.clear, in: RoundedRectangle(cornerRadius: 7))
            .contentShape(Rectangle())
    }
}

struct SidebarAttentionButton: View {
    @EnvironmentObject private var store: AppStore
    @Environment(\.workspaceApprovals) private var inboxes
    @Environment(\.workspaceAttention) private var readings
    @Environment(\.workspaceCoverage) private var coverage

    var body: some View { AttentionObserving(cache: store.attentionCache) { content } }

    private var content: some View {
        let count = store.attentionBadgeCount(inboxes: inboxes, readings: readings)
        return Button {
            UIClickDiagnostics.shared.recordUIAction(action: "open_needs_attention", source: "sidebar_attention_button")
            store.showOnlyAttention = true
        } label: {
            HStack(spacing: 7) {
                Image(systemName: "tray").foregroundStyle(.secondary)
                Text("Inbox").font(.callout.weight(.medium))
                Spacer(minLength: 2)
                if count > 0 || coverage.detail != nil {
                    Text(coverage.badge(count)).font(.caption.monospacedDigit())
                }
            }.modifier(SidebarPlaceRow(selected: store.showOnlyAttention))
        }.buttonStyle(.plain).accessibilityAddTraits(store.showOnlyAttention ? .isSelected : []).accessibilityLabel("Inbox").accessibilityValue(coverage.accessibleCount(count))
            .help(coverage.detail ?? "Pending requests, interrupted replies and failed checks.")
    }
}
