import SwiftUI

struct ContentView: View {
    static let windowID = "workspace"
    var workspaceColorScheme: ColorScheme?
    @State private var previewColorScheme: ColorScheme?

    private var sampleBot: Bot? {
        guard store.selectedGroup == nil, let bot = store.selectedBot, bot.sampleProfile != nil else { return nil }
        return bot
    }
    @EnvironmentObject private var store: AppStore
    @Environment(\.openSettings) private var openSettings
    @Environment(\.openWindow) private var openWindow
    @Environment(\.controlActiveState) private var windowActivity
    @StateObject private var warmPool = WarmBotPoolController()
    @State private var readingWindow = UUID()
    @State private var pendingCommand: AppCommand?
    private struct DecisionTerminal: Identifiable {
        let bot: Bot
        let agent: HerdrClient.AgentRef
        var id: UUID { bot.id }
    }
    @State private var decisionTerminal: DecisionTerminal?
    @AppStorage("accent") private var accent = AppTheme.defaultAccent
    private var hasCompetingVaultSheet: Bool {
        (store.showingNewBot && store.herdrConfigured) || store.showingTemplateImport || store.showingGrokImport
            || store.showingNewGroup || store.editingBot != nil || store.missionEditor != nil || store.showingCommandPalette || store.showingActivity || store.place == .integrations || store.modalErrorMessage != nil || decisionTerminal != nil
    }

    private func openDecisionTerminal(for bot: Bot) {
        store.dismissError()
        let server = store.herdrServer(for: bot)
        Task {
            do {
                let ref = try await store.liveTerminalRef(for: bot)
                guard store.bots.contains(bot), store.herdrServer(for: bot) == server else { return }
                decisionTerminal = DecisionTerminal(bot: bot, agent: ref)
            } catch { store.presentError(error.localizedDescription, reason: .terminal, bot: bot) }
        }
    }

    private func continueLaunch() {
        guard store.persistenceEnabled || store.isSetupPreview else { return }
        store.startHerdrHelperPolling()
        store.startLaunchWork()
        store.startTeamCoordination()
        if FirstRun.settle(store) { store.openSetup(openWindow: openWindow) }
    }

    @ViewBuilder private func inspector<Panel: View>(@ViewBuilder details: () -> Panel) -> some View {
        let showingTerminal = store.workspaceSelection.hasShowingTerminal
        ZStack {
            details()
                .environment(\.inspectorVisible, !showingTerminal)
                .opacity(showingTerminal ? 0 : 1)
                .allowsHitTesting(!showingTerminal)
                .accessibilityHidden(showingTerminal)
            if showingTerminal, let request = store.inspectorTerminal {
                WorkspaceTerminals(request: request, docked: true)
                    .id(request.id)
                    .frame(maxWidth: .infinity, maxHeight: .infinity)
                    .background(AppColor.panel)
            }
        }
    }

    private func workspace(detailsVisible: Bool, compact: Bool) -> some View {
        let selection = store.workspaceSelection
        let sidebarHidden = compact ? store.compactPane != .sidebar : store.sidebarHidden
        let hasDetail = selection.hasDetail
        let inspectorPresented = selection.hasInspector && detailsVisible
        let botInspectorVisible = inspectorPresented && selection.isBotInspectorActive
        // App commands and pane buttons own the preference. A split view can report
        // a temporary collapse while resizing, even after the window has widened.
        return NavigationSplitView(columnVisibility: .constant(sidebarHidden ? .detailOnly : .all)) {
            SidebarView(selection: .constant(nil), belowWorkflowBar: selection.hasSampleBot, isVisible: !sidebarHidden)
                .navigationSplitViewColumnWidth(min: SidebarMetrics.width.min,
                                                ideal: PanelWidth.sidebar.preferred(in: store.defaults),
                                                max: SidebarMetrics.width.max)
                .background(SidebarWidthClamp(defaults: store.defaults, adjacentMinimum: ChromeMetrics.chatWidthWithInspector
                    + (inspectorPresented ? ChromeMetrics.infoWidth.min + 1 : 0)))
                .disabled(store.storeRestoreOffer != nil)
                .toolbar(removing: .sidebarToggle).ignoresSafeArea(.container, edges: .top)
        } detail: {
            VStack(spacing: 0) {
                Group {
                    if hasDetail {
                        WorkspaceDetailContent(warmPool: warmPool, detailsVisible: detailsVisible, compact: compact)
                            .frame(minWidth: ChromeMetrics.chatWidthWithInspector)
                            .rightColumn(isPresented: inspectorPresented, expandable: selection.hasShowingTerminal) {
                                inspector {
                                    WorkspaceInspectorContent(warmPool: warmPool, detailsVisible: detailsVisible)
                                }
                            }
                    } else {
                        SetupEmptyState()
                            .overlay(alignment: .topLeading) {
                                if sidebarHidden {
                                    HStack {
                                        ShowSidebarItem()
                                        Spacer()
                                    }
                                    .padding(.horizontal, ChromeMetrics.headerPadding)
                                    .frame(height: ChromeMetrics.titleRow)
                                    .windowDragStrip(probe: "empty_strip")
                                }
                            }
                    }
                }
                .frame(maxWidth: .infinity, maxHeight: .infinity)
                ChatSSHLoginBanner(store: store)
                    .layoutPriority(1)
            }
            .onChange(of: botInspectorVisible) { _, visible in
                if !visible { warmPool.setInspectorVisible(false) }
            }
            .onChange(of: hasDetail) { _, active in
                if !active { warmPool.deactivateAll() }
            }
            .disabled(store.storeRestoreOffer != nil).ignoresSafeArea(.container, edges: .top)
            .overlay(alignment: .top) { StoreRestorePrompt() }
        }.navigationSplitViewStyle(.balanced).tint(AppTheme.accentColor(for: accent)).background(AppColor.chat)
    }

    var body: some View {
        VStack(spacing: 0) {
            if store.workspaceSelection.hasSampleBot, let bot = sampleBot {
                SampleWorkflowTabs(bot: bot, previewColorScheme: $previewColorScheme)
                    .padding(.leading, ChromeMetrics.lightsClearance)
                    .padding(.trailing, 12).padding(.vertical, 6)
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .background(AppColor.sidebar)
                    .windowDragStrip(probe: "sample_workflows")
                Divider()
            }
            GeometryReader { geometry in
                let visible = store.showsInfo(at: geometry.size.width)
                let compact = ChromeMetrics.usesCompactPanes(at: geometry.size.width)
                workspace(detailsVisible: visible, compact: compact)
                    .environment(\.compactWorkspace, compact)
                    .onChange(of: compact) { store.compactPane = nil }
                    .onReceive(NotificationCenter.default.publisher(for: .toggleSidebar)) { _ in
                        if windowActivity == .key { AppCommand.toggleSidebar.performWorkspaceAction(in: store, windowWidth: geometry.size.width) }
                    }
                    .environment(\.visibleWorkspaceDetails, visible)
                    .environment(\.compactWorkspaceHeight, geometry.size.height < 580)
                    .onReceive(NotificationCenter.default.publisher(for: .toggleInfo)) { _ in
                        if windowActivity == .key { AppCommand.toggleInfo.performWorkspaceAction(in: store, windowWidth: geometry.size.width) }
                    }
            }
            .frame(maxWidth: .infinity, maxHeight: .infinity)
            // Transient network trouble is this line, never the alert below.
            if let notice = store.connectionNotice { ConnectionNoticeBar(text: notice) { store.dismissError() }.layoutPriority(1) }
        }
        .ignoresSafeArea(.container, edges: .top)
        .overlay {
            if let expanded = store.expandedBrowserBox {
                BrowserBoxExpandedOverlay(request: expanded)
                    .id(expanded.id)
                    .frame(maxWidth: .infinity, maxHeight: .infinity)
            }
        }
        .preferredColorScheme(store.workspaceSelection.hasSampleBot ? (previewColorScheme ?? workspaceColorScheme) : workspaceColorScheme)
        .environment(\.timeZone, store.workspaceSelection.displayZone)
        .environment(\.appStoreRef, store.storeRef)
        .environment(\.storeRelay, store.sharedRelay)
        .onChange(of: windowActivity, initial: true) { _, activity in
            store.workspaceFocusChanged(readingWindow, focused: activity == .key)
        }
        .onDisappear {
            warmPool.tearDownAll()
            store.workspaceFocusChanged(readingWindow, focused: false)
        }
        .task { if store.storeRestoreOffer == nil { continueLaunch() } }
        .onChange(of: store.storeRestoreOffer) { _, offer in
            if offer == nil { continueLaunch() }
        }
        // "New agent" with no server opens the setup window instead of an editor whose bot could not answer.
        .sheet(isPresented: Binding(get: { store.showingNewBot && store.herdrConfigured }, set: { store.showingNewBot = $0 })) { BotEditorView(bot: nil) }
        .onChange(of: store.showingNewBot) { _, shown in if shown, !store.herdrConfigured { store.showingNewBot = false; store.openSetup(openWindow: openWindow) } }
        .sheet(isPresented: $store.showingTemplateImport) { TemplateImportView() }
        .sheet(isPresented: $store.showingGrokImport) { GrokImportSheet(store: store) }
        .sheet(isPresented: $store.showingNewGroup) { NewGroupSheet(preselected: store.selectedGroup == nil ? Set(store.selectedBot.map { [$0.id] } ?? []) : []) }
        .sheet(item: $store.missionEditor) { request in
            if let owner = store.bots.first(where: { $0.id == request.bot }) { MissionSheet(bot: owner, draft: request.draft) }
        }
        .sheet(item: $store.editingBot) { BotEditorView(bot: $0) }
        .onReceive(NotificationCenter.default.publisher(for: .newBot)) { _ in store.showingNewBot = true }
        .onReceive(NotificationCenter.default.publisher(for: .commandPalette)) { _ in store.showingCommandPalette = true }
        .sheet(isPresented: $store.showingCommandPalette, onDismiss: {
            if let command = pendingCommand {
                pendingCommand = nil
                command.perform(in: store, openSettings: openSettings, openWindow: openWindow)
            }
        }) { CommandPaletteView(selectCommand: { pendingCommand = $0 }, openSetup: { store.openSetup(openWindow: openWindow) }) }
        .sheet(isPresented: $store.showingActivity) { WorkspaceActivityView() }
        .modifier(WorkspaceApprovalReader())
        .modifier(HerdrVaultPrompts(anotherSheet: hasCompetingVaultSheet))
        .modifier(OneServerNotice())
        .sheet(item: $decisionTerminal) { target in
            HerdrTerminalSheet(bot: target.bot, agent: target.agent)
        }
        .alert(store.blockedDecisionBot == nil ? "Something went wrong" : "Session waiting for a decision",
               isPresented: Binding(get: { store.modalErrorMessage != nil }, set: { if !$0, store.modalErrorMessage != nil { store.dismissError() } })) {
            if let bot = store.blockedDecisionBot {
                Button("Open Live Terminal") { openDecisionTerminal(for: bot) }
                Button("Close", role: .cancel) { store.dismissError() }
            } else {
                Button("OK") { store.dismissError() }
            }
        } message: { Text(store.modalErrorMessage ?? "") }
    }
}

private struct ChatSSHLoginBanner: View {
    let store: AppStore

    var body: some View {
        let _ = (store.herdrPolling.sshLogins.requestsByServer, store.workspaceSelection.selectedBot, store.workspaceSelection.selectedGroup)
        let requests = store.chatSSHLoginRequests
        if !requests.isEmpty {
            VStack(spacing: 0) {
                ForEach(requests) { server in ChatSSHLoginBar(server: server) }
            }
        }
    }
}

private struct WorkspaceDetailContent: View {
    @EnvironmentObject private var store: AppStore
    @ObservedObject var warmPool: WarmBotPoolController
    let detailsVisible: Bool
    let compact: Bool

    var body: some View {
        let selection = store.workspaceSelection
        let directActive = selection.hasDirectBot
        ZStack {
            if directActive || warmPool.hasChatHosts {
                SelectionWarmChatPoolRepresentable(
                    controller: warmPool,
                    store: store,
                    detailsVisible: detailsVisible,
                    compact: compact
                )
                    .opacity(directActive ? 1 : 0)
                    .allowsHitTesting(directActive)
                    .accessibilityHidden(!directActive)
            }
            if let place = selection.place {
                WorkspacePlaceView(place: place).id(place)
            } else if selection.showOnlyAttention {
                WorkspaceActivityView(attentionOnly: true)
            } else if selection.hasGroup, let group = selection.selectedGroup {
                GroupChatView(group: group, initialDraft: store.drafts.text(for: group.id)).id(group.id)
            } else if selection.hasActiveHelper, let bot = selection.selectedBot, let helper = selection.openHerdrHelper {
                // One of the bot's helper agents, read-only, in place of its chat.
                Group {
                    if let native = helper.native {
                        NativeSessionView(bot: bot, selection: helper, native: native)
                    } else {
                        HerdrHelperView(bot: bot, selection: helper)
                    }
                }.id(helper)
            }
        }
    }
}

/// A place in the chat's room. The same views, with the same frame, can stand in a sheet.
struct WorkspacePlaceView: View {
    @EnvironmentObject private var store: AppStore
    let place: WorkspacePlace

    var body: some View {
        Group {
            switch place {
            case .todos: FleetTodosView()
            case .messageBoard: FleetMessageBoardView()
            case .integrations: IntegrationsHubView()
            }
        }
        .environment(\.framePresentation, .place)
        .environment(\.frameClose, { store.closePlace() })
        .frame(maxWidth: .infinity, maxHeight: .infinity)
        .background(AppColor.chat)
    }
}

private struct WorkspaceInspectorContent: View {
    @EnvironmentObject private var store: AppStore
    @ObservedObject var warmPool: WarmBotPoolController
    let detailsVisible: Bool

    var body: some View {
        let selection = store.workspaceSelection
        if selection.hasGroup, let group = selection.selectedGroup {
            GroupInfoPanel(group: group)
        } else if selection.hasSelectedBot {
            SelectionWarmInspectorPoolRepresentable(
                controller: warmPool,
                store: store,
                detailsVisible: detailsVisible && selection.isBotInspectorActive
            )
        }
    }
}
