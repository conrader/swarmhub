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

    @Test func groupParentActionsCoverReadyBlockedAndCompletedPlans() {
        #expect(GroupedTodoAction.available(for: groupedTodo(), isGroupParent: true)
                == [.start, .markDone, .rename, .dismiss])
        #expect(GroupedTodoAction.available(for: groupedTodo(blockedBy: [2]), isGroupParent: true)
                == [.forceStart, .markDone, .rename, .dismiss])
        #expect(GroupedTodoAction.available(for: groupedTodo(status: "done"), isGroupParent: true)
                == [.rename, .dismiss])
        #expect(GroupedTodoAction.available(for: groupedTodo(source: "helper"), isGroupParent: true).isEmpty)
    }

    @Test func queuedGroupedStepsCanBeCompletedOrDismissedRegardlessOfBlockers() {
        #expect(GroupedTodoAction.available(for: groupedTodo(parentID: 3), isGroupParent: false)
                == [.start, .markDone, .rename, .dismiss])
        #expect(GroupedTodoAction.available(for: groupedTodo(parentID: 3, blockedBy: [2]), isGroupParent: false)
                == [.forceStart, .markDone, .rename, .dismiss])
    }

    @Test func waitingTodosOfferToContinueAndNeverToStart() {
        for isGroupParent in [true, false] {
            for blockedBy in [[], [2]] {
                #expect(GroupedTodoAction.available(for: groupedTodo(status: "waiting", blockedBy: blockedBy), isGroupParent: isGroupParent)
                        == [.continueNow, .markDone, .rename, .dismiss])
            }
        }
    }

    @Test func waitingTodosCanStillBeMentionedWithTheirReason() {
        let todo = FleetBotTodo(id: 9, botID: "bot", botName: "Bot", title: "Send the offer", status: "waiting", source: "bot",
                                waiting: FleetTodoWait(what: "the customer's reply", next: "2031-05-04"))
        let mention = AppStore.makeTodoMention(todo, serverID: "s", includeBotName: false, isCurrentBot: true)
        #expect(todo.isNotStarted)
        #expect(mention.token == "#todo-9")
        #expect(mention.subtitle == "Waiting · the customer's reply")
    }

    private func groupedTodo(
        status: String = "queued", source: String = "user", parentID: Int? = nil, blockedBy: [Int] = []
    ) -> FleetBotTodo {
        FleetBotTodo(id: 1, botID: "bot", botName: "Bot", title: "Plan work", status: status,
                     source: source, createdMs: 1, updatedMs: 1, parentID: parentID,
                     dependsOn: blockedBy, blockedBy: blockedBy)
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

    @Test func persistedRoutinesTabReopensSeparatelyFromTodos() {
        let file = temporaryStore()
        let defaults = isolatedDefaults()
        defaults.set("Routines", forKey: AppStore.inspectorTabKey)

        #expect(AgentInfoTab.fromPersisted("Routines") == .routines)
        #expect(AgentInfoTab.fromPersisted("Todos") == .todos)
        #expect(AgentInfoTab.fromPersisted("Skills") == .skills)
        #expect(AgentInfoTab.fromPersisted("UnknownTab") == nil)

        let reopened = makeStore(file: file, defaults: defaults)
        #expect(reopened.infoTab == .routines)
    }

    // MARK: - 2. AgentInfoTab.todos & AppCommand.todos

    @Test func todosTabIsPrimaryAndCommandWiredCleanly() {
        #expect(AgentInfoTab.allCases.prefix(3) == [.overview, .todos, .approvals])
        #expect(AgentInfoTab.todos.rawValue == "Todos")
        #expect(AgentInfoTab.todos.symbol == "checklist")

        #expect(AppCommand.todos.title == "Todos")
        #expect(AppCommand.todos.icon == "checklist")
        #expect(AppCommand.todos.section == "View")
        #expect(AppCommand.todos.shortcutText == "⌥⌘4")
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

        #expect(AppCommand.routines.infoTab == .routines)
        #expect(AppCommand.routines.shortcutText == "⌥⌘8")
        store.selectedGroup = nil
        store.selectedBot = herdrBot
        store.infoTab = .overview
        store.showInfo = false
        #expect(AppCommand.routines.isEnabled(in: store))
        AppCommand.routines.performWorkspaceAction(in: store)
        #expect(store.showInfo && store.infoTab == .routines)

        store.selectedBot = mockBot
        #expect(!AppCommand.routines.isEnabled(in: store))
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
        #expect(TodoMentionItem.Kind.allCases == [.todo, .step, .promise, .goal, .checkin])

        let longTitle = "Investigate intermittent timeout when syncing build cache to mini-m4 runner overnight"
        let ownStep1 = TodoMentionItem(id: "step:1", kind: .step, token: "#1", title: "Run tests on mini-m4", subtitle: "In progress", isCurrentBot: true)
        let ownPromise = TodoMentionItem(id: "promise:14", kind: .promise, token: "#promise-14", title: "Send invoice to client", subtitle: "Overdue", isCurrentBot: true)
        let ownGoal = TodoMentionItem(id: "goal:5", kind: .goal, token: "#goal-5", title: longTitle, subtitle: "Running", isCurrentBot: true)
        let otherPromise = TodoMentionItem(id: "promise:22", kind: .promise, token: "#promise-22", title: "Send invoice summary", subtitle: "Finance · Overdue", isCurrentBot: false)
        let otherCheckin = TodoMentionItem(id: "checkin:3", kind: .checkin, token: "#checkin-3", title: "Daily health check", subtitle: "Watcher · daily", isCurrentBot: false)

        let all = [otherPromise, ownStep1, otherCheckin, ownPromise, ownGoal]

        // Current-bot items always rank ahead of other bots even when input order puts another bot first.
        let bare = TodoMention.suggestions(for: "", in: all)
        #expect(bare.prefix(3).allSatisfy { $0.isCurrentBot })
        #expect(bare.dropFirst(3).allSatisfy { !$0.isCurrentBot })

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

        // Direct bot items: botA's live steps, promise, goal, checkin come first (isCurrentBot == true),
        // followed by Builder's checklist and Watcher's promise (isCurrentBot == false).
        // Bot-to-bot hand-offs must NEVER be mixed into todos or '#' autocomplete.
        let botItems = store.todoMentionItems(for: botA)
        let own = botItems.filter(\.isCurrentBot)
        let others = botItems.filter { !$0.isCurrentBot }
        #expect(own.map(\.token) == ["#1", "#2", "#promise-14", "#goal-5", "#checkin-3"])
        #expect(others.map(\.token) == ["#1", "#promise-22"])
        #expect(others.first?.subtitle?.contains("Builder") == true)
        #expect(others.last?.subtitle?.contains("Watcher") == true)
        #expect(!botItems.contains { $0.token.contains("handoff") || $0.title.contains("Run release tests") })
        #expect(TodoMention.suggestions(for: "handoff", in: botItems).isEmpty)
        #expect(TodoMention.suggestions(for: "Run release tests", in: botItems).isEmpty)

        // Effective live steps falls back to server checklist for botB.
        #expect(store.effectiveLiveSteps(for: botB).map(\.title) == ["Compile release"])
        let botBItems = store.todoMentionItems(for: botB)
        #expect(!botBItems.contains { $0.token.contains("handoff") || $0.title.contains("Run release tests") })

        // Group items: botA + botB actual todos first, Watcher's promise after; handoffs still excluded.
        let groupItems = store.todoMentionItems(for: group)
        let groupOwn = groupItems.filter { $0.isCurrentBot }
        let groupOthers = groupItems.filter { !$0.isCurrentBot }
        #expect(groupOwn.contains { $0.token == "#1" && $0.title == "Compile release" })
        #expect(groupOthers.map(\.token) == ["#promise-22"])
        #expect(!groupItems.contains { $0.token.contains("handoff") || $0.title.contains("Run release tests") })

        // Inserting from the right panel populates pendingComposerInsertion and requests composer focus.
        let chosen = try #require(own.first)
        store.insertTodoMention(chosen, into: botA.id)
        #expect(store.pendingComposerInsertion?.conversationID == botA.id)
        #expect(store.pendingComposerInsertion?.text == "#1 (Review PR)")
        #expect(store.composerFocus == botA.id)
    }

    @Test func todosPanelsAndBadgeOnlyIncludeOpenTrackedTodos() async throws {
        let botA = Bot(name: "Jarvis", backend: .herdr)
        let botB = Bot(name: "Builder", backend: .herdr)
        let fixture = ServerFixture { _ in (404, [:]) }
        let store = fixture.store
        store.launchWorkEnabled = false
        store.saveHerdrServers([fixture.server])
        store.bots = [botA, botB]

        store.liveSteps[botA.id] = [HerdrTodoStep(title: "Streaming step", status: "in_progress")]
        #expect(store.fleetTodoOpenCount == 0)
        let builder = botB.id.uuidString.lowercased()
        store.fleetTodosByServer[fixture.server.id] = FleetTodosResponse(
            generatedMs: 1_745_000_000_000,
            promises: [
                FleetPromiseTodo(id: 22, botID: botB.id.uuidString.lowercased(), botName: "Builder", text: "Cut release tag", dueMs: nil, createdMs: 100, overdue: false)
            ],
            handoffs: [
                FleetHandoffTodo(id: 8, kind: "handoff", state: "open", senderID: botA.id.uuidString.lowercased(), senderName: "Jarvis", receiverID: botB.id.uuidString.lowercased(), receiverName: "Builder", text: "Secret handoff ask", createdMs: 200, deadlineMs: nil)
            ],
            goals: [
                FleetGoalTodo(id: 5, botID: builder, botName: "Builder", objective: "Keep CI green", state: "running", pause: nil, detail: "", updatedMs: 200)
            ],
            checkins: [
                FleetCheckinTodo(id: 66, botID: builder, botName: "Builder", text: "Morning standup", schedule: "daily", nextMs: nil)
            ],
            liveChecklists: [
                FleetLiveChecklist(botID: builder, botName: "Builder", launchKey: "k1", steps: [.init(title: "Compile release", status: "in_progress")])
            ],
            todos: [
                FleetBotTodo(id: 1, botID: builder, botName: "Builder", title: "Test release", status: "queued", source: "bot", createdMs: 100, updatedMs: 100),
                FleetBotTodo(id: 2, botID: builder, botName: "Builder", title: "Hidden helper", status: "in_progress", source: "helper", createdMs: 100, updatedMs: 100)
            ]
        )
        #expect(store.fleetTodoOpenCount == 1)
        store.inspectorTodosScope = .currentBot
        try await withAccessibleBlock(BotTodosPanel(bot: botA).frame(width: 280), fixture: fixture, size: .init(width: 280, height: 320)) { host in
            let text = try await mountedText(host)
            #expect(text.contains("No open todos for Jarvis"))
            #expect(text.contains("Show all fleet todos (1)"))
            #expect(!text.contains("Hand-offs"))
            #expect(!text.contains("Secret handoff ask"))
        }

        let excluded = ["Streaming step", "Cut release tag", "Secret handoff ask", "Keep CI green", "Morning standup",
                        "Compile release", "Hidden helper", "Live Steps", "Promises", "Hand-offs", "Goals", "Check-ins"]
        store.inspectorTodosScope = .allFleet
        try await withAccessibleBlock(BotTodosPanel(bot: botA).frame(width: 280), fixture: fixture, size: .init(width: 280, height: 320)) { host in
            let text = try await mountedText(host)
            #expect(text.contains("1 open"))
            #expect(text.contains("Test release"))
            for title in excluded { #expect(!text.contains(title)) }
        }

        try await withAccessibleBlock(FleetTodosView(), fixture: fixture) { host in
            let text = try await mountedText(host)
            #expect(text.contains("Test release"))
            for title in excluded { #expect(!text.contains(title)) }
        }
        store.fleetTodosByServer = [:]
        #expect(store.fleetTodoOpenCount == 0)
    }

    @Test func botTodosPanelOmitsCheckinsInBothScopesWhileKeepingHashMentions() async throws {
        let botA = Bot(name: "Jarvis", backend: .herdr)
        let fixture = ServerFixture { _ in (404, [:]) }
        let store = fixture.store
        store.launchWorkEnabled = false
        store.saveHerdrServers([fixture.server])
        store.bots = [botA]

        store.fleetTodosByServer[fixture.server.id] = FleetTodosResponse(
            generatedMs: 1_745_000_000_000,
            promises: [],
            handoffs: [],
            goals: [],
            checkins: [
                FleetCheckinTodo(id: 66, botID: botA.id.uuidString.lowercased(), botName: "Jarvis", text: "Daily check-in #66", schedule: "daily 09:00", nextMs: nil)
            ],
            liveChecklists: []
        )

        // '#' autocomplete still includes #checkin-66.
        let mentions = store.todoMentionItems(for: botA)
        #expect(mentions.contains { $0.token == "#checkin-66" && $0.title == "Daily check-in #66" })

        store.inspectorTodosScope = .currentBot
        try await withAccessibleBlock(BotTodosPanel(bot: botA).frame(width: 280), fixture: fixture, size: .init(width: 280, height: 320)) { host in
            let text = try await mountedText(host)
            #expect(text.contains("No open todos for Jarvis."))
            #expect(!text.contains("Scheduled Check-ins"))
            // `check-in #66` avoids Vision OCR flakiness on "Daily" ("Dally" at .caption size).
            #expect(!text.contains("check-in #66"))
        }

        store.inspectorTodosScope = .allFleet
        try await withAccessibleBlock(BotTodosPanel(bot: botA).frame(width: 280), fixture: fixture, size: .init(width: 280, height: 320)) { host in
            let text = try await mountedText(host)
            #expect(text.contains("No open todos across the fleet."))
            #expect(!text.contains("Scheduled Check-ins"))
            #expect(!text.contains("check-in #66"))
        }
    }

    @Test func refreshFleetTodosMarks404ServersUnsupported() async {
        let fixture = ServerFixture { _ in (404, [:]) }
        let store = fixture.store
        let ok = await store.refreshFleetTodos(for: fixture.server)
        #expect(!ok)
        #expect(store.fleetTodosUnsupported.contains(fixture.server.id))
        #expect(store.fleetTodosByServer[fixture.server.id] == nil)
    }

    // MARK: - 5. Zero-Token Auto Todo Queue (Priority Order, Collapsed Done, # Autocomplete, HTTP Moderation)

    @Test func botTodosPanelOrdersFailedInProgressQueuedCollapsesDoneAndExcludesHandoffs() async throws {
        let botA = Bot(name: "Jarvis", backend: .herdr)
        let botB = Bot(name: "Builder", backend: .herdr)
        let botAID = botA.id.uuidString.lowercased()
        let botBID = botB.id.uuidString.lowercased()
        let fixture = ServerFixture { _ in (404, [:]) }
        let store = fixture.store
        store.launchWorkEnabled = false
        store.saveHerdrServers([fixture.server])
        store.bots = [botA, botB]

        let nowMs = Int64(Date().timeIntervalSince1970 * 1000)
        // Supply todos in scrambled order to verify strict priority ordering in UI.
        store.fleetTodosByServer[fixture.server.id] = FleetTodosResponse(
            generatedMs: nowMs,
            promises: [],
            handoffs: [
                FleetHandoffTodo(
                    id: 99,
                    kind: "handoff",
                    state: "open",
                    senderID: botAID,
                    senderName: "Jarvis",
                    receiverID: botBID,
                    receiverName: "Builder",
                    text: "Forbidden handoff item",
                    createdMs: nowMs - 1000,
                    deadlineMs: nil
                )
            ],
            goals: [],
            checkins: [],
            liveChecklists: [],
            todos: [
                FleetBotTodo(
                    id: 211, botID: botAID, botName: "Jarvis", title: "Zombie helper",
                    status: "failed", source: "helper", helperName: "zombie",
                    createdMs: nowMs - 1000, updatedMs: nowMs
                ),
                FleetBotTodo(
                    id: 4,
                    botID: botAID,
                    botName: "Jarvis",
                    title: "Shipped earlier today",
                    status: "done",
                    source: "bot",
                    createdMs: nowMs - 7_200_000,
                    updatedMs: nowMs - 3_600_000,
                    completedMs: nowMs - 3_600_000
                ),
                FleetBotTodo(
                    id: 3,
                    botID: botAID,
                    botName: "Jarvis",
                    title: "Queued release notes",
                    status: "queued",
                    source: "user",
                    eta: "~10m",
                    createdMs: nowMs - 5_000,
                    updatedMs: nowMs - 5_000
                ),
                FleetBotTodo(
                    id: 2,
                    botID: botAID,
                    botName: "Jarvis",
                    title: "Smooth chat scroll",
                    status: "in_progress",
                    source: "bot",
                    createdMs: nowMs - 120_000,
                    updatedMs: nowMs - 120_000
                ),
                FleetBotTodo(
                    id: 5,
                    botID: botAID,
                    botName: "Jarvis",
                    title: "Independent review branch",
                    status: "in_review",
                    source: "bot",
                    detail: "Awaiting review",
                    createdMs: nowMs - 240_000,
                    updatedMs: nowMs - 90_000
                ),
                FleetBotTodo(
                    id: 1,
                    botID: botAID,
                    botName: "Jarvis",
                    title: "Nightly test runner",
                    status: "failed",
                    source: "bot",
                    detail: "Timed out after 30m without answering",
                    createdMs: nowMs - 1_900_000,
                    updatedMs: nowMs - 60_000
                ),
            ]
        )

        #expect(store.fleetTodosByServer[fixture.server.id]?.openBadgeCount == 4)
        store.inspectorTodosScope = .currentBot
        try await withAccessibleBlock(BotTodosPanel(bot: botA).frame(width: 300), fixture: fixture, size: .init(width: 300, height: 640)) { host in
            let text = try await mountedText(host)
            // 4 open items (failed + in_review + in_progress + queued); done is collapsed, handoff excluded.
            #expect(!text.contains("Zombie helper"))
            #expect(!text.contains("#helper-zombie"))
            #expect(text.contains("1 failed"))
            #expect(text.contains("4 open"))
            #expect(text.contains("Add todo"))
            #expect(text.contains("Failed"))
            #expect(text.contains("Timed out after 30m without answering"))
            #expect(text.contains("In review"))
            #expect(text.contains("Awaiting review"))
            #expect(text.contains("In progress"))
            #expect(text.contains("Queued"))
            #expect(text.contains("ETA ~10m"))
            #expect(text.contains("Completed today (1)"))
            // Collapsed by default: done item body shouldn't clutter the expanded queue.
            #expect(!text.contains("Shipped earlier today"))
            // Zero handoffs mixed in.
            #expect(!text.contains("Forbidden handoff item"))
            #expect(!text.contains("Hand-offs"))

            // Strict priority order in rendered hierarchy: Failed -> In Review -> In Progress -> Queued -> Completed today.
            let failedRange = try #require(text.range(of: "Nightly test runner"))
            let inReviewRange = try #require(text.range(of: "Independent review branch"))
            let inProgressRange = try #require(text.range(of: "Smooth chat scroll"))
            let queuedRange = try #require(text.range(of: "Queued release notes"))
            let completedRange = try #require(text.range(of: "Completed today (1)"))
            #expect(failedRange.lowerBound < inReviewRange.lowerBound)
            #expect(inReviewRange.lowerBound < inProgressRange.lowerBound)
            #expect(inProgressRange.lowerBound < queuedRange.lowerBound)
            #expect(queuedRange.lowerBound < completedRange.lowerBound)
        }
    }

    @Test func hashAutocompleteRanksBotTodosByScopeAndPriorityWithHelperTokens() {
        let botA = Bot(name: "Jarvis", backend: .herdr)
        let botB = Bot(name: "Builder", backend: .herdr)
        let botAID = botA.id.uuidString.lowercased()
        let botBID = botB.id.uuidString.lowercased()
        let fixture = ServerFixture { _ in (404, [:]) }
        let store = fixture.store
        store.saveHerdrServers([fixture.server])
        store.bots = [botA, botB]

        store.fleetTodosByServer[fixture.server.id] = FleetTodosResponse(
            generatedMs: 1_800_000_000_000,
            promises: [],
            handoffs: [
                FleetHandoffTodo(
                    id: 77,
                    kind: "handoff",
                    state: "open",
                    senderID: botAID,
                    senderName: "Jarvis",
                    receiverID: botBID,
                    receiverName: "Builder",
                    text: "Never appear in hash autocomplete",
                    createdMs: 100,
                    deadlineMs: nil
                )
            ],
            goals: [],
            checkins: [],
            liveChecklists: [],
            todos: [
                FleetBotTodo(id: 50, botID: botBID, botName: "Builder", title: "Other bot failed helper", status: "failed", source: "helper", helperName: "other-fail", detail: "Crash", createdMs: 10, updatedMs: 50),
                FleetBotTodo(id: 51, botID: botAID, botName: "Jarvis", title: "Queued deploy", status: "queued", source: "user", eta: "~15m", createdMs: 20, updatedMs: 20),
                FleetBotTodo(id: 52, botID: botAID, botName: "Jarvis", title: "Active helper task", status: "in_progress", source: "helper", helperName: "smooth-chat-scroll", createdMs: 30, updatedMs: 30),
                FleetBotTodo(id: 55, botID: botAID, botName: "Jarvis", title: "Awaiting sign-off helper", status: "in_review", source: "helper", helperName: "review-gate", detail: "Awaiting review", createdMs: 35, updatedMs: 35),
                FleetBotTodo(id: 53, botID: botAID, botName: "Jarvis", title: "Failed helper task", status: "failed", source: "helper", helperName: "broken-build", detail: "Timed out", createdMs: 40, updatedMs: 40),
                FleetBotTodo(id: 54, botID: botAID, botName: "Jarvis", title: "Done task excluded", status: "done", source: "bot", createdMs: 5, updatedMs: 60, completedMs: 60),
            ]
        )

        let items = store.todoMentionItems(for: botA)
        // Current bot's failed -> in_review -> in_progress -> queued come first, followed by other bot's failed; done & handoffs excluded.
        #expect(items.map(\.token) == ["#helper-broken-build", "#helper-review-gate", "#helper-smooth-chat-scroll", "#todo-51", "#helper-other-fail"])
        #expect(items.prefix(4).allSatisfy { $0.isCurrentBot })
        #expect(items[1].subtitle?.contains("In review") == true)
        #expect(items[1].subtitle?.contains("Awaiting review") == true)
        #expect(items.last?.isCurrentBot == false)
        #expect(!items.contains { $0.title.contains("Done task excluded") })
        #expect(!items.contains { $0.title.contains("Never appear") })

        // Typing #helper matches helper-linked todos; typing #todo-51 matches the queued todo.
        let helperMatches = TodoMention.suggestions(for: "helper", in: items)
        #expect(helperMatches.map(\.token) == ["#helper-broken-build", "#helper-review-gate", "#helper-smooth-chat-scroll", "#helper-other-fail"])
        let todoMatches = TodoMention.suggestions(for: "todo-51", in: items)
        #expect(todoMatches.map(\.token) == ["#todo-51"])
        #expect(TodoMention.complete("Check #smooth", with: items[2]) == "Check #helper-smooth-chat-scroll (Active helper task) ")
        #expect(TodoMention.complete("Prioritize #todo-51", with: items[3]) == "Prioritize #todo-51 (Queued deploy) ")
    }

    @Test func todoMutationRefreshCannotBeOverwrittenByAnOlderPoll() async throws {
        final class PollCounter: @unchecked Sendable {
            private let lock = NSLock()
            private var count = 0

            func next() -> Int {
                lock.withLock {
                    count += 1
                    return count
                }
            }
        }

        let counter = PollCounter()
        let fixture = ServerFixture { request in
            guard request.url?.path == "/api/fleet/todos" else { return (404, [:]) }
            if counter.next() == 1 {
                return (200, MockHTTPProtocol.Delayed(after: .seconds(1), status: 200, body: ["generated_ms": 10]))
            }
            return (200, ["generated_ms": 20])
        }
        let olderPoll = Task { await fixture.store.refreshFleetTodos(for: fixture.server) }
        try await waitUntil(timeout: .seconds(5)) { fixture.paths.contains("/api/fleet/todos") }
        let refreshed = await fixture.store.refreshFleetTodos(for: fixture.server, afterMutation: true)
        let oldApplied = await olderPoll.value

        #expect(refreshed)
        #expect(!oldApplied)
        #expect(fixture.store.fleetTodosByServer[fixture.server.id]?.generatedMs == 20)
        #expect(fixture.store.fleetTodosInFlight.isEmpty)
    }

    @Test func renameTodoSendsTitleWithoutChangingTaskStatus() async throws {
        let botID = UUID().uuidString.lowercased()
        let todo = FleetBotTodo(id: 7, botID: botID, botName: "Jarvis", title: "OAuth", status: "failed",
                               source: "bot", detail: "Waiting for access", createdMs: 1, updatedMs: 1)
        let fixture = ServerFixture { request in
            let row: [String: Any] = [
                "id": 7, "bot_id": botID, "bot_name": "Jarvis", "title": "Google OAuth setup",
                "status": "failed", "source": "bot", "detail": "Waiting for access",
                "created_ms": 1, "updated_ms": 2,
            ]
            if request.httpMethod == "PATCH", request.url?.path == "/api/bots/\(botID)/todos/7",
               let body = request.bodyData,
               let patch = try? JSONSerialization.jsonObject(with: body) as? [String: String],
               patch == ["title": "Google OAuth setup"] {
                return (200, ["todo": row])
            }
            if request.url?.path == "/api/fleet/todos" {
                return (200, ["todos": [row]])
            }
            return (400, [:])
        }
        try await fixture.store.renameTodo(todo, title: "Google OAuth setup", on: fixture.server)
        let updated = try #require(fixture.store.fleetTodosByServer[fixture.server.id]?.trackedTodos.first)
        #expect(updated.title == "Google OAuth setup")
        #expect(updated.isFailed)
        #expect(updated.detail == "Waiting for access")
    }

    @Test func storeCreateAndUpdateTodoCallBotTodoEndpointsAndRefreshSnapshot() async throws {
        final class StateBox: @unchecked Sendable {
            private let lock = NSLock()
            private var paths: [String] = []
            private var status = "queued"

            func record(_ entry: String) {
                lock.withLock { paths.append(entry) }
            }

            func setStatus(_ next: String) {
                lock.withLock { status = next }
            }

            func currentStatus() -> String {
                lock.withLock { status }
            }

            func recordedPaths() -> [String] {
                lock.withLock { paths }
            }
        }

        let botA = Bot(name: "Jarvis", backend: .herdr)
        let botAID = botA.id.uuidString.lowercased()
        let box = StateBox()

        let fixture = ServerFixture { request in
            let method = request.httpMethod ?? "GET"
            let path = request.url?.path ?? ""
            box.record("\(method) \(path)")

            if method == "POST", path == "/api/bots/\(botAID)/todos" {
                return (201, [
                    "todo": [
                        "id": 7,
                        "bot_id": botAID,
                        "bot_name": "Jarvis",
                        "title": "Smoke test release",
                        "status": "queued",
                        "source": "user",
                        "eta": "~5m",
                        "created_ms": 1000,
                        "updated_ms": 1000,
                    ]
                ])
            }
            if method == "PATCH", path == "/api/bots/\(botAID)/todos/7" {
                box.setStatus("done")
                return (200, [
                    "todo": [
                        "id": 7,
                        "bot_id": botAID,
                        "bot_name": "Jarvis",
                        "title": "Smoke test release",
                        "status": "done",
                        "source": "user",
                        "eta": "~5m",
                        "created_ms": 1000,
                        "updated_ms": 2000,
                        "completed_ms": 2000,
                    ]
                ])
            }
            if method == "GET", path == "/api/fleet/todos" {
                let status = box.currentStatus()
                return (200, [
                    "generated_ms": 2000,
                    "promises": [],
                    "handoffs": [],
                    "goals": [],
                    "checkins": [],
                    "live_checklists": [],
                    "todos": [[
                        "id": 7,
                        "bot_id": botAID,
                        "bot_name": "Jarvis",
                        "title": "Smoke test release",
                        "status": status,
                        "source": "user",
                        "eta": "~5m",
                        "created_ms": 1000,
                        "updated_ms": 2000,
                    ]],
                ])
            }
            return (404, [:])
        }
        let store = fixture.store
        store.saveHerdrServers([fixture.server])
        store.bots = [botA]

        let created = try await store.createTodo(
            for: botAID,
            title: "Smoke test release",
            status: "queued",
            eta: "~5m",
            on: fixture.server
        )
        #expect(created.id == 7)
        #expect(created.status == "queued")
        #expect(store.fleetTodosByServer[fixture.server.id]?.todos.first?.status == "queued")

        let updated = try await store.updateTodo(created, status: "done", on: fixture.server)
        #expect(updated.status == "done")
        #expect(store.fleetTodosByServer[fixture.server.id]?.todos.first?.status == "done")

        let calls = box.recordedPaths()
        #expect(calls.contains("POST /api/bots/\(botAID)/todos"))
        #expect(calls.contains("PATCH /api/bots/\(botAID)/todos/7"))
    }
}

extension TodosPanelAndHashMentionTests {
    @Test func todoApprovalResponseImmediatelyUpdatesBlockedRows() throws {
        let json = #"""
        {
          "todo": {"id":1,"bot_id":"bot","bot_name":"RunStage","title":"Accept voice","status":"done","updated_ms":2},
          "unblocked": [{"id":2,"bot_id":"bot","bot_name":"RunStage","title":"Animate","depends_on":[1],"updated_ms":2}]
        }
        """#
        let update = try JSONDecoder().decode(HerdrClient.BotTodoEnvelope.self, from: Data(json.utf8))
        var snapshot = FleetTodosResponse(todos: [
            FleetBotTodo(id: 1, botID: "bot", botName: "RunStage", title: "Accept voice", status: "in_review", source: "bot"),
            FleetBotTodo(id: 2, botID: "bot", botName: "RunStage", title: "Animate", status: "queued", source: "bot",
                         dependsOn: [1], blockedBy: [1])
        ])
        snapshot.applyTodoUpdate(update.todo, unblocked: update.unblocked ?? [])
        #expect(snapshot.todos.first(where: { $0.id == 1 })?.isDone == true)
        #expect(snapshot.todos.first(where: { $0.id == 2 })?.isReady == true)

        let olderJSON = #"{"todo":{"id":1,"bot_id":"bot","bot_name":"RunStage","title":"Accept voice","status":"done"}}"#
        let older = try JSONDecoder().decode(HerdrClient.BotTodoEnvelope.self, from: Data(olderJSON.utf8))
        #expect(older.todo.isDone)
        #expect(older.unblocked == nil)
    }
}
