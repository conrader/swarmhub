import Foundation
import Observation
import SwarmHubCore
import SwiftUI

/// The phone's view of one workspace server: its bots, their chats, missions and the approvals waiting.
@Observable @MainActor final class MobileStore {
    private(set) var api: WorkspaceAPI?
    private(set) var address = ""
    var bots: [Bot] = []
    var mainBot: String?
    /// The bot that holds the server's Browser Box: it wears the globe in the list.
    var browserBot: String?
    var missions: [String: Mission] = [:]
    var approvals: [Approvals.Pending] = []
    var pendingEmailDrafts: [PendingEmailDraft] = []
    var vaultRequests: [VaultRequest] = []
    var pendingChannelDrafts: [PendingChannelDraft] = []
    /// What bots want to post on GitHub, on the paired server.
    private(set) var gitHubDrafts: GitHubDraftStore?
    var channelDraftActing: [ChannelDraftKey: ChannelDraftActionKind] = [:]
    var channelDraftErrors: [ChannelDraftKey: String] = [:]
    var pendingApprovalsBadgeCount: Int { approvals.count + pendingEmailDrafts.count + vaultRequests.count + pendingChannelDrafts.count + (gitHubDrafts?.pending.count ?? 0) }
    struct EmailDraftKey: Hashable, Sendable {
        let session: SessionRef
        let message: Int64
    }
    private(set) var emailDraftSuggestions: [EmailDraftKey: EmailDraftSuggestion] = [:]
    private(set) var emailDraftErrors: [EmailDraftKey: String] = [:]
    private(set) var emailDraftLoading: Set<EmailDraftKey> = []
    private(set) var emailDraftActing: [EmailDraftKey: EmailDraftActionKind] = [:]
    @ObservationIgnored private var emailDraftLoadGeneration: [EmailDraftKey: Int] = [:]
    private(set) var liveSteps: [String: [TodoStep]] = [:]
    /// The plan of each bot's current work, when its workspace knows plans.
    private(set) var livePlans: [String: TurnPlan] = [:]
    private(set) var liveDrafts: [String: LiveDraftState] = [:]
    private(set) var liveTools: [String: [AgentSSEEvent.ToolCall]] = [:]
    private(set) var isFleetSSEConnected = false
    private(set) var connectedChatSSEBotIDs: Set<String> = []
    private(set) var fleetTodos = FleetTodosSnapshot()
    private(set) var fleetBoard = FleetBoardSnapshot()
    private(set) var fleetBoardLoaded = false
    private(set) var fleetBoardLoading = false
    private(set) var fleetBoardUnsupported = false

    func isChatSSEConnected(for botID: String) -> Bool {
        connectedChatSSEBotIDs.contains(botID)
    }
    var problem: String?
    var approvalsProblem: String?
    var fleetTodosProblem: String?
    var fleetBoardProblem: String?
    var pendingBotNavigation: String?
    var refreshing = false
    private(set) var serverVersion: String?
    struct HeldBurst: Identifiable, Equatable, Sendable {
        let id: UUID
        let bot: Bot
        let botID: String
        let connectionID: UUID
        var lines: [String]
        var attachments: [TaskAttachment] = []
        var isComposingFollowUp: Bool
        let createdAt: Date

        var mergedText: String { lines.joined(separator: "\n") }
    }

    private(set) var chats: [String: Chat] = [:]
    private(set) var activeChatBotIDs: Set<String> = []
    var isChatOpen: Bool { !activeChatBotIDs.isEmpty }
    /// Counts the times the app came to the front. What the server said in an earlier visit may be old.
    private(set) var front = 0
    /// The visit in which the bot directory was last read.
    private(set) var directoryFront: Int?
    @ObservationIgnored private var workspaceFront: Int?
    private(set) var chatOpenings: [String: ChatOpening] = [:]
    @ObservationIgnored private var chatPatienceTimers: [String: Task<Void, Never>] = [:]
    /// How long an opening chat waits for the server before it shows the messages saved earlier.
    @ObservationIgnored var chatPatience: Duration = .seconds(5)
    private(set) var heldBursts: [String: HeldBurst] = [:]
    private(set) var stoppingBots: Set<String> = []
    @ObservationIgnored var burstQuiet: Duration = ProcessInfo.processInfo.environment["XCTestConfigurationFilePath"] != nil ? .zero : .seconds(5)
    @ObservationIgnored var burstTypingQuiet: Duration = .seconds(8)
    /// The Mac's arrangement of the list, from a workspace that keeps it.
    private(set) var layout: PhoneLayout? { didSet { if layout != oldValue { avatars = [:] } } }
    /// One more with every bot and avatar saved on this phone: a read that began before it does not undo it on screen.
    @ObservationIgnored private var directoryEdits = 0
    @ObservationIgnored private var layoutEdits = 0
    /// Each bot's resolved avatar, by bot id, until the layout changes: rows read it, never recompute it.
    @ObservationIgnored private var avatars: [String: BotListModel.Avatar] = [:]
    /// The server's agents, for each bot's working state.
    private(set) var workspace: Workspace?
    @ObservationIgnored private var workspaceGeneration = 0
    /// The helpers of each bot's running agent, by bot id.
    private(set) var helperLists: [String: HelperList] = [:]
    /// The usage limits and the load the server last reported.
    private(set) var serverStatus = ServerStatus()
    private(set) var health = ConnectionHealth()
    /// Sections folded or opened on this phone, by section id; the Mac's folds otherwise.
    var folds: [String: Bool] = [:] {
        didSet {
            if folds != oldValue { rebuildListSnapshot() }
        }
    }
    /// Precomputed bot list sections, rows, activities, and helper rows derived once per store update.
    private(set) var listSnapshot = BotListModel.Snapshot()

    private struct SendResult {
        var session: SessionRef?
        var taskID: Int?
        var baseline: Int?
        let delivery: MessageDelivery
    }

    @ObservationIgnored private var chatReads: [String: UUID] = [:]
    @ObservationIgnored private var chatSessionGeneration: [String: UInt64] = [:]
    @ObservationIgnored private var identityReads: [String: UUID] = [:]
    @ObservationIgnored private var noticeReads: [String: UUID] = [:]
    @ObservationIgnored private var writes: [String: Task<Void, Never>] = [:]
    @ObservationIgnored private var heldBurstTimers: [String: Task<Void, Never>] = [:]
    @ObservationIgnored private var activeRefresh: (id: UUID, connection: UUID, lightweight: Bool, task: Task<Void, Never>)?
    @ObservationIgnored private var failedSendBots: Set<String> = []
    @ObservationIgnored private var questionsByBot: [String: BotListModel.Question] = [:]
    @ObservationIgnored private var localActivityByBot: [String: BotListModel.LocalActivity] = [:]
    @ObservationIgnored private var cachedProfiles: [Profile]?
    @ObservationIgnored private var cachedProfilesAt: Date?
    @ObservationIgnored private var profilesTask: (connection: UUID, task: Task<[Profile], Error>)?
    @ObservationIgnored private var backfilledSessions: [String: SessionRef] = [:]
    @ObservationIgnored private var fleetSSELastEntryID: Int64?
    @ObservationIgnored private var chatSSERunTokens: [String: UUID] = [:]
    @ObservationIgnored private var voiceControllers: [String: VoiceMessageController] = [:]
    @ObservationIgnored private let voiceRecordingsRoot: URL
    @ObservationIgnored var voiceRecorderFactory: @MainActor () -> VoiceAudioRecording = { IOSVoiceAudioRecorder() }
    @ObservationIgnored var sseSleep: @MainActor (Duration) async throws -> Void = { try await Task.sleep(for: $0) }
    private(set) var connectionID = UUID()

    nonisolated static let initialVisibleMessageTarget = 60
    nonisolated static let initialBackfillMaxPages = 3
    nonisolated static let initialNoticeLimit = 40
    nonisolated static let maxConcurrentHelperRequests = 3
    nonisolated static let maxDeltaPendingLag = 25
    private static let profilesCacheTTL: TimeInterval = 60

    private func api(for connection: UUID) -> WorkspaceAPI? {
        connection == connectionID ? api : nil
    }

    /// Integrations of the server `connection` stands for, or nil once this iPhone moved to another one.
    func integrationsModel(for connection: UUID) -> IntegrationsViewModel? {
        guard let api = api(for: connection) else { return nil }
        return IntegrationsViewModel(
            backend: SwarmHubIntegrationsClient(transport: api),
            extraBotNames: bots.map(\.name)
        )
    }

    /// Channel drafts and GitHub drafts: different services with the same question for the person.
    func refreshDrafts(in connection: UUID) async {
        async let channels: Void = refreshChannelDrafts(in: connection)
        async let gitHub: Void = refreshGitHubDrafts(in: connection)
        _ = await (channels, gitHub)
    }

    private func refreshGitHubDrafts(in connection: UUID) async {
        guard let api = api(for: connection) else { return }
        let drafts = gitHubDrafts ?? GitHubDraftStore(backend: SwarmHubIntegrationsClient(transport: api))
        gitHubDrafts = drafts
        await drafts.load()
    }

    private func resetPairing() {
        connectionID = UUID()
        activeRefresh = nil
        chatReads.removeAll()
        chatSessionGeneration.removeAll()
        identityReads.removeAll()
        noticeReads.removeAll()
        writes.removeAll()
        for timer in heldBurstTimers.values { timer.cancel() }
        heldBurstTimers.removeAll()
        heldBursts.removeAll()
        for voice in voiceControllers.values { voice.keepRecordingForLater() }
        voiceControllers.removeAll()
        chats.removeAll()
        activeChatBotIDs.removeAll()
        directoryFront = nil
        workspaceFront = nil
        chatOpenings.removeAll()
        for timer in chatPatienceTimers.values { timer.cancel() }
        chatPatienceTimers.removeAll()
        failedSendBots.removeAll()
        questionsByBot.removeAll()
        localActivityByBot.removeAll()
        cachedProfiles = nil
        cachedProfilesAt = nil
        profilesTask?.task.cancel()
        profilesTask = nil
        backfilledSessions.removeAll()
        journal = nil
        historyCache = nil
        journalProblem = nil
        bots = []
        mainBot = nil
        browserBot = nil
        missions = [:]
        approvals = []
        pendingEmailDrafts = []
        vaultRequests = []
        pendingChannelDrafts = []
        gitHubDrafts = nil
        channelDraftActing = [:]
        channelDraftErrors = [:]
        emailDraftSuggestions = [:]
        emailDraftErrors = [:]
        emailDraftLoading = []
        emailDraftActing = [:]
        emailDraftLoadGeneration.removeAll()
        liveSteps = [:]
        livePlans = [:]
        liveDrafts = [:]
        liveTools = [:]
        isFleetSSEConnected = false
        connectedChatSSEBotIDs.removeAll()
        chatSSERunTokens.removeAll()
        fleetSSELastEntryID = nil
        fleetTodos = FleetTodosSnapshot()
        fleetBoard = FleetBoardSnapshot()
        fleetBoardLoaded = false
        fleetBoardLoading = false
        fleetBoardUnsupported = false
        problem = nil
        approvalsProblem = nil
        fleetTodosProblem = nil
        fleetBoardProblem = nil
        pendingBotNavigation = nil
        serverVersion = nil
        layout = nil
        avatars = [:]
        workspace = nil
        workspaceGeneration &+= 1
        helperLists = [:]
        serverStatus = ServerStatus()
        folds = [:]
        health = ConnectionHealth()
        listSnapshot = BotListModel.Snapshot()
        openAtLaunch = nil
        refreshing = false
    }

    @ObservationIgnored private let journalDirectory: URL
    @ObservationIgnored private var journal: ChatJournal?
    @ObservationIgnored private var journals: [URL: ChatJournal] = [:]
    @ObservationIgnored private var historyCache: ChatHistoryCache?
    @ObservationIgnored private var historyCaches: [URL: ChatHistoryCache] = [:]
    private(set) var journalProblem: String?

    private func openJournal(for api: WorkspaceAPI) {
        let file = ChatJournal.file(for: api, directory: journalDirectory)
        let selected = journals[file] ?? ChatJournal(file: file)
        selected.onAsyncFlushResult = { [weak self, weak selected] result in
            guard let self, let selected, self.journal === selected else { return }
            switch result {
            case .success:
                if self.journalProblem != nil { self.journalProblem = nil }
            case .failure:
                if self.journalProblem != Self.storageProblem { self.journalProblem = Self.storageProblem }
            }
        }
        journals[file] = selected
        journal = selected
        restore(selected)
        recoverLeftoverVoiceRecordings()

        let cacheFile = ChatHistoryCache.file(for: api, directory: journalDirectory)
        let cache = historyCaches[cacheFile] ?? ChatHistoryCache(file: cacheFile)
        historyCaches[cacheFile] = cache
        historyCache = cache
        let epoch = connectionID
        cache.loadAsync { [weak self, weak cache] decoded in
            guard let self, let cache, self.historyCache === cache, self.connectionID == epoch else { return }
            self.restoreHistoryCache(decoded)
        }
    }

    private func restoreHistoryCache(_ entries: [String: ChatHistoryCache.SavedBot]) {
        var changed = false
        for (id, saved) in entries {
            // Never overwrite a chat that has already loaded fresh server data or has a newer known session.
            if let existing = chats[id], existing.loaded { continue }
            if let bot = bots.first(where: { $0.id == id }),
               let authoritative = authoritativeSession(for: bot),
               authoritative != saved.session {
                continue
            }
            var chat = chats[id] ?? Chat()
            if chat.session == nil || chat.session == saved.session {
                chat.applyCached(saved)
                chats[id] = chat
                changed = true
            }
        }
        if changed {
            syncChatListState()
        }
    }

    func waitForHistoryCacheLoad() async {
        await historyCache?.waitForLoad()
    }

    func chatDidAppear(_ botID: String) {
        activeChatBotIDs.insert(botID)
        if isBehind(botID) { chats[botID]?.confirmedFront = nil }
        chatOpenings[botID] = ChatOpening()
        startChatPatience(for: botID)
    }

    func chatDidDisappear(_ botID: String) {
        activeChatBotIDs.remove(botID)
        chatOpenings[botID] = nil
        chatPatienceTimers.removeValue(forKey: botID)?.cancel()
    }

    /// The app is back from the background: nothing read before counts as current any more. A chat the person was
    /// reading stays on screen and is refreshed in place.
    func cameToFront() {
        for botID in activeChatBotIDs {
            let content = chatContent(for: botID)
            // Messages already marked as saved earlier keep the mark until the server answers.
            if content != .saved { chatOpenings[botID] = ChatOpening(reading: content == .current) }
        }
        front += 1
        // A refresh left from before the pause waits on dead connections; the next one must not wait for it.
        activeRefresh?.task.cancel()
        activeRefresh = nil
        for botID in activeChatBotIDs { startChatPatience(for: botID) }
    }

    private func startChatPatience(for botID: String) {
        chatPatienceTimers.removeValue(forKey: botID)?.cancel()
        guard !isCurrent(botID) else { return }
        chatPatienceTimers[botID] = Task { [weak self, chatPatience] in
            try? await Task.sleep(for: chatPatience)
            guard !Task.isCancelled, let self, !self.isCurrent(botID) else { return }
            self.chatOpenings[botID]?.waitedTooLong()
        }
    }

    private func saveHistoryCache(_ chat: Chat, for id: String) {
        historyCache?.save(chat.cachedHistorySnapshot(), for: id)
    }

    private func restore(_ journal: ChatJournal) {
        do {
            try journal.read()
            try journal.flush()
            if journalProblem != nil { journalProblem = nil }
        } catch { journalProblem = Self.storageProblem }
        for (id, saved) in journal.saved {
            var chat = chats[id] ?? Chat()
            let recovered = saved.restored()
            if chat.session == nil { chat.select(recovered.session) }
            chat.outbox = recovered.outbox
            chat.choiceSubmissions = recovered.choiceSubmissions
            chat.choiceErrors = recovered.choiceErrors
            chat.draft = recovered.draft
            chat.draftAttachments = recovered.draftAttachments
            chat.draftRevision = recovered.draftRevision
            chat.dismissedSendFailures = recovered.dismissedSendFailures
            chat.rebuild()
            chats[id] = chat
        }
        syncChatListState()
    }

    private static let storageProblem = "Chat storage is unavailable. Keep this app open to preserve unsaved text."

    func retryChatStorage(in connection: UUID) {
        guard connection == connectionID, let journal, journalProblem != nil else { return }
        if !journal.loaded { restore(journal) }
        else {
            do { try journal.flush(); journalProblem = nil }
            catch { journalProblem = Self.storageProblem }
        }
    }

    /// Synchronously flushes any dirty state and drains in-flight background journal writes (e.g. on backgrounding).
    func flushJournal() {
        historyCache?.flush()
        guard let journal else { return }
        do {
            try journal.flush()
            if journalProblem != nil { journalProblem = nil }
        } catch {
            journalProblem = Self.storageProblem
        }
    }

    func waitForHistoryCacheWrites() async {
        await historyCache?.waitForPendingWrites()
    }

    @discardableResult
    private func save(_ chat: Chat, for id: String, immediately: Bool = true) -> Bool {
        guard let journal else { return false }
        do {
            try journal.save(chat, for: id, immediately: immediately)
            if immediately && journalProblem != nil { journalProblem = nil }
            return true
        } catch {
            journalProblem = Self.storageProblem
            return false
        }
    }

    private func syncChatListState() {
        var nextFailed = Set<String>()
        var nextActivity: [String: BotListModel.LocalActivity] = [:]
        var nextQuestions: [String: BotListModel.Question] = [:]
        var botIDs = Set(chats.keys)
        botIDs.formUnion(heldBursts.keys)
        for id in botIDs {
            let chat = chats[id]
            if chat?.hasConfirmedSendFailure == true {
                nextFailed.insert(id)
            }
            if let activity = BotListModel.localActivity(chat: chat, heldBurst: heldBursts[id]) {
                nextActivity[id] = activity
            }
            if let question = BotListModel.question(in: chat) { nextQuestions[id] = question }
        }
        guard nextFailed != failedSendBots || nextActivity != localActivityByBot || nextQuestions != questionsByBot else { return }
        failedSendBots = nextFailed
        questionsByBot = nextQuestions
        localActivityByBot = nextActivity
        rebuildListSnapshot()
    }

    func applyBotModelUpdate(botID: String, template: String, model: String) {
        guard let index = bots.firstIndex(where: { $0.id == botID }) else { return }
        let existing = bots[index]
        bots[index] = Bot(
            id: existing.id,
            name: existing.name,
            agentName: existing.agentName,
            main: existing.main,
            template: template,
            model: model,
            instructions: existing.instructions,
            projects: existing.projects,
            unread: existing.unread,
            readThrough: existing.readThrough,
            last: existing.last,
            latestSession: existing.latestSession,
            sleeping: existing.sleeping,
            takesInitiative: existing.takesInitiative,
            blockedWindow: existing.blockedWindow,
            revision: existing.revision
        )
        rebuildListSnapshot()
    }

    /// The directory the server answered to a change made here.
    func applyDirectory(_ directory: Directory) {
        directoryEdits &+= 1
        bots = Self.ordered(directory.bots, main: directory.main)
        mainBot = directory.main
        rebuildListSnapshot()
    }

    /// A bot's name and revision as the server answered them.
    func applyBotName(botID: String, name: String, revision: Int64?) {
        guard let index = bots.firstIndex(where: { $0.id.caseInsensitiveCompare(botID) == .orderedSame }) else { return }
        directoryEdits &+= 1
        var next = bots
        next[index].name = name
        if let revision { next[index].revision = revision }
        bots = Self.ordered(next, main: mainBot)
        rebuildListSnapshot()
    }

    /// The layout the server answered to an avatar saved here.
    func applyLayout(_ next: PhoneLayout?) {
        layoutEdits &+= 1
        if layout != next { layout = next }
        rebuildListSnapshot()
    }

    func rebuildListSnapshot(now: Date = .now) {
        let next = BotListModel.snapshot(
            bots: bots,
            mainBot: mainBot,
            browserBot: browserBot,
            missions: missions,
            layout: layout,
            folds: folds,
            workspace: workspace,
            helperLists: helperLists,
            approvals: approvals,
            vaultRequests: vaultRequests,
            failedSendBots: failedSendBots,
            questions: questionsByBot,
            localActivity: localActivityByBot,
            avatarProvider: { [self] in self.avatar(of: $0) },
            now: now
        )
        if listSnapshot != next {
            listSnapshot = next
        }
    }

    private final class StoreAPIHolder: @unchecked Sendable {
        @MainActor weak var store: MobileStore?
    }

    let meetingRecorder: MeetingRecorderController

    @ObservationIgnored private let keychain = KeychainCredentials()
    @ObservationIgnored private let defaults: UserDefaults
    private static let addressKey = "workspaceAddress", tokenAccount = "workspace-token"

    /// Debug builds only: a bot chat to open at launch, for screenshots (`-OpenBot NAME`).
    var openAtLaunch: String?
    /// A pairing link opened from the Camera app, waiting for the setup screen (or for confirmation to switch).
    var pendingPairing: Pairing?

    /// `api`: a server to use as it is, without the saved one (tests).
    init(
        defaults: UserDefaults = .standard,
        api given: WorkspaceAPI? = nil,
        journalDirectory: URL? = nil,
        recordingsDirectory: URL? = nil,
        voiceRecordingsDirectory: URL? = nil
    ) {
        self.journalDirectory = journalDirectory ?? URL.applicationSupportDirectory.appendingPathComponent("ChatJournal", isDirectory: true)
        self.voiceRecordingsRoot = voiceRecordingsDirectory ?? VoiceMessageController.defaultDirectory()
        self.defaults = defaults
        let apiHolder = StoreAPIHolder()
        self.meetingRecorder = MeetingRecorderController(
            uploader: HerdrMeetingUploadClient { apiHolder.store?.api },
            recordingsDirectory: recordingsDirectory ?? PendingMeetingStore.defaultDirectory()
        )
        defer { apiHolder.store = self }
        if let given {
            address = given.base.absoluteString
            api = given
            openJournal(for: given)
            return
        }
        #if DEBUG
        // Debug builds only: connect from launch arguments, without the Keychain (`-ServerAddress URL -ServerToken HEX`).
        let arguments = UserDefaults(suiteName: nil) ?? .standard
        if let typed = arguments.string(forKey: "ServerAddress"), let url = WorkspaceAPI.address(typed),
           let token = arguments.string(forKey: "ServerToken") {
            address = url.absoluteString
            let savedAPI = WorkspaceAPI(base: url, token: token)
            api = savedAPI
            openJournal(for: savedAPI)
            // UI tests hold the server's answer longer, or shorter, than a person would wait (`-ChatPatience SECONDS`).
            if arguments.object(forKey: "ChatPatience") != nil { chatPatience = .seconds(arguments.double(forKey: "ChatPatience")) }
            openAtLaunch = arguments.string(forKey: "OpenBot")
            return
        }
        #endif
        if let saved = defaults.string(forKey: Self.addressKey), let url = WorkspaceAPI.address(saved),
           let token = try? keychain.read(Self.tokenAccount) {
            address = saved
            let savedAPI = WorkspaceAPI(base: url, token: token)
            api = savedAPI
            openJournal(for: savedAPI)
        }
    }

    var connected: Bool { api != nil }

    // MARK: Connection

    /// Checks the address and token against the server, then keeps them: the token in this iPhone's Keychain.
    func connect(address typed: String, token typedToken: String) async -> String? {
        guard let url = WorkspaceAPI.address(typed) else { return WorkspaceAPI.Failure.badAddress.errorDescription }
        let token = typedToken.trimmingCharacters(in: .whitespacesAndNewlines)
        guard token.count == 64, token.allSatisfy(\.isHexDigit) else { return "The access key is 64 letters and digits (0–9, a–f)." }
        let candidate = WorkspaceAPI(base: url, token: token)
        do {
            let workspace = try await candidate.workspace()
            try keychain.write(token, account: Self.tokenAccount)
            defaults.set(url.absoluteString, forKey: Self.addressKey)
            activate(candidate, workspace: workspace)
            await refresh(in: connectionID)
            return nil
        } catch {
            return error.localizedDescription
        }
    }

    /// Install a verified pairing before its directory request can suspend.
    func activate(_ candidate: WorkspaceAPI, workspace: Workspace) {
        if journal?.file != ChatJournal.file(for: candidate, directory: journalDirectory) {
            resetPairing()
            openJournal(for: candidate)
        }
        address = candidate.base.absoluteString
        api = candidate
        self.workspace = workspace
        workspaceFront = front
        serverVersion = workspace.bridge?.version
    }

    func disconnect() {
        try? keychain.remove(Self.tokenAccount)
        defaults.removeObject(forKey: Self.addressKey)
        resetPairing()
        api = nil
    }

    /// Flushes idle keep-alive sockets on foreground resume without interrupting active SSE streams.
    func resetConnections() async {
        await api?.resetConnections()
    }

    // MARK: Reading

    enum PeriodicRefreshKind: Equatable, Sendable {
        /// Full HTTP reconciliation (directory, approvals, feed, layout, todos, workspace, helpers).
        case full
        /// Lightweight directory + workspace refresh while ChatView is open.
        case lightweight
        /// Workspace working-state + helpers only (`/api/workspace` + `/helpers`) while Fleet SSE is connected.
        case presenceAndHelpers
    }

    struct PeriodicRefreshStep: Equatable, Sendable {
        let intervalSeconds: Int
        let kind: PeriodicRefreshKind
    }

    /// Computes the next periodic refresh delay and scope. Fleet SSE pushes directory, entries, approvals,
    /// and cards, but NOT `/api/workspace` working state or `/helpers`, so while `!isChatOpen` we keep a
    /// lightweight ~10s presence/helpers cadence alongside the 45s full reconciliation safety net.
    nonisolated static func nextPeriodicRefresh(
        isFleetSSEConnected: Bool,
        isChatOpen: Bool,
        failuresInARow: Int,
        secondsSinceFullRefresh: TimeInterval
    ) -> PeriodicRefreshStep {
        if isFleetSSEConnected {
            if isChatOpen {
                return PeriodicRefreshStep(intervalSeconds: 45, kind: .lightweight)
            }
            if failuresInARow > 0 {
                return PeriodicRefreshStep(intervalSeconds: 5, kind: .full)
            }
            let presenceInterval = 10
            if secondsSinceFullRefresh + Double(presenceInterval) >= 45 {
                return PeriodicRefreshStep(intervalSeconds: presenceInterval, kind: .full)
            }
            return PeriodicRefreshStep(intervalSeconds: presenceInterval, kind: .presenceAndHelpers)
        } else if isChatOpen {
            return PeriodicRefreshStep(intervalSeconds: 30, kind: .lightweight)
        } else {
            return PeriodicRefreshStep(intervalSeconds: failuresInARow > 0 ? 5 : 10, kind: .full)
        }
    }

    /// Refreshes only `/api/workspace` (working state) and `/helpers` (when `!isChatOpen`),
    /// avoiding redundant polling of endpoints already pushed in real time by Fleet SSE.
    ///
    /// `withHelpers`: also while a chat is open, for the counts beside its model (`ChatView`).
    func refreshPresenceAndHelpers(in connection: UUID, withHelpers: Bool = false) async {
        guard !Task.isCancelled, let api = api(for: connection) else { return }
        if let active = activeRefresh, active.connection == connection, !active.lightweight {
            await active.task.value
            // A full refresh leaves the helpers out while a chat is open.
            guard withHelpers, isChatOpen, connection == connectionID, !Task.isCancelled else { return }
        }
        func current() -> Bool { connection == connectionID && !Task.isCancelled }
        let wsGeneration = workspaceGeneration
        let asked = front
        guard let answer = try? await api.workspace(codejobs: true) else { return }
        guard current() else { return }
        takeReadings(of: answer)
        guard wsGeneration == workspaceGeneration else { return }
        let nextWorkspace = answer.withoutReadings
        let currentBots = bots
        let nextHelperLists: [String: HelperList]?
        if withHelpers || !isChatOpen {
            nextHelperLists = await Self.helpers(
                of: currentBots,
                in: nextWorkspace,
                api: api,
                prioritizedBotIDs: activeChatBotIDs
            )
        } else {
            nextHelperLists = nil
        }
        guard current(), wsGeneration == workspaceGeneration else { return }
        workspaceFront = asked
        if workspace != nextWorkspace {
            workspaceGeneration &+= 1
            workspace = nextWorkspace
            clearIdleStopProblems(in: connection)
        }
        if let nextHelperLists, helperLists != nextHelperLists {
            helperLists = nextHelperLists
        }
        invalidateStaleCachedSessions(in: connection)
        rebuildListSnapshot(now: .now)
    }

    func refresh(in connection: UUID, lightweight: Bool = false) async {
        guard !Task.isCancelled, api(for: connection) != nil else { return }
        while let active = activeRefresh, active.connection == connection {
            if lightweight || !active.lightweight {
                await active.task.value
                return
            }
            // A full refresh cannot coalesce onto an in-flight lightweight refresh:
            // wait for the lightweight pass to settle, then run (or coalesce onto) a full refresh.
            await active.task.value
            guard !Task.isCancelled, api(for: connection) != nil else { return }
        }
        let refreshID = UUID()
        let task = Task<Void, Never> { [weak self] in
            guard let self else { return }
            defer {
                if self.activeRefresh?.id == refreshID {
                    self.activeRefresh = nil
                }
            }
            await self.performRefresh(in: connection, lightweight: lightweight)
        }
        activeRefresh = (refreshID, connection, lightweight, task)
        await task.value
    }

    private func performRefresh(in connection: UUID, lightweight: Bool = false) async {
        guard !Task.isCancelled, let api = api(for: connection) else { return }
        retryChatStorage(in: connection)
        func current() -> Bool { connection == connectionID && !Task.isCancelled }
        let directoryEdits = self.directoryEdits, layoutEdits = self.layoutEdits
        @discardableResult
        func take(_ ordered: [Bot], main: String?) -> Bool {
            guard directoryEdits == self.directoryEdits else { return false }
            if bots != ordered { bots = ordered }
            if mainBot != main { mainBot = main }
            return true
        }
        if !refreshing { refreshing = true }
        defer { if connection == connectionID && refreshing { refreshing = false } }
        var startedHealth = health
        startedHealth.began(at: .now)
        let asked = front
        if health != startedHealth { health = startedHealth }
        do {
            if lightweight {
                async let directory = api.bots()
                let wsGeneration = workspaceGeneration
                async let agents = api.workspace(codejobs: false)

                let found = try await directory
                guard current() else { return }
                let orderedBots = Self.ordered(found.bots, main: found.main)
                var okHealth = health
                okHealth.succeeded(at: .now)
                if health != okHealth { health = okHealth }
                directoryAnswered(asked: asked, in: connection) { take(orderedBots, main: found.main) }

                let answer = try? await agents
                guard current() else { return }
                if let answer { takeReadings(of: answer) }
                let nextWorkspace = answer?.withoutReadings
                take(orderedBots, main: found.main)
                if problem != nil { problem = nil }
                if nextWorkspace != nil, wsGeneration == workspaceGeneration { workspaceFront = asked }
                if let nextWorkspace, wsGeneration == workspaceGeneration, workspace != nextWorkspace {
                    workspaceGeneration &+= 1
                    workspace = nextWorkspace
                    clearIdleStopProblems(in: connection)
                }
                invalidateStaleCachedSessions(in: connection)
                rebuildListSnapshot(now: .now)
                return
            }

            async let directory = api.bots()
            async let pending = api.approvals()
            async let pendingDrafts = api.pendingEmailDrafts()
            async let pendingVault = api.vaultRequests()
            async let feed = api.botHistory(bot: "", after: nil, limit: 1, compact: false)
            let wsGeneration = workspaceGeneration
            async let agents = api.workspace(codejobs: true)
            async let arrangement = api.layout()
            async let holder = api.browserBot()
            async let todos = api.fleetTodos()

            let found = try await directory
            guard current() else { return }
            let orderedBots = Self.ordered(found.bots, main: found.main)
            // The server answered: that is what the banner is about. The reads below fill in the list; one that is
            // slow or fails (a bot's helpers above all) does not make the server unreachable.
            var okHealth = health
            okHealth.succeeded(at: .now)
            if health != okHealth { health = okHealth }

            directoryAnswered(asked: asked, in: connection) { take(orderedBots, main: found.main) }

            // On initial cold load, publish the bot list as soon as /bots returns so the user doesn't wait
            // for approvals, missions, or per-bot helper requests; subsequent refreshes commit in one batch.
            if bots.isEmpty && !orderedBots.isEmpty {
                take(orderedBots, main: found.main)
                if problem != nil { problem = nil }
                rebuildListSnapshot(now: .now)
            }

            // Collect remaining responses into local values before mutating store state in a single turn.
            var nextApprovals: [Approvals.Pending]?
            var nextApprovalsProblem: String?
            do {
                nextApprovals = try await pending.pending
            } catch is CancellationError {
                nextApprovalsProblem = nil
            } catch {
                nextApprovalsProblem = error.localizedDescription
            }
            let nextPendingEmailDrafts = try? await pendingDrafts
            let nextVaultRequests = try? await pendingVault

            let nextMissions: [String: Mission]? = (try? await feed)?.missions.map {
                Dictionary($0.map { ($0.bot, $0) }, uniquingKeysWith: { $1 })
            }

            // An older workspace has no layout: the list is then newest first, as the Mac shows it unarranged.
            // A layout that can't be read this time keeps the one on screen.
            var layoutUpdated = false
            var nextLayout: PhoneLayout?
            do {
                nextLayout = try await arrangement
                layoutUpdated = true
            } catch {}

            // An older server without the route: nobody wears the globe.
            let nextBrowserBot = (try? await holder)?.bot
            let nextFleetTodos = try? await todos

            let answer = try? await agents
            if let answer, current() { takeReadings(of: answer) }
            let nextWorkspace = answer?.withoutReadings
            let nextHelperLists: [String: HelperList]?
            if let nextWorkspace, !isChatOpen {
                nextHelperLists = await Self.helpers(
                    of: orderedBots,
                    in: nextWorkspace,
                    api: api,
                    prioritizedBotIDs: activeChatBotIDs
                )
            } else {
                nextHelperLists = nil
            }

            guard current() else { return }
            take(orderedBots, main: found.main)
            if problem != nil { problem = nil }
            if let nextApprovals {
                if approvals != nextApprovals { approvals = nextApprovals }
                if approvalsProblem != nil { approvalsProblem = nil }
            } else if let nextApprovalsProblem {
                if approvalsProblem != nextApprovalsProblem { approvalsProblem = nextApprovalsProblem }
            }
            if let nextPendingEmailDrafts {
                let mergedDrafts = mergePendingEmailDrafts(nextPendingEmailDrafts)
                if pendingEmailDrafts != mergedDrafts {
                    pendingEmailDrafts = mergedDrafts
                }
            }
            if let nextVaultRequests, vaultRequests != nextVaultRequests {
                vaultRequests = nextVaultRequests
            }
            if let nextMissions, missions != nextMissions { missions = nextMissions }
            if layoutUpdated, layoutEdits == self.layoutEdits, layout != nextLayout { layout = nextLayout }
            if browserBot != nextBrowserBot { browserBot = nextBrowserBot }
            if let nextFleetTodos {
                if fleetTodos != nextFleetTodos { fleetTodos = nextFleetTodos }
                if fleetTodosProblem != nil { fleetTodosProblem = nil }
            }
            if nextWorkspace != nil, wsGeneration == workspaceGeneration { workspaceFront = asked }
            if let nextWorkspace, wsGeneration == workspaceGeneration, workspace != nextWorkspace {
                workspaceGeneration &+= 1
                workspace = nextWorkspace
                clearIdleStopProblems(in: connection)
            }
            if let nextHelperLists, helperLists != nextHelperLists {
                workspaceGeneration &+= 1
                helperLists = nextHelperLists
            }
            invalidateStaleCachedSessions(in: connection)
            rebuildListSnapshot(now: .now)
        } catch is CancellationError {
            guard current() else { return }
            var cancelledHealth = health
            cancelledHealth.cancelled()
            if health != cancelledHealth { health = cancelledHealth }
        } catch WorkspaceAPI.Failure.unreachable(_), WorkspaceAPI.Failure.timedOut, WorkspaceAPI.Failure.connectionLost {
            guard current() else { return }
            // Shown by the banner only once it lasts (`ConnectionHealth`): one dropped request does not flash it.
            var failedHealth = health
            failedHealth.failed(at: .now)
            if health != failedHealth { health = failedHealth }
        } catch {
            guard current() else { return }
            let message = error.localizedDescription
            if problem != message { problem = message }
            var failedHealth = health
            failedHealth.failed(at: .now)
            if health != failedHealth { health = failedHealth }
        }
    }

    /// The first directory read since the app came to the front names the session each bot is in now. It is not held
    /// back for the slower reads beside it, or an open chat would show the messages of a session that has ended.
    private func directoryAnswered(asked: Int, in connection: UUID, take: () -> Bool) {
        guard asked == front, !knowsSessions else { return }
        guard take() else { return }
        directoryFront = front
        if problem != nil { problem = nil }
        invalidateStaleCachedSessions(in: connection)
        rebuildListSnapshot(now: .now)
    }

    /// Lightweight approvals-only poll for the Approvals tab, avoiding duplicate full refresh storms.
    func refreshApprovals(in connection: UUID) async {
        guard !Task.isCancelled, let api = api(for: connection) else { return }
        async let approvalsTask = api.approvals()
        async let draftsTask = api.pendingEmailDrafts()
        async let vaultTask = api.vaultRequests()
        var nextApprovals: [Approvals.Pending]?
        var nextApprovalsProblem: String?
        do {
            nextApprovals = try await approvalsTask.pending
        } catch is CancellationError {
            return
        } catch {
            nextApprovalsProblem = error.localizedDescription
        }
        var nextDrafts: [PendingEmailDraft]?
        var nextDraftsProblem: String?
        do {
            nextDrafts = try await draftsTask
        } catch is CancellationError {
            return
        } catch WorkspaceAPI.Failure.http(404, _) {
            nextDrafts = []
        } catch {
            nextDraftsProblem = error.localizedDescription
        }
        var nextVaultRequests: [VaultRequest]?
        var nextVaultProblem: String?
        do {
            nextVaultRequests = try await vaultTask
        } catch is CancellationError {
            return
        } catch WorkspaceAPI.Failure.http(404, _) {
            nextVaultRequests = []
        } catch {
            nextVaultProblem = error.localizedDescription
        }
        guard !Task.isCancelled, connection == connectionID else { return }
        var changed = false
        if let nextApprovals {
            if approvals != nextApprovals { approvals = nextApprovals; changed = true }
        }
        if let nextDrafts {
            let mergedDrafts = mergePendingEmailDrafts(nextDrafts)
            if pendingEmailDrafts != mergedDrafts {
                pendingEmailDrafts = mergedDrafts
            }
        }
        if let nextVaultRequests {
            if vaultRequests != nextVaultRequests { vaultRequests = nextVaultRequests; changed = true }
        }
        let combinedProblem = nextApprovalsProblem ?? nextDraftsProblem ?? nextVaultProblem
        if approvalsProblem != combinedProblem {
            approvalsProblem = combinedProblem
        }
        if changed { rebuildListSnapshot(now: .now) }
    }

    /// Refreshes only pending Vault requests (`GET /api/vault/requests`).
    func refreshVaultRequests(in connection: UUID) async {
        guard !Task.isCancelled, let api = api(for: connection) else { return }
        do {
            let next = try await api.vaultRequests()
            guard !Task.isCancelled, connection == connectionID else { return }
            if vaultRequests != next {
                vaultRequests = next
                rebuildListSnapshot(now: .now)
            }
        } catch {
            // Keep last known requests on transient poll errors.
        }
    }

    /// Each running bot's helpers, fetched with bounded concurrency so sidebar refreshes do not
    /// flood Tailscale/DERP with 14+ simultaneous requests. Prioritized bots (e.g. an open chat)
    /// and actively working bots are scheduled ahead of idle sidebar bots.
    nonisolated static func helpers(
        of bots: [Bot],
        in workspace: Workspace,
        api: WorkspaceAPI,
        prioritizedBotIDs: Set<String> = [],
        maxConcurrency: Int = MobileStore.maxConcurrentHelperRequests
    ) async -> [String: HelperList] {
        let index = BotListModel.AgentIndex(workspace: workspace)
        var prioritizedTargets: [(String, Agent)] = []
        var workingTargets: [(String, Agent)] = []
        var idleTargets: [(String, Agent)] = []
        for bot in bots {
            guard let agent = index.liveAgent(of: bot) else { continue }
            if prioritizedBotIDs.contains(bot.id) {
                prioritizedTargets.append((bot.id, agent))
            } else if agent.status?.state == "working" || agent.status?.state == "running" {
                workingTargets.append((bot.id, agent))
            } else {
                idleTargets.append((bot.id, agent))
            }
        }
        let targets = prioritizedTargets + workingTargets + idleTargets
        guard !targets.isEmpty else { return [:] }
        let limit = max(1, maxConcurrency)
        return await withTaskGroup(of: (String, HelperList?).self) { group in
            var lists: [String: HelperList] = [:]
            var nextIndex = 0
            let initialBatch = min(limit, targets.count)
            while nextIndex < initialBatch {
                let (botID, agent) = targets[nextIndex]
                nextIndex += 1
                group.addTask { (botID, try? await api.helpers(of: agent)) }
            }
            for await (id, list) in group {
                if let list { lists[id] = list }
                if nextIndex < targets.count {
                    let (botID, agent) = targets[nextIndex]
                    nextIndex += 1
                    group.addTask { (botID, try? await api.helpers(of: agent)) }
                }
            }
            return lists
        }
    }

    var serverName: String { api?.base.host ?? "the server" }

    /// The usage limits and the load that came with a workspace answer. An answer without them (an older server) clears them.
    private func takeReadings(of answer: Workspace) {
        let next = ServerStatus(answer, server: serverName)
        if serverStatus != next { serverStatus = next }
    }

    func activity(of bot: Bot) -> BotActivity {
        listSnapshot.activitiesByBot[bot.id]
            ?? BotListModel.activity(bot, workspace: workspace, helpers: helperLists[bot.id], approvals: approvals, vaultRequests: vaultRequests)
    }

    func helperRows(of bot: Bot) -> [HelperRow] {
        listSnapshot.helperRowsByBot[bot.id] ?? []
    }

    func helperRows(of bot: Bot, now: Date) -> [HelperRow] {
        helperLists[bot.id].map { BotListModel.helperRows($0, now: now) } ?? []
    }

    func look(of bot: Bot) -> PhoneLayout.Look? { layout?.bots[bot.id.lowercased()] }

    /// The bot's avatar as the Mac draws it, resolved once per bot and layout.
    func avatar(of bot: Bot) -> BotListModel.Avatar {
        if let cached = avatars[bot.id] { return cached }
        let avatar = BotListModel.avatar(look(of: bot), botID: bot.id)
        avatars[bot.id] = avatar
        return avatar
    }

    /// Resolves a sender or receiver party on an inter-bot exchange card to its avatar look.
    func partyLook(id: String?, name: String) -> BotExchangePartyLook? {
        if let id = id?.trimmingCharacters(in: .whitespacesAndNewlines), !id.isEmpty,
           let matched = bots.first(where: { $0.id.caseInsensitiveCompare(id) == .orderedSame }) {
            return BotExchangePartyLook(botID: matched.id, avatar: avatar(of: matched))
        }
        let target = name.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !target.isEmpty,
              let matched = bots.first(where: { $0.name.caseInsensitiveCompare(target) == .orderedSame }) else {
            return nil
        }
        return BotExchangePartyLook(botID: matched.id, avatar: avatar(of: matched))
    }

    /// A helper's conversation, read-only.
    func helperTranscript(_ session: SessionRef, in connection: UUID) async throws -> [ChatLine] {
        guard let api = api(for: connection) else { return [] }
        let page = try await api.history(session)
        return connection == connectionID ? Transcript.lines(from: page.items) : []
    }

    /// The main bot first, then the ones with unread lines, then by name.
    nonisolated static func ordered(_ bots: [Bot], main: String?) -> [Bot] {
        bots.sorted { a, b in
            if (a.id == main) != (b.id == main) { return a.id == main }
            if (a.unread > 0) != (b.unread > 0) { return a.unread > 0 }
            return a.name.localizedCaseInsensitiveCompare(b.name) == .orderedAscending
        }
    }

    /// The agent the server runs for this bot now, if any: same name, or the same id suffix after a rename.
    nonisolated static func liveAgent(of bot: Bot, in workspace: Workspace) -> Agent? {
        let live = workspace.agents.filter { $0.state == "live" && $0.parent == nil }
        return live.first { $0.name == bot.agentName } ?? live.first { suffix($0.name) == suffix(bot.agentName) && suffix($0.name) != nil }
    }

    nonisolated static func suffix(_ name: String) -> String? {
        guard let dash = name.lastIndex(of: "-") else { return nil }
        let tail = name[name.index(after: dash)...]
        return tail.isEmpty ? nil : String(tail)
    }

    nonisolated static func profile(of bot: Bot, in profiles: [Profile]) -> Profile? {
        profiles.first { $0.runtimeName == bot.agentName }
            ?? profiles.first { $0.runtimeName.flatMap(suffix) == suffix(bot.agentName) && suffix(bot.agentName) != nil }
    }

    private func liveSession(of bot: Bot, in workspace: Workspace?) -> SessionRef? {
        guard let workspace, let agent = Self.liveAgent(of: bot, in: workspace) else { return nil }
        return SessionRef(core: workspace.core, address: agent.address, createdMs: agent.createdMs)
    }

    /// Authoritative server-known session for `bot` (live agent first, then `bot.latestSession` from `/api/bots`).
    private func authoritativeSession(for bot: Bot) -> SessionRef? {
        let currentBot = bots.first(where: { $0.id == bot.id }) ?? bot
        let latest = currentBot.latestSession ?? bot.latestSession
        guard let live = liveSession(of: bot, in: workspace) else { return latest }
        // An agent list from before the app came to the front can still name a session that has ended since.
        if knowsSessions, workspaceFront != front, let latest, latest.createdMs > live.createdMs { return latest }
        return live
    }

    /// Resolves the target session in strict priority order:
    /// `liveSession` -> `bot.latestSession` -> cached `chats[bot.id]?.session`.
    func preferredSession(for bot: Bot) -> SessionRef? {
        authoritativeSession(for: bot) ?? chats[bot.id]?.session
    }

    /// Synchronously restores a single bot's cached history from disk if not yet loaded,
    /// so opening a bot chat at launch renders immediately without waiting for the rest of the fleet cache.
    private func restoreCachedChatIfNeeded(for bot: Bot, in connection: UUID) {
        guard connection == connectionID else { return }
        if let existing = chats[bot.id], existing.loaded { return }
        guard let saved = historyCache?.loadBotIfNeeded(bot.id) else { return }
        if let authoritative = authoritativeSession(for: bot), authoritative != saved.session {
            return
        }
        var chat = chats[bot.id] ?? Chat()
        guard chat.session == nil || chat.session == saved.session else { return }
        chat.botName = bot.name
        chat.applyCached(saved)
        chats[bot.id] = chat
        syncChatListState()
    }

    /// Immediately switches a stale cached chat to a newer known `liveSession` or `bot.latestSession` at T=0s
    /// so old session messages never flash while the fresh history request is in flight.
    @discardableResult
    func reconcileSessionIfNeeded(for bot: Bot, in connection: UUID) -> SessionRef? {
        guard connection == connectionID else { return nil }
        restoreCachedChatIfNeeded(for: bot, in: connection)
        guard let target = authoritativeSession(for: bot) else { return chats[bot.id]?.session }
        if var chat = chats[bot.id] {
            if chat.session != target {
                chatReads[bot.id] = nil
                noticeReads[bot.id] = nil
                backfilledSessions.removeValue(forKey: bot.id)
                chatSessionGeneration[bot.id, default: 0] &+= 1
                chat.botName = bot.name
                chat.select(target)
                chat.loaded = false
                chat.clearStopProblem()
                chat.problem = nil
                chats[bot.id] = chat
                syncChatListState()
            }
        } else {
            var chat = Chat()
            chat.botName = bot.name
            chat.select(target)
            chats[bot.id] = chat
            syncChatListState()
        }
        return target
    }

    private func invalidateStaleCachedSessions(in connection: UUID) {
        guard connection == connectionID else { return }
        var switchedActiveBots: [Bot] = []
        var anyChanged = false
        for bot in bots {
            guard let target = authoritativeSession(for: bot),
                  var chat = chats[bot.id],
                  chat.session != target else { continue }
            chatReads[bot.id] = nil
            noticeReads[bot.id] = nil
            backfilledSessions.removeValue(forKey: bot.id)
            chatSessionGeneration[bot.id, default: 0] &+= 1
            chat.botName = bot.name
            chat.select(target)
            chat.loaded = false
            chat.clearStopProblem()
            chat.problem = nil
            chats[bot.id] = chat
            anyChanged = true
            if activeChatBotIDs.contains(bot.id) {
                switchedActiveBots.append(bot)
            }
        }
        if anyChanged {
            syncChatListState()
        }
        for bot in switchedActiveBots {
            Task { @MainActor [weak self] in
                await self?.loadChat(bot, in: connection)
            }
        }
    }

    func isStopping(_ bot: Bot) -> Bool {
        stoppingBots.contains(bot.id)
    }

    func isBotWorking(_ bot: Bot, in connection: UUID) -> Bool {
        guard connection == connectionID, let workspace,
              let agent = Self.liveAgent(of: bot, in: workspace) else { return false }
        return agent.isInTurn || agent.status?.state == "blocked" || agent.ready == false
    }

    /// Live-turn read cues for outgoing message receipts, derived from existing SSE and workspace state.
    func outgoingReadSignal(for bot: Bot, in connection: UUID) -> OutgoingReadSignal {
        guard connection == connectionID,
              let displayedSession = chats[bot.id]?.session,
              let activeSession = authoritativeSession(for: bot),
              displayedSession == activeSession else {
            return OutgoingReadSignal()
        }
        let hasDraft = !(liveDrafts[bot.id]?.text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty ?? true)
        let hasTools = !(liveTools[bot.id]?.isEmpty ?? true)
        let hasSteps = !(liveSteps[bot.id]?.isEmpty ?? true)
        let activeTask = workspace.flatMap { Self.liveAgent(of: bot, in: $0)?.activeHumanTask }
        return OutgoingReadSignal(
            botBeganResponding: hasDraft || hasTools || hasSteps,
            activeHumanTask: activeTask
        )
    }

    private func clearIdleStopProblems(in connection: UUID) {
        guard connection == connectionID else { return }
        for bot in bots {
            guard var chat = chats[bot.id], chat.hasStopProblem, chat.clearStopProblemWhenIdle,
                  !isBotWorking(bot, in: connection) else { continue }
            chat.clearStopProblem()
            chats[bot.id] = chat
        }
    }

    private func cancelQueuedSendsForStop(_ botID: String, in connection: UUID) {
        let held = cancelHeldBurstWithAttachments(for: botID)
        var waitingTexts: [String] = []
        var waitingAttachments: [TaskAttachment] = []
        if connection == connectionID, var chat = chats[botID] {
            let waiting = chat.outbox.filter { $0.delivery == .waiting }
            if !waiting.isEmpty {
                waitingTexts = waiting.map(\.text)
                waitingAttachments = waiting.flatMap(\.attachments)
                for item in waiting {
                    if let lineID = item.choiceLineID {
                        chat.choiceSubmissions.removeValue(forKey: lineID)
                    }
                }
                chat.outbox.removeAll { $0.delivery == .waiting }
                chat.rebuild()
                chats[botID] = chat
                syncChatListState()
                save(chat, for: botID, immediately: false)
            }
            if !chat.outbox.contains(where: { $0.delivery == .sending }) {
                writes[botID]?.cancel()
                writes[botID] = nil
            }
        }
        let restoredParts = [held?.text].compactMap { $0 } + waitingTexts
        let combined = restoredParts
            .filter { !$0.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty }
            .joined(separator: "\n")
        let restoredAttachments = (held?.attachments ?? []) + waitingAttachments
        if !combined.isEmpty || !restoredAttachments.isEmpty {
            restoreHeldBurstToDraft(combined, attachments: restoredAttachments, for: botID)
        }
    }

    func stop(_ bot: Bot, in connection: UUID) async {
        guard let api = api(for: connection), !stoppingBots.contains(bot.id) else { return }
        stoppingBots.insert(bot.id)
        defer { stoppingBots.remove(bot.id) }
        chats[bot.id]?.clearStopProblem()
        cancelQueuedSendsForStop(bot.id, in: connection)
        do {
            let currentWorkspace: Workspace
            if let existing = workspace, Self.liveAgent(of: bot, in: existing) != nil {
                currentWorkspace = existing
            } else {
                currentWorkspace = try await api.workspace(codejobs: true).withoutReadings
                guard connection == connectionID else { return }
                workspaceGeneration &+= 1
                workspace = currentWorkspace
                rebuildListSnapshot()
            }
            guard let agent = Self.liveAgent(of: bot, in: currentWorkspace) else {
                if connection == connectionID {
                    chats[bot.id, default: Chat()].setStopProblem("\(bot.name) has no active session to stop.", clearWhenIdle: false)
                }
                return
            }
            let outcome = try await api.interrupt(agent)
            guard connection == connectionID else { return }
            switch outcome {
            case .stopped:
                chats[bot.id]?.clearStopProblem()
            case .stillWorking:
                chats[bot.id, default: Chat()].setStopProblem("\(bot.name) is still working.", clearWhenIdle: true)
            case .unconfirmed:
                chats[bot.id, default: Chat()].setStopProblem("Stop sent, but \(bot.name) did not confirm.", clearWhenIdle: true)
            }
            let postStopGeneration = workspaceGeneration
            if let nextWorkspace = (try? await api.workspace(codejobs: true))?.withoutReadings,
               connection == connectionID,
               workspaceGeneration == postStopGeneration {
                workspaceGeneration &+= 1
                if workspace != nextWorkspace {
                    workspace = nextWorkspace
                    clearIdleStopProblems(in: connection)
                    rebuildListSnapshot()
                }
            }
        } catch {
            guard connection == connectionID else { return }
            chats[bot.id, default: Chat()].setStopProblem("Could not stop \(bot.name): \(error.localizedDescription)", clearWhenIdle: false)
        }
    }

    private func freshCachedProfiles(now: Date = .now) -> [Profile]? {
        guard let cachedProfiles, let cachedProfilesAt,
              now.timeIntervalSince(cachedProfilesAt) < Self.profilesCacheTTL else { return nil }
        return cachedProfiles
    }

    private func fetchProfiles(api: WorkspaceAPI, connection: UUID, forceRefresh: Bool = false) async throws -> [Profile] {
        if !forceRefresh, let cached = freshCachedProfiles() {
            return cached
        }
        if !forceRefresh, let active = profilesTask, active.connection == connection {
            return try await active.task.value
        }
        let task = Task<[Profile], Error> {
            try await api.profiles()
        }
        profilesTask = (connection, task)
        do {
            let profiles = try await task.value
            if profilesTask?.task == task { profilesTask = nil }
            if connection == connectionID {
                cachedProfiles = profiles
                cachedProfilesAt = .now
            }
            return profiles
        } catch {
            if profilesTask?.task == task { profilesTask = nil }
            throw error
        }
    }

    private func resolveSession(
        _ bot: Bot,
        api: WorkspaceAPI,
        connection: UUID,
        preferCachedWorkspace: Bool = false,
        allowCachedProfiles: Bool = false,
        allowProfilesFallback: Bool = true
    ) async throws -> SessionRef? {
        if preferCachedWorkspace, let existing = workspace {
            if let live = liveSession(of: bot, in: existing) { return live }
            if let latest = bots.first(where: { $0.id == bot.id })?.latestSession ?? bot.latestSession { return latest }
            guard allowProfilesFallback else { return nil }
            let profiles = try await fetchProfiles(api: api, connection: connection, forceRefresh: !allowCachedProfiles)
            guard connection == connectionID, !Task.isCancelled else { throw CancellationError() }
            return Self.profile(of: bot, in: profiles)?.sessions.first
        }
        let roster = try await api.workspace()
        guard connection == connectionID, !Task.isCancelled else { throw CancellationError() }
        if let live = liveSession(of: bot, in: roster) { return live }
        if let latest = bots.first(where: { $0.id == bot.id })?.latestSession ?? bot.latestSession { return latest }
        guard allowProfilesFallback else { return nil }
        let profiles = try await fetchProfiles(api: api, connection: connection, forceRefresh: !allowCachedProfiles)
        guard connection == connectionID, !Task.isCancelled else { throw CancellationError() }
        return Self.profile(of: bot, in: profiles)?.sessions.first
    }

    func loadChat(_ bot: Bot, in connection: UUID) async {
        guard let api = api(for: connection) else { return }
        // Reconcile before registering our read token so switching away from a stale session
        // invalidates any older in-flight `loadChat` without cancelling this read.
        let reconciled = reconcileSessionIfNeeded(for: bot, in: connection)
        let read = UUID()
        let asked = front
        chatReads[bot.id] = read
        let generation = chatSessionGeneration[bot.id, default: 0]
        func current() -> Bool {
            !Task.isCancelled
                && connection == connectionID
                && chatReads[bot.id] == read
                && chatSessionGeneration[bot.id, default: 0] == generation
        }
        do {
            // Strict priority: liveSession -> bot.latestSession -> cached chat.session -> fallback resolveSession().
            let session: SessionRef?
            if let authoritative = reconciled {
                session = authoritative
            } else if let cached = freshCachedProfiles().flatMap({ Self.profile(of: bot, in: $0)?.sessions.first }) {
                session = cached
            } else {
                session = try await resolveSession(
                    bot,
                    api: api,
                    connection: connection,
                    preferCachedWorkspace: workspace != nil,
                    allowCachedProfiles: true
                )
            }
            guard current() else { return }

            // If a newly resolved session differs from cached state, switch immediately before awaiting history.
            if let existing = chats[bot.id], existing.session != session {
                var switched = existing
                noticeReads[bot.id] = nil
                backfilledSessions.removeValue(forKey: bot.id)
                switched.botName = bot.name
                switched.select(session)
                switched.loaded = false
                chats[bot.id] = switched
                syncChatListState()
            }

            let deltaAfter: Int?
            if let session, let existing = chats[bot.id], existing.session == session, existing.loaded {
                deltaAfter = existing.deltaCursor()
            } else {
                deltaAfter = nil
            }

            var usedDelta = false
            let page: HistoryPage?
            if let session {
                if let deltaAfter {
                    let deltaPage = try await api.history(
                        session,
                        after: Int64(deltaAfter),
                        limit: Self.initialVisibleMessageTarget,
                        markup: false
                    )
                    guard current() else { return }
                    if deltaPage.more == true {
                        if deltaPage.before != nil && !deltaPage.items.isEmpty {
                            // Server returned the newest tail directly with a gap cursor (`before`).
                            page = deltaPage
                            usedDelta = false
                        } else {
                            // Server signaled >limit newer rows without a newest-tail window; jump straight to newest tail.
                            page = try await api.history(
                                session,
                                limit: Self.initialVisibleMessageTarget,
                                markup: false
                            )
                            usedDelta = false
                        }
                    } else if deltaPage.more == nil, deltaPage.before == nil,
                              deltaPage.items.count >= Self.initialVisibleMessageTarget {
                        // Defensive fallback for servers that cap ascending deltas without reporting `more`.
                        page = try await api.history(
                            session,
                            limit: Self.initialVisibleMessageTarget,
                            markup: false
                        )
                        usedDelta = false
                    } else if deltaPage.more == nil, deltaPage.before != nil,
                              let firstID = deltaPage.items.first?.id, firstID > deltaAfter + 1 {
                        // Older server ignored `after` across a gap: apply as a disjoint newest tail.
                        page = deltaPage
                        usedDelta = false
                    } else {
                        page = deltaPage
                        usedDelta = true
                    }
                } else {
                    page = try await api.history(
                        session,
                        limit: Self.initialVisibleMessageTarget,
                        markup: false
                    )
                    usedDelta = false
                }
            } else {
                page = nil
            }
            guard current() else { return }
            var chat = chats[bot.id] ?? Chat()
            chat.botName = bot.name
            if chat.session != session {
                noticeReads[bot.id] = nil
                backfilledSessions.removeValue(forKey: bot.id)
            }
            chat.select(session)
            if let page {
                if usedDelta, let deltaAfter {
                    chat.applyDelta(page, after: deltaAfter)
                } else {
                    chat.apply(page)
                }
            }
            chat.loaded = true
            if asked == front { chat.confirmedFront = front }
            if chat.hasStopProblem {
                if chat.clearStopProblemWhenIdle && !isBotWorking(bot, in: connection) {
                    chat.clearStopProblem()
                }
            } else {
                chat.problem = nil
            }
            if chats[bot.id] != chat {
                chats[bot.id] = chat
                syncChatListState()
                save(chat, for: bot.id, immediately: false)
                saveHistoryCache(chat, for: bot.id)
            }
        } catch is CancellationError {
            return
        } catch {
            guard current() else { return }
            chats[bot.id, default: Chat()].clearStopProblem()
            chats[bot.id, default: Chat()].problem = error.localizedDescription
            chatOpenings[bot.id, default: ChatOpening()].failed()
        }
    }

    /// Backfills additional history pages after first paint so each bot opens with a generous
    /// message window (e.g. 60+ visible lines) when talking to an older 30-row server.
    /// Skips immediately when the initial `limit=60` fetch already returned the tail or reached the start.
    func backfillInitialHistory(
        _ bot: Bot,
        in connection: UUID,
        targetVisibleCount: Int = MobileStore.initialVisibleMessageTarget,
        maxPages: Int = MobileStore.initialBackfillMaxPages
    ) async {
        guard connection == connectionID, !Task.isCancelled,
              let initial = chats[bot.id], initial.loaded, let session = initial.session else { return }
        guard backfilledSessions[bot.id] != session else { return }
        backfilledSessions[bot.id] = session
        guard initial.before != nil, initial.lines.count < targetVisibleCount else { return }

        var pagesFetched = 0
        while pagesFetched < maxPages, !Task.isCancelled, connection == connectionID {
            guard let current = chats[bot.id],
                  current.session == session,
                  let cursorBefore = current.before,
                  current.lines.count < targetVisibleCount,
                  current.loadingOlder == nil else { break }
            await loadOlder(bot, in: connection)
            pagesFetched += 1
            if chats[bot.id]?.before == cursorBefore {
                break
            }
        }
    }

    /// Reconciles the open chat's session identity without stalling first paint.
    func refreshChatIdentity(_ bot: Bot, in connection: UUID, allowProfilesFallback: Bool = true) async {
        guard let api = api(for: connection), let previous = chats[bot.id], previous.loaded || previous.session != nil else { return }
        let read = UUID()
        identityReads[bot.id] = read
        do {
            let session = try await resolveSession(
                bot,
                api: api,
                connection: connection,
                allowProfilesFallback: allowProfilesFallback
            )
            guard !Task.isCancelled, identityReads[bot.id] == read, var chat = chats[bot.id],
                  chat.session == previous.session else { return }
            // When profiles fallback is skipped and no live/latest session was reported, keep the known session.
            guard let resolved = session ?? (allowProfilesFallback ? nil : previous.session),
                  chat.session != resolved else {
                if allowProfilesFallback, session == nil, chat.session != nil {
                    chatReads[bot.id] = nil
                    noticeReads[bot.id] = nil
                    backfilledSessions.removeValue(forKey: bot.id)
                    chatSessionGeneration[bot.id, default: 0] &+= 1
                    chat.botName = bot.name
                    chat.select(nil)
                    chat.loaded = true
                    chat.clearStopProblem()
                    chat.problem = nil
                    chats[bot.id] = chat
                    syncChatListState()
                    save(chat, for: bot.id, immediately: false)
                    saveHistoryCache(chat, for: bot.id)
                }
                return
            }
            chatReads[bot.id] = nil
            noticeReads[bot.id] = nil
            backfilledSessions.removeValue(forKey: bot.id)
            chatSessionGeneration[bot.id, default: 0] &+= 1
            chat.botName = bot.name
            chat.select(resolved)
            chat.loaded = false
            chat.clearStopProblem()
            chat.problem = nil
            chats[bot.id] = chat
            syncChatListState()
            save(chat, for: bot.id, immediately: false)
            saveHistoryCache(chat, for: bot.id)
            await loadChat(bot, in: connection)
        } catch { /* Continue reading the last known session. */ }
    }

    func loadNotices(_ bot: Bot, in connection: UUID) async {
        guard let api = api(for: connection), chats[bot.id]?.loaded == true else { return }
        let read = UUID()
        noticeReads[bot.id] = read
        let afterCursor = chats[bot.id]?.lastNoticeID.map(Int64.init)
        guard let feed = try? await api.botHistory(bot: bot.id, after: afterCursor, limit: Self.initialNoticeLimit, compact: true),
              !Task.isCancelled, noticeReads[bot.id] == read, var chat = chats[bot.id] else { return }
        chat.botName = bot.name
        chat.applyNotices(feed.items, cards: feed.cards, botID: bot.id)
        if let newest = feed.items.map(\.id).max() {
            chat.lastNoticeID = max(chat.lastNoticeID ?? 0, newest)
            chat.readTarget = max(chat.readTarget ?? 0, newest)
        }
        if chats[bot.id] != chat {
            chats[bot.id] = chat
            syncChatListState()
            saveHistoryCache(chat, for: bot.id)
        }
    }

    var outstandingReceipts: [String: [Chat.Outgoing]] {
        chats.compactMapValues { chat in
            let items = chat.outbox.filter(\.tracksReceipt)
            return items.isEmpty ? nil : items
        }
    }

    /// True when the latest known workspace snapshot proves this receipt's session can no longer advance
    /// (the workspace core changed or the session's agent is no longer live).
    nonisolated static func isSessionDead(_ session: SessionRef, in workspace: Workspace?) -> Bool {
        guard let workspace else { return false }
        if workspace.core != session.core { return true }
        return !workspace.agents.contains {
            $0.state == "live" && $0.address == session.address && $0.createdMs == session.createdMs
        }
    }

    private nonisolated static func isTerminalReceiptState(_ state: String) -> Bool {
        state == "sent" || state == "not_sent"
    }

    func cancelQueuedMessage(_ item: Chat.Outgoing, for bot: Bot, in connection: UUID) async {
        guard let api = api(for: connection), item.session == SessionRef(core: "", address: bot.id, createdMs: 0),
              let task = item.taskID, item.delivery == .queued, chats[bot.id]?.outbox.contains(item) == true else { return }
        do {
            struct Cancellation: Decodable { let cancelled: Bool }
            let result: Cancellation = try await api.post("/api/bots/\(WorkspaceAPI.segment(bot.id))/messages/\(task)/cancel",
                                                          json: [String: String]())
            guard connectionID == connection else { return }
            if !result.cancelled { chats[bot.id]?.problem = "The workspace could no longer cancel this message." }
            await refreshReceipt(item, for: bot.id, in: connection)
        } catch {
            if connectionID == connection { chats[bot.id]?.problem = error.localizedDescription }
        }
    }

    func trackReceipts(in connection: UUID) async {
        guard connection == connectionID else { return }
        await withTaskGroup(of: Void.self) { group in
            for (botID, items) in outstandingReceipts {
                for item in items {
                    group.addTask {
                        while !Task.isCancelled {
                            let keepTracking = await self.refreshReceipt(item, for: botID, in: connection)
                            if !keepTracking { break }
                            try? await Task.sleep(for: .seconds(4))
                        }
                    }
                }
            }
        }
    }

    /// The exclusive before cursor fetches the page ending at the receipt, even
    /// after the task has left the latest page or the bot has switched sessions.
    /// Returns `true` when polling should continue, `false` when the receipt settled, was cleared, or is no longer tracked.
    @discardableResult
    func refreshReceipt(_ item: Chat.Outgoing, for botID: String, in connection: UUID) async -> Bool {
        // The polling task may still hold the pre-recovery copy after a pending or failed status read.
        guard !Task.isCancelled, let api = api(for: connection), let journal,
              var item = chats[botID]?.outbox.first(where: { $0.id == item.id && $0.tracksReceipt }),
              let session = item.session else { return false }
        if session.core.isEmpty, session.address == botID, item.taskID == nil {
            let path = "/api/bots/\(WorkspaceAPI.segment(botID))/messages/by-client/\(WorkspaceAPI.segment(item.id))"
            guard let receipt: MessageReceipt = try? await api.get(path), let task = receipt.taskId, task > 0 else { return true }
            guard connection == connectionID, self.journal === journal, var chat = chats[botID],
                  let index = chat.outbox.firstIndex(where: { $0.id == item.id && $0.needsReview }) else { return false }
            chat.outbox[index].taskID = task
            chat.outbox[index].delivery = .queued
            item = chat.outbox[index]
            chat.clearAcknowledgedDraft(item)
            chat.rebuild()
            chats[botID] = chat
            syncChatListState()
            save(chat, for: botID)
            // Admission only identifies the task. It may have settled while we were offline.
        }
        guard let id = item.taskID, id > 0 else { return false }
        if session.core.isEmpty && session.createdMs == 0 && session.address == botID {
            guard let row: HistoryPage.Item = try? await api.get("/api/bots/\(WorkspaceAPI.segment(botID))/messages/\(id)") else { return true }
            guard connection == connectionID, self.journal === journal, var chat = chats[botID],
                  chat.settle(item, with: row) else { return false }
            if chats[botID] != chat {
                chats[botID] = chat
                syncChatListState()
                save(chat, for: botID, immediately: Self.isTerminalReceiptState(row.state))
            }
            return !Self.isTerminalReceiptState(row.state)
        }
        let beforeCursor = id == Int.max ? nil : id + 1
        guard let page = try? await api.history(session, before: beforeCursor) else { return true }
        var row = page.items.first(where: { $0.id == id && $0.kind == "task" })

        // If the receipt is still waiting (missing or non-terminal) and the workspace snapshot proves
        // its core or session is dead, perform one final history check before clearing the stale receipt.
        let stillWaiting = row.map { !Self.isTerminalReceiptState($0.state) } ?? true
        if stillWaiting, connection == connectionID, self.journal === journal, Self.isSessionDead(session, in: workspace) {
            guard !Task.isCancelled else { return false }
            guard let finalPage = try? await api.history(session, before: beforeCursor) else { return true }
            guard connection == connectionID, self.journal === journal, !Task.isCancelled else { return false }
            let finalRow = finalPage.items.first(where: { $0.id == id && $0.kind == "task" })
            if let finalRow, Self.isTerminalReceiptState(finalRow.state) {
                row = finalRow
            } else {
                if var chat = chats[botID], chat.clearStaleReceipt(item) {
                    chats[botID] = chat
                    syncChatListState()
                    save(chat, for: botID, immediately: false)
                }
                return false
            }
        }

        guard let row else { return true }
        let terminal = Self.isTerminalReceiptState(row.state)
        // Once the view's epoch ends, only a terminal receipt can improve its journal.
        if connection != connectionID && !terminal { return false }
        if self.journal === journal {
            guard !Task.isCancelled || connection != connectionID, var chat = chats[botID], chat.settle(item, with: row) else { return false }
            if chats[botID] != chat {
                chats[botID] = chat
                syncChatListState()
                save(chat, for: botID, immediately: false)
            }
            return !terminal && chat.outbox.contains(where: { $0.id == item.id && $0.tracksReceipt })
        } else if var chat = journal.saved[botID]?.restored(interrupted: false), chat.settle(item, with: row) {
            try? journal.save(chat, for: botID, immediately: false)
            return false
        }
        return false
    }

    func allowAnotherSend(_ id: String, for bot: Bot, in connection: UUID) {
        guard connection == connectionID, var chat = chats[bot.id], let i = chat.outbox.firstIndex(where: { $0.id == id }),
              chat.outbox[i].needsReview else { return }
        chat.outbox[i].reviewed = true
        if let lineID = chat.outbox[i].choiceLineID {
            chat.choiceSubmissions.removeValue(forKey: lineID)
            chat.choiceErrors.removeValue(forKey: lineID)
        }
        if chat.draft.isEmpty && chat.draftAttachments.isEmpty {
            chat.draft = chat.outbox[i].text
            chat.draftAttachments = chat.outbox[i].attachments
            chat.draftRevision += 1
        }
        chat.rebuild()
        chats[bot.id] = chat
        syncChatListState()
        save(chat, for: bot.id, immediately: false)
    }

    func hasConfirmedSendFailure(for bot: Bot, in connection: UUID) -> Bool {
        connection == connectionID && chats[bot.id]?.hasConfirmedSendFailure == true
    }

    func dismissSendFailure(_ id: String, for bot: Bot, in connection: UUID) {
        guard connection == connectionID, var chat = chats[bot.id], chat.dismissSendFailure(id) else { return }
        chats[bot.id] = chat
        syncChatListState()
        save(chat, for: bot.id, immediately: false)
    }

    /// Runs in the visible chat's task. Leaving it or advancing its target cancels
    /// the request/backoff. A slow receipt never holds the next transcript refresh.
    func acknowledgeWhileOpen(_ bot: Bot, through target: Int, in connection: UUID) async {
        guard let api = api(for: connection) else { return }
        while !Task.isCancelled, connectionID == connection, let chat = chats[bot.id],
              chat.readTarget == target, target > max(chat.acknowledgedThrough, bot.readThrough) {
            do {
                try await api.markRead(bot: bot.id, through: target)
                guard !Task.isCancelled, connectionID == connection else { return }
                if let previous = chats[bot.id]?.acknowledgedThrough {
                    chats[bot.id]?.acknowledgedThrough = max(previous, target)
                }
                return
            } catch {
                // The server applies max(read_through, target), including if a lost
                // response already advanced it. Retrying this receipt is idempotent.
                do { try await Task.sleep(for: .seconds(4)) } catch { return }
            }
        }
    }

    /// The history line to mark read through: the newest line, never behind what the server already has.
    nonisolated static func readMark(newest: Int?, of bot: Bot) -> Int { max(newest ?? bot.readThrough, bot.readThrough) }

    /// Marks the bot's conversation read up to its newest line, without opening it.
    func markRead(_ bot: Bot, in connection: UUID) async {
        do { try await sendRead(bot, in: connection) } catch {
            if connection == connectionID { problem = error.localizedDescription }
        }
    }

    /// Every unread bot; one problem line names the bots that could not be marked.
    func markAllRead(in connection: UUID) async {
        var failed: [String] = []
        var reason: String?
        for bot in bots where bot.unread > 0 {
            do { try await sendRead(bot, in: connection) } catch {
                failed.append(bot.name)
                reason = reason ?? error.localizedDescription
            }
        }
        if connection == connectionID, let reason { problem = Self.markAllProblem(failed: failed, reason: reason) }
    }

    nonisolated static func markAllProblem(failed: [String], reason: String) -> String {
        "Couldn’t mark \(failed.joined(separator: ", ")) as read: \(reason)"
    }

    private func sendRead(_ bot: Bot, in connection: UUID) async throws {
        guard let api = api(for: connection), bot.unread > 0 else { return }
        let newest = try await api.botHistory(bot: bot.id, limit: 1).items.last?.id
        guard connection == connectionID else { return }
        try await api.markRead(bot: bot.id, through: Self.readMark(newest: newest, of: bot))
        if connection == connectionID, let index = bots.firstIndex(where: { $0.id == bot.id }), bots[index].unread != 0 {
            bots[index].unread = 0
            rebuildListSnapshot()
        }
    }

    func loadOlder(_ bot: Bot, in connection: UUID) async {
        guard let api = api(for: connection), let chat = chats[bot.id], let session = chat.session, let cursor = chat.before,
              chat.loadingOlder == nil else { return }
        let requestID = UUID()
        chats[bot.id]?.loadingOlder = requestID
        func current() -> Bool {
            connection == connectionID && chats[bot.id]?.session == session && chats[bot.id]?.loadingOlder == requestID
        }
        defer { if current() { chats[bot.id]?.loadingOlder = nil } }
        do {
            let page = try await api.history(session, before: cursor)
            guard current(), !Task.isCancelled, var updated = chats[bot.id] else { return }
            updated.botName = bot.name
            updated.apply(page, before: cursor)
            updated.lastOlderPage = requestID
            chats[bot.id] = updated
            syncChatListState()
            save(updated, for: bot.id, immediately: false)
            saveHistoryCache(updated, for: bot.id)
        } catch is CancellationError {
            return
        } catch {
            if current(), !Task.isCancelled { chats[bot.id]?.problem = error.localizedDescription }
        }
    }

    // MARK: Voice Messages

    /// Undelivered recordings stay with the server they were made for, like the drafts in its journal.
    private var voiceRecordingsDirectory: URL {
        let pairing = journal?.file.deletingPathExtension().lastPathComponent ?? "unpaired"
        return voiceRecordingsRoot.appendingPathComponent(pairing, isDirectory: true)
    }

    func voiceController(for botID: String, in connection: UUID) -> VoiceMessageController {
        guard connection == connectionID else {
            return VoiceMessageController(
                recorder: voiceRecorderFactory(),
                recordingsDirectory: VoiceMessageController.directory(forBotID: botID, root: voiceRecordingsDirectory)
            )
        }
        if let existing = voiceControllers[botID] {
            return existing
        }
        let created = VoiceMessageController(
            recorder: voiceRecorderFactory(),
            recordingsDirectory: VoiceMessageController.directory(forBotID: botID, root: voiceRecordingsDirectory)
        )
        voiceControllers[botID] = created
        return created
    }

    func stopOtherActiveVoiceRecordings(except botID: String) {
        for (id, controller) in voiceControllers where id != botID && controller.phase.isRecording {
            controller.handleUnexpectedStop(notice: L10n.tr("Voice recording stopped when you started recording in another chat."))
        }
    }

    func handleAppDidBackgroundVoice() {
        for controller in voiceControllers.values {
            controller.handleAppDidBackground()
        }
    }

    private func recoverLeftoverVoiceRecordings() {
        let recovered = VoiceMessageController.scanLeftoverRecordings(in: voiceRecordingsDirectory)
        for (botID, url) in recovered {
            let controller = voiceController(for: botID, in: connectionID)
            controller.recoverLeftoverRecording(audioURL: url)
        }
    }

    /// Submits a transcribed voice message on its own without merging or clearing the chat's
    /// typed draft or pending photos. Returns `true` only when accepted into the held burst or outbox.
    @discardableResult
    func submitVoiceTranscript(_ text: String, to bot: Bot, in connection: UUID) -> Bool {
        let trimmed = text.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else { return false }
        if workspace?.botMessageQueue != true, workspace != nil || bots.isEmpty, burstQuiet > .zero {
            return holdBurst(trimmed, attachments: [], to: bot, in: connection, clearMatchingDraft: false)
        }
        return dispatchImmediate(trimmed, attachments: [], to: bot, in: connection, clearMatchingDraft: false) != nil
    }

    // MARK: Sending

    func setDraft(_ draft: String, attachments: [TaskAttachment]? = nil, for bot: Bot, in connection: UUID, immediately: Bool = true) {
        guard connection == connectionID else { return }
        var chat = chats[bot.id] ?? Chat()
        let attachmentsUnchanged = attachments == nil || chat.draftAttachments == attachments
        if chat.draft == draft && attachmentsUnchanged && chat.draftRevision > 0 && !immediately { return }
        chat.draft = draft
        if let attachments { chat.draftAttachments = attachments }
        chat.draftRevision += 1
        chats[bot.id] = chat
        save(chat, for: bot.id, immediately: immediately)
    }

    func setDraftAttachments(_ attachments: [TaskAttachment], for bot: Bot, in connection: UUID, immediately: Bool = false) {
        guard connection == connectionID else { return }
        var chat = chats[bot.id] ?? Chat()
        if chat.draftAttachments == attachments && chat.draftRevision > 0 && !immediately { return }
        chat.draftAttachments = attachments
        chat.draftRevision += 1
        chats[bot.id] = chat
        save(chat, for: bot.id, immediately: immediately)
    }

    /// Keep a copy and register the write synchronously in tap order. The next draft may be
    /// edited while this one is in flight. Only the matching acknowledged draft is cleared.
    @discardableResult
    func submit(_ text: String, attachments: [TaskAttachment] = [], to bot: Bot, in connection: UUID) -> Task<Void, Never>? {
        if workspace?.botMessageQueue != true, workspace != nil || bots.isEmpty, burstQuiet > .zero {
            holdBurst(text, attachments: attachments, to: bot, in: connection)
            return nil
        }
        return dispatchImmediate(text, attachments: attachments, to: bot, in: connection)
    }

    @discardableResult
    private func holdBurst(
        _ text: String,
        attachments: [TaskAttachment] = [],
        to bot: Bot,
        in connection: UUID,
        clearMatchingDraft: Bool = true
    ) -> Bool {
        guard api(for: connection) != nil else { return false }
        retryChatStorage(in: connection)
        var chat = chats[bot.id] ?? Chat()
        guard journal != nil, chat.canSend(text, attachments: attachments) else { return false }
        chat.clearStopProblem()
        chats[bot.id] = chat
        if var existing = heldBursts[bot.id], existing.connectionID == connection {
            let combinedAttachments = existing.attachments + attachments
            if (try? TaskAttachment.validate(combinedAttachments)) == nil {
                flushHeldBurst(for: bot.id)
                heldBurstTimers.removeValue(forKey: bot.id)?.cancel()
                heldBursts[bot.id] = HeldBurst(
                    id: UUID(),
                    bot: bot,
                    botID: bot.id,
                    connectionID: connection,
                    lines: text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty ? [] : [text],
                    attachments: attachments,
                    isComposingFollowUp: false,
                    createdAt: .now
                )
            } else {
                if !text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
                    existing.lines.append(text)
                }
                existing.attachments = combinedAttachments
                existing.isComposingFollowUp = false
                heldBursts[bot.id] = existing
            }
        } else {
            heldBurstTimers.removeValue(forKey: bot.id)?.cancel()
            heldBursts[bot.id] = HeldBurst(
                id: UUID(),
                bot: bot,
                botID: bot.id,
                connectionID: connection,
                lines: text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty ? [] : [text],
                attachments: attachments,
                isComposingFollowUp: false,
                createdAt: .now
            )
        }
        if clearMatchingDraft && chat.draft == text && chat.draftAttachments == attachments {
            chat.draft = ""
            chat.draftAttachments = []
            chat.draftRevision += 1
            chats[bot.id] = chat
            save(chat, for: bot.id, immediately: false)
        }
        scheduleHeldBurstTimer(for: bot.id, delay: burstQuiet)
        syncChatListState()
        return true
    }

    private func scheduleHeldBurstTimer(for botID: String, delay: Duration) {
        heldBurstTimers.removeValue(forKey: botID)?.cancel()
        guard let burst = heldBursts[botID] else { return }
        let burstID = burst.id
        heldBurstTimers[botID] = Task { [weak self] in
            do {
                try await Task.sleep(for: delay)
            } catch {
                return
            }
            guard let self, !Task.isCancelled else { return }
            guard self.heldBursts[botID]?.id == burstID else { return }
            self.flushHeldBurst(for: botID)
        }
    }

    func noteComposerTyping(for botID: String, hasDraft: Bool) {
        guard var burst = heldBursts[botID], burst.connectionID == connectionID else { return }
        if hasDraft {
            burst.isComposingFollowUp = true
            heldBursts[botID] = burst
            let delay = burstQuiet > .zero ? max(burstTypingQuiet, burstQuiet) : burstTypingQuiet
            scheduleHeldBurstTimer(for: botID, delay: delay)
        } else if burst.isComposingFollowUp {
            burst.isComposingFollowUp = false
            heldBursts[botID] = burst
            scheduleHeldBurstTimer(for: botID, delay: burstQuiet)
        }
    }

    private func restoreHeldBurstToDraft(_ merged: String, attachments: [TaskAttachment] = [], for botID: String) {
        guard !merged.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty || !attachments.isEmpty else { return }
        var chat = chats[botID] ?? Chat()
        if !merged.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
            let existing = chat.draft
            let combined = existing.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
                ? merged
                : merged + "\n" + existing
            chat.draft = combined
        }
        if !attachments.isEmpty {
            chat.draftAttachments = attachments + chat.draftAttachments
        }
        chat.draftRevision += 1
        chats[botID] = chat
        save(chat, for: botID, immediately: false)
    }

    func rotateConnectionIDForTesting() {
        connectionID = UUID()
    }

    @discardableResult
    func flushHeldBurst(for botID: String) -> Task<Void, Never>? {
        heldBurstTimers.removeValue(forKey: botID)?.cancel()
        guard let burst = heldBursts.removeValue(forKey: botID) else { return nil }
        let merged = burst.mergedText
        guard !merged.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty || !burst.attachments.isEmpty else {
            syncChatListState()
            return nil
        }
        guard burst.connectionID == connectionID else {
            restoreHeldBurstToDraft(merged, attachments: burst.attachments, for: botID)
            syncChatListState()
            return nil
        }
        guard let write = dispatchImmediate(merged, attachments: burst.attachments, to: burst.bot, in: burst.connectionID) else {
            restoreHeldBurstToDraft(merged, attachments: burst.attachments, for: botID)
            syncChatListState()
            return nil
        }
        return write
    }

    func flushAllHeldBursts() {
        for botID in Array(heldBursts.keys) {
            flushHeldBurst(for: botID)
        }
    }

    @discardableResult
    func cancelHeldBurst(for botID: String) -> String? {
        cancelHeldBurstWithAttachments(for: botID)?.text
    }

    @discardableResult
    func cancelHeldBurstWithAttachments(for botID: String) -> (text: String, attachments: [TaskAttachment])? {
        heldBurstTimers.removeValue(forKey: botID)?.cancel()
        guard let burst = heldBursts.removeValue(forKey: botID) else { return nil }
        syncChatListState()
        return (burst.mergedText, burst.attachments)
    }

    @discardableResult
    private func dispatchImmediate(_ text: String, attachments: [TaskAttachment] = [], to bot: Bot, in connection: UUID,
                                   choiceLineID: String? = nil, clearMatchingDraft: Bool = true) -> Task<Void, Never>? {
        guard let api = api(for: connection) else { return nil }
        let message = text
        retryChatStorage(in: connection)
        var chat = chats[bot.id] ?? Chat()
        guard let journal, chat.canSend(message, attachments: attachments) else { return nil }
        chat.clearStopProblem()
        var clearedDraft = false
        if clearMatchingDraft && choiceLineID == nil && chat.draft == message && chat.draftAttachments == attachments {
            chat.draft = ""
            chat.draftAttachments = []
            chat.draftRevision += 1
            clearedDraft = true
        }
        let item = Chat.Outgoing(id: "local" + UUID().uuidString, text: message, attachments: attachments,
                                 atMs: Int64(Date.now.timeIntervalSince1970 * 1000), draftRevision: chat.draftRevision,
                                 choiceLineID: choiceLineID, clearedDraft: clearedDraft)
        if let choiceLineID {
            let option = chat.choiceSubmissions[choiceLineID]?.option ?? Transcript.splitAnswerQuote(message)?.body ?? message
            chat.choiceSubmissions[choiceLineID] = Chat.ChoiceSubmission(option: option, phase: .submitting, outboxID: item.id, error: nil)
            chat.choiceErrors.removeValue(forKey: choiceLineID)
        }
        chat.outbox.append(item)
        chat.rebuild()
        chats[bot.id] = chat
        guard save(chat, for: bot.id) else {
            chat.outbox[chat.outbox.count - 1].delivery = .failed("The iPhone could not save this send.")
            chat.restoreDraftIfUnchanged(for: item.id)
            chat.rebuild()
            chats[bot.id] = chat
            syncChatListState()
            save(chat, for: bot.id)
            return nil
        }
        syncChatListState()
        let previous = writes[bot.id]
        let write = Task {
            await previous?.value
            guard connectionID == connection else { return }
            let receipt: SendResult
            do {
                receipt = try await deliver(message, attachments: attachments, to: bot, api: api, connection: connection, item: item)
            } catch {
                // All fallible reads and local validation precede the POST. Write errors
                // are classified at the POST itself, where a lost response is ambiguous.
                receipt = SendResult(delivery: .failed(error.localizedDescription))
            }
            let active = self.journal === journal
            guard var latest = active ? chats[bot.id] : journal.saved[bot.id]?.restored(interrupted: false),
                  let index = latest.outbox.firstIndex(where: { $0.id == item.id }) else { return }
            latest.lastCompletedWrite = item.id
            latest.outbox[index].session = receipt.session
            latest.outbox[index].taskID = receipt.taskID
            latest.outbox[index].delivery = receipt.delivery
            latest.outbox[index].baseline = receipt.baseline
            if receipt.delivery == .accepted || (receipt.delivery == .queued && receipt.taskID != nil) {
                latest.clearAcknowledgedDraft(latest.outbox[index])
            } else {
                latest.restoreDraftIfUnchanged(for: item.id)
            }
            latest.rebuild()
            if active {
                chats[bot.id] = latest
                syncChatListState()
                save(latest, for: bot.id, immediately: false)
                if connection == connectionID && !latest.sending { writes[bot.id] = nil }
            } else {
                // A response can arrive after switching accounts. Keep it with its original pairing.
                try? journal.save(latest, for: bot.id, immediately: false)
            }
        }
        writes[bot.id] = write
        return write
    }

    func send(_ text: String, attachments: [TaskAttachment] = [], to bot: Bot, in connection: UUID) async {
        guard let write = submit(text, attachments: attachments, to: bot, in: connection) else { return }
        await write.value
        if connectionID == connection { await loadChat(bot, in: connection) }
    }

    private func writeFailure(_ error: Error, session: SessionRef? = nil) -> SendResult {
        switch error as? WorkspaceAPI.Failure {
        case .notSent(_, let id):
            return SendResult(session: session, taskID: id, delivery: .failed(error.localizedDescription))
        case .unconfirmed(_, let id):
            return SendResult(session: session, taskID: id, delivery: .uncertain(error.localizedDescription))
        case .unauthorized, .forbidden:
            return SendResult(session: session, delivery: .failed(error.localizedDescription))
        default:
            return SendResult(session: session, delivery: .uncertain(error.localizedDescription))
        }
    }

    /// Whether a failed steer goes to the bot's queue instead. After a lost or unclear answer only a server that
    /// knows both as one message (`oneMessage`) makes that safe; an older one could deliver it twice.
    private nonisolated static func shouldFallbackFromSteer(_ error: Error, oneMessage: Bool) -> Bool {
        switch error as? WorkspaceAPI.Failure {
        case .http(404, _), .http(408, _), .http(409, _), .http(429, _), .notSent:
            return true
        case .http(let code, _):
            return code >= 500 && oneMessage
        // `.unreachable` also stands for every transport error without a case of its own.
        case .timedOut, .connectionLost, .unreachable, .unconfirmed, .undecodable:
            return oneMessage
        default:
            return false
        }
    }

    private func deliver(_ text: String, attachments: [TaskAttachment] = [], to bot: Bot, api: WorkspaceAPI, connection: UUID, item: Chat.Outgoing) async throws -> SendResult {
        // Keep the queued state throughout preflight. Cross this durable boundary immediately before the POST.
        func beginPost(session: SessionRef?, baseline: Int?) throws {
            guard connectionID == connection, !Task.isCancelled, var chat = chats[bot.id],
                  let index = chat.outbox.firstIndex(where: { $0.id == item.id }) else { throw CancellationError() }
            chat.outbox[index].session = session
            chat.outbox[index].baseline = baseline
            chat.outbox[index].delivery = .sending
            chat.rebuild()
            guard save(chat, for: bot.id) else { throw CocoaError(.fileWriteUnknown) }
            chats[bot.id] = chat
        }
        guard connectionID == connection, !Task.isCancelled,
              chats[bot.id]?.outbox.contains(where: { $0.id == item.id }) == true else { throw CancellationError() }
        try TaskAttachment.validate(attachments)
        // The directory can publish a chat before the first workspace refresh completes.
        // Discover the capability before entering any legacy readiness wait.
        let roster: Workspace
        if let cached = workspace, cached.botMessageQueue == true { roster = cached }
        else { roster = try await api.workspace() }
        guard connection == connectionID else { throw CancellationError() }
        // Default mid-turn sends to Steer when the bot has a live working agent and the server advertises steering.
        if item.choiceLineID == nil,
           roster.currentTurnSteer == true,
           let agent = Self.liveAgent(of: bot, in: roster),
           agent.isSteerableWorking,
           attachments.isEmpty || roster.attachments == true {
            let steerSession = SessionRef(core: roster.core, address: agent.address, createdMs: agent.createdMs)
            try beginPost(session: steerSession, baseline: nil)
            do {
                let receipt = try await api.steer(agent, core: roster.core, text: text, files: attachments, clientID: item.id)
                return SendResult(session: steerSession, taskID: receipt.taskId, delivery: receipt.delivery)
            } catch where Self.shouldFallbackFromSteer(error, oneMessage: roster.botMessageQueue == true && roster.steerQueueFallback == true) {
                // The turn ended, or the server was busy or did not answer: fall back transparently to enqueue/send
                // with the exact same `item.id` so messages are never lost or duplicated.
            } catch {
                return writeFailure(error, session: steerSession)
            }
        }
        if roster.botMessageQueue == true {
            // A bot receipt follows the task even if its launch changes before dispatch.
            let scope = SessionRef(core: "", address: bot.id, createdMs: 0)
            try beginPost(session: scope, baseline: nil)
            do {
                let receipt = try await api.enqueue(bot, id: item.id, text: text, files: attachments)
                guard let id = receipt.taskId else {
                    return SendResult(session: scope, delivery: .uncertain("The workspace did not return a task ID."))
                }
                return SendResult(session: scope, taskID: id, delivery: .queued)
            } catch { return writeFailure(error, session: scope) }
        }
        var workspace = roster
        if let agent = Self.liveAgent(of: bot, in: workspace) {
            // Wait for the turn it is on, like the Mac app: typing into a working agent would cut into it.
            var agent = agent
            for _ in 0..<45 where agent.status?.state == "working" {
                try await Task.sleep(for: .seconds(2))
                guard connection == connectionID, !Task.isCancelled,
                      chats[bot.id]?.outbox.contains(where: { $0.id == item.id }) == true else { throw CancellationError() }
                workspace = try await api.workspace().withoutReadings
                guard connection == connectionID else { throw CancellationError() }
                guard let now = Self.liveAgent(of: bot, in: workspace) else { break }
                agent = now
            }
            if agent.status?.state == "blocked" {
                throw WorkspaceAPI.Failure.http(409, agent.hasTerminal
                    ? "\(bot.name) is waiting at a question in its terminal. Answer it on the Mac or in the browser workspace first."
                    : "\(bot.name) is waiting for a decision. Its session has no terminal: answer it under Approvals first.")
            }
            if agent.status?.state == "working" {
                throw WorkspaceAPI.Failure.http(409, "\(bot.name) is still working on its last turn. Try again when it has answered.")
            }
            if Self.liveAgent(of: bot, in: workspace) != nil {
                guard connectionID == connection else { throw CancellationError() }
                let session = SessionRef(core: workspace.core, address: agent.address, createdMs: agent.createdMs)
                // Only this preflight describes the intended session immediately before this POST.
                // A failed read leaves legacy receipts without a text-matching baseline.
                let baseline = (try? await api.history(session)).map { $0.items.last?.id ?? 0 }
                guard connectionID == connection else { throw CancellationError() }
                try beginPost(session: session, baseline: baseline)
                do {
                    let receipt = try await api.message(agent, core: workspace.core, text: text, files: attachments)
                    let delivery: MessageDelivery = receipt.taskId == nil && baseline == nil && receipt.delivery == .accepted
                        ? .uncertain("The server did not identify this task and its prior history was unavailable.")
                        : receipt.delivery
                    return SendResult(session: session, taskID: receipt.taskId, baseline: baseline, delivery: delivery)
                } catch { return writeFailure(error, session: session) }
            }
        }
        let profiles = try await api.profiles()
        let body = try JSONSerialization.data(withJSONObject: try Self.launchBody(for: bot, text: text, workspace: workspace, profiles: profiles, hasAttachments: !attachments.isEmpty))
        guard connectionID == connection else { throw CancellationError() }
        try beginPost(session: nil, baseline: nil)
        do {
            let launched = try await api.launch(body, files: attachments)
            let session = SessionRef(core: launched.core ?? workspace.core, address: launched.address, createdMs: launched.createdMs)
            return SendResult(session: session, taskID: launched.taskId, baseline: 0, delivery: launched.delivery)
        } catch { return writeFailure(error) }
    }

    /// What starts a bot's agent with the person's message, the way the Mac app starts it.
    nonisolated static func launchBody(for bot: Bot, text: String, workspace: Workspace, profiles: [Profile], hasAttachments: Bool = false) throws -> [String: Any] {
        let usable = workspace.templates.filter { $0.error == nil }
        // Like the Mac app: a bot's own template, never another one, so its work stays on its program and account.
        let chosen = bot.template.isEmpty ? usable.first : usable.first(where: { $0.name == bot.template })
        guard let template = chosen else {
            throw WorkspaceAPI.Failure.http(409, bot.template.isEmpty
                ? "The server has no agent program set up to start \(bot.name)."
                : "\(bot.name) runs on \(bot.template), which this server can't start right now. Check it in SwarmHub for Mac.")
        }
        let profile = profile(of: bot, in: profiles)
        let effectiveText = text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty && hasAttachments
            ? TaskAttachment.emptyTextFallback
            : text
        var body: [String: Any] = [
            "name": profile?.runtimeName ?? bot.agentName,
            "template": template.name,
            "task": Transcript.firstTask(effectiveText, instructions: bot.instructions),
            "expected_core": workspace.core,
        ]
        if let profile { body["profile_id"] = profile.id }
        if !bot.projects.isEmpty { body["projects"] = bot.projects }
        if bot.id.count == 36, UUID(uuidString: bot.id) != nil { body["workspace_id"] = bot.id.lowercased() }
        if template.modelAgent != nil {
            let own = bot.model.isEmpty || bot.model == "@provider-default" ? nil : bot.model
            if let model = own ?? template.models?.first?.id { body["model_id"] = model }
        }
        return body
    }

    /// Synchronously locks the choice card on first tap and dispatches its reply immediately (bypassing burst hold).
    /// Returns nil if the card is already submitting, answered, closed, or unconfirmed, guaranteeing at-most-once send.
    @discardableResult
    func submitChoice(_ option: String, to choices: ChatLine.Choices, on lineID: String, from bot: Bot, in connection: UUID) -> Task<Void, Never>? {
        guard api(for: connection) != nil else { return nil }
        let trimmedOption = option.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmedOption.isEmpty else { return nil }
        var chat = chats[bot.id] ?? Chat()
        guard chat.choiceState(for: lineID).isInteractive else { return nil }
        chat.choiceErrors.removeValue(forKey: lineID)
        chat.choiceSubmissions[lineID] = Chat.ChoiceSubmission(option: trimmedOption, phase: .submitting)
        chats[bot.id] = chat

        let replyText = Transcript.answer(trimmedOption, to: choices.prompt, from: bot.name)
        guard let write = dispatchImmediate(replyText, to: bot, in: connection, choiceLineID: lineID) else {
            if var rolledBack = chats[bot.id], rolledBack.choiceSubmissions[lineID]?.phase == .submitting {
                rolledBack.choiceSubmissions.removeValue(forKey: lineID)
                if rolledBack.choiceErrors[lineID] == nil {
                    rolledBack.choiceErrors[lineID] = journalProblem ?? "Could not send your answer. Tap to try again."
                }
                chats[bot.id] = rolledBack
            }
            return nil
        }
        return write
    }

    func answer(_ option: String, to choices: ChatLine.Choices, on lineID: String? = nil, from bot: Bot, in connection: UUID) async {
        let cardKey = lineID ?? "choice:" + Transcript.normalizedQuestion(choices.prompt)
        guard let write = submitChoice(option, to: choices, on: cardKey, from: bot, in: connection) else { return }
        await write.value
        if connectionID == connection { await loadChat(bot, in: connection) }
    }

    // MARK: Approvals and missions

    // MARK: Email drafts

    func loadEmailDraft(session: SessionRef, message: Int64, in connection: UUID, force: Bool = false) async {
        guard !Task.isCancelled, let api = api(for: connection) else { return }
        let key = EmailDraftKey(session: session, message: message)
        if !force && (emailDraftLoading.contains(key) || emailDraftSuggestions[key] != nil) { return }
        let generation = (emailDraftLoadGeneration[key] ?? 0) &+ 1
        emailDraftLoadGeneration[key] = generation
        emailDraftLoading.insert(key)
        if force { emailDraftErrors.removeValue(forKey: key) }
        defer {
            if connection == connectionID, emailDraftLoadGeneration[key] == generation {
                emailDraftLoading.remove(key)
            }
        }
        do {
            let suggestion = try await api.emailDraft(session: session, message: message)
            guard !Task.isCancelled, connection == connectionID, emailDraftLoadGeneration[key] == generation else { return }
            emailDraftSuggestions[key] = suggestion
            emailDraftErrors.removeValue(forKey: key)
            syncChatEmailDraftState(session: session, message: message, state: suggestion.state)
        } catch is CancellationError {
            return
        } catch {
            guard !Task.isCancelled, connection == connectionID, emailDraftLoadGeneration[key] == generation else { return }
            emailDraftErrors[key] = error.localizedDescription
        }
    }

    @discardableResult
    func sendEmailDraft(
        session: SessionRef,
        message: Int64,
        revision: Int64,
        accountID: String? = nil,
        to: [String]? = nil,
        subject: String? = nil,
        body: String? = nil,
        action: EmailDraftGmailAction = .send,
        in connection: UUID
    ) async -> Result<EmailDraftSuggestion, Error> {
        guard let api = api(for: connection) else {
            return .failure(WorkspaceAPI.Failure.unreachable("Not connected to the workspace server."))
        }
        let key = EmailDraftKey(session: session, message: message)
        guard emailDraftActing[key] == nil else {
            return .failure(WorkspaceAPI.Failure.http(409, "This email draft is already being processed."))
        }
        emailDraftActing[key] = action == .send ? .sending : .saving
        let shown = emailDraftSuggestions[key]?.draft
            ?? pendingEmailDrafts.first { $0.session == session && $0.message == message }?.payload
        emailDraftErrors.removeValue(forKey: key)
        defer {
            if connection == connectionID {
                emailDraftActing.removeValue(forKey: key)
            }
        }
        do {
            let updated = try await api.sendEmailDraft(
                session: session,
                message: message,
                revision: revision,
                accountID: accountID,
                to: to,
                subject: subject,
                body: body,
                copies: shown?.shownCopies,
                action: action
            )
            guard connection == connectionID else { return .success(updated) }
            invalidateEmailDraftLoads(for: key)
            emailDraftSuggestions[key] = updated
            emailDraftErrors.removeValue(forKey: key)
            reconcilePendingEmailDraft(session: session, message: message, with: updated)
            syncChatEmailDraftState(session: session, message: message, state: updated.state)
            return .success(updated)
        } catch {
            guard connection == connectionID else { return .failure(error) }
            emailDraftErrors[key] = error.localizedDescription
            if case WorkspaceAPI.Failure.http(let status, _) = error, status == 409 || status == 502 {
                if let refreshed = try? await api.emailDraft(session: session, message: message),
                   connection == connectionID {
                    invalidateEmailDraftLoads(for: key)
                    emailDraftSuggestions[key] = refreshed
                    syncChatEmailDraftState(session: session, message: message, state: refreshed.state)
                    reconcilePendingEmailDraft(session: session, message: message, with: refreshed)
                } else if status == 502, action == .send, connection == connectionID {
                    invalidateEmailDraftLoads(for: key)
                    markEmailDraftUncertainLocally(session: session, message: message, revision: revision)
                }
            }
            return .failure(error)
        }
    }

    @discardableResult
    func dismissEmailDraft(
        session: SessionRef,
        message: Int64,
        revision: Int64,
        in connection: UUID
    ) async -> Result<EmailDraftSuggestion, Error> {
        guard let api = api(for: connection) else {
            return .failure(WorkspaceAPI.Failure.unreachable("Not connected to the workspace server."))
        }
        let key = EmailDraftKey(session: session, message: message)
        guard emailDraftActing[key] == nil else {
            return .failure(WorkspaceAPI.Failure.http(409, "This email draft is already being processed."))
        }
        emailDraftActing[key] = .dismissing
        emailDraftErrors.removeValue(forKey: key)
        defer {
            if connection == connectionID {
                emailDraftActing.removeValue(forKey: key)
            }
        }
        do {
            let updated = try await api.dismissEmailDraft(session: session, message: message, revision: revision)
            guard connection == connectionID else { return .success(updated) }
            invalidateEmailDraftLoads(for: key)
            emailDraftSuggestions[key] = updated
            emailDraftErrors.removeValue(forKey: key)
            reconcilePendingEmailDraft(session: session, message: message, with: updated)
            syncChatEmailDraftState(session: session, message: message, state: updated.state)
            return .success(updated)
        } catch {
            guard connection == connectionID else { return .failure(error) }
            emailDraftErrors[key] = error.localizedDescription
            if case WorkspaceAPI.Failure.http(409, _) = error,
               let refreshed = try? await api.emailDraft(session: session, message: message),
               connection == connectionID {
                invalidateEmailDraftLoads(for: key)
                emailDraftSuggestions[key] = refreshed
                syncChatEmailDraftState(session: session, message: message, state: refreshed.state)
                reconcilePendingEmailDraft(session: session, message: message, with: refreshed)
            }
            return .failure(error)
        }
    }

    /// Removes a locally-retained `uncertain` warning card from Approvals after the user checks Gmail Sent.
    func clearUncertainPendingEmailDraft(session: SessionRef, message: Int64) {
        pendingEmailDrafts.removeAll {
            $0.session == session && $0.message == message && $0.draftState == .uncertain
        }
        let key = EmailDraftKey(session: session, message: message)
        if emailDraftSuggestions[key]?.draftState == .uncertain {
            emailDraftErrors.removeValue(forKey: key)
        }
    }

    private func invalidateEmailDraftLoads(for key: EmailDraftKey) {
        emailDraftLoadGeneration[key] = (emailDraftLoadGeneration[key] ?? 0) &+ 1
        emailDraftLoading.remove(key)
    }

    private func reconcilePendingEmailDraft(session: SessionRef, message: Int64, with refreshed: EmailDraftSuggestion) {
        if refreshed.draftState?.isActionable != true && refreshed.draftState != .uncertain {
            pendingEmailDrafts.removeAll { $0.session == session && $0.message == message }
            return
        }
        if let index = pendingEmailDrafts.firstIndex(where: { $0.session == session && $0.message == message }) {
            pendingEmailDrafts[index] = pendingEmailDrafts[index].updating(from: refreshed)
        }
    }

    private func markEmailDraftUncertainLocally(session: SessionRef, message: Int64, revision: Int64) {
        let key = EmailDraftKey(session: session, message: message)
        let uncertain = EmailDraftState.uncertain.rawValue
        if let existing = emailDraftSuggestions[key] {
            emailDraftSuggestions[key] = existing.withState(uncertain)
        } else {
            emailDraftSuggestions[key] = EmailDraftSuggestion(state: uncertain, revision: revision)
        }
        if let index = pendingEmailDrafts.firstIndex(where: { $0.session == session && $0.message == message }) {
            pendingEmailDrafts[index] = pendingEmailDrafts[index].withState(uncertain)
        }
        syncChatEmailDraftState(session: session, message: message, state: uncertain)
    }

    private func mergePendingEmailDrafts(_ incoming: [PendingEmailDraft]) -> [PendingEmailDraft] {
        let incomingKeys = Set(incoming.map { EmailDraftKey(session: $0.session, message: $0.message) })
        let preservedUncertain = pendingEmailDrafts.filter { draft in
            draft.draftState == .uncertain
                && !incomingKeys.contains(EmailDraftKey(session: draft.session, message: draft.message))
        }
        if preservedUncertain.isEmpty { return incoming }
        return preservedUncertain + incoming
    }

    private func syncChatEmailDraftState(session: SessionRef, message: Int64, state: String) {
        let messageInt = Int(message)
        for (botID, existing) in chats where existing.session == session {
            var updated = existing
            updated.updateEmailDraftState(messageID: messageInt, state: state)
            if updated != existing {
                chats[botID] = updated
            }
        }
    }

    func decide(_ approval: Approvals.Pending, _ decision: String, in connection: UUID) async {
        guard let api = api(for: connection) else { return }
        do {
            try await api.decide(approval: approval.id, decision)
            guard connection == connectionID else { return }
            approvals.removeAll { $0.id == approval.id }
            rebuildListSnapshot()
        } catch {
            guard connection == connectionID else { return }
            problem = error.localizedDescription
            if let fresh = try? await api.approvals(), connection == connectionID {
                if approvals != fresh.pending {
                    approvals = fresh.pending
                    rebuildListSnapshot()
                }
            }
        }
    }

    // MARK: Vault

    struct StaleVaultSession: Identifiable, Equatable, Sendable {
        let bot: Bot
        let core: String
        let address: String
        let createdMs: Int64
        let isBusy: Bool
        var id: String { bot.id }
    }

    static func matchesVaultRequest(_ request: VaultRequest, bot: Bot) -> Bool {
        request.bot.caseInsensitiveCompare(bot.name) == .orderedSame
            || request.bot.caseInsensitiveCompare(bot.agentName) == .orderedSame
    }

    func vaultRequests(for bot: Bot) -> [VaultRequest] {
        vaultRequests.filter { Self.matchesVaultRequest($0, bot: bot) }
    }

    func decideVaultRequest(_ request: VaultRequest, decision: VaultDecision, in connection: UUID) async throws {
        guard let api = api(for: connection) else {
            throw WorkspaceAPI.Failure.unreachable("Not connected to a workspace.")
        }
        _ = try await api.vaultDecide(request, decision)
        guard connection == connectionID else { return }
        vaultRequests.removeAll { $0.id == request.id }
        rebuildListSnapshot()
        if let fresh = try? await api.vaultRequests(), connection == connectionID, vaultRequests != fresh {
            vaultRequests = fresh
            rebuildListSnapshot()
        }
    }

    func staleVaultSession(for bot: Bot) -> StaleVaultSession? {
        guard let workspace, !workspace.core.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else {
            return nil
        }
        let index = BotListModel.AgentIndex(workspace: workspace)
        guard let agent = index.liveAgent(of: bot), agent.vaultSessionStale == true else {
            return nil
        }
        let hasLiveHelper = workspace.agents.contains { candidate in
            candidate.state == "live"
                && candidate.parent?.address == agent.address
                && candidate.parent?.createdMs == agent.createdMs
        }
        let busy = hasLiveHelper || !agent.isIdleForVaultRecovery
        return StaleVaultSession(
            bot: bot,
            core: workspace.core,
            address: agent.address,
            createdMs: agent.createdMs,
            isBusy: busy
        )
    }

    func staleVaultSessions() -> [StaleVaultSession] {
        bots.compactMap { staleVaultSession(for: $0) }
    }

    func recoverVaultSession(for bot: Bot, in connection: UUID) async throws {
        guard let api = api(for: connection) else {
            throw WorkspaceAPI.Failure.unreachable("Not connected to a workspace.")
        }
        let freshWorkspace = try await api.workspace(codejobs: false)
        guard connection == connectionID else { return }
        let index = BotListModel.AgentIndex(workspace: freshWorkspace)
        guard let agent = index.liveAgent(of: bot), agent.vaultSessionStale == true else {
            workspaceGeneration &+= 1
            workspace = freshWorkspace
            rebuildListSnapshot()
            return
        }
        let hasLiveHelper = freshWorkspace.agents.contains { candidate in
            candidate.state == "live"
                && candidate.parent?.address == agent.address
                && candidate.parent?.createdMs == agent.createdMs
        }
        guard !hasLiveHelper, agent.isIdleForVaultRecovery else {
            throw WorkspaceAPI.Failure.http(
                409,
                "This bot or its helpers are still busy. Wait for them to finish, then try again."
            )
        }
        try await api.vaultRecoverSession(
            core: freshWorkspace.core,
            botID: bot.id,
            address: agent.address,
            createdMs: agent.createdMs
        )
        guard connection == connectionID else { return }
        if let refreshed = (try? await api.workspace(codejobs: true))?.withoutReadings, connection == connectionID {
            workspaceGeneration &+= 1
            workspace = refreshed
            rebuildListSnapshot()
        }
    }

    func missionPage(_ bot: Bot, in connection: UUID) async -> MissionPage? {
        guard let api = api(for: connection) else { return nil }
        let page = try? await api.mission(bot: bot.id)
        guard connection == connectionID else { return nil }
        if let mission = page?.mission, missions[bot.id] != mission {
            missions[bot.id] = mission
            rebuildListSnapshot()
        }
        return page
    }

    func changeMission(_ bot: Bot, _ action: String, in connection: UUID) async -> String? {
        guard let api = api(for: connection) else { return nil }
        do {
            try await api.changeMission(bot: bot.id, action)
            _ = await missionPage(bot, in: connection)
            return nil
        } catch { return error.localizedDescription }
    }

    // MARK: Todos

    /// What the chat shows above the message field: at most one list.
    func livePlan(of bot: String) -> TurnPlan? {
        livePlans[bot] ?? liveSteps[bot].flatMap { $0.isEmpty ? nil : TurnPlan(steps: $0) }
    }

    private func showLivePlan(_ plan: TurnPlan?, of bot: String) {
        if let plan, plan.isShownLive {
            if livePlans[bot] != plan { livePlans[bot] = plan }
        } else if livePlans[bot] != nil {
            livePlans.removeValue(forKey: bot)
            // The bare steps end in the next event; without this they would show for a moment.
            if liveSteps[bot] != nil { liveSteps.removeValue(forKey: bot) }
        }
    }

    func refreshLiveSteps(for bot: Bot, in connection: UUID) async {
        guard !Task.isCancelled, let api = api(for: connection) else { return }
        guard let session = chats[bot.id]?.session ?? liveSession(of: bot, in: workspace) else {
            showLivePlan(nil, of: bot.id)
            if liveSteps[bot.id] != nil { liveSteps.removeValue(forKey: bot.id) }
            return
        }
        do {
            let preview = try await api.draftPreview(session)
            guard !Task.isCancelled, connection == connectionID else { return }
            showLivePlan(preview.plan, of: bot.id)
            if preview.steps.isEmpty {
                if liveSteps[bot.id] != nil { liveSteps.removeValue(forKey: bot.id) }
            } else if liveSteps[bot.id] != preview.steps {
                liveSteps[bot.id] = preview.steps
            }
        } catch WorkspaceAPI.Failure.http(404, _) {
            guard !Task.isCancelled, connection == connectionID else { return }
            showLivePlan(nil, of: bot.id)
            if liveSteps[bot.id] != nil { liveSteps.removeValue(forKey: bot.id) }
        } catch {
            // Keep last known steps on transient poll failure.
        }
    }

    func refreshFleetTodos(in connection: UUID) async {
        guard !Task.isCancelled, let api = api(for: connection) else { return }
        do {
            let next = try await api.fleetTodos()
            guard !Task.isCancelled, connection == connectionID else { return }
            if fleetTodos != next { fleetTodos = next }
            if fleetTodosProblem != nil { fleetTodosProblem = nil }
        } catch {
            guard !Task.isCancelled, connection == connectionID else { return }
            let message = error.localizedDescription
            if fleetTodosProblem != message { fleetTodosProblem = message }
        }
    }

    func updateTodo(_ todo: FleetBotTodo, status: String, in connection: UUID) async {
        guard let api = api(for: connection) else { return }
        do {
            let envelope = try await api.updateTodo(botID: todo.botID, todoID: todo.id, status: status)
            guard connection == connectionID else { return }
            fleetTodos.applyTodoUpdate(envelope.todo, unblocked: envelope.unblocked ?? [])
            if fleetTodosProblem != nil { fleetTodosProblem = nil }
            await refreshFleetTodos(in: connection)
        } catch {
            guard connection == connectionID else { return }
            fleetTodosProblem = error.localizedDescription
        }
    }

    /// Refreshes `GET /api/fleet/board` while the Message board tab is active (never called while hidden).
    func refreshFleetBoard(in connection: UUID) async {
        guard !Task.isCancelled, let api = api(for: connection) else { return }
        if !fleetBoardLoaded { fleetBoardLoading = true }
        defer {
            if connection == connectionID {
                fleetBoardLoading = false
                // A cancelled request (a quick tab change) has shown nothing yet.
                if !Task.isCancelled { fleetBoardLoaded = true }
            }
        }
        do {
            let next = try await api.fleetBoard()
            guard !Task.isCancelled, connection == connectionID else { return }
            if !fleetBoard.contentEquals(next) || fleetBoard.generatedMs != next.generatedMs {
                fleetBoard = next
            }
            if fleetBoardUnsupported { fleetBoardUnsupported = false }
            if fleetBoardProblem != nil { fleetBoardProblem = nil }
        } catch WorkspaceAPI.Failure.http(404, _) {
            guard !Task.isCancelled, connection == connectionID else { return }
            fleetBoard = FleetBoardSnapshot()
            fleetBoardUnsupported = true
            fleetBoardProblem = nil
        } catch is CancellationError {
            return
        } catch {
            guard !Task.isCancelled, connection == connectionID else { return }
            let message = error.localizedDescription
            if fleetBoardProblem != message { fleetBoardProblem = message }
        }
    }

    /// Fetches `GET /api/fleet/board/{id}` (entry + history timeline) for the tapped board row.
    func fetchFleetBoardEntry(id: Int64, in connection: UUID) async throws -> FleetBoardEntryDetail {
        guard let api = api(for: connection) else {
            throw WorkspaceAPI.Failure.connectionLost
        }
        return try await api.fleetBoardEntry(id: id)
    }

    // MARK: Persistent SSE Streaming

    /// Maintains a persistent SSE stream to `GET /api/bots/events` with exponential backoff,
    /// applying bot directory updates (including immediate `latestSession` rotation), entries,
    /// approvals, and card state changes in real time.
    func runFleetSSE(in connection: UUID) async {
        guard api(for: connection) != nil else { return }
        var backoff = SSEBackoff()
        defer {
            if connection == connectionID, isFleetSSEConnected {
                isFleetSSEConnected = false
            }
        }

        while !Task.isCancelled, let api = api(for: connection) {
            var receivedFrame = false
            do {
                let stream = api.streamBotEvents(after: fleetSSELastEntryID)
                for try await event in stream {
                    guard !Task.isCancelled, connection == connectionID else { return }
                    if !receivedFrame {
                        receivedFrame = true
                        backoff.reset()
                        if !isFleetSSEConnected {
                            isFleetSSEConnected = true
                        }
                    }
                    applyFleetSSEEvent(event, in: connection)
                }
            } catch {
                guard !Task.isCancelled, connection == connectionID else { return }
                if isFleetSSEConnected { isFleetSSEConnected = false }
                switch SSEErrorAction.classify(error) {
                case .stop, .degradeToPolling:
                    return
                case .retry:
                    break
                }
            }

            guard !Task.isCancelled, connection == connectionID else { return }
            if isFleetSSEConnected { isFleetSSEConnected = false }
            let delay = backoff.nextDelay()
            do {
                try await sseSleep(delay)
            } catch {
                return
            }
        }
    }

    private func applyFleetSSEEvent(_ event: BotSSEEvent, in connection: UUID) {
        guard connection == connectionID else { return }
        switch event {
        case .snapshot(let snapshot):
            let orderedBots = Self.ordered(snapshot.bots, main: snapshot.main)
            var okHealth = health
            okHealth.succeeded(at: .now)
            if health != okHealth { health = okHealth }
            directoryFront = front
            if bots != orderedBots { bots = orderedBots }
            if mainBot != snapshot.main { mainBot = snapshot.main }
            if problem != nil { problem = nil }
            if let last = snapshot.last {
                fleetSSELastEntryID = max(fleetSSELastEntryID ?? 0, last)
            }
            if let nextApprovals = snapshot.approvals {
                if approvals != nextApprovals { approvals = nextApprovals }
                if approvalsProblem != nil { approvalsProblem = nil }
            }
            for entry in snapshot.historyItems {
                fleetSSELastEntryID = max(fleetSSELastEntryID ?? 0, Int64(entry.id))
                applyFleetEntry(entry, in: connection)
            }
            if let nextCards = snapshot.cards {
                applyFleetCards(nextCards, in: connection)
            }
            invalidateStaleCachedSessions(in: connection)
            rebuildListSnapshot(now: .now)

        case .bots(let directory):
            let orderedBots = Self.ordered(directory.bots, main: directory.main)
            var okHealth = health
            okHealth.succeeded(at: .now)
            if health != okHealth { health = okHealth }
            directoryFront = front
            if bots != orderedBots { bots = orderedBots }
            if mainBot != directory.main { mainBot = directory.main }
            if problem != nil { problem = nil }
            invalidateStaleCachedSessions(in: connection)
            rebuildListSnapshot(now: .now)

        case .entry(let entry):
            fleetSSELastEntryID = max(fleetSSELastEntryID ?? 0, Int64(entry.id))
            applyFleetEntry(entry, in: connection)

        case .approvals(let nextApprovals):
            var changed = false
            if approvals != nextApprovals {
                approvals = nextApprovals
                changed = true
            }
            if approvalsProblem != nil { approvalsProblem = nil }
            if changed { rebuildListSnapshot(now: .now) }

        case .cards(let nextCards):
            applyFleetCards(nextCards, in: connection)

        case .heartbeat:
            var okHealth = health
            okHealth.succeeded(at: .now)
            if health != okHealth { health = okHealth }
        }
    }

    private func applyFleetEntry(_ entry: BotHistory.Entry, in connection: UUID) {
        guard connection == connectionID,
              let botID = entry.bot, !botID.isEmpty,
              var chat = chats[botID], chat.loaded else { return }
        if let matchedBot = bots.first(where: { $0.id == botID }) {
            chat.botName = matchedBot.name
        }
        chat.applyNotices([entry], botID: botID)
        chat.lastNoticeID = max(chat.lastNoticeID ?? 0, entry.id)
        chat.readTarget = max(chat.readTarget ?? 0, entry.id)
        if chats[botID] != chat {
            chats[botID] = chat
            syncChatListState()
            saveHistoryCache(chat, for: botID)
        }
    }

    private func applyFleetCards(_ cards: [BotHistory.Card], in connection: UUID) {
        guard connection == connectionID else { return }
        var anyChanged = false
        for (botID, existing) in chats where existing.loaded {
            var chat = existing
            chat.applyNotices([], cards: cards, botID: botID)
            if chat != existing {
                chats[botID] = chat
                saveHistoryCache(chat, for: botID)
                anyChanged = true
            }
        }
        if anyChanged {
            syncChatListState()
        }
    }

    /// Maintains a persistent SSE stream to `GET /api/agents/{address}/{created_ms}/events?after=<cursor>`
    /// for the open chat session, reconnecting with exponential backoff on transient failures,
    /// forcing at most one immediate resync on `draft_append` UTF-8 offset mismatch before backing off,
    /// and reconciling session identity + final history on `.end`.
    func runChatSSE(for bot: Bot, session: SessionRef, in connection: UUID) async {
        guard api(for: connection) != nil else { return }
        if chatSSERunTokens[bot.id] != nil {
            liveDrafts.removeValue(forKey: bot.id)
            liveTools.removeValue(forKey: bot.id)
        }
        let runToken = UUID()
        chatSSERunTokens[bot.id] = runToken
        var backoff = SSEBackoff()
        var consecutiveDraftResyncs = 0
        defer {
            if connection == connectionID, chatSSERunTokens[bot.id] == runToken {
                chatSSERunTokens.removeValue(forKey: bot.id)
                connectedChatSSEBotIDs.remove(bot.id)
                liveDrafts.removeValue(forKey: bot.id)
                liveTools.removeValue(forKey: bot.id)
            }
        }

        while !Task.isCancelled, let api = api(for: connection), chatSSERunTokens[bot.id] == runToken {
            if let activeSession = chats[bot.id]?.session, activeSession != session {
                return
            }
            let afterCursor: Int? = chats[bot.id].flatMap { existing in
                existing.session == session ? existing.deltaCursor() : nil
            }
            var receivedFrame = false
            var needsDraftResync = false
            var ended = false

            do {
                let stream = api.streamAgentEvents(session, after: afterCursor.map(Int64.init))
                for try await event in stream {
                    guard !Task.isCancelled, connection == connectionID, chatSSERunTokens[bot.id] == runToken else { return }
                    if let activeSession = chats[bot.id]?.session, activeSession != session {
                        return
                    }
                    switch applyChatSSEEvent(event, for: bot, session: session, afterCursor: afterCursor, in: connection) {
                    case .continue:
                        switch event {
                        case .draft, .draftAppend, .history:
                            if consecutiveDraftResyncs > 0 {
                                consecutiveDraftResyncs = 0
                                backoff.reset()
                            }
                        default:
                            break
                        }
                        if !receivedFrame {
                            receivedFrame = true
                            if consecutiveDraftResyncs == 0 {
                                backoff.reset()
                            }
                            connectedChatSSEBotIDs.insert(bot.id)
                        }
                    case .resyncDraft:
                        needsDraftResync = true
                    case .ended:
                        ended = true
                    }
                    if needsDraftResync || ended {
                        break
                    }
                }
            } catch {
                guard !Task.isCancelled, connection == connectionID, chatSSERunTokens[bot.id] == runToken else { return }
                connectedChatSSEBotIDs.remove(bot.id)
                switch SSEErrorAction.classify(error) {
                case .stop, .degradeToPolling:
                    return
                case .retry:
                    break
                }
            }

            guard !Task.isCancelled, connection == connectionID, chatSSERunTokens[bot.id] == runToken else { return }
            connectedChatSSEBotIDs.remove(bot.id)

            if ended {
                liveDrafts.removeValue(forKey: bot.id)
                liveTools.removeValue(forKey: bot.id)
                await refreshChatIdentity(bot, in: connection, allowProfilesFallback: false)
                guard !Task.isCancelled, connection == connectionID, chatSSERunTokens[bot.id] == runToken else { return }
                await loadChat(bot, in: connection)
                return
            }

            if needsDraftResync {
                liveDrafts.removeValue(forKey: bot.id)
                consecutiveDraftResyncs += 1
                if consecutiveDraftResyncs == 1 {
                    continue
                }
            }

            let delay = backoff.nextDelay()
            do {
                try await sseSleep(delay)
            } catch {
                return
            }
        }
    }

    private enum ChatSSEOutcome {
        case `continue`
        case resyncDraft
        case ended
    }

    private func applyChatSSEEvent(
        _ event: AgentSSEEvent,
        for bot: Bot,
        session: SessionRef,
        afterCursor: Int?,
        in connection: UUID
    ) -> ChatSSEOutcome {
        guard connection == connectionID else { return .ended }
        switch event {
        case .snapshot(let snapshot):
            var chat = chats[bot.id] ?? Chat()
            chat.botName = bot.name
            chat.select(session)
            if let page = snapshot.history {
                if let afterCursor {
                    if page.before != nil, let firstID = page.items.first?.id, firstID > afterCursor + 1 {
                        chat.apply(page)
                    } else {
                        chat.applyDelta(page, after: afterCursor)
                    }
                } else {
                    chat.apply(page)
                }
                chat.confirmedFront = front
            }
            if snapshot.agent?.state == "live" { chat.liveFront = front }
            chat.loaded = true
            if chat.hasStopProblem {
                if chat.clearStopProblemWhenIdle && !isBotWorking(bot, in: connection) {
                    chat.clearStopProblem()
                }
            } else {
                chat.problem = nil
            }
            if chats[bot.id] != chat {
                chats[bot.id] = chat
                syncChatListState()
                save(chat, for: bot.id, immediately: false)
                saveHistoryCache(chat, for: bot.id)
            }

            if let draft = snapshot.draft {
                var state = LiveDraftState()
                state.applyDraft(draft)
                if liveDrafts[bot.id] != state { liveDrafts[bot.id] = state }
            } else if liveDrafts[bot.id] != nil {
                liveDrafts.removeValue(forKey: bot.id)
            }

            let sortedTools = snapshot.tools.sorted { $0.seq < $1.seq }
            if sortedTools.isEmpty {
                if liveTools[bot.id] != nil { liveTools.removeValue(forKey: bot.id) }
            } else if liveTools[bot.id] != sortedTools {
                liveTools[bot.id] = sortedTools
            }

            showLivePlan(snapshot.plan, of: bot.id)
            if snapshot.steps.isEmpty {
                if liveSteps[bot.id] != nil { liveSteps.removeValue(forKey: bot.id) }
            } else if liveSteps[bot.id] != snapshot.steps {
                liveSteps[bot.id] = snapshot.steps
            }

            if let agent = snapshot.agent {
                applyAgentUpdate(agent, session: session, in: connection)
            }
            if let helpers = snapshot.helpers {
                if helperLists[bot.id] != helpers {
                    helperLists[bot.id] = helpers
                    rebuildListSnapshot(now: .now)
                }
            }
            return .continue

        case .history(let item):
            var chat = chats[bot.id] ?? Chat()
            chat.botName = bot.name
            chat.select(session)
            let changed = chat.upsertHistoryItem(item)
            chat.loaded = true
            if changed || chats[bot.id] != chat {
                chats[bot.id] = chat
                syncChatListState()
                save(chat, for: bot.id, immediately: false)
                saveHistoryCache(chat, for: bot.id)
            }
            return .continue

        case .draft(let draft):
            if let draft {
                var state = liveDrafts[bot.id] ?? LiveDraftState()
                state.applyDraft(draft)
                if liveDrafts[bot.id] != state { liveDrafts[bot.id] = state }
            } else if liveDrafts[bot.id] != nil {
                liveDrafts.removeValue(forKey: bot.id)
            }
            return .continue

        case .draftAppend(let id, let offset, let text):
            var state = liveDrafts[bot.id] ?? LiveDraftState()
            guard state.applyAppend(id: id, offset: offset, text: text) else {
                return .resyncDraft
            }
            liveDrafts[bot.id] = state
            return .continue

        case .tool(let call):
            var tools = liveTools[bot.id] ?? []
            if let idx = tools.firstIndex(where: { $0.seq == call.seq }) {
                tools[idx] = call
            } else {
                tools.append(call)
                tools.sort { $0.seq < $1.seq }
            }
            if liveTools[bot.id] != tools {
                liveTools[bot.id] = tools
            }
            return .continue

        case .plan(let plan):
            showLivePlan(plan, of: bot.id)
            return .continue

        case .steps(let steps):
            if steps.isEmpty {
                if liveSteps[bot.id] != nil { liveSteps.removeValue(forKey: bot.id) }
            } else if liveSteps[bot.id] != steps {
                liveSteps[bot.id] = steps
            }
            return .continue

        case .agent(let agent):
            applyAgentUpdate(agent, session: session, in: connection)
            return .continue

        case .helpers(let helpers):
            if let helpers {
                if helperLists[bot.id] != helpers {
                    helperLists[bot.id] = helpers
                    rebuildListSnapshot(now: .now)
                }
            } else if helperLists[bot.id] != nil {
                helperLists.removeValue(forKey: bot.id)
                rebuildListSnapshot(now: .now)
            }
            return .continue

        case .end:
            return .ended

        case .heartbeat:
            return .continue
        }
    }

    private func applyAgentUpdate(_ agent: Agent, session: SessionRef, in connection: UUID) {
        guard connection == connectionID else { return }
        if var ws = workspace {
            if let index = ws.agents.firstIndex(where: { $0.address == agent.address && $0.createdMs == agent.createdMs }) {
                guard ws.agents[index] != agent else { return }
                ws.agents[index] = agent
            } else if ws.core == session.core {
                ws.agents.append(agent)
            } else {
                return
            }
            workspaceGeneration &+= 1
            workspace = ws
            clearIdleStopProblems(in: connection)
            rebuildListSnapshot(now: .now)
        } else {
            workspaceGeneration &+= 1
            workspace = Workspace(core: session.core, agents: [agent])
            clearIdleStopProblems(in: connection)
            rebuildListSnapshot(now: .now)
        }
    }
}
