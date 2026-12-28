import SwiftUI

/// Primary navigation stays fixed above the conversation list.
struct SidebarView: View {
    @Environment(\.openSettings) private var openSettings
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
            Divider()
            Button(AppCommand.recordings.title, systemImage: AppCommand.recordings.icon) { store.sidebarPanel = .recordings }
                .accessibilityIdentifier("meeting.recorder.button")
        } label: { RoundSidebarLabel(symbol: "plus") }
            .menuStyle(.button).buttonStyle(.plain).menuIndicator(.hidden).fixedSize()
            .help(L10n.tr("New bot or group (%@)", AppCommand.newAgent.shortcutText)).accessibilityLabel(L10n.tr("New")).chromeProbe("new_bot")
            .popover(isPresented: panel(.recordings), arrowEdge: .bottom) { MeetingRecorderPopoverView(recorder: store.meetingRecorder, store: store) }
    }

    private var search: some View {
        Button {
            UIClickDiagnostics.shared.recordUIAction(action: "open_command_palette", source: "sidebar_search")
            store.showingCommandPalette = true
        } label: {
            HStack(spacing: 9) {
                Image(systemName: "magnifyingglass").frame(width: 18)
                Text(L10n.tr("Search")).foregroundStyle(AppColor.text)
                Spacer()
                Text(AppCommand.quickSwitcher.shortcutText).font(.system(size: 11)).foregroundStyle(AppColor.quietText)
            }.font(.system(size: 13)).foregroundStyle(AppColor.secondaryText).padding(.horizontal, SidebarMetrics.rowPadding).frame(height: 28)
                .contentShape(Rectangle())
        }.buttonStyle(.plain).accessibilityLabel(L10n.tr("Search")).chromeProbe("search")
    }

    var body: some View {
        let _ = (ChatScrollProfiler.sidebarViewBodyCount &+= 1)
        let archives = store.bots.filter { $0.grokHistoryCount > 0 }.map(\.id) + store.groups.filter { $0.grokHistoryCount > 0 }.map(\.id)
        GeometryReader { window in
        let low = window.size.height < SidebarMetrics.lowWindow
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
            SidebarPlaces(store: store, low: low) {
                if belowWorkflowBar {
                    HStack(spacing: 4) {
                        search
                        HideSidebarButton()
                        newMenu
                    }
                } else { search }
            }
            .task(id: archives) {
                var changed = false
                for id in archives {
                    guard !Task.isCancelled else { return }
                    if await store.grokHistory.prepareNewest(for: id) { changed = true }
                }
                if changed { store.sidebarArranger.startAgain(); store.objectWillChange.send() }
            }
            SidebarChatList(low: low, actions: SidebarListActions(botToDelete: $botToDelete, groupToDelete: $groupToDelete,
                                                                 askNewSection: { sectionPrompt = .new($0) }, askRename: { sectionPrompt = .rename($0) },
                                                                 askDelete: askDeleteSection))
            ReviewUpdatesButton()
            settingsRow.layoutPriority(1)
        }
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

    /// An empty section goes at once; one with chats asks first (its chats only move to Unsectioned).
    private func askDeleteSection(_ id: UUID) {
        if store.sidebar.section(id)?.chats.isEmpty ?? true { store.deleteSidebarSection(id) } else { sectionToDelete = id }
    }

    private var integrationServer: HerdrServer? { store.herdrConfigured ? store.theHerdrServer : nil }

    private func panel(_ panel: AppStore.SidebarPanel) -> Binding<Bool> {
        Binding(get: { store.sidebarPanel == panel }, set: { if !$0, store.sidebarPanel == panel { store.sidebarPanel = nil } })
    }

    /// The end of the list: one plain row. What else the Workspace menu held has a home of its own (Navigate menu, ⌘K,
    /// the + menu, Settings) and stands in this row's context menu too.
    private var settingsRow: some View {
        SettingsLink {
            HStack(spacing: 9) {
                Image(systemName: AppCommand.settings.icon).font(.system(size: 13)).foregroundStyle(AppColor.secondaryText).frame(width: 18)
                Text(L10n.tr("Settings")).font(.system(size: 13)).foregroundStyle(AppColor.text).lineLimit(1)
                Spacer(minLength: 4)
                Text(AppCommand.settings.shortcutText).font(.system(size: 11)).foregroundStyle(AppColor.quietText)
            }.padding(.horizontal, SidebarMetrics.rowPadding).frame(height: 28).contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .accessibilityLabel(L10n.tr("Settings"))
        .accessibilityIdentifier("sidebar.settings")
        .chromeProbe("sidebar_settings")
        .contextMenu {
            ForEach([AppCommand.activity, .usage, .recordings], id: \.self) { command in
                Button(command.title, systemImage: command.icon) { command.performWorkspaceAction(in: store) }
            }
            Button(L10n.tr("Updates…"), systemImage: "arrow.down.to.line") {
                store.settingsDestination = .pane(.updates)
                openSettings()
            }
        }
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
        .popover(isPresented: panel(.usage)) { usageSummary }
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
}

/// Search and the four places. Each number is read in its own view, so that polling draws only that number again.
private struct SidebarPlaces<Search: View>: View {
    let store: AppStore
    let low: Bool
    @ViewBuilder let search: () -> Search

    var body: some View {
        VStack(spacing: 1) {
            search()
            if low { HStack(spacing: 2) { places } } else { places }
        }.padding(.horizontal, SidebarMetrics.listInset).padding(.vertical, 4)
    }

    @ViewBuilder private var places: some View {
        SidebarAttentionButton(low: low)
        SidebarTodosButton(store: store, low: low)
        SidebarMessageBoardButton(store: store, low: low)
        SidebarIntegrationsButton(store: store, low: low)
    }
}

/// The accounts the bots may use. It also says when something is connected.
private struct SidebarIntegrationsButton: View {
    @ObservedObject var store: AppStore
    let low: Bool

    private var server: HerdrServer? { store.herdrConfigured ? store.theHerdrServer : nil }
    private var connected: Bool { server != nil && store.integrationStatusServer == server }

    var body: some View {
        SidebarPlace(title: L10n.tr("Integrations"), symbol: AppCommand.integrations.icon, count: connected && !low ? L10n.tr("Connected") : nil,
                     selected: store.workspaceSelection.place == .integrations, low: low,
                     help: L10n.tr("Integrations") + " (" + AppCommand.integrations.shortcutText + ")", identifier: "sidebar.integrations") {
            UIClickDiagnostics.shared.recordUIAction(action: "open_integrations", source: "sidebar_integrations_button")
            store.place = .integrations
        }.accessibilityValue(connected ? L10n.tr("Connected") : "")
    }
}

/// Scoped Todos button observing only `herdrPolling.todos.openBadgeCount` so 15s todo polls
/// and live checklist step updates never invalidate `SidebarView`.
private struct SidebarTodosButton: View {
    let store: AppStore
    let low: Bool

    var body: some View {
        let count = store.herdrPolling.todos.openBadgeCount
        SidebarPlace(title: L10n.tr("Todos"), symbol: "checklist", count: count > 0 ? "\(count)" : nil, selected: store.workspaceSelection.place == .todos, low: low,
                     help: L10n.tr("Todos of all bots"), identifier: "sidebar.todos") {
            UIClickDiagnostics.shared.recordUIAction(action: "open_fleet_todos", source: "sidebar_todos_button")
            store.place = .todos
        }.accessibilityValue(count == 0 ? "" : "\(count)")
    }
}

/// Entry point to the read-only Message board (no badge or background polling).
private struct SidebarMessageBoardButton: View {
    let store: AppStore
    let low: Bool

    var body: some View {
        SidebarPlace(title: L10n.tr("Message board"), symbol: "text.bubble", selected: store.workspaceSelection.place == .messageBoard, low: low,
                     help: L10n.tr("Messages no bot has taken yet"), identifier: "sidebar.messageBoard") {
            UIClickDiagnostics.shared.recordUIAction(action: "open_message_board", source: "sidebar_message_board_button")
            store.place = .messageBoard
        }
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
                    workingAgents: { [store, server] in store.workingAgents(on: server) },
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
        } else if isVisible, store.herdrConfigured {
            // The message box shows the load only under a bot's chat, so here it must not depend on a quota being known.
            QuotaServerLoad(server: store.theHerdrServer).id(store.theHerdrServer).font(.caption).foregroundStyle(.secondary)
                .padding(.horizontal, SidebarMetrics.listInset + 6).padding(.top, 6)
        }
    }
}

/// Scroll only on explicit navigation. Polling and opening a terminal preview preserve the reading position.
struct SidebarSessionScrollView<Content: View>: View {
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

struct SidebarAttentionButton: View {
    @EnvironmentObject private var store: AppStore
    @Environment(\.workspaceApprovals) private var inboxes
    @Environment(\.workspaceAttention) private var readings
    @Environment(\.workspaceCoverage) private var coverage
    var low = false

    var body: some View { AttentionObserving(cache: store.attentionCache) { content } }

    private var content: some View {
        let count = store.attentionBadgeCount(inboxes: inboxes, readings: readings)
        return SidebarPlace(title: L10n.tr("Inbox"), symbol: "tray", count: count > 0 || coverage.detail != nil ? coverage.badge(count) : nil, urgent: count > 0,
                            selected: store.showOnlyAttention, low: low,
                            help: coverage.detail ?? L10n.tr("Requests, interrupted replies and failed checks"), identifier: "sidebar.inbox") {
            UIClickDiagnostics.shared.recordUIAction(action: "open_needs_attention", source: "sidebar_attention_button")
            store.showOnlyAttention = true
        }.accessibilityValue(coverage.accessibleCount(count))
    }
}
