import SwiftUI
import Testing
@testable import AgentApp

@Suite @MainActor struct TodosPanelAndHashMentionTests {
    private func makeStore(file: URL? = nil, defaults: UserDefaults? = nil, readOnly: Bool = false, demoMode: Bool = false) -> AppStore {
        AppStore(
            demoMode: demoMode,
            storeURL: file ?? temporaryStore(),
            autoStart: false,
            readOnly: readOnly,
            keyStore: InMemoryKeyStore(),
            defaults: defaults ?? isolatedDefaults()
        )
    }

    // MARK: - 1. Right-panel persistence

    @Test func inspectorTabVisibilityAndTodosScopePersistAcrossRestarts() {
        let file = temporaryStore()
        let defaults = isolatedDefaults()

        let first = makeStore(file: file, defaults: defaults)
        #expect(first.persistenceEnabled)
        #expect(first.infoTab == .overview)
        #expect(first.inspectorVisibilityChoice == nil)
        #expect(first.inspectorTodosScope == .currentBot)

        first.openInfoTab(.todos)
        first.inspectorTodosScope = .allFleet
        #expect(defaults.string(forKey: AppStore.inspectorTabKey) == AgentInfoTab.todos.rawValue)
        #expect(defaults.object(forKey: AppStore.inspectorVisibleKey) as? Bool == true)
        #expect(defaults.string(forKey: AppStore.inspectorTodosScopeKey) == InspectorTodosScope.allFleet.rawValue)

        let reopened = makeStore(file: file, defaults: defaults)
        #expect(reopened.infoTab == .todos)
        #expect(reopened.inspectorVisibilityChoice == true)
        #expect(reopened.showInfo)
        #expect(reopened.inspectorTodosScope == .allFleet)

        // Closing Details and switching to another tab persists cleanly too.
        reopened.showInfo = false
        reopened.infoTab = .team
        reopened.inspectorTodosScope = .currentBot

        let third = makeStore(file: file, defaults: defaults)
        #expect(third.infoTab == .team)
        #expect(third.inspectorVisibilityChoice == false)
        #expect(!third.showInfo)
        #expect(!third.showsInfo(at: 1200))
        #expect(third.inspectorTodosScope == .currentBot)
    }

    @Test func inspectorPreferencesDoNotPolluteDefaultsWhenPersistenceIsDisabled() {
        let file = temporaryStore()
        let defaults = isolatedDefaults()

        let readOnlyStore = makeStore(file: file, defaults: defaults, readOnly: true)
        #expect(!readOnlyStore.persistenceEnabled)
        readOnlyStore.infoTab = .todos
        readOnlyStore.showInfo = false
        readOnlyStore.inspectorTodosScope = .allFleet

        #expect(defaults.object(forKey: AppStore.inspectorTabKey) == nil)
        #expect(defaults.object(forKey: AppStore.inspectorVisibleKey) == nil)
        #expect(defaults.object(forKey: AppStore.inspectorTodosScopeKey) == nil)

        let demoStore = makeStore(file: file, defaults: defaults, demoMode: true)
        #expect(!demoStore.persistenceEnabled)
        demoStore.infoTab = .approvals
        demoStore.showInfo = true
        demoStore.inspectorTodosScope = .allFleet

        #expect(defaults.object(forKey: AppStore.inspectorTabKey) == nil)
        #expect(defaults.object(forKey: AppStore.inspectorVisibleKey) == nil)
        #expect(defaults.object(forKey: AppStore.inspectorTodosScopeKey) == nil)
    }

    @Test func visibleInfoTabPreservesPersistedTabAcrossBotSwitches() {
        let file = temporaryStore()
        let defaults = isolatedDefaults()
        let store = makeStore(file: file, defaults: defaults)

        let browserBot = Bot(name: "Jarvis", backend: .herdr)
        browserBot.canManageBots = true
        let workerBot = Bot(name: "Coder", backend: .herdr)
        let mockBot = Bot(name: "Mock", backend: .mock)
        store.bots = [browserBot, workerBot, mockBot]

        // Persisted .desktop falls back on workerBot without overwriting infoTab or defaults.
        store.openInfoTab(.desktop)
        #expect(store.visibleInfoTab(for: browserBot) == .desktop)
        #expect(store.visibleInfoTab(for: workerBot) == .overview)
        #expect(store.infoTab == .desktop)
        #expect(defaults.string(forKey: AppStore.inspectorTabKey) == AgentInfoTab.desktop.rawValue)
        #expect(store.visibleInfoTab(for: browserBot) == .desktop)

        // Persisted .todos works on all Herdr bots, falls back on mockBot, and survives switching back.
        store.openInfoTab(.todos)
        #expect(store.visibleInfoTab(for: browserBot) == .todos)
        #expect(store.visibleInfoTab(for: workerBot) == .todos)
        #expect(store.visibleInfoTab(for: mockBot) == .overview)
        #expect(store.infoTab == .todos)
        #expect(defaults.string(forKey: AppStore.inspectorTabKey) == AgentInfoTab.todos.rawValue)
    }

    // MARK: - 2. AgentInfoTab.todos & AppCommand.todos

    @Test func todosTabIsPrimaryAndCommandWiredCleanly() {
        #expect(AgentInfoTab.allCases.prefix(3) == [.overview, .todos, .approvals])
        #expect(AgentInfoTab.todos.rawValue == "Todos")
        #expect(AgentInfoTab.todos.symbol == "checklist")

        #expect(AppCommand.todos.title == "Todos")
        #expect(AppCommand.todos.icon == "checklist")
        #expect(AppCommand.todos.section == "View")
        #expect(AppCommand.todos.shortcutText == "⌘4")
        #expect(AppCommand.todos.infoTab == .todos)

        let store = makeStore()
        let herdrBot = Bot(name: "Alpha", backend: .herdr)
        let mockBot = Bot(name: "Local", backend: .mock)
        let group = GroupChat(name: "Ops", memberIDs: [herdrBot.id])
        store.bots = [herdrBot, mockBot]
        store.groups = [group]

        #expect(store.infoTabs(for: herdrBot).contains(.todos))
        #expect(!store.infoTabs(for: mockBot).contains(.todos))

        store.selectedBot = herdrBot
        store.selectedGroup = nil
        store.showInfo = false
        #expect(AppCommand.todos.isEnabled(in: store))
        AppCommand.todos.performWorkspaceAction(in: store)
        #expect(store.showInfo && store.infoTab == .todos)

        store.selectedBot = mockBot
        #expect(!AppCommand.todos.isEnabled(in: store))

        store.selectedGroup = group
        #expect(AppCommand.todos.isEnabled(in: store))
    }

    // MARK: - 3. TodoMention parsing, filtering, completion & menu navigation

    @Test func typedQueryTriggersOnlyInValidHashContexts() {
        #expect(TodoMention.typedQuery(in: "#") == "")
        #expect(TodoMention.typedQuery(in: "#1") == "1")
        #expect(TodoMention.typedQuery(in: "#promise-14") == "promise-14")
        #expect(TodoMention.typedQuery(in: "Please check #2") == "2")
        #expect(TodoMention.typedQuery(in: "Line one\n#inv") == "inv")
        #expect(TodoMention.typedQuery(in: "cc @Bot#1a2b3c4d and #goal") == "goal")

        // Must NOT trigger inside URLs, bot disambiguators, inline words, markdown headings, or completed mentions.
        #expect(TodoMention.typedQuery(in: "https://x.com#top") == nil)
        #expect(TodoMention.typedQuery(in: "check http://example.com/docs#api") == nil)
        #expect(TodoMention.typedQuery(in: "@Bot#1a2b3c4d") == nil)
        #expect(TodoMention.typedQuery(in: "foo#123") == nil)
        #expect(TodoMention.typedQuery(in: "# Heading") == nil)
        #expect(TodoMention.typedQuery(in: "## Subheading") == nil)
        #expect(TodoMention.typedQuery(in: "#1 (Run tests on mini-m4) ") == nil)
        #expect(TodoMention.typedQuery(in: "Check #promise-14 (Send invoice) please") == nil)
        #expect(TodoMention.typedQuery(in: "#1\nnext line") == nil)
        #expect(TodoMention.typedQuery(in: "No hash here") == nil)
    }

    @Test func todoMentionFilteringRankingCompletionAndTruncation() {
        let longTitle = "Investigate intermittent timeout when syncing build cache to mini-m4 runner overnight"
        let ownStep1 = TodoMentionItem(id: "step:1", kind: .step, token: "#1", title: "Run tests on mini-m4", subtitle: "In progress", isCurrentBot: true)
        let ownPromise = TodoMentionItem(id: "promise:14", kind: .promise, token: "#promise-14", title: "Send invoice to client", subtitle: "Overdue", isCurrentBot: true)
        let ownHandoff = TodoMentionItem(id: "handoff:8", kind: .handoff, token: "#handoff-8", title: "Deploy staging build", subtitle: "Jarvis → Ops · Open", isCurrentBot: true)
        let ownGoal = TodoMentionItem(id: "goal:5", kind: .goal, token: "#goal-5", title: longTitle, subtitle: "Running", isCurrentBot: true)
        let otherPromise = TodoMentionItem(id: "promise:22", kind: .promise, token: "#promise-22", title: "Send invoice summary", subtitle: "Finance · Overdue", isCurrentBot: false)
        let otherCheckin = TodoMentionItem(id: "checkin:3", kind: .checkin, token: "#checkin-3", title: "Daily health check", subtitle: "Watcher · daily", isCurrentBot: false)

        let all = [otherPromise, ownStep1, otherCheckin, ownPromise, ownHandoff, ownGoal]

        // Current-bot items always rank ahead of other bots even when input order puts another bot first.
        let bare = TodoMention.suggestions(for: "", in: all)
        #expect(bare.prefix(4).allSatisfy { $0.isCurrentBot })
        #expect(bare.dropFirst(4).allSatisfy { !$0.isCurrentBot })

        // Match by number/token (with or without #), title substring, kind, and subtitle.
        #expect(TodoMention.suggestions(for: "1", in: all).first == ownStep1)
        #expect(TodoMention.suggestions(for: "#promise-14", in: all) == [ownPromise])
        #expect(TodoMention.suggestions(for: "invoice", in: all) == [ownPromise, otherPromise])
        #expect(TodoMention.suggestions(for: "checkin", in: all) == [otherCheckin])
        #expect(TodoMention.suggestions(for: "finance", in: all) == [otherPromise])

        // Limit caps results at 8 items.
        let many = (1...12).map { i in
            TodoMentionItem(id: "step:\(i)", kind: .step, token: "#\(i)", title: "Step \(i)", isCurrentBot: true)
        }
        #expect(TodoMention.suggestions(for: "", in: many).count == 8)

        // Completion replaces trailing #query and never retriggers typedQuery.
        let completed = TodoMention.complete("Please finish #prom", with: ownPromise)
        #expect(completed == "Please finish #promise-14 (Send invoice to client) ")
        #expect(TodoMention.typedQuery(in: completed) == nil)

        // Long titles truncate cleanly at ~60 chars.
        let truncated = TodoMention.truncatedTitle(longTitle)
        #expect(truncated.count <= TodoMention.titleTruncationLimit)
        #expect(truncated.hasSuffix("…"))
        #expect(ownGoal.insertionText == "#goal-5 (\(truncated))")

        // Insert replaces active #query or appends cleanly with spacing.
        #expect(TodoMention.insert(ownStep1.insertionText, into: "") == "#1 (Run tests on mini-m4) ")
        #expect(TodoMention.insert(ownStep1.insertionText, into: "Status of") == "Status of #1 (Run tests on mini-m4) ")
        #expect(TodoMention.insert(ownStep1.insertionText, into: "Status of #1") == "Status of #1 (Run tests on mini-m4) ")
    }

    @Test func todoMentionMenuKeyboardNavigationAndComposerIntegration() {
        let items = [
            TodoMentionItem(id: "step:1", kind: .step, token: "#1", title: "Build", isCurrentBot: true),
            TodoMentionItem(id: "promise:2", kind: .promise, token: "#promise-2", title: "Ship release", isCurrentBot: true),
            TodoMentionItem(id: "goal:3", kind: .goal, token: "#goal-3", title: "Zero regressions", isCurrentBot: true),
        ]
        let menu = TodoMentionMenu()
        let draft = "check #"

        // Down arrow cycles forward with wrap-around; Up arrow cycles backward.
        #expect(menu.handle(key: 125, choices: items, selected: items[0], draft: draft) == .highlight(items[1]))
        #expect(menu.active == items[1].id)
        #expect(menu.handle(key: 125, choices: items, selected: items[1], draft: draft) == .highlight(items[2]))
        #expect(menu.handle(key: 125, choices: items, selected: items[2], draft: draft) == .highlight(items[0]))
        #expect(menu.handle(key: 126, choices: items, selected: items[0], draft: draft) == .highlight(items[2]))

        // Return (36), keypad Enter (76), and Tab (48) insert the highlighted item.
        #expect(menu.handle(key: 36, choices: items, selected: items[2], draft: draft) == .insert(items[2]))
        #expect(menu.handle(key: 76, choices: items, selected: items[1], draft: draft) == .insert(items[1]))
        #expect(menu.handle(key: 48, choices: items, selected: items[0], draft: draft) == .insert(items[0]))

        // Escape (53) dismisses for this draft; unrelated keys stay unhandled.
        #expect(menu.handle(key: 53, choices: items, selected: items[0], draft: draft) == .dismiss)
        #expect(menu.dismissed == draft)
        #expect(menu.handle(key: 12, choices: items, selected: items[0], draft: draft) == .unhandled)

        menu.reset()
        #expect(menu.active == nil && menu.dismissed == nil)

        // ComposerView surfaces todoSuggestions for # queries and respects / and @ priority.
        let composer = ComposerView(
            text: .constant("check #ship"),
            attachments: .constant([]),
            isStreaming: false,
            send: {},
            stop: {},
            todoMentionItems: items
        )
        #expect(composer.todoSuggestions == [items[1]])

        let withAtAndHash = ComposerView(
            text: .constant("ask @ja"),
            attachments: .constant([]),
            isStreaming: false,
            send: {},
            stop: {},
            mentionMembers: [GroupRouting.Member(id: UUID(), name: "Jarvis")],
            todoMentionItems: items
        )
        #expect(withAtAndHash.suggestions.count == 1)
        #expect(withAtAndHash.todoSuggestions.isEmpty)
    }

    // MARK: - 4. AppStore todoMentionItems & refreshFleetTodos

    @Test func storeCollectsTodosForBotAndGroupWithCurrentBotFirst() async throws {
        let botA = Bot(name: "Jarvis", backend: .herdr)
        let botB = Bot(name: "Builder", backend: .herdr)
        let botC = Bot(name: "Watcher", backend: .herdr)

        let botAID = botA.id.uuidString.lowercased()
        let botBID = botB.id.uuidString.lowercased()
        let botCID = botC.id.uuidString.lowercased()

        let fixture = ServerFixture { request in
            if request.url?.path == "/api/fleet/todos" {
                return (200, [
                    "generated_ms": 1_745_000_000_000,
                    "promises": [
                        ["id": 14, "bot_id": botAID, "bot_name": "Jarvis", "text": "Send weekly digest", "created_ms": 100, "overdue": true],
                        ["id": 22, "bot_id": botCID, "bot_name": "Watcher", "text": "Rotate keys", "created_ms": 200, "overdue": false],
                    ],
                    "handoffs": [
                        ["id": 8, "kind": "handoff", "state": "open", "sender_id": botAID, "sender_name": "Jarvis", "receiver_id": botBID, "receiver_name": "Builder", "text": "Run release tests", "created_ms": 300],
                    ],
                    "goals": [
                        ["id": 5, "bot_id": botAID, "bot_name": "Jarvis", "objective": "Keep CI green", "state": "running", "detail": "", "updated_ms": 400],
                    ],
                    "checkins": [
                        ["id": 3, "bot_id": botAID, "bot_name": "Jarvis", "text": "Morning standup", "schedule": "daily 09:00"],
                    ],
                    "live_checklists": [
                        ["bot_id": botBID, "bot_name": "Builder", "launch_key": "k1", "steps": [
                            ["title": "Compile release", "status": "in_progress"],
                        ]],
                    ],
                ])
            }
            return (404, [:])
        }
        let store = fixture.store
        store.saveHerdrServers([fixture.server])
        store.bots = [botA, botB, botC]
        let group = GroupChat(name: "Core", memberIDs: [botA.id, botB.id])
        store.groups = [group]

        // Streamed live steps for botA take precedence for botA.
        store.liveSteps[botA.id] = [
            HerdrTodoStep(title: "Review PR", status: "done"),
            HerdrTodoStep(title: "Merge fix", status: "in_progress"),
        ]

        let refreshed = await store.refreshFleetTodos(for: fixture.server)
        #expect(refreshed)
        #expect(store.fleetTodosByServer[fixture.server.id]?.promises.count == 2)

        // Direct bot items: botA's live steps, promise, handoff, goal, checkin come first (isCurrentBot == true),
        // followed by Builder's checklist and Watcher's promise (isCurrentBot == false).
        let botItems = store.todoMentionItems(for: botA)
        let own = botItems.filter(\.isCurrentBot)
        let others = botItems.filter { !$0.isCurrentBot }
        #expect(own.map(\.token) == ["#1", "#2", "#promise-14", "#handoff-8", "#goal-5", "#checkin-3"])
        #expect(others.map(\.token) == ["#1", "#promise-22"])
        #expect(others.first?.subtitle?.contains("Builder") == true)
        #expect(others.last?.subtitle?.contains("Watcher") == true)

        // Effective live steps falls back to server checklist for botB.
        #expect(store.effectiveLiveSteps(for: botB).map(\.title) == ["Compile release"])

        // Group items: botA + botB items first, Watcher's promise after.
        let groupItems = store.todoMentionItems(for: group)
        let groupOwn = groupItems.filter { $0.isCurrentBot }
        let groupOthers = groupItems.filter { !$0.isCurrentBot }
        #expect(groupOwn.contains { $0.token == "#1" && $0.title == "Compile release" })
        #expect(groupOthers.map(\.token) == ["#promise-22"])

        // Inserting from the right panel populates pendingComposerInsertion and requests composer focus.
        let chosen = try #require(own.first)
        store.insertTodoMention(chosen, into: botA.id)
        #expect(store.pendingComposerInsertion?.conversationID == botA.id)
        #expect(store.pendingComposerInsertion?.text == "#1 (Review PR)")
        #expect(store.composerFocus == botA.id)
    }

    @Test func refreshFleetTodosMarks404ServersUnsupported() async {
        let fixture = ServerFixture { _ in (404, [:]) }
        let store = fixture.store
        let ok = await store.refreshFleetTodos(for: fixture.server)
        #expect(!ok)
        #expect(store.fleetTodosUnsupported.contains(fixture.server.id))
        #expect(store.fleetTodosByServer[fixture.server.id] == nil)
    }
}
