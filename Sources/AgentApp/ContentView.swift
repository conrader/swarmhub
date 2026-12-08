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
            || store.showingNewGroup || store.editingBot != nil || store.missionEditor != nil || store.showingCommandPalette || store.showingActivity || store.showingTodos || store.modalErrorMessage != nil || decisionTerminal != nil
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
        let showingTerminal = store.inspectorTerminal != nil
        ZStack {
            details()
                .environment(\.inspectorVisible, !showingTerminal)
                .opacity(showingTerminal ? 0 : 1)
                .allowsHitTesting(!showingTerminal)
                .accessibilityHidden(showingTerminal)
            if let request = store.inspectorTerminal {
                WorkspaceTerminals(request: request, docked: true)
                    .id(request.id)
                    .frame(maxWidth: .infinity, maxHeight: .infinity)
                    .background(AppColor.panel)
            }
        }
    }

    private func workspace(detailsVisible: Bool, compact: Bool) -> some View {
        let sidebarHidden = compact ? store.compactPane != .sidebar : store.sidebarHidden
        let activeBot = store.selectedBot
        let activeGroup = store.selectedGroup
        let activeHelper = (!store.showOnlyAttention && activeGroup == nil && activeBot != nil)
            ? store.openHerdrHelper.flatMap { $0.botID == activeBot?.id ? $0 : nil }
            : nil
        let directBot: Bot? = (!store.showOnlyAttention && activeGroup == nil && activeHelper == nil) ? activeBot : nil
        let hasDetail = store.showOnlyAttention || activeGroup != nil || activeBot != nil
        let hasInspector = store.showOnlyAttention
            ? (activeGroup != nil || activeBot != nil || store.inspectorTerminal != nil)
            : (activeGroup != nil || activeBot != nil)
        let inspectorPresented = hasInspector && detailsVisible
        let botInspectorVisible = inspectorPresented && store.inspectorTerminal == nil && activeGroup == nil && activeBot != nil
        // App commands and pane buttons own the preference. A split view can report
        // a temporary collapse while resizing, even after the window has widened.
        return NavigationSplitView(columnVisibility: .constant(sidebarHidden ? .detailOnly : .all)) {
            SidebarView(selection: $store.selectedBot, belowWorkflowBar: sampleBot != nil, isVisible: !sidebarHidden)
                .navigationSplitViewColumnWidth(min: SidebarMetrics.width.min, ideal: SidebarMetrics.width.ideal, max: SidebarMetrics.width.max)
                .background(SidebarWidthClamp())
                .disabled(store.storeRestoreOffer != nil)
                .toolbar(removing: .sidebarToggle).ignoresSafeArea(.container, edges: .top)
        } detail: {
            VStack(spacing: 0) {
                Group {
                    if hasDetail {
                        ZStack {
                            if directBot != nil || warmPool.hasChatHosts {
                                WarmChatPoolRepresentable(controller: warmPool, store: store, activeBot: directBot)
                                    .opacity(directBot == nil ? 0 : 1)
                                    .allowsHitTesting(directBot != nil)
                                    .accessibilityHidden(directBot == nil)
                            }
                            if store.showOnlyAttention {
                                WorkspaceActivityView(attentionOnly: true)
                            } else if let group = activeGroup {
                                GroupChatView(group: group, initialDraft: store.drafts.text(for: group.id)).id(group.id)
                            } else if let bot = activeBot, let helper = activeHelper {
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
                        .frame(minWidth: ChromeMetrics.chatWidthWithInspector)
                        .rightColumn(isPresented: inspectorPresented, expandable: store.inspectorTerminal != nil) {
                            inspector {
                                if let group = activeGroup {
                                    GroupInfoPanel(group: group)
                                } else if let bot = activeBot {
                                    WarmInspectorPoolRepresentable(
                                        controller: warmPool,
                                        store: store,
                                        activeBot: bot,
                                        infoTab: store.infoTab,
                                        isVisible: botInspectorVisible
                                    )
                                }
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
                if !store.chatSSHLoginRequests.isEmpty {
                    VStack(spacing: 0) {
                        ForEach(store.chatSSHLoginRequests) { server in ChatSSHLoginBar(server: server) }
                    }
                    .layoutPriority(1)
                }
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
            if let bot = sampleBot {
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
        .preferredColorScheme(sampleBot == nil ? workspaceColorScheme : previewColorScheme ?? workspaceColorScheme)
        .environment(\.timeZone, store.personDisplayZone)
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
        .sheet(isPresented: $store.showingTodos) { FleetTodosView() }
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
