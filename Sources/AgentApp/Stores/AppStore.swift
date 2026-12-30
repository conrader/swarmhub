import Combine
import Foundation
import AppKit

@MainActor final class AppStore: ObservableObject {
    @Published var autonomyReceipts: [HerdrServer: AutonomyReceipt] = [:]
    @Published var changingAutonomy: Set<HerdrServer> = []
    lazy var attentionCache = WorkspaceAttentionCache(store: self)
    /// Needs Attention items the person dismissed, by `AttentionMark.key` (`AppStore+AttentionDismiss.swift`).
    @Published var dismissedAttention: [String: Date] = [:]
    /// Owning operation ID for each active dismissal (`AttentionMark.key` → owner UUID), so an older Clear All
    /// cannot commit or undo an item superseded by Show Again, individual Dismiss, or a newer Clear All.
    var dismissedAttentionOwners: [String: UUID] = [:]
    /// CI failure keys cleared inside an uncommitted Clear All Undo window; excluded from `store.json` until committed.
    var pendingClearCIKeys: Set<String> = []
    /// CI failure keys whose server review request is currently in flight.
    var inFlightCIReviewKeys: Set<String> = []
    /// Why the server refused to mark a CI failure reviewed, by `AttentionMark.key`; this launch only.
    @Published var ciReviewProblems: [String: String] = [:]
    @Published var completedWorkspaceReviews: [WorkspaceReview] = []
    @Published var bots: [Bot] = []
    /// Per server id: which bot has its Browser Box, as the server last said (`hasBrowserBox`). A new holder closes the
    /// screen connection of every other bot on that server (`dropBrowserBoxSessions`).
    @Published var browserBoxBots: [String: BrowserBoxHolder] = [:] { didSet { dropBrowserBoxSessions() } }
    /// The holder's Browser Box screen connection, kept here so that switching to another bot and back does not reconnect
    /// (`browserBoxSession`). Keyed by server id and bot.
    var browserBoxSessions: [String: BrowserBoxModel] = [:]
    /// When each server was last asked who holds its browser (`refreshBrowserBoxHolder`).
    var browserBoxHolderReads: [String: Date] = [:]
    /// Bots whose Browser Box window is open: their Desktop tab leaves the screen's one connection to the window.
    @Published var browserBoxWindows: Set<UUID> = []
    /// The Browser Box currently expanded as a full-window overlay in the main SwarmHub window.
    @Published var expandedBrowserBox: BrowserBoxWindowRequest?
    /// Window groups share chat selection. A headless store has no attached workspace.
    var focusedWorkspaceWindows: Set<UUID>?
    let workspaceSelection = WorkspaceSelection()
    lazy var sharedRelay = StoreRelay(store: self)
    var selectedBot: Bot? {
        get { workspaceSelection.selectedBot }
        set { if workspaceSelection.selectedBot !== newValue { workspaceSelection.selectedBot = newValue } }
    }
    /// The running turn of each conversation, keyed by its id (`AppStore+TurnSlots.swift`).
    @Published var runningTurns: [UUID: ConversationTurn] = [:]
    var turnLimits: TurnLimits
    @Published var recentInboxDecisions: [InboxDecisionReceipt] = []
    var showOnlyAttention: Bool {
        get { workspaceSelection.showOnlyAttention }
        set {
            if workspaceSelection.showOnlyAttention != newValue {
                if newValue { messageHighlight.clear(); place = nil }
                workspaceSelection.showOnlyAttention = newValue
            }
        }
    }
    /// Todos, the message board, Integrations or Activity in the chat's room (`WorkspacePlace`), nil while a chat or the inbox shows.
    var place: WorkspacePlace? {
        get { workspaceSelection.place }
        set {
            guard workspaceSelection.place != newValue else { return }
            if newValue != nil {
                messageHighlight.clear()
                if workspaceSelection.showOnlyAttention { workspaceSelection.showOnlyAttention = false }
                if inspectorTerminal != nil { inspectorTerminal = nil }
                compactPane = nil
            }
            workspaceSelection.place = newValue
        }
    }
    /// The selected chat is behind the inbox or a place.
    var coversChat: Bool { workspaceSelection.coversChat }

    /// Leaves a place for the chat that was open before it, as selecting that chat would.
    func closePlace() {
        guard place != nil else { return }
        if let group = selectedGroup { open(group) }
        else if let bot = selectedBot { open(bot, helper: openHerdrHelper) }
        else { place = nil }
    }
    @Published var integrationStatusServer: HerdrServer?
    /// Live checklist steps for each bot's active turn, keyed by `bot.id`.
    /// Stored in `herdrPolling` so streaming step updates only invalidate the active bot's scoped observers.
    var liveSteps: [UUID: [HerdrTodoStep]] {
        get { herdrPolling.liveSteps }
        set { herdrPolling.setLiveSteps(newValue) }
    }
    /// Latest `/api/fleet/todos` snapshot per server id, used for the sidebar open-count badge, right-panel Todos tab, and `#` autocomplete.
    /// Stored in `herdrPolling.todos` so 15s polling ticks never broadcast `AppStore.objectWillChange`.
    var fleetTodosByServer: [String: FleetTodosResponse] {
        get { herdrPolling.todos.byServer }
        set { herdrPolling.setFleetTodos(newValue) }
    }
    var fleetTodosInFlight: [String: UUID] = [:]
    @Published var fleetTodosUnsupported: Set<String> = []
    @Published var fleetTodosErrors: [String: String] = [:]
    @Published var fleetBoardByServer: [String: FleetBoardSnapshot] = [:]
    var fleetBoardInFlight: [String: UUID] = [:]
    @Published var fleetBoardUnsupported: Set<String> = []
    @Published var fleetBoardErrors: [String: String] = [:]

    static let inspectorTabKey = "swarmhub.inspector.tab"
    static let inspectorVisibleKey = "swarmhub.inspector.visible"
    static let inspectorTodosScopeKey = "swarmhub.inspector.todosScope"
    private var restoringInspectorPreferences = false

    var fleetTodoOpenCount: Int { herdrPolling.todos.openBadgeCount }
    var inspectorTerminal: TerminalBrowserRequest? {
        get { workspaceSelection.inspectorTerminal }
        set { if workspaceSelection.inspectorTerminal != newValue { workspaceSelection.inspectorTerminal = newValue } }
    }

    func previewInInspector(_ request: TerminalBrowserRequest, fallbackBot: Bot? = nil) {
        if place != nil { closePlace() }
        if !showOnlyAttention, selectedGroup == nil, selectedBot == nil, let fallbackBot { open(fallbackBot) }
        inspectorTerminal = request
        revealDetails()
    }
    /// A deliberate open or close takes precedence over each window’s initial layout.
    @Published var inspectorVisibilityChoice: Bool? { didSet { persistInspectorVisibility() } }
    var showInfo: Bool {
        get { inspectorVisibilityChoice ?? true }
        set { inspectorVisibilityChoice = newValue }
    }
    enum CompactPane { case sidebar, details }
    @Published var compactPane: CompactPane?
    /// Bumped when the inspector is logically presented (`showInfo == true`) but visually collapsed/zero-width
    /// inside `RightColumn`'s `NSSplitView`, so `RightColumn` restores it instead of treating a Details click as a close.
    @Published var inspectorRestoreGeneration = 0
    /// Observed live width and collapsed state of the inspector pane (non-published to avoid layout feedback loops).
    var lastObservedInspectorWidth: CGFloat = 0
    var isInspectorCollapsedInSplit = false

    func revealDetails(at width: CGFloat? = nil) {
        if let width = width ?? activeWorkspaceWindowWidth(), ChromeMetrics.usesCompactPanes(at: width) {
            compactPane = .details
        } else {
            showInfo = true
            if isInspectorCollapsedInSplit {
                inspectorRestoreGeneration &+= 1
            }
        }
    }

    func showsInfo(at width: CGFloat) -> Bool {
        if ChromeMetrics.usesCompactPanes(at: width) { return compactPane == .details }
        return inspectorVisibilityChoice ?? ChromeMetrics.showsInspectorByDefault(at: width)
    }

    private func activeWorkspaceWindowWidth() -> CGFloat? {
        guard let app = NSApp else { return nil }
        if let key = app.keyWindow, key.title == AppConstants.name, let width = key.contentView?.bounds.width, width > 0 {
            return width
        }
        if let main = app.mainWindow, main.title == AppConstants.name, let width = main.contentView?.bounds.width, width > 0 {
            return width
        }
        if let width = app.keyWindow?.contentView?.bounds.width, width > 0 {
            return width
        }
        return nil
    }

    /// Single source of truth for toggling Details from any chrome button, header title, or menu command.
    /// Always consults live window width when available (preventing stale warm-pool environment closures from
    /// issuing no-op toggles) and recovers a collapsed/zero-width `NSSplitView` inspector pane instead of closing it.
    func toggleDetails(
        source: String,
        windowWidth: CGFloat? = nil,
        fallbackCompact: Bool? = nil,
        fallbackVisible: Bool? = nil,
        bot: Bot? = nil,
        diagnostics: UIClickDiagnostics = .shared
    ) {
        let effectiveWidth = windowWidth ?? activeWorkspaceWindowWidth()
        let isCompact = effectiveWidth.map(ChromeMetrics.usesCompactPanes) ?? fallbackCompact ?? false
        let beforeVisible = effectiveWidth.map { showsInfo(at: $0) } ?? fallbackVisible ?? (isCompact ? compactPane == .details : showInfo)
        let staleEnvMismatch = (fallbackCompact != nil && fallbackCompact != isCompact)
            || (fallbackVisible != nil && fallbackVisible != beforeVisible)

        let targetBot = bot ?? workspaceSelection.untrackedSelectedBot
        var note: String?

        if !isCompact && beforeVisible && isInspectorCollapsedInSplit {
            // Inspector was logically visible but collapsed to zero width in the split view: restore it visibly.
            showInfo = true
            isInspectorCollapsedInSplit = false
            inspectorRestoreGeneration &+= 1
            note = "restored_collapsed_inspector"
        } else if isCompact {
            compactPane = beforeVisible ? nil : .details
        } else {
            showInfo = !beforeVisible
        }

        let afterVisible = effectiveWidth.map { showsInfo(at: $0) } ?? (isCompact ? compactPane == .details : showInfo)
        diagnostics.recordChromeAction(
            action: "toggle_details",
            source: source,
            botID: targetBot?.id,
            botName: targetBot?.name,
            beforeVisible: beforeVisible,
            afterVisible: afterVisible,
            showInfo: showInfo,
            compact: isCompact,
            compactPane: compactPane.map { $0 == .sidebar ? "sidebar" : "details" } ?? "none",
            windowWidth: effectiveWidth,
            inspectorWidth: lastObservedInspectorWidth,
            inspectorCollapsed: isInspectorCollapsedInSplit,
            staleEnvMismatch: staleEnvMismatch,
            note: note
        )
    }

    func closeDetails(
        source: String,
        windowWidth: CGFloat? = nil,
        fallbackCompact: Bool? = nil,
        diagnostics: UIClickDiagnostics = .shared
    ) {
        let effectiveWidth = windowWidth ?? activeWorkspaceWindowWidth()
        let isCompact = effectiveWidth.map(ChromeMetrics.usesCompactPanes) ?? fallbackCompact ?? false
        let beforeVisible = effectiveWidth.map { showsInfo(at: $0) } ?? (isCompact ? compactPane == .details : showInfo)
        let targetBot = workspaceSelection.untrackedSelectedBot

        if isCompact {
            compactPane = nil
        } else {
            showInfo = false
        }

        let afterVisible = effectiveWidth.map { showsInfo(at: $0) } ?? (isCompact ? compactPane == .details : showInfo)
        diagnostics.recordChromeAction(
            action: "close_details",
            source: source,
            botID: targetBot?.id,
            botName: targetBot?.name,
            beforeVisible: beforeVisible,
            afterVisible: afterVisible,
            showInfo: showInfo,
            compact: isCompact,
            compactPane: compactPane.map { $0 == .sidebar ? "sidebar" : "details" } ?? "none",
            windowWidth: effectiveWidth,
            inspectorWidth: lastObservedInspectorWidth,
            inspectorCollapsed: isInspectorCollapsedInSplit
        )
    }

    @Published var showingNewBot = false; @Published var showingTemplateImport = false; @Published var showingCommandPalette = false
    /// What stands open beside the list: the usage at the Settings row, the recorder at the + menu.
    enum SidebarPanel { case usage, recordings }
    @Published var sidebarPanel: SidebarPanel?
    @Published var showingHiddenBots = false
    @Published var helperSteeringDrafts: [UUID: HelperSteeringDraft] = [:]
    var helperChatDrafts: [HelperSteeringTarget.ID: String] = [:]
    var inactiveHelperInstructions: [HelperSteeringTarget.ID: String] = [:]
    @Published var draftReplyIDs: [UUID: UUID] = [:]
    var replyTo: ChatMessage? {
        get {
            guard let conversation = openConversation, let id = draftReplyIDs[conversation.id] else { return nil }
            return conversation.messages.first { $0.id == id }
        }
        set {
            if let conversation = openConversation { draftReplyIDs[conversation.id] = newValue?.id }
        }
    }
    /// The destination the Settings window opens and then clears.
    @Published var settingsDestination: SettingsLayout.Destination?
    /// The Grok Bot import sheet, and whether Grok Bot is on this Mac at all (existence checks only, run once, on first
    /// use; false hides every door).
    @Published var showingGrokImport = false
    var grokDestination: GrokDestination?
    var setupForGrok = false
    var grokStartsWithExport = false
    /// Bumping `setupGeneration` restarts the setup window; `--setup-preview` runs on a throwaway store, keys and
    /// settings (Settings are off).
    @Published var setupGeneration = 0; var isSetupPreview = false
    /// The port forwards this app opened to Herdr servers reached over SSH (`AppStore+Herdr.swift`).
    let herdrTunnels = HerdrTunnels()
    /// Live transport state per `.ssh` server for the Settings transport badge.
    @Published var herdrActiveTransports: [String: HerdrActiveTransport] = [:]
    /// Routes `.ssh` servers over direct Tailscale HTTPS with automatic SSH fallback and periodic re-probing.
    lazy var herdrTransportRouter: HerdrTransportRouter = {
        let router = HerdrTransportRouter(tunnels: herdrTunnels)
        router.onStateChange = { [weak self] serverID, _ in
            Task { @MainActor [weak self] in
                guard let self else { return }
                let liveState = self.herdrTransportRouter.activeTransport(for: serverID)
                if self.herdrActiveTransports[serverID] != liveState {
                    self.herdrActiveTransports[serverID] = liveState
                }
            }
        }
        return router
    }()
    var personTimezoneObserver: AnyCancellable?
    var personSettingsModels: [String: HerdrPersonSettings] = [:]
    /// Scoped observable state for high-churn Herdr polling data (presence, readiness, helpers, readings, quotas, rosters, SSH logins).
    let herdrPolling = HerdrPollingState()
    // Keep capability observations scoped to the endpoint, including address changes.
    var botQueueCores: [HerdrServer: String] = [:]
    var botChoiceReplyServers: Set<HerdrServer> = []
    /// Servers with `HerdrClient.Workspace.steerQueueFallback`.
    var steerQueueServers: Set<HerdrServer> = []
    /// Per-server short-TTL cache & in-flight coalescer for `/api/workspace` and `/api/profiles`.
    var herdrWorkspaceCaches: [String: (key: String, cache: HerdrWorkspaceCache)] = [:]
    /// Per-server `workspace_root` observed from `/api/workspace` (e.g. `/Users/you/swarmhub-agents`), for resolving relative links.
    var herdrWorkspaceRoots: [String: String] = [:]
    /// In-flight `refreshHerdrAgentReading` tasks coalesced per `(bot, server, template, shared, model)`.
    var herdrReadingInFlight: [HerdrReadingKey: Task<HerdrAgentReading?, Never>] = [:]
    /// Config key that produced each bot's current `herdrAgentReadings` entry.
    var herdrReadingConfigKeys: [UUID: HerdrReadingKey] = [:]
    /// Short TTL for reusing a fresh `refreshHerdrAgentReading` snapshot when `requireFresh == false`.
    var herdrReadingCacheTTL: Duration = HerdrWorkspaceCache.defaultTTL
    /// Negative/positive lookup cache of message IDs already checked by `attachJournalPublications`.
    var checkedPublicationMessageIDs: Set<UUID> = []
    /// Each direct or group session's last helper listing, its read state, and the helper open in the detail column.
    var herdrHelpers: [HerdrHelperParent: HerdrClient.Helpers] {
        get { herdrPolling.helpers }
        set { if herdrPolling.setHelpers(newValue) { herdrHelpersRevision &+= 1 } }
    }
    var openHerdrHelper: HerdrHelperSelection? {
        get { workspaceSelection.openHerdrHelper }
        set { if workspaceSelection.openHerdrHelper != newValue { workspaceSelection.openHerdrHelper = newValue } }
    }
    var herdrHelperReads: [HerdrHelperParent: HerdrHelperRead] {
        get { herdrPolling.helperReads }
        set { if herdrPolling.setHelperReads(newValue) { herdrHelpersRevision &+= 1 } }
    }
    private(set) var herdrHelpersRevision = 0
    var helperRosters: [String: HerdrHelperRoster] {
        get { herdrPolling.rosters.rostersByServer }
        set { herdrPolling.setRosters(newValue) }
    }
    var helperRosterObserved: [String: ContinuousClock.Instant] = [:]
    var legacyHelperParentServers: Set<HerdrServer> = []
    var helperGroupNames: [HerdrHelperParent: String] {
        get { herdrPolling.helperGroupNames }
        set { herdrPolling.setHelperGroupNames(newValue) }
    }
    var archivedHelperRevisions: [HerdrHelperParent: Int64] = [:]
    var helperListingFailures: [HerdrHelperParent: Int] = [:]
    var cachedServerList: (json: String?, legacy: String?, servers: [HerdrServer])?
    /// Memoized lookups that view bodies ask for often (`AppStoreLookupCaches`).
    let lookupCaches = AppStoreLookupCaches()
    var teamPolling: Task<Void, Never>?
    var teamRegistrations: [String: Task<Bool, Error>] = [:]
    var teamSynced: [String: (signature: Int, members: [HerdrClient.TeamMember], at: Date, ok: Bool)] = [:]
    /// Servers whose sidebar layout is being read or written now (`AppStore+SidebarLayoutSync.swift`).
    var sidebarLayoutSyncing: Set<String> = []
    /// Bots just imported from a server whose avatar this Mac chose itself: one the server's layout has comes first
    /// (`AppStore+SidebarLayoutSync.swift`).
    var unsettledAvatars: Set<UUID> = []
    /// The order of the list, and whether its rows may move now.
    let sidebarArranger = SidebarArranger()
    /// Servers without `/api/app/layout`, and when to look again.
    var sidebarLayoutUnsupported: [String: Date] = [:]
    /// Each server's bot revisions as its history feed last listed them (`TeamSync`).
    var teamFeedRevisions: [String: [String: Int64]] = [:]
    /// Servers without bot revisions: the app sends them every bot whole, as before.
    var teamLegacyServers: Set<String> = []
    /// Cached authoritative latest session per bot from `GET /api/bots` (fallback when `/api/bots/{id}/journal` is absent).
    var botLatestSessions: [UUID: HerdrClient.BotJournalSession] = [:]
    /// Servers whose active bot has run its initial cold-start journal reconciliation in this app launch.
    var journalReconciledOnStart: Set<String> = []
    /// In-flight non-blocking journal reconciliation tasks keyed by `bot.id`.
    var journalReconcileTasks: [UUID: Task<Void, Never>] = [:]
    var livePlanTasks: [UUID: Task<Void, Never>] = [:]
    /// Last successful journal reconciliation time per `bot.id` (throttles rapid bot switches).
    var journalReconciledAt: [UUID: Date] = [:]
    /// Servers that returned 404 for `GET /api/bots/{id}/journal`, falling back to `latest_session` + `/api/history/...`.
    var botJournalEndpointUnsupported: Set<String> = []
    /// What a bot's settings say about its sync with the server: an edit the person made while the server changed the
    /// same setting was kept (`TeamSync.keptNotice`), until the server takes it; or the bot was removed on the server.
    @Published var teamSyncNotices: [UUID: (text: String, at: Date)] = [:]
    @Published var sleepChanges: Set<UUID> = []
    @Published var applyingSleepOffers: [String: PendingHerdrSleep] = [:]
    var sleepRevision: [String: Int] = [:]
    @Published var teamErrors: [String: String] = [:]
    /// Each server's AI usage-limit readings, from its workspace feed.
    var herdrAIQuotas: [String: [AIQuota.Row]] {
        get { herdrPolling.quotas.quotasByServer }
        set { herdrPolling.setQuotas(newValue) }
    }
    /// Each Herdr bot's newest mission, as its workspace last reported it (`AppStore+Missions.swift`).
    @Published var herdrMissions: [UUID: HerdrClient.ServerMission] = [:]
    /// Servers that keep missions: their bots show the Mission button.
    @Published var missionServers: Set<String> = []
    /// The mission window that is open, and the direction it starts with.
    @Published var missionEditor: MissionEditorRequest?
    /// New bots whose mission is being set on their server right now.
    var missionDeliveries: Set<String> = []
    /// Decided bot proposals that are being reported to their server right now (`AppStore+BotProposals.swift`).
    var proposalDeliveries: Set<String> = []
    var herdrHelperPoll: Task<Void, Never>?; var herdrHelperFailures: [String: Int] = [:]
    /// The bots whose running turn is on the bridge's event stream, which owns their helper lists during the turn.
    var herdrStreamingParents: Set<HerdrHelperParent> = []
    /// When a turn's stream last said anything about a parent's helpers (`herdrLive`): a stream quiet for longer than
    /// `streamedHelpersLifetime` no longer keeps polling away from them.
    var herdrStreamedHelpersAt: [HerdrHelperParent: Date] = [:]
    /// The server whose stream holds a parent's helpers, so only that stream's end releases the hold.
    var herdrStreamServers: [HerdrHelperParent: String] = [:]
    var herdrStreaming: Set<UUID> { Set(herdrStreamingParents.map(\.botID)) }
    /// A move can be undone while its record is still current and its source cleanup has finished.
    var herdrMoveInProgress = false
    var latestHerdrMoves: [UUID: UUID] = [:]
    var herdrMovingWork: Set<UUID> = []
    var herdrMovesCleaning: Set<UUID> = []
    @Published var checkingHerdrModelChoices: Set<UUID> = []
    let botUsageBook = BotUsageBook()
    lazy var storeRef = AppStoreRef(self)

    var herdrAgentPresence: [UUID: HerdrAgentPresence] {
        get { herdrPolling.presence }
        set {
            let old = herdrPolling.setPresence(newValue)
            botUsageBook.sync(old: old, new: newValue)
        }
    }

    func usageEntry(for bot: Bot) -> BotUsageEntry {
        botUsageBook.entry(for: bot.id, current: herdrPresence(for: bot)?.usage)
    }

    @Published var herdrStoppingBots: Set<UUID> = []
    /// Latest workspace approval inboxes mirrored from `WorkspaceApprovalReader` so scenes outside `ContentView` (like the menu bar) can inspect pending approvals.
    @Published var workspaceApprovalInboxes: [String: WorkspaceApprovalInbox] = [:]
    let emailDraftCache = HerdrEmailDraftCache()
    @Published var pendingEmailDraftsByServer: [String: [HerdrEmailDraft.Pending]] = [:]
    @Published var resolvedEmailDraftKeys: Set<String> = []
    /// What each Herdr bot's agent runs on, as last read from its server (`refreshHerdrAgentReading`): the Details
    /// panel and the chat header show it by name.
    var herdrReadingUpdated: [UUID: ContinuousClock.Instant] = [:]
    var herdrAgentReadings: [UUID: HerdrAgentReading] {
        get { herdrPolling.readings }
        set { herdrPolling.setReadings(newValue) }
    }
    /// Each Herdr bot's quota fallback while it lasts, and whether the bot uses one at all, as its server's bot
    /// directory last said (`AppStore+HerdrQuotaFallback.swift`). A server without the fallback fills neither.
    @Published var herdrQuotaFallbacks: [UUID: HerdrQuotaFallback] = [:]
    @Published var herdrFallbackFlags: [UUID: Bool] = [:]
    /// The program name of each template, by server, for a fallback that names a template without a model.
    var herdrTemplateLabels: [String: [String: String]] = [:]
    /// Whether each Herdr bot's agent is running, and ready for a message or still starting (`AppStore+HerdrWarm.swift`):
    /// the chat header says it. `herdrWarming`: the starts ahead of time that are on their way, by bot; a message to
    /// such a bot waits for its start. `herdrNoWarmStarts`: the servers and agent programs that refused such a start.
    var sshLoginRequests: [String: HerdrServer] {
        get { herdrPolling.sshLogins.requestsByServer }
        set { herdrPolling.setSSHLogins(newValue) }
    }
    var herdrReadiness: [UUID: HerdrAgentReadiness] {
        get { herdrPolling.readiness }
        set { if herdrPolling.setReadiness(newValue) { herdrPromptsFollowReadiness() } }
    }
    /// Waiting terminal prompts, keyed by the bot or group conversation ID.
    @Published var herdrPrompts: [UUID: HerdrPrompt] = [:]
    var herdrPromptBook = HerdrPromptBook()
    /// The terminal open over the workspace so that the person can answer what a bot's session waits for.
    @Published var decisionTerminal: BotTerminalTarget?
    var notificationBook = NotificationBook()
    var herdrWarming: [UUID: Task<Void, Never>] = [:]
    @Published var serverAIRevision = 0
    /// An AI registration or installation stays in flight when its Settings section closes.
    @Published var serversChangingAIs: Set<String> = []
    var localServiceSetupInProgress = false
    @Published var herdrNoWarmStarts: Set<String> = []
    /// Applied to every Herdr client the store makes; tests point it at a scripted server.
    var herdrClientSetup: (@Sendable (inout HerdrClient) -> Void)?
    /// Each Herdr server's Skills section, by server id (`HerdrSkillsModel`).
    var herdrSkillModels: [String: HerdrSkillsModel] = [:]
    /// Each Herdr server's library, and skillshare on every server (`HerdrSkillLibraryModel.swift`).
    var herdrLibraryModels: [String: HerdrLibraryModel] = [:]; var herdrLibraryServersModel: HerdrLibraryServersModel?
    /// One per Herdr server: its project servers and projects (`HerdrProjectsModel`).
    var herdrProjectModels: [String: HerdrProjectsModel] = [:]
    /// How a server's machine is told apart (`HerdrMachineIdentity.resolve`); tests pass their own.
    var herdrMachineIdentity: (@Sendable (HerdrServer) -> HerdrMachineIdentity?)?
    var herdrMachineTimeout = HerdrMachineIdentity.timeout
    /// Places (`AppStore.placeKey`) found to be THE server's machine, keyed to that server's id: `confirmSameMachine`
    /// resolves off the main thread and records the answer on the main actor after the await; the next save reads
    /// it and clears it.
    var herdrSameMachine: [String: String] = [:]
    var applyingProjects: [UUID: Task<String, Error>] = [:]
    /// The setup wizard's ending (`AppStore+SetupHerdr.swift`): the bot whose composer takes the keyboard once, and the
    /// chat it ended in with the number of messages it had then, which says that the first reply takes longer.
    let composerKeyboard = ComposerKeyboardHandoff()
    let composerFocusSignal = ComposerFocusSignal()
    @Published var helperComposerFocus: HelperSteeringTarget.ID?
    var composerFocus: UUID? {
        get { composerFocusSignal.target }
        set {
            if let newValue {
                composerFocusSignal.request(newValue)
            } else if composerFocusSignal.target != nil {
                composerFocusSignal.target = nil
            }
        }
    }
    var herdrLanding: (bot: UUID, messages: Int)?
    /// Requests of a main bot's reply that the app is settling right now (`AppStore+HerdrBots.swift`): not offered meanwhile.
    var herdrReviewCreating: Set<String> = []
    var herdrSettling: Set<String> = []
    lazy var grokBotPresent: Bool = GrokLocator.live().isPresent
    /// The sidebar column is collapsed (the window has no title bar, so the toggle lives in the sidebar row and the headers).
    @Published var sidebarHidden = false
    var infoTab: AgentInfoTab {
        get { workspaceSelection.infoTab }
        set {
            if workspaceSelection.infoTab != newValue {
                workspaceSelection.infoTab = newValue
                persistInspectorTab()
            }
        }
    }
    var inspectorTodosScope: InspectorTodosScope {
        get { workspaceSelection.inspectorTodosScope }
        set {
            if workspaceSelection.inspectorTodosScope != newValue {
                workspaceSelection.inspectorTodosScope = newValue
                persistInspectorTodosScope()
            }
        }
    }
    @Published var editingBot: Bot?; @Published var errorMessage: String? { didSet { pendingError = nil } }
    var pendingError: DismissedError?
    /// A message the transcript should scroll to after opening a media item or search result.
    @Published var sidebarReveal: (request: UUID, target: SidebarSessionID)?
    @Published var scrollTarget: ChatMessageLocation?
    @Published private(set) var scrollTargetNonce: UInt64 = 0
    let messageHighlight = ChatMessageHighlightModel()
    /// Optional bounded older-history page loader used when jumping to a target message not yet in memory.
    var olderHistoryPageLoader: ChatViewport.OlderHistoryPageLoader?

    func requestScrollTarget(_ location: ChatMessageLocation) {
        if let previous = scrollTarget, previous.conversation != location.conversation {
            chatScroll.clearPendingJump(previous.conversation)
        }
        if case .live = location.row {
            chatScroll.prepareForJump(location.conversation)
        } else {
            chatScroll.clearPendingJump(location.conversation)
        }
        scrollTargetNonce &+= 1
        scrollTarget = location
    }

    func clearScrollTarget() {
        if let previous = scrollTarget {
            chatScroll.clearPendingJump(previous.conversation)
            scrollTarget = nil
        }
    }
    /// A saved document on its way from the Media tab into a chat's composer.
    @Published var pendingComposerAttachment: PendingComposerAttachment?
    /// A todo `#` mention handed from the right-panel Todos tab into the active chat's composer.
    @Published var pendingComposerInsertion: PendingComposerInsertion?
    /// A waiting user bubble handed from its context menu back into the bot's composer for editing.
    @Published var pendingQueuedSendEdit: PendingQueuedSendEdit?
    /// The one-time caption under the composer after the first steer.
    @Published var steerHint: String?
    /// Group chats; `selectedGroup` wins over `selectedBot` in the detail column.
    @Published var groups: [GroupChat] = []
    var selectedGroup: GroupChat? {
        get { workspaceSelection.selectedGroup }
        set { if workspaceSelection.selectedGroup !== newValue { workspaceSelection.selectedGroup = newValue } }
    }
    @Published var showingNewGroup = false
    var migratedGroupNames: [String] = []
    private(set) lazy var attachmentEncoder = AttachmentEncoder(directory: fileURL.deletingLastPathComponent().appending(path: "attachments", directoryHint: .isDirectory))
    private(set) lazy var meetingRecorder: MeetingRecorderController = {
        let dir = fileURL.deletingLastPathComponent().appending(path: "meeting-recordings", directoryHint: .isDirectory)
        let uploader = HerdrMeetingUploadClient { [weak self] in
            try await MainActor.run {
                guard let self else { throw BackendError.unavailable("Workspace unavailable.") }
                let server = self.selectedBot.map { self.herdrServer(for: $0) } ?? self.herdrServers[0]
                return try self.herdrClient(for: server)
            }
        }
        return MeetingRecorderController(uploader: uploader, recordingsDirectory: dir, userName: { [weak self] in
            self?.userName ?? GroupRouting.defaultUserName
        })
    }()
    lazy var voiceMessage: VoiceMessageController = makeVoiceMessageController()
    /// The clock (tests set it).
    var now: () -> Date = { .now }
    /// Waits before a user's turn that never left the Mac is sent again (none in tests unless a test sets them), and the
    /// pause itself (tests return at once).
    var sendRetryDelays: [Duration] = TestRunGuard.isTestRun ? [] : [.seconds(1), .seconds(3), .seconds(8), .seconds(15)]
    var sendRetrySleep: @Sendable (Duration) async throws -> Void = { try await Task.sleep(for: $0) }
    /// Unsent composer text per chat, read by the sidebar's "Draft:" line.
    let drafts = ComposerDrafts()
    /// The suggested next message of each direct chat (`AppStore+Suggestion.swift`).
    let suggestions = SuggestionCache()
    private var composerIntakes: [UUID: AttachmentIntake] = [:]

    func attachmentIntake(for conversationID: UUID) -> AttachmentIntake {
        if let intake = composerIntakes[conversationID] { return intake }
        let intake = AttachmentIntake()
        composerIntakes[conversationID] = intake
        return intake
    }

    func discardComposerAttachments(for conversationID: UUID) {
        if let intake = composerIntakes.removeValue(forKey: conversationID) { intake.discard(store: self) }
    }

    /// Where each chat was left and whether it is away from the newest message.
    let chatScroll = ChatScrollModel()
    let keyStore: any KeyStore; let defaults: UserDefaults
    /// Turn bookkeeping, the token autosave interval and the connectivity events (injectable).
    /// How long lines sent in a quick burst wait for one more (`AppStore+BurstHold.swift`); `.zero` holds nothing.
    /// Tests that do not look at bursts run with `.zero`, so their sends go out at once.
    /// The last 200 flushed bursts (rows and how each went), for tests; the same facts go to the unified log.
    var burstLog: [(rows: Int, outcome: BurstOutcome)] = []
    var burstQuiet: Duration = TestRunGuard.isTestRun ? .zero : .seconds(5)
    /// How long a held burst waits while the person is actively typing or attaching a follow-up in the composer.
    var burstTypingQuiet: Duration = TestRunGuard.isTestRun ? .zero : .seconds(8)
    /// How long a message about to start waits for its acknowledgement sentence (`AppStore+QuickAck.swift`).
    var forwardWait: Duration = QuickAck.forwardWait
    /// Queued prompt-server claims that have already run their immediate first check and now poll on a 2s interval.
    var promptQueueChecked: Set<UUID> = []
    let turns = TurnBook(); var autosaveInterval: Duration = .seconds(2); var connectivity: (any ConnectivitySource)?
    /// The summaries being made for imported bots' handoffs (`AppStore+GrokHandoff.swift`).
    let grokHandoffs = GrokHandoffBook()
    /// The execution ledger (`runtime.sqlite`, opened by `journal()`).
    var runtime: (any RuntimeStoring)?
    let fileURL: URL
    private var writerLease: StoreWriterLease?
    /// Writes store.json off the main thread (`StoreWriter.swift`).
    let storeWriter: StoreWriter
    /// How long `save()` waits to gather more changes into one write. A window coalesces for 2 s; tests and headless
    /// commands write at once (a command can exit right after it saves).
    var saveDelay: Duration = .zero
    /// The open save window. While one is open, App Nap may not stretch its timer (`saveActivity`).
    private var pendingSave: Task<Void, Never>? {
        didSet {
            if pendingSave != nil, saveActivity == nil {
                saveActivity = ProcessInfo.processInfo.beginActivity(options: .userInitiatedAllowingIdleSystemSleep, reason: "Saving chats")
            } else if pendingSave == nil, let activity = saveActivity {
                ProcessInfo.processInfo.endActivity(activity); saveActivity = nil
            }
        }
    }
    private var saveActivity: NSObjectProtocol?
    /// Quit, sleep and an update relaunch write an open save window at once (`watchForQuitWhileSaving`).
    private var saveFlushObservers: [NSObjectProtocol] = []
    private var saveSequence = 0, appliedSaveSequence = 0
    /// SHA-256 of store.json as this window last wrote or loaded it; the file itself is not kept in memory.
    var storeRevision: Data? { storeWriter.digest }
    /// The digest of a restored store, while Undo is still possible.
    var restoreUndoRevision: Data?
    /// SHA-256 of the post-adoption live snapshot matching `restoreUndoRevision`, so pruning during adoption does not block Undo.
    var restoreUndoLiveDigest: Data?
    /// Pins, sections and folds of the sidebar (`AppStore+SidebarSections.swift`).
    @Published var sidebar = SidebarOrganisation()
    var removedBots: [String: Set<String>] = [:]
    var deletedGroupIDs: [UUID] = []
    var pendingHerdrEndings: [HerdrAgentEnding] = []
    var busyHerdrEndings: Set<HerdrAgentEnding> = []
    /// A set-aside store (`store.json.corrupt-*`, a backup) this launch offers to restore (`AppStore+StoreRestore.swift`).
    @Published var storeRestoreOffer: StoreRestore.Offer?; @Published var storeRestoreNote: String?
    /// This launch moved an unreadable store.json aside.
    private(set) var unreadableStoreSetAside = false
    private(set) lazy var grokHistory = GrokHistoryStore(directory: fileURL.deletingLastPathComponent().appending(path: "grok-history", directoryHint: .isDirectory))
    /// Prepended to every session id the app creates (chat, group).
    var sessionNamespace = ""
    private(set) var persistenceEnabled = true
    let backendFactory: ((Bot) throws -> any AgentBackend)?
    let didCancelLocalStream: (() -> Void)?
    /// The launch work of a real window runs (`startLaunchWork`): off in tests, headless commands and the demo.
    var launchWorkEnabled = false

    /// `autoStart`: the launch work a real window does. Tests and headless commands pass false.
    /// `readOnly`: opening the store for `--render-snapshot` leaves the store file and settings untouched.
    init(demoMode: Bool = false, storeURL: URL? = nil, autoStart: Bool = true, readOnly: Bool = false, exclusiveWriter: Bool = false, backendFactory: ((Bot) throws -> any AgentBackend)? = nil, didCancelLocalStream: (() -> Void)? = nil, keyStore: any KeyStore = KeychainKeyStore(), defaults: UserDefaults = .standard, connectivity: (any ConnectivitySource)? = nil) {
        // A test run never opens the real store.json or the standard defaults; either is reported and replaced.
        var storeURL = storeURL, defaults = defaults
        if storeURL == nil, TestRunGuard.refuses("AppStore without storeURL (the real store.json)") {
            storeURL = FileManager.default.temporaryDirectory.appending(path: "AgentAppTests-unguarded-\(UUID().uuidString)/store.json")
        }
        if defaults === UserDefaults.standard, TestRunGuard.refuses("AppStore on UserDefaults.standard") { defaults = TestRunGuard.scratchDefaults("unguarded-\(UUID().uuidString)") }
        self.keyStore = keyStore; self.defaults = defaults; self.connectivity = connectivity
        turnLimits = TurnLimits(defaults: defaults)
        self.backendFactory = backendFactory
        self.didCancelLocalStream = didCancelLocalStream
        let directory = storeURL?.deletingLastPathComponent() ?? FileManager.default.urls(for: .applicationSupportDirectory, in: .userDomainMask).first!.appending(path: "AgentApp", directoryHint: .isDirectory)
        try? FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true); fileURL = storeURL ?? directory.appending(path: "store.json")
        storeWriter = StoreWriter(url: fileURL)
        workspaceSelection.onDisplayZoneSync = { [weak self] in
            self?.syncWorkspaceDisplayZone()
        }
        herdrPolling.onAttentionRelevantChange = { [weak self] in
            self?.attentionCache.markPollingDirty()
        }
        if autoStart, !TestRunGuard.isTestRun { saveDelay = .seconds(2) }
        var liveStoreIsHealthy = false
        if !readOnly, !demoMode, storeURL == nil || exclusiveWriter {
            do { writerLease = try StoreWriterLease(store: fileURL) }
            catch {
                persistenceEnabled = false
                errorMessage = "SwarmHub could not acquire its store. Close the other SwarmHub window or import and reopen."
                return
            }
        }
        if readOnly { persistenceEnabled = false }
        if demoMode {
            persistenceEnabled = false
            loadDemoData()
        } else if FileManager.default.fileExists(atPath: fileURL.path) {
            do {
                // The stamp comes from the descriptor that was read (`StoreWriter.read`), not a later stat.
                let (data, stamp) = try StoreWriter.read(fileURL)
                var file = try StoreFile.decode(data)
                let botState = try file.hydrateExternalMessages(from: fileURL)
                storeWriter.adopt(data, stamp: stamp, botState: botState)
                if !readOnly, file.bots.contains(where: \.needsRetiredBackendMigration) {
                    do { try data.write(to: fileURL.appendingPathExtension("before-herdr-only-\(UUID().uuidString)"), options: .atomic) }
                    catch {
                        persistenceEnabled = false
                        errorMessage = "Could not save a pre-migration copy. The saved store was kept."
                    }
                }
                adoptStoreFile(file)
                if !readOnly { recoverRestoreUndoIfAvailable(data) }
                if !migratedGroupNames.isEmpty, persistenceEnabled { save() }
                liveStoreIsHealthy = true
            } catch {
                persistenceEnabled = false
                if readOnly {
                    errorMessage = "Could not read store.json: \(error.localizedDescription)"
                } else {
                    let stamp = ISO8601DateFormatter().string(from: .now).replacingOccurrences(of: ":", with: "-")
                    let backup = fileURL.appendingPathExtension("corrupt-\(stamp)-\(UUID().uuidString)")
                    do { try FileManager.default.moveItem(at: fileURL, to: backup); unreadableStoreSetAside = true; storeWriter.adopt(nil, stamp: nil) }
                    catch { errorMessage = "Could not read or back up store.json: \(error.localizedDescription)" }
                    if unreadableStoreSetAside { errorMessage = "The saved store could not be decoded. It was moved to \(backup.lastPathComponent)." }
                }
            }
            if herdrConfigured {
                SampleWorkspace.hideConfiguredSamples(in: bots)
                if restoreUndoRevision != nil { captureRestoreUndoLiveBaseline() }
            }
        }
        if !demoMode, !readOnly {
            if !liveStoreIsHealthy {
                storeRestoreOffer = StoreRestore.offer(
                    store: fileURL, resolvedThrough: defaults.object(forKey: StoreRestore.decisionKey(for: fileURL)) as? Date,
                    declined: Set(defaults.stringArray(forKey: StoreRestore.declinedKey) ?? []),
                    hideSamples: herdrConfigured)
                if storeRestoreOffer != nil { persistenceEnabled = false }
                else if unreadableStoreSetAside { persistenceEnabled = true }
            }
        }
        // A fresh install starts empty; the setup window or "Look around with sample agents" fills it.
        if !demoMode, !readOnly, persistenceEnabled { migrateSampleBots(); migrateRetiredGeminiTemplates(); migrateToOneServer(); restoreLedger() }
        if persistenceEnabled { restoreInspectorPreferences() }
        selectVisibleChat()
        syncWorkspaceDisplayZone()
        launchWorkEnabled = !demoMode && autoStart
        if connectivity != nil { listenForConnectivity() }
    }

    private func restoreInspectorPreferences() {
        guard persistenceEnabled else { return }
        restoringInspectorPreferences = true
        defer { restoringInspectorPreferences = false }
        if let raw = defaults.string(forKey: Self.inspectorTabKey), let tab = AgentInfoTab.fromPersisted(raw) {
            infoTab = tab
            if raw != tab.rawValue { defaults.set(tab.rawValue, forKey: Self.inspectorTabKey) }
        }
        if defaults.object(forKey: Self.inspectorVisibleKey) != nil {
            inspectorVisibilityChoice = defaults.bool(forKey: Self.inspectorVisibleKey)
        }
        if let raw = defaults.string(forKey: Self.inspectorTodosScopeKey), let scope = InspectorTodosScope(rawValue: raw) {
            inspectorTodosScope = scope
        }
    }

    private func persistInspectorTab() {
        guard persistenceEnabled, !restoringInspectorPreferences else { return }
        defaults.set(infoTab.rawValue, forKey: Self.inspectorTabKey)
    }

    private func persistInspectorVisibility() {
        guard persistenceEnabled, !restoringInspectorPreferences else { return }
        if let choice = inspectorVisibilityChoice {
            defaults.set(choice, forKey: Self.inspectorVisibleKey)
        } else {
            defaults.removeObject(forKey: Self.inspectorVisibleKey)
        }
    }

    private func persistInspectorTodosScope() {
        guard persistenceEnabled, !restoringInspectorPreferences else { return }
        defaults.set(inspectorTodosScope.rawValue, forKey: Self.inspectorTodosScopeKey)
    }

    func pruneExpiredInboxDecisions() {
        let date = now()
        let recent = recentInboxDecisions.filter { $0.isRecent(at: date) }
        if recent.count != recentInboxDecisions.count { recentInboxDecisions = recent }
    }

    /// The decoded store becomes this window's state (launch, and the restore of a set-aside store).
    func adoptStoreFile(_ file: StoreFile) {
        turns.scheduledGoals.removeAll()
        bots = file.bots
        let date = now()
        recentInboxDecisions = Array((file.recentInboxDecisions ?? []).filter { $0.isRecent(at: date) }.prefix(20))
        dismissedAttention = prunedAttentionDismissals(file.dismissedAttention ?? [:])
        restoreSampleSessions()
        groups = file.groups; removedBots = file.removedBots ?? [:]; deletedGroupIDs = file.deletedGroupIDs ?? []
        pendingHerdrEndings = file.pendingHerdrEndings ?? []
        chatScroll.restore(file.scrollPositions)
        sidebar = file.sidebar ?? SidebarOrganisation(); sidebar.prune(keeping: Set(bots.map(\.id) + groups.map(\.id)))
        turns.roundsAtLaunch = Set(groups.filter { $0.round != nil }.map(\.id))
        migrateArchivedGroups()
    }

    /// A restored store is this launch's store again, saved as store.json.
    func adoptRestoredStore(_ file: StoreFile) {
        persistenceEnabled = true; unreadableStoreSetAside = false
        adoptStoreFile(file)
        if herdrConfigured { SampleWorkspace.hideConfiguredSamples(in: bots) }
    }
    /// A recovery choice can conflict with another launch that has already saved a store.
    var writerLeaseAvailable: Bool { writerLease != nil }
    func pauseSavingForRecovery() { flushPendingSave(); persistenceEnabled = false }

    func resumeSavingAfterRecovery() {
        guard !FileManager.default.fileExists(atPath: fileURL.path) else { return }
        persistenceEnabled = true; unreadableStoreSetAside = false
        if errorMessage?.hasPrefix("The saved store could not be decoded.") == true { errorMessage = nil }
    }
    @discardableResult func addBot(name: String, persona: String, backend: BackendKind, avatarName: BotAvatarName?, avatar: AvatarChoice = .unpicked, template: String? = nil, model: String = HerdrModelChoice.recommended, mission: String? = nil, title: String = "", notificationsEnabled: Bool = true, main: Bool = false) -> Bot? {
        guard storeRestoreOffer == nil else { return nil }
        let bot = Bot(name: name, title: title, persona: persona, backend: backend, avatarName: avatarName)
        bot.notificationsEnabled = notificationsEnabled
        if case .unpicked = avatar, avatarName == nil { bot.avatarMark = unusedAvatar(seed: bot.avatarSeed) } else { avatar.apply(to: bot) }
        bot.offersReleaseNotesExample = backend == .herdr
        if backend == .herdr {
            if let template {
                setHerdrTemplate(template, for: bot)
            } else if let main = herdrMainBot(on: herdrServer(for: bot)) {
                setHerdrTemplate(herdrTemplate(for: main) ?? "", for: bot)
            }
            setHerdrModel(model, for: bot)
            plantMission(mission, for: bot)
        }
        bots.insert(bot, at: 0)
        if main && backend == .herdr { setCanManageBots(bot, true) }
        selectedBot = bot
        rememberSelection(bot: bot)
        save()
        return bot
    }
    /// A template becomes a Herdr bot on the first server: its name, title, description, instructions and avatar.
    @discardableResult func importTemplate(_ plan: TemplateImportPlan) -> Bot {
        let manifest = plan.manifest
        let bot = Bot(name: manifest.name, title: manifest.title, description: manifest.description, persona: manifest.instructions, backend: .herdr, avatarName: plan.avatarName)
        if plan.avatarName == nil { bot.avatarMark = unusedAvatar(seed: plan.avatarSeed) }
        setHerdrServer(theHerdrServer.id, for: bot)
        bots.insert(bot, at: 0); selectedBot = bot; rememberSelection(bot: bot); save(); return bot
    }
    /// Removes the bot and its chat from this Mac, and ends its agent on its server (`AppStore+HerdrRemoval.swift`).
    func delete(_ bot: Bot) {
        guard storeRestoreOffer == nil else { return }
        let oldBots = bots, oldMembers = groups.map(\.memberIDs), oldRemoved = removedBots
        let oldEndings = pendingHerdrEndings
        let endings = herdrEndingsForRemoval(of: bot)
        pendingHerdrEndings.append(contentsOf: endings.filter { !oldEndings.contains($0) })
        if bot.backend == .herdr, !bot.isReadOnlyArchive, !bot.isDemo {
            removedBots[herdrServer(for: bot).id, default: []].insert(bot.id.uuidString.lowercased())
        }
        let duplicateMains = duplicateHerdrMainBots(of: bot)
        for other in duplicateMains { other.canManageBots = false }
        bots.removeAll { $0.id == bot.id }; groups.forEach { $0.removeWorkflowMember(bot.id) }
        if selectedBot == bot { if selectedGroup == nil { selectVisibleChat() } else { selectedBot = nil } }
        if persistenceEnabled {
            saveNow()
            if turns.saveFailing {
                for other in duplicateMains { other.canManageBots = true }
                bots = oldBots; removedBots = oldRemoved; pendingHerdrEndings = oldEndings
                for (group, ids) in zip(groups, oldMembers) { group.memberIDs = ids }
                selectVisibleChat()
                return
            }
        }
        // Cancel held bursts/flushes only after deletion commits so a rolled-back delete never strands held rows.
        turns.bursts.removeValue(forKey: bot.id)?.timer?.cancel()
        turns.pendingFlushes.removeValue(forKey: bot.id)?.cancel()
        forgetSuggestion(for: bot)
        grokHistory.remove(bot.id); forgetGrokHandoff(bot.id); forgetHerdrCarryOver(bot.id)
        discardComposerAttachments(for: bot.id)
        if !endings.isEmpty { herdrAgentRemoved(bot, endings: endings) }
    }
    /// Writes store.json; a failed write is reported once per streak instead of being swallowed.
    var storeFile: StoreFile {
        var file = StoreFile(bots: bots, groups: groups, scrollPositions: chatScroll.stored)
        file.sidebar = sidebar.isEmpty ? nil : sidebar
        file.removedBots = removedBots.isEmpty ? nil : removedBots
        file.deletedGroupIDs = deletedGroupIDs.isEmpty ? nil : deletedGroupIDs
        file.pendingHerdrEndings = pendingHerdrEndings.isEmpty ? nil : pendingHerdrEndings
        let botIDs = Set(bots.map(\.id))
        let date = now()
        let receipts = recentInboxDecisions.filter { botIDs.contains($0.botID) && $0.isRecent(at: date) }
        file.recentInboxDecisions = receipts.isEmpty ? nil : receipts
        let dismissed = prunedAttentionDismissals(dismissedAttention).filter { !pendingClearCIKeys.contains($0.key) }
        file.dismissedAttention = dismissed.isEmpty ? nil : dismissed
        return file
    }

    /// The store as values, taken on the main actor; any partial replies are in it.
    func storeSnapshot() -> StoreSnapshot {
        // All conversations contribute their latest partial reply to the same atomic snapshot.
        for buffer in turns.textBuffers.values { buffer.flush() }
        return StoreSnapshot(storeFile)
    }

    /// Writes store.json now and throws what went wrong; for callers that report the failure themselves.
    func writeStore() throws {
        pendingSave?.cancel(); pendingSave = nil
        saveSequence += 1; let sequence = saveSequence
        try storeWriter.write(storeSnapshot())
        appliedSaveSequence = max(appliedSaveSequence, sequence)
    }

    /// Saves soon: the first call opens a `saveDelay` window, later calls in it change nothing, and at its end the
    /// store as it is then is written off the main thread. A failed write is reported once per streak.
    func save() {
        guard persistenceEnabled else { return }
        guard saveDelay > .zero else { saveNow(); return }
        guard pendingSave == nil else { return }
        watchForQuitWhileSaving()
        let delay = saveDelay
        pendingSave = Task { [weak self] in
            try? await Task.sleep(for: delay)
            guard !Task.isCancelled else { return }
            self?.commitPendingSave()
        }
    }

    /// Ends the save window: the snapshot is taken now, encoded and written on the writer's queue.
    func commitPendingSave() {
        pendingSave?.cancel(); pendingSave = nil
        guard persistenceEnabled else { return }
        saveSequence += 1; let sequence = saveSequence
        storeWriter.enqueue(storeSnapshot()) { [weak self] failure in
            Task { @MainActor in self?.applySaveOutcome(sequence, failure: failure) }
        }
    }

    /// Writes at once off the main thread without blocking MainActor, suspending until the write completes.
    @discardableResult func saveNowAsync() async -> String? {
        pendingSave?.cancel(); pendingSave = nil
        guard persistenceEnabled else { return nil }
        watchForQuitWhileSaving()
        saveSequence += 1; let sequence = saveSequence
        let snapshot = storeSnapshot()
        do {
            try await storeWriter.writeAsync(snapshot)
            applySaveOutcome(sequence, failure: nil)
            return nil
        } catch {
            let failure = error.localizedDescription
            applySaveOutcome(sequence, failure: failure)
            return failure
        }
    }

    /// Writes at once and waits synchronously. Reserved for genuine termination/relaunch/sleep hooks and callers
    /// that require synchronous disk state before returning.
    @discardableResult func saveNow() -> String? {
        pendingSave?.cancel(); pendingSave = nil
        guard persistenceEnabled else { return nil }
        saveSequence += 1; let sequence = saveSequence
        do {
            try storeWriter.write(storeSnapshot())
            applySaveOutcome(sequence, failure: nil)
            return nil
        } catch {
            let failure = error.localizedDescription
            applySaveOutcome(sequence, failure: failure)
            return failure
        }
    }

    var hasPendingSave: Bool { pendingSave != nil }
    var savingActivityHeld: Bool { saveActivity != nil }

    /// Registered by the first coalesced save, whatever ran before it (launch work, store recovery): quit, sleep and
    /// Sparkle's relaunch write the open window synchronously on the main thread, before the app goes.
    private func watchForQuitWhileSaving() {
        guard saveFlushObservers.isEmpty else { return }
        let flush: @Sendable (Notification) -> Void = { [weak self] _ in
            MainActor.assumeIsolated { self?.flushPendingSave() }
        }
        let center = NotificationCenter.default
        saveFlushObservers = [
            center.addObserver(forName: NSApplication.willTerminateNotification, object: nil, queue: .main, using: flush),
            center.addObserver(forName: AppUpdater.willRelaunchNotification, object: nil, queue: .main, using: flush),
            NSWorkspace.shared.notificationCenter.addObserver(forName: NSWorkspace.willSleepNotification, object: nil, queue: .main, using: flush),
        ]
    }

    /// A save still waiting for its window is written now, and queued writes finish.
    func flushPendingSave() {
        if pendingSave != nil { saveNow() }
        storeWriter.drain()
    }

    /// The newest save's outcome wins; an older write finishing late does not undo it.
    private func applySaveOutcome(_ sequence: Int, failure: String?) {
        guard sequence > appliedSaveSequence else { return }
        appliedSaveSequence = sequence
        if let failure {
            if !turns.saveFailing { errorMessage = "Could not save your chats: \(failure)" }
            turns.saveFailing = true
        } else {
            turns.saveFailing = false
        }
    }
    /// Dispatch from the selected composer, retaining the draft on refusal.
    @discardableResult func send(text: String, attachments: [ChatAttachment] = [], queueFollowUp: Bool = false, steerSession: WorkspaceSteerTarget? = nil) -> Bool {
        guard storeRestoreOffer == nil, let bot = selectedBot, !bot.isReadOnlyArchive, !text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty || !attachments.isEmpty else { return false }
        if bot.backend == .herdr, !validateHerdrDraft(text, attachments: attachments, bot: bot) { return false }
        if let steerSession {
            guard usesWorkspaceQueue(bot) else { return false }
            flushBurst(for: bot, settle: true)
            let user = ChatMessage(role: .user, content: text, createdAt: now(), replyToID: replyTo?.id, attachments: attachments)
            if let replyTo { user.metadata[ChoiceReply.quoteKey] = String(SwarmhubBlock.visibleText(replyTo.content).suffix(1200)) }
            guard sendWorkspaceSteer(user, bot: bot, session: steerSession) else { return false }
        } else if !queueFollowUp, burstEligible(bot, replyToID: replyTo?.id) {
            guard holdForBurst(text: text, attachments: attachments, bot: bot, replyToID: replyTo?.id) else { return false }
        } else {
            flushBurst(for: bot, settle: true)
            guard send(text: text, attachments: attachments, bot: bot, conversation: bot, replyToID: replyTo?.id, waitWhenFull: true,
                       metadata: queueFollowUp ? [TurnWaitCopy.explicitQueue: "1"] : [:]) else { return false }
            // No hold: each line is its own delivery, and the log says so (the "before" of the burst saving).
            if burstQuiet == .zero, bot.backend == .herdr, bot.sampleProfile == nil, let row = bot.messages.last(where: { $0.role == .user }) {
                didFlushBurst(row, rows: 1, bot: bot, outcome: dispatchedOutcome(of: row))
            }
        }
        replyTo = nil
        return true
    }
    /// Deliver to the captured direct recipient. Capacity waits apply only to new turns.
    @discardableResult func send(text: String, attachments: [ChatAttachment] = [], bot: Bot, conversation: any Conversation, replyToID: UUID?, waitWhenFull: Bool = false,
                                 metadata: [String: String] = [:]) -> Bool {
        guard storeRestoreOffer == nil, !bot.isReadOnlyArchive, !text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty || !attachments.isEmpty else { return false }
        // Whatever else is sent to a chat must not overtake lines held from a burst.
        if conversation === bot {
            finishPendingFlush(for: bot)
            if turns.bursts[bot.id] != nil { flushBurst(for: bot, settle: true) }
        }
        let user = ChatMessage(role: .user, content: text, createdAt: now(), metadata: metadata, replyToID: replyToID, attachments: attachments)
        if bot.backend == .herdr, !validateHerdrDraft(user.modelText, attachments: attachments, bot: bot) { return false }
        return dispatch(user, bot: bot, conversation: conversation, waitWhenFull: waitWhenFull)
    }
    /// Attaches a newly sent outgoing user message to the latest unread outgoing bubble so the bubble expands
    /// immediately until it is read (blue ✓✓) or a bot reply appears after it.
    /// Skipped for group chats (`GroupChatView` does not coalesce outgoing bubbles).
    func stampOutgoingBubbleGroupIfUnread(_ user: ChatMessage, in conversation: any Conversation) {
        guard conversation is Bot,
              OutgoingMessageReceipt.isHumanOutgoing(user),
              user.metadata[OutgoingMessageReceipt.attachedToKey] == nil,
              let root = OutgoingBubbleCoalescer.unreadGroupRoot(in: conversation.messages, replyToID: user.replyToID) else { return }
        user.metadata[OutgoingMessageReceipt.attachedToKey] = root
    }

    /// Sends an already built user row: quote, goal handling, then steer, wait or start. `user` is not meant to be in
    /// `conversation.messages`: dispatch removes it first, whatever the outcome. A refusal leaves the rest of the
    /// conversation as it was.
    @discardableResult func dispatch(_ user: ChatMessage, bot: Bot, conversation: any Conversation, waitWhenFull: Bool) -> Bool {
        if conversation.messages.contains(where: { $0 === user }) { conversation.messages.removeAll { $0 === user } }
        let attachments = user.attachments, replyToID = user.replyToID, metadata = user.metadata
        guard bots.contains(where: { $0 === bot }), conversation === bot else { return false }
        if !user.isDraftApproval, let id = replyToID, user.metadata[ChoiceReply.quoteKey] == nil,
           let source = conversation.messages.first(where: { $0.id == id }) {
            user.metadata[ChoiceReply.quoteKey] = String(SwarmhubBlock.visibleText(source.content).suffix(1200))
        }
        // An approval is a one-time instruction. Repeating it in later goal steps could send the draft again.
        // Server-owned goals run on the workspace server; normal chat messages must not be hijacked as local goal steps.
        var revised = bot.sampleProfile == nil && !user.isDraftApproval && metadata[GoalKey.attempt] == nil && bot.goal?.serverGoal == nil ? bot.goal : nil
        var stepGuidance = ""
        if revised?.state.active == true {
            guard goalDestinationMatches(bot) else { return false }
            let guidance = user.modelText + attachments.map { "\nAttached file: " + $0.name }.joined()
            if user.metadata[GoalKey.amendment] == revised?.id.uuidString {
                revised?.objective += "\nFollow-up: " + guidance
            } else {
                stepGuidance = guidance
            }
            guard let revised, validateHerdrDraft(revised.request(for: UUID(), guidance: stepGuidance), attachments: attachments, bot: bot) else { return false }
        } else { revised = nil }
        if revised == nil, canSubmitToWorkspace(user, bot: bot) {
            if !user.isChoiceReply, let turn = turn(in: bot), turn.steerAvailable, user.metadata[TurnWaitCopy.explicitQueue] != "1" {
                return steer(user, bot: bot, turn: turn)
            }
            do { try validateArtifactAccess(user, botID: bot.id) }
            catch { presentError(error.localizedDescription, reason: .send, bot: bot); return false }
            captureAttachments(user, readers: [bot.id])
            pinSubmission(user, bot: bot)
            stampOutgoingBubbleGroupIfUnread(user, in: bot)
            bot.messages.append(user)
            guard waitForTurn(user, in: bot, reason: "Draft on this Mac · awaiting workspace confirmation",
                              predecessor: .independent) else { return false }
            armWorkspaceReceipt(user, bot: bot)
            sendQueuedNextMessage()
            return true
        }
        let activeTurn = turn(in: conversation)
        if let turn = activeTurn, !user.isDraftSend, user.metadata[TurnWaitCopy.explicitQueue] != "1" {
            return steer(user, bot: bot, turn: turn)
        }
        // A card's answer to a bot that waits at its terminal goes once the terminal is ready, like a message the
        // server refused for that reason; a typed message still offers the terminal.
        let answersChoice = user.isChoiceReply
        // Only a choice is queued: a draft or page approval delivered later could go against another version.
        let queuedAtPrompt = herdrWaits(bot).waits && answersChoice
        if herdrWaits(bot).waits && !queuedAtPrompt {
            presentError("Open the live terminal or use the approval card if one is shown. After answering, send your message again.", reason: .decision, bot: bot)
            return false
        }
        let full = turnCapacityProblem(for: [bot])
        if let full, !waitWhenFull { presentError(full, reason: .capacity, bot: bot); return false }
        if let initial = revised?.initialAttachments, !initial.isEmpty, revised?.attempt == nil {
            user.attachments = initial + attachments
            guard let goal = revised, validateHerdrDraft(goal.request(for: UUID(), guidance: stepGuidance), attachments: user.attachments, bot: bot) else { return false }
            revised?.initialAttachments = nil
        }
        let activeBackend: any AgentBackend; let images: [String]
        do {
            try validateArtifactAccess(user, botID: bot.id)
            activeBackend = try backend(for: bot); images = try user.attachments.filter { $0.kind == .image }.map(attachmentEncoder.dataURL(for:))
        } catch { presentError(error.localizedDescription, reason: .send, bot: bot); return false }
        steerHint = nil
        captureAttachments(user, readers: [bot.id])
        if conversation === bot { bot.offersReleaseNotesExample = false }
        if let goal = revised, let attempt = goal.attempt,
           let waiting = turns.nextMessages.first(where: { $0.conversation === bot && $0.bubble.metadata[GoalKey.attempt] == attempt.uuidString }) {
            let files = waiting.bubble.attachments + attachments
            let combined = [waiting.bubble.metadata[GoalKey.guidance] ?? "", stepGuidance].filter { !$0.isEmpty }.joined(separator: "\n")
            let request = goal.request(for: attempt, guidance: combined)
            guard validateHerdrDraft(request, attachments: files, bot: bot) else { return false }
            waiting.bubble.attachments = files
            waiting.bubble.metadata[GoalKey.guidance] = combined
            waiting.bubble.metadata[GoalKey.request] = request
            user.metadata[SteerKey.steer] = "goalContext"
            bot.goal = goal
            stampOutgoingBubbleGroupIfUnread(user, in: conversation)
            conversation.messages.append(user)
            objectWillChange.send(); saveNow()
            return true
        }
        let previousGoal = bot.goal
        if var goal = revised {
            let attempt = goal.begin()
            user.metadata[GoalKey.request] = goal.request(for: attempt, guidance: stepGuidance)
            if !stepGuidance.isEmpty { user.metadata[GoalKey.guidance] = stepGuidance }
            user.metadata[GoalKey.attempt] = attempt.uuidString
            turns.scheduledGoals.remove(goal.id)
            bot.goal = goal
        }
        stampOutgoingBubbleGroupIfUnread(user, in: conversation)
        conversation.messages.append(user)
        let accepted: Bool
        let draftWait = activeTurn == nil ? nil : TurnWaitCopy.afterAnswer
        if queuedAtPrompt { user.metadata[TurnWaitCopy.promptServer] = herdrServer(for: bot).id }
        if let reason = (queuedAtPrompt ? TurnWaitCopy.atPrompt : nil) ?? full ?? draftWait ?? (hasWaitingTurn(in: conversation) ? TurnWaitCopy.behind : nil) {
            accepted = waitForTurn(user, in: conversation, reason: reason, predecessor: predecessorForSend(user, in: conversation),
                                   initialDraftSend: user.isDraftSend)
            if accepted, activeTurn != nil, user.metadata[TurnWaitCopy.explicitQueue] == "1" {
                submitDirectFollowUps(in: bot)
            }
        } else {
            accepted = startChatTurn(bot: bot, conversation: conversation, user: user, images: images, backend: activeBackend)
        }
        if !accepted {
            conversation.messages.removeAll { $0 === user }
            if revised != nil {
                bot.goal = previousGoal
                if let goal = previousGoal, goal.state == .queued { turns.scheduledGoals.insert(goal.id) }
            }
        }
        return accepted
    }
    func validateHerdrDraft(_ text: String, attachments: [ChatAttachment], bot: Bot? = nil) -> Bool {
        do { try checkHerdrDraft(text, attachments: attachments, bot: bot); return true }
        catch { presentError(error.localizedDescription, reason: .send, bot: bot); return false }
    }
    /// What `validateHerdrDraft` checks, without telling the person.
    func checkHerdrDraft(_ text: String, attachments: [ChatAttachment], bot: Bot? = nil) throws {
        try HerdrClient.validateMessage(text)
        try HerdrClient.TaskFile.validate(attachments.map(attachmentEncoder.taskFile(for:)))
        if let bot, bot.messages.allSatisfy({ $0.role != .assistant }), let backend = try? herdrBackend(for: bot) {
            try HerdrClient.validateMessage(text, limit: HerdrClient.firstMessageBudget(
                instructions: backend.standingInstructions, hasFiles: !attachments.isEmpty))
        }
    }

    /// Starts the turn answering `user`, a row of `conversation`. The reply goes right under it and the turn sends the
    /// chat only up to it: messages queued after it wait below and go in their own turns.
    func startChatTurn(bot: Bot, conversation: any Conversation, user: ChatMessage, images: [String] = [], backend activeBackend: any AgentBackend) -> Bool {
        let herdr = activeBackend is HerdrBackend
        let files: [HerdrClient.TaskFile]
        do { files = herdr ? try user.attachments.map(attachmentEncoder.taskFile(for:)) : [] }
        catch { presentError(error.localizedDescription, reason: .attachment, bot: bot); return false }
        // A message that already started a turn and then waited for its bot keeps that turn's time.
        let started = user.metadata.removeValue(forKey: TurnWaitCopy.turnStarted).flatMap(TimeInterval.init).map(Date.init(timeIntervalSince1970:))
        let assistant = ChatMessage(role: .assistant, content: "", createdAt: started ?? now(), isStreaming: true, metadata: [TurnKey.forUser: user.id.uuidString], turnState: .incomplete)
        if let herdr = activeBackend as? HerdrBackend { assistant.metadata[TurnKey.agent] = herdr.client.sendTransportStatus.code }
        if let ack = user.metadata[QuickAckKey.sentence], !ack.isEmpty {
            assistant.streamingPlaceholder = ack
        }
        if let index = conversation.messages.firstIndex(where: { $0 === user }) { conversation.messages.insert(assistant, at: index + 1) } else { conversation.messages.append(assistant) }
        let turn = beginTurn(in: conversation, bot: bot, assistant: assistant)
        turn.awaitingSteerCapability = (activeBackend as? HerdrBackend)?.steers == true
        turn.goalAttempt = user.metadata[GoalKey.attempt].flatMap(UUID.init(uuidString:))
        assistant.metadata[GoalKey.attempt] = user.metadata[GoalKey.attempt]
        // The sent row and its reply placeholder are on disk before the message can reach the server.
        objectWillChange.send()
        if let failure = saveBeforeSending() {
            let outcome = finishTurn(.error(failure), assistant: assistant, bot: bot, in: conversation)
            if let attempt = turn.goalAttempt {
                settleGoalTurn(in: bot, attempt: attempt, row: assistant, outcome: outcome, waitingForPerson: false)
            }
            endTurn(turn.token)
            save()
            return true
        }
        let streamToken = turn.token
        let history = chatHistory(conversation, upTo: conversation.messages.contains { $0 === user } ? user : nil, excluding: assistant, inlineFiles: !herdr)
        turn.task = Task { [weak self] in
            await self?.runChatTurn(bot: bot, conversation: conversation, assistant: assistant, history: history, images: herdr ? [] : images, systemPrompt: bot.outboundPersona,
                                    backend: activeBackend, token: streamToken, files: files)
        }
        return true
    }

    func saveBeforeSending() -> BackendError? {
        saveNow().map { .unavailable("Could not save this message in chat history. \($0)") }
    }

    func backend(for bot: Bot) throws -> any AgentBackend {
        if let backendFactory { return try backendFactory(bot) }
        switch bot.backend {
        case .mock: return MockBackend(sampleName: bot.sampleProfile == nil ? nil : bot.name)
        case .herdr: return try herdrBackend(for: bot)
        }
    }
}
