import Foundation
import Testing
@testable import AgentApp

// Helper agents of a Herdr bot: what the bridge lists, what the bot's agent is told, which bots are read and when,
// and looking into one.

@MainActor private func helperStore() -> AppStore {
    let store = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
    store.saveHerdrServer(store.herdrServers[0], token: "t")
    return store
}

private func decoded<T: Decodable>(_ type: T.Type, _ json: String) throws -> T {
    let decoder = JSONDecoder(); decoder.keyDecodingStrategy = .convertFromSnakeCase
    return try decoder.decode(type, from: Data(json.utf8))
}

private let listingJSON = """
{"core":"c0","parent":{"address":"t2x","created_ms":1794843679838},"limit":3,"stop_after_seconds":60,"helpers":[
 {"address":"t31","created_ms":1794843760636,"name":"two","terminal":"two-t2x","template":"one","model":"some-model","difficulty":"easy","task":"Reply with exactly:\\ntwo ok","started_ms":1794843760415,"state":"live","status":{"state":"done"},"reason":null,"answered":true,"reply":{"id":182,"text":"follow-up ok","at_ms":1794843937842,"truncated":false}},
 {"address":"t32","created_ms":1794843765312,"name":"three","state":"live","status":{"state":"working"},"answered":false,"reply":null},
 {"address":"t33","created_ms":1,"name":"four","state":"finished","status":null,"reason":"killed","answered":true},
 {"address":"t34","created_ms":2,"name":"five","state":"gone","some_later_field":7}]}
"""

@Test func herdrHelpersDecodeAsTheBridgeListsThem() throws {
    let list = try decoded(HerdrClient.Helpers.self, listingJSON)
    #expect(list.core == "c0" && list.limit == 3 && list.stopAfterSeconds == 60 && list.parent == HerdrClient.AgentRef(address: "t2x", createdMs: 1794843679838))
    #expect(list.helpers.map(\.name) == ["two", "three", "four", "five"] && list.helpers[0].id == "t31/1794843760636")
    #expect(list.helpers[0].runLine == "some-model" && list.helpers[0].difficultyLine == "Easy task" && list.helpers[0].reply?.text == "follow-up ok" && list.helpers[1].runLine.isEmpty)
    #expect(list.helpers.map(\.statusLine) == ["Answered", "Working", "Answered", "Session ended"])
    #expect(list.helpers.map(\.isLive) == [true, true, false, false] && list.helpers.map(\.isWorking) == [false, true, false, false])
    #expect(HerdrHelperRow.fragment(list.helpers[0]) == "Answered · some-model" && HerdrHelperRow.fragment(list.helpers[1]) == "Working")
    #expect(HerdrHelpersSection.count(list) == "2 of 3 running")
    #expect(HerdrHelpersSection.count(HerdrClient.Helpers(core: "c", parent: list.parent, helpers: [list.helpers[1]])) == "1 running")
    let waiting = HerdrClient.Helper(address: "a", createdMs: 1, name: "n", state: "live", status: .init(state: "blocked"))
    let failed = HerdrClient.Helper(address: "a", createdMs: 1, name: "n", state: "live", status: .init(state: "error"))
    let starting = HerdrClient.Helper(address: "a", createdMs: 1, name: "n", state: "live"), quiet = HerdrClient.Helper(address: "a", createdMs: 1, name: "n", state: "finished")
    #expect([waiting, failed, starting, quiet].map(\.statusLine) == ["Waiting for an answer in its terminal", "Reported an error", "Starting", "Stopped without an answer"])
    // Only a running helper held at a question gets the card that opens its terminal to answer.
    let signIn = HerdrClient.Helper(address: "a", createdMs: 1, name: "n", state: "live", status: .init(state: "blocked", kind: "auth"))
    let ended = HerdrClient.Helper(address: "a", createdMs: 1, name: "n", state: "finished", status: .init(state: "blocked"))
    #expect([waiting, signIn, failed, starting, ended].map(HerdrHelperView.waitsForAnswer) == [true, true, false, false, false])
    #expect(HerdrHelperView.waitTitle(waiting) == "n is waiting for your answer" && HerdrHelperView.waitTitle(signIn) == "n needs you to sign in")
}

@Test func nativeCodexChildrenKeepTheirOwningLaunchAndCore() throws {
    let list = try decoded(HerdrClient.Helpers.self, """
        {"core":"c1","parent":{"address":"t2","created_ms":10},"helpers":[],"codex_threads":[
        {"id":"child","parent":"root","name":"Atlas","created_ms":15,"state":"working","task":"Read logs","reply":"","model":"qa"}]}
        """)
    let thread = try #require(list.codexThreads?.first)
    #expect(list.hasSidebarSessions && list.sidebarSessions.isEmpty)
    #expect(thread.name == "Atlas" && thread.task == "Read logs" && thread.statusLine == "Working")
    let terminal = LiveTerminal(thread: thread, owner: list.parent, core: list.core)
    #expect(terminal.id == .codexThread(core: "c1", owner: list.parent, thread: "child"))
    #expect(terminal.id != LiveTerminal(thread: thread, owner: .init(address: "t2", createdMs: 20), core: list.core).id)
    #expect(terminal.id != LiveTerminal(thread: thread, owner: list.parent, core: "c2").id)
    let legacy = try decoded(HerdrClient.Helpers.self, """
        {"core":"c1","parent":{"address":"t2","created_ms":10},"helpers":[]}
        """)
    #expect(!legacy.hasSidebarSessions && legacy.codexThreads == nil)
}

@Test func claudeChildOpensItsOwnActivityWithoutAChildTerminal() throws {
    let list = try decoded(HerdrClient.Helpers.self, """
        {"core":"c","parent":{"address":"t1","created_ms":4},"helpers":[],"claude_threads":[
        {"id":"a123","runtime":"claude","parent":"p","name":"Check parser","created_ms":6,"state":"answered","task":"Read errors","reply":"OK"}]}
        """)
    let child = try #require(list.nativeThreads.first)
    #expect(list.hasSidebarSessions && list.codexThreads == nil && child.provider == .claude)
    let target = LiveTerminal(thread: child, owner: list.parent, core: list.core)
    #expect(target.id == .claudeThread(core: "c", owner: list.parent, thread: "a123"))
    #expect(target.detail == "Claude session" && target.id.child?.runtime == .claude)
}

@Test func openCodeChildUsesItsOwnActivityEndpoint() throws {
    let list = try decoded(HerdrClient.Helpers.self, """
        {"core":"core","parent":{"address":"t7","created_ms":5},"helpers":[],"opencode_threads":[
        {"id":"ses_reader","runtime":"opencode","parent":"ses_parent","name":"Reader","created_ms":12,"state":"working","task":"Read logs","reply":""}]}
        """)
    let child = try #require(list.nativeThreads.first)
    let target = LiveTerminal(thread: child, owner: list.parent, core: list.core)
    #expect(list.hasSidebarSessions && target.detail == "OpenCode session")
    #expect(target.id == .opencodeThread(core: "core", owner: list.parent, thread: "ses_reader"))
    #expect(target.id.child?.runtime == .opencode)
}

@Test func archivedCodexActivityFromAnOlderWorkspaceHasNoInterruptTarget() throws {
    let archived = try decoded(HerdrClient.ThreadActivity.self, """
        {"transcript":"Task Read logs","state":"answered"}
        """)
    let live = try decoded(HerdrClient.ThreadActivity.self, """
        {"transcript":"Task Read logs","state":"working","active_turn":"second-turn"}
        """)
    #expect(archived.activeTurn == nil && archived.state == "answered")
    #expect(live.activeTurn == "second-turn" && live.state == "working")
}

/// #todo-6765: the line under a helper's name is its state and its model; the tool or file is in the tooltip.
@Test func sidebarHelperShowsOnlyItsStateAndModel() {
    var helper = HerdrClient.Helper(address: "r", createdMs: 1, name: "checks", model: "claude-opus-5-6", modelLabel: "Opus 5.6", task: "Run CI",
                                    sidebarSummary: "Read · flame.png", state: "live", status: .init(state: "working"))
    #expect(HerdrHelperRow.fragment(helper) == "Working · Opus 5.6")
    #expect(HerdrHelperRow.tooltip(helper) == "checks · Opus 5.6 · Working · Read · flame.png · Run CI")
    helper.sidebarSummary = nil
    #expect(HerdrHelperRow.tooltip(helper) == "checks · Opus 5.6 · Working · Run CI", "the assignment is there once")
    helper.status = .init(state: "blocked")
    #expect(HerdrHelperRow.fragment(helper) == "Needs input · Opus 5.6")
    #expect(HerdrHelperRow.tooltip(helper) == "checks · Opus 5.6 · Waiting for an answer in its terminal · Run CI")
}

@Test func sidebarDistinguishesCurrentWorkFromAnEarlierReply() {
    let reply = HerdrClient.Helper.Reply(id: 1, text: "14 call sites\nupdated.")
    var helper = HerdrClient.Helper(address: "r", createdMs: 4, name: "tests", task: "Run CI", state: "live",
                                    status: .init(state: "working"), answered: true, reply: reply)
    #expect(HerdrHelperRow.fragment(helper) == "Working")
    helper.status = .init(state: "blocked")
    #expect(HerdrHelperRow.fragment(helper) == "Needs input")
    helper.status = .init(state: "error")
    #expect(HerdrHelperRow.fragment(helper) == "Reported an error")
    let archived = HerdrClient.Helper(address: "r", createdMs: 4, name: "tests", state: "gone", answered: true, reply: reply)
    #expect(archived.statusLine == "Answered" && HerdrHelperRow.fragment(archived) == "Answered")
    #expect(HerdrHelperRow.tooltip(archived) == "tests · Answered · 14 call sites updated.")
    #expect(HerdrHelperRow.brief(String(repeating: "a", count: 500)).count == 201)
    let stopped = HerdrClient.Helper(address: "r", createdMs: 4, name: "tests", state: "finished")
    #expect(HerdrHelperRow.fragment(stopped) == "Stopped" && HerdrHelperRow.tooltip(stopped) == "tests · Stopped without an answer")
}

/// A helper's terminal is named by the agent that started it; it is never taken for a bot's own agent.
@Test func aHelperIsNotABotsAgent() async throws {
    let workspace = try decoded(HerdrClient.Workspace.self, """
    {"core":"c0","version":"1","templates":[],"agents":[
     {"address":"t2x","created_ms":10,"name":"jarvis-abc123","state":"live","template":"one","status":{"state":"working"}},
     {"address":"t31","created_ms":11,"name":"abc123-t2x","state":"live","template":"one","status":null,"parent":{"address":"t2x","created_ms":10}},
     {"address":"t40","created_ms":12,"name":"other-ffffff","state":"live","template":"one","status":null}]}
    """)
    let client = HerdrClient(baseURL: URL(string: "http://127.0.0.1:8787")!, token: "t")
    #expect(client.liveAgent(named: "jarvis-abc123", in: workspace)?.address == "t2x" && client.liveAgent(named: "renamed-abc123", in: workspace)?.address == "t2x")
    #expect(client.liveAgent(named: "x-t2x", in: workspace) == nil)
    #expect(workspace.agents[1].parent == workspace.agents[0].ref && workspace.agents[0].parent == nil)
    let none = try await client.helpers(of: workspace.agents[2], in: workspace)
    #expect(none == nil, "an agent with no helper in the workspace costs no request")
}

@Test func aHelpersTerminalReadsAsPlainLines() {
    #expect(HerdrClient.screenText("\r\n\u{1B}[1mbold\u{1B}[0m line   \r\n\u{1B}]0;title\u{07}next\u{08}\n\n") == "bold line\nnext")
    #expect(HerdrClient.screenText(String(repeating: "0123456789\n", count: 10_000)).utf8.count <= HerdrClient.screenBytes)
    let log = HerdrClient.HelperLog(replies: [.init(id: 1, kind: "reply", text: "saved")], draft: "so far")
    #expect(log.latestReply(answered: false) == "so far" && log.latestReply(answered: true) == "saved" && HerdrClient.HelperLog().latestReply(answered: true) == nil)
}

/// The note says how to start a helper and how to choose its difficulty, and names no model: the server picks it.
@Test func theHelperNoteNamesTheCommandAndNoModel() {
    let note = HerdrHelperNote.text
    #expect(note.contains("swarmhub-herdr helper start --difficulty easy|medium|hard") && note.contains("helper wait NAME") && note.utf8.count < 1_500)
    #expect(note.contains("--worktree[=BRANCH]") && note.contains("--after \"NEXT STEP\"") && note.contains("Avoid `helper wait NAME` in main chat"))
    #expect(note.contains("reply <20s") && note.contains("no inline research, web searches, or `npx`/build/test scans first") && note.contains("offload step 1") && note.contains("end your main turn immediately"))
    #expect(note.contains("not detached shell scripts") && note.contains("show in the sidebar"))
    #expect(note.contains("helper after NAME") && note.contains("before ending your turn"))
    #expect(note.contains("easy for small mechanical edits, medium for normal features and fixes, hard for design-heavy or risky work"))
    #expect(note.contains("the person's helper model choice for this bot or its default for the difficulty") && note.contains("stops a helper a short while after it has answered"))
    #expect(note.contains("easy|medium|hard --kind KIND ") && note.contains("KIND: vision_video_3d, coding, architecture_review, research_long_ctx, ops_quick or writing_pl."))
    let once = (marker: HerdrHelperNote.marker, note: note)
    #expect(HerdrClient.notes(reminder: nil, once: [once], tasks: ["hello"]) == [note], "a running agent that never read it is told")
    #expect(HerdrClient.notes(reminder: "r", once: [once], tasks: ["Standing instructions…\n" + note, "hello"]) == ["r"], "one that read it is not told again")
    #expect(HerdrClient.notes(reminder: nil, once: [], tasks: []).isEmpty && HerdrClient.notes(reminder: note, once: [once, once], tasks: []) == [note], "and never twice in one message")
}

/// Helpers are for every Herdr bot: the switch is on until its person turns it off, and the notes never shorten
/// the bot's own instructions.
@MainActor @Test func everyHerdrBotIsToldAboutHelpersUnlessItsSwitchIsOff() throws {
    let store = helperStore()
    let jarvis = Bot(name: "Jarvis", persona: String(repeating: "x", count: 9_000), backend: .herdr), plain = Bot(name: "Plain", backend: .herdr), old = Bot(name: "Old", backend: .mock)
    store.bots = [jarvis, plain, old]
    #expect(store.startsHerdrHelpers(jarvis) && store.startsHerdrHelpers(plain) && !store.startsHerdrHelpers(old), "on for every Herdr bot, and only for those")
    let told = try store.herdrBackend(for: plain)
    let operational = try #require(HerdrBackend.operationalApprovals)
    #expect(operational.contains("independent, complete, readable copy"))
    #expect(told.helperNote == HerdrHelperNote.text && told.launchInstructions == operational + "\n\n" + HerdrBackend.choiceNote + "\n\n" + HerdrBackend.draftNote + "\n\n" + HerdrBotAsk.note(main: nil) + "\n\n" + HerdrHelperNote.text + "\n\n" + HerdrBotMessage.note + "\n\n" + HerdrBackend.publishNote + "\n\n" + HerdrBotMessage.roster(["Jarvis"]), "a bot with the default instructions gets the notes alone")
    store.setCanManageBots(jarvis, true)
    let main = try store.herdrBackend(for: jarvis)
    #expect(main.helperNote == HerdrHelperNote.text && main.creationNote == AppStore.herdrCreationNote && main.askNote == nil)
    let launch = try #require(main.launchInstructions)
    #expect(launch.hasSuffix(HerdrModelRequest.brief + "\n\n" + HerdrBackend.choiceNote + "\n\n" + HerdrBackend.draftNote + "\n\n" + AppStore.herdrCreationNote + "\n\n" + HerdrHelperNote.text + "\n\n" + HerdrBotMessage.note + "\n\n" + HerdrAboutYou.how + "\n\n" + HerdrBackend.publishNote + "\n\n" + HerdrBotMessage.roster(["Plain"])) && launch.hasPrefix(String(repeating: "x", count: 6_990)), "the notes come after the bot's own instructions and do not shorten them")
    let budget = HerdrClient.firstMessageBudget(instructions: launch, hasFiles: false)
    let text = String(repeating: "m", count: budget)
    let first = HerdrClient.firstTask(text, instructions: launch)
    #expect(first.utf8.count <= HerdrClient.taskBytes && first.contains(HerdrHelperNote.text) && first.hasSuffix(text))
    #expect(throws: BackendError.self) { try HerdrClient.validateMessage(text + "m", limit: budget) }
    store.setStartsHerdrHelpers(false, for: jarvis)
    let off = try store.herdrBackend(for: jarvis)
    #expect(!store.startsHerdrHelpers(jarvis) && off.helperNote == nil && off.creationNote != nil && store.startsHerdrHelpers(plain), "its own switch turns it off for that bot only")
    #expect(off.notes.map(\.marker) == [HerdrBackend.operationalMarker, HerdrModelRequest.marker, HerdrBackend.choiceMarker, HerdrBackend.draftMarker, HerdrBotRequest.marker, HerdrBotMessage.marker, HerdrAboutYou.marker, HerdrBackend.publishMarker] && told.notes.map(\.marker) == [HerdrBackend.operationalMarker, HerdrBackend.choiceMarker, HerdrBackend.draftMarker, HerdrBotAsk.marker, HerdrHelperNote.marker, HerdrBotMessage.marker, HerdrBackend.publishMarker])
}

@MainActor @Test func aHelperOpensInPlaceOfItsBotsChat() async throws {
    let store = helperStore()
    let jarvis = Bot(name: "Jarvis", backend: .herdr), other = Bot(name: "Other", backend: .herdr)
    store.bots = [jarvis, other]
    let list = try decoded(HerdrClient.Helpers.self, listingJSON)
    store.herdrHelpers[jarvis.id] = list
    store.open(other)
    jarvis.unreadCount = 1
    store.open(list.helpers[1], of: jarvis)
    #expect(!store.showsDirectChat(jarvis) && jarvis.unreadCount == 1)
    store.directReplyArrived(ChatMessage(role: .assistant, content: "The build is ready."), from: jarvis)
    #expect(jarvis.unreadCount == 2)
    #expect(store.selectedBot === jarvis && store.openHerdrHelper == HerdrHelperSelection(botID: jarvis.id, helperID: "t32/1794843765312"))
    #expect(store.isOpen(list.helpers[1], of: jarvis) && !store.isOpen(list.helpers[0], of: jarvis) && !store.isOpen(list.helpers[1], of: other))
    store.open(jarvis)
    #expect(store.showsDirectChat(jarvis) && !jarvis.isUnread)
    store.directReplyArrived(ChatMessage(role: .assistant, content: "Here is the log."), from: jarvis)
    #expect(!jarvis.isUnread)
    #expect(store.openHerdrHelper == nil && store.selectedBot === jarvis, "opening the bot shows its chat again")
    // A bot that was deleted takes its helpers off the screen at the next read; a server with no token shows none.
    store.bots = [other]; store.herdrHelpers[other.id] = list
    store.saveHerdrServer(HerdrServer(id: HerdrServer.defaultID, name: "Lab", kind: .address, address: "http://127.0.0.1:1"), token: nil)
    store.setHerdrToken("", for: store.herdrServers[0])
    await store.refreshHerdrHelpers(on: store.herdrServer(for: other).id)
    #expect(store.herdrHelpers.isEmpty)
}

@MainActor @Test func helperGuidanceSteersItsBusyParentInPlace() async throws {
    let backend = ScriptedTurnBackend()
    let (store, bot) = steerStore(backend)
    let list = try decoded(HerdrClient.Helpers.self, listingJSON)
    let helper = list.helpers[1]
    store.herdrHelpers[bot.id] = list
    let selection = HerdrHelperSelection(botID: bot.id, helperID: helper.id)
    try await startSteerableTurn(store, backend, running: true)
    store.open(helper, of: bot)
    #expect(store.guideHelper(helper, selection: selection, of: bot, instruction: "Use the blue render."))
    try await backend.calls.wait { $0.contains { $0.hasPrefix("steer:") && $0.contains(helper.name) && $0.contains("Use the blue render.") } }
    #expect(store.showsDirectChat(bot))
    await backend.end()
}

@MainActor @Test func groupHelperGuidancePreservesTheGroupDraftAndTargetsItsParent() async throws {
    let backend = ScriptedTurnBackend()
    let (store, bot) = steerStore(backend)
    let other = Bot(name: "Reviewer", backend: .mock)
    store.bots.append(other)
    let quote = ChatMessage(role: .assistant, content: "Group draft reply target")
    let group = GroupChat(name: "Render", memberIDs: [bot.id, other.id], messages: [quote])
    store.groups = [group]
    store.draftReplyIDs[group.id] = quote.id
    let runtime = try #require(HerdrBackend.groupRuntimeName(sessionID: store.turnSessionID(in: group, bot: bot), botID: bot.id))
    let list = try decoded(HerdrClient.Helpers.self, listingJSON)
    let helper = list.helpers[1]
    var selection = HerdrHelperSelection(botID: bot.id, helperID: helper.id, groupRuntime: "retired")
    store.herdrHelpers[selection.parent] = list
    #expect(!store.guideHelper(helper, selection: selection, of: bot, instruction: "Wrong session"))
    selection.groupRuntime = runtime
    store.herdrHelpers[selection.parent] = list
    #expect(store.guideHelper(helper, selection: selection, of: bot, instruction: "Review the lighting."))
    let message = try #require(group.messages.last(where: { $0.role == .user }))
    #expect(message.content == "Review the lighting." && message.metadata[HelperGuidanceKey.helper] == helper.name)
    #expect(message.modelText.contains(helper.name) && message.modelText.hasSuffix("\nReview the lighting."))
    #expect(store.latestGuidance(for: selection, of: bot) === message)
    #expect(message.metadata[TurnWaitCopy.recipients] == bot.id.uuidString && message.replyToID == nil)
    #expect(store.selectedGroup === group && store.draftReplyIDs[group.id] == quote.id)
    #expect(bot.messages.isEmpty && other.messages.isEmpty)
    try await backend.calls.wait { !$0.isEmpty }
    await backend.end()
}

/// The helper settings are the server's: the form offers only what the server listed and sends its own field names back.
@Test func helperSettingsAreEditedWithTheServersOwnChoices() throws {
    let settings = try decoded(HerdrHelperSettings.self, """
    {"policy":{"max_running":3,"stop_after_seconds":90,"difficulties":{"easy":{"template":"one","model":"model-a"},"hard":{"template":"two","model":"model-c"}}},
     "problem":null,"bounds":{"max_running":{"min":0,"max":16},"stop_after_seconds":{"min":5,"max":86400,"default":60}}}
    """)
    var draft = HerdrHelperPolicyDraft(settings)
    #expect(draft.stopUnansweredSeconds == nil && draft.unansweredDelays().isEmpty && draft.policy.body["stop_unanswered_after_seconds"] == nil, "an older server has no such setting and is not sent one")
    #expect(draft.maxRunning == 3 && draft.stopAfterSeconds == 90 && draft.runningRange == 0...16 && draft.stopAfterRange == 5...86_400)
    #expect(draft.tiers == ["easy": .init(template: "one", model: "model-a"), "hard": .init(template: "two", model: "model-c")] && draft.policy == settings.policy && draft.problem == nil)
    #expect(draft.delays() == [15, 30, 60, 90, 120, 300, 900, 3_600], "round delays, and the saved one whatever it is")
    #expect([5, 60, 90, 120, 3_600, 7_200, 86_400].map(HerdrHelperPolicyDraft.delayLabel) == ["5 seconds", "1 minute", "90 seconds", "2 minutes", "1 hour", "2 hours", "24 hours"])
    let offered = [HerdrClient.Template.Model(id: "model-b", label: nil), HerdrClient.Template.Model(id: "model-c", label: nil)]
    draft.setTemplate("two", for: "medium", offered: offered)
    #expect(draft.tiers["medium"] == .init(template: "two", model: "model-b"), "a newly chosen program starts on the first model the server lists for it")
    draft.setTemplate("three", for: "hard", offered: offered)
    #expect(draft.tiers["hard"]?.model == "model-c", "a model the new program also offers is kept")
    draft.setTemplate("four", for: "hard", offered: [])
    #expect(draft.problem == "Choose a model for hard helpers." && draft.policy.difficulties["hard"] == nil, "no model yet: not sent")
    draft.setTemplate("", for: "easy", offered: [])
    #expect(draft.tiers["easy"] == nil, "no program: that difficulty is not allowed")
    draft.setTemplate("two", for: "hard", offered: offered); draft.tiers["hard"]?.model = "model-c"; draft.maxRunning = 2; draft.stopAfterSeconds = 300
    let body = draft.policy.body
    #expect(body["max_running"] as? Int == 2 && body["stop_after_seconds"] as? Int == 300)
    #expect(body["difficulties"] as? [String: [String: String]] == ["medium": ["template": "two", "model": "model-b"], "hard": ["template": "two", "model": "model-c"]])
    // No policy on the server yet: nothing is allowed, and the server's default delay is the starting point.
    let none = HerdrHelperPolicyDraft(try decoded(HerdrHelperSettings.self, #"{"policy":null,"problem":"No helper policy yet.","bounds":{"stop_after_seconds":{"min":5,"max":600,"default":45}}}"#))
    #expect(none.tiers.isEmpty && none.maxRunning == 6 && none.stopAfterSeconds == 45 && none.delays() == [15, 30, 45, 60, 120, 300] && none.policy.difficulties.isEmpty)
    let templates = [HerdrClient.Template(name: "a", description: nil, error: nil, runtime: nil, modelAgent: "x"), HerdrClient.Template(name: "b", description: nil, error: nil, runtime: nil),
                     HerdrClient.Template(name: "c", description: nil, error: "broken", runtime: nil, modelAgent: "x")]
    #expect(HerdrHelperPolicyDraft.templates(in: templates).map(\.name) == ["a"], "only a usable program that takes a model can run helpers")
    #expect(HerdrHelperPolicySection.reason(HerdrClient.Failure.http(404, "x")).contains("needs an update") && HerdrHelperPolicySection.reason(HerdrClient.Failure.http(422, "The server's own sentence.")) == "The server's own sentence.")
}

/// A helper that never answers is stopped after a time the server keeps; the form shows it only for a server that has it.
@Test func theUnansweredStopIsEditedWhenTheServerHasIt() throws {
    let settings = try decoded(HerdrHelperSettings.self, """
    {"policy":{"max_running":3,"stop_after_seconds":60,"stop_unanswered_after_seconds":1800,"difficulties":{"easy":{"template":"one","model":"model-a"}}},
     "problem":null,"bounds":{"max_running":{"min":0,"max":16},"stop_after_seconds":{"min":5,"max":86400,"default":60},"stop_unanswered_after_seconds":{"min":60,"max":604800,"default":1800}}}
    """)
    var draft = HerdrHelperPolicyDraft(settings)
    #expect(draft.stopUnansweredSeconds == 1_800 && draft.stopUnansweredRange == 60...604_800 && draft.policy == settings.policy)
    #expect(draft.unansweredDelays() == [300, 900, 1_800, 3_600, 7_200, 14_400, 28_800, 86_400] && HerdrHelperPolicyDraft.delayLabel(1_800) == "30 minutes")
    draft.stopUnansweredSeconds = 7_200
    #expect(draft.policy.body["stop_unanswered_after_seconds"] as? Int == 7_200 && draft != HerdrHelperPolicyDraft(settings))
    // No policy yet: the server's default is where the form starts. A saved value outside the usual choices is kept.
    let fresh = HerdrHelperPolicyDraft(try decoded(HerdrHelperSettings.self, #"{"policy":null,"bounds":{"stop_unanswered_after_seconds":{"min":60,"max":3600,"default":1200}}}"#))
    #expect(fresh.stopUnansweredSeconds == 1_200 && fresh.unansweredDelays() == [300, 900, 1_200, 1_800, 3_600])
}

@Test func chatKeepsTheLatestHelperAnswerWhenItsTerminalCloses() {
    let previous = HerdrClient.Helper.Reply(id: 4, text: "old")
    let current = HerdrClient.Helper.Reply(id: 7, text: "build succeeded")
    let working = HerdrClient.Helper(address: "t1", createdMs: 1, name: "worker", state: "live", answered: false, reply: previous)
    let newest = HerdrClient.Helper(address: "t2", createdMs: 2, name: "compiler", state: "gone", answered: true, reply: current)
    let older = HerdrClient.Helper(address: "t3", createdMs: 3, name: "other", state: "finished", answered: true, reply: previous)
    let list = HerdrClient.Helpers(core: "test", parent: .init(address: "p", createdMs: 1), helpers: [working, older], lastResult: newest)
    #expect(list.inChat.map(\.name) == ["worker", "compiler"])
    #expect(list.sidebarSessions.map(\.name) == ["worker", "other", "compiler"])
    let overlap = HerdrClient.Helpers(core: list.core, parent: list.parent, helpers: [newest], lastResult: newest)
    #expect(overlap.sidebarSessions.count == 1)
    let archived = HerdrClient.Helpers(core: list.core, parent: list.parent, helpers: [working], lastResult: newest, recentSessions: [older, newest])
    #expect(archived.sidebarSessions.map(\.id) == [working.id, newest.id, older.id])
    #expect(archived.inChat.map(\.id) == [working.id, newest.id])
    #expect(working.resultPreview == nil)
    #expect(newest.resultPreview == "build succeeded")
}

@Test func chatDropsAFinishedHelpersAnswerHalfAnHourAfterIt() {
    let answeredAt = Date(timeIntervalSince1970: 1_796_000_000)
    let reply = HerdrClient.Helper.Reply(id: 7, text: "build succeeded", atMs: Int64(answeredAt.timeIntervalSince1970 * 1000))
    let working = HerdrClient.Helper(address: "t1", createdMs: 1, name: "worker", state: "live", answered: false)
    let ended = HerdrClient.Helper(address: "t2", createdMs: 2, name: "compiler", state: "gone", answered: true, reply: reply)
    let list = HerdrClient.Helpers(core: "test", parent: .init(address: "p", createdMs: 1), helpers: [working], lastResult: ended)
    #expect(list.inChat(at: answeredAt.addingTimeInterval(29 * 60)).map(\.name) == ["worker", "compiler"])
    #expect(list.inChat(at: answeredAt.addingTimeInterval(31 * 60)).map(\.name) == ["worker"])
    // A helper that is still live stays, however old its answer.
    let liveDone = HerdrClient.Helper(address: "t3", createdMs: 3, name: "reviewer", state: "live", answered: true, reply: reply)
    let kept = HerdrClient.Helpers(core: "test", parent: list.parent, helpers: [liveDone], lastResult: liveDone)
    #expect(kept.inChat(at: answeredAt.addingTimeInterval(3 * 3600)).map(\.name) == ["reviewer"])
}

@Test @MainActor func promotionCopiesAllHistoryAndKeepsModelAndParentScope() async throws {
    let store = helperStore(), parent = Bot(name: "Parent", backend: .herdr)
    store.bots = [parent, Bot(name: "two", backend: .mock)]
    let list = try decoded(HerdrClient.Helpers.self, listingJSON)
    let helper = list.helpers[0], selection = HerdrHelperSelection(botID: parent.id, helperID: helper.id, groupRuntime: "group-parent")
    let bridge = MockHTTPProtocol.serve { request in
        if request.url!.path.hasSuffix("/helpers") { return (200, try! JSONSerialization.jsonObject(with: Data(listingJSON.utf8))) }
        if request.url!.query != nil { return (200, ["items": [["id": 1, "kind": "task", "text": "Original assignment"], ["id": 2, "kind": "task", "text": "Never delivered", "state": "not_sent"]]]) }
        return (200, ["before": 3, "items": [["id": 4, "kind": "reply", "text": "Full answer", "codex_model": "actual-model"]]])
    }
    store.saveHerdrServer(.init(id: HerdrServer.defaultID, name: "Test", kind: .address, address: "http://\(bridge.host)"), token: "t")
    store.herdrClientSetup = { $0.session = bridge.session }
    store.herdrHelpers[selection.parent] = list
    await #expect(throws: (any Error).self) {
        _ = try await store.promoteHelper(helper, core: "another-core", selection: selection, of: parent)
    }
    let promoted = try await store.promoteHelper(helper, core: list.core, selection: selection, of: parent)
    #expect(promoted.name == "two 2" && store.herdrModel(for: promoted) == "some-model" && store.herdrTemplate(for: promoted) == "one")
    #expect(promoted.messages.filter { $0.role != .system }.map(\.content) == ["Original assignment", "Full answer"])
    #expect(promoted.messages.first { $0.role == .assistant }?.runSummary?.model == "actual-model")
    #expect(try await store.promoteHelper(helper, core: list.core, selection: selection, of: parent) === promoted)
    #expect(store.bots.count == 3 && store.herdrCarryOver(for: promoted) != nil)
    let restored = try JSONDecoder().decode(Bot.self, from: JSONEncoder().encode(promoted))
    #expect(restored.promotedHelper == promoted.promotedHelper)
}

@Test @MainActor func promotionBeforeTaskRegistrationCollectsExactlyOneAnswer() async throws {
    let store = helperStore(), bot = Bot(name: "Sampler", backend: .herdr)
    store.bots = [bot]
    let server = store.herdrServer(for: bot)
    bot.promotedHelper = .init(serverID: server.id, core: "c", session: .init(address: "child", createdMs: 1),
                               parentID: UUID(), pendingAfter: 0, awaitingTask: "First assignment")
    bot.messages = [ChatMessage(role: .user, content: "First assignment", metadata: [PromotedHelper.rowKey: "assignment"])]
    let (host, session) = MockHTTPProtocol.serve { _ in
        (200, ["items": [["id": 4, "kind": "task", "text": "First assignment"],
                         ["id": 6, "kind": "reply", "text": "Delayed answer"],
                         ["id": 9, "kind": "task", "text": "Another job"],
                         ["id": 10, "kind": "reply", "text": "Unrelated answer"]]])
    }
    let client = HerdrClient(baseURL: URL(string: "http://\(host)")!, token: "t", session: session)
    let workspace = try decoded(HerdrClient.Workspace.self, #"{"core":"c","agents":[],"templates":[]}"#)
    for _ in 0..<2 { await store.collectPromotedReplies(on: server, workspace: workspace, client: client) }
    #expect(bot.messages.map(\.content) == ["First assignment", "Delayed answer"])
    #expect(bot.promotedHelper?.pendingAfter == nil && bot.promotedHelper?.handoffID != nil)
    let handoff = try #require(await store.herdrCarryHandoff(for: bot.id, status: { _ in }))
    #expect(store.herdrCarrySource(for: bot)?.lead == handoff.lead)
    #expect(handoff.lead != GrokHandoff.lead(for: bot.id, origin: .ownChat))
}

@Test @MainActor func chatOffersSSHLoginOnlyForItsOwnPasswordChallenge() async throws {
    let store = helperStore()
    let server = HerdrServer(id: "remote", name: "Studio", kind: .ssh, address: HerdrServer.loopback(port: 8787),
                             sshHost: "studio.test", sshUser: "deployed")
    store.addLegacyHerdrServer(server, token: "workspace-token")
    let remote = Bot(name: "Remote", backend: .herdr), peer = Bot(name: "Peer", backend: .herdr)
    let local = Bot(name: "Local", backend: .herdr)
    store.bots = [remote, peer, local]
    for bot in [remote, peer] { store.setHerdrServer(server.id, for: bot) }
    store.herdrClientSetup = { client in
        client.prepareTransport = { throw HerdrTunnel.Failure.ended("Permission denied (publickey,password).") }
    }
    await store.refreshHerdrHelpers(on: server.id)
    store.selectedBot = local
    #expect(store.chatSSHLoginRequests.isEmpty)
    store.selectedBot = remote
    #expect(store.chatSSHLoginRequests == [server])
    store.selectedGroup = GroupChat(name: "Shared", memberIDs: [local.id, remote.id, peer.id])
    #expect(store.chatSSHLoginRequests == [server])
    store.herdrClientSetup = { client in
        client.prepareTransport = { throw HerdrTunnel.Failure.ended("Permission denied (publickey).") }
    }
    await store.refreshHerdrHelpers(on: server.id)
    #expect(store.chatSSHLoginRequests.isEmpty)
}

@Test @MainActor func helperAssignmentPreservesShellTextAndMarksOnlyPairedCodeSpans() {
    let task = HerdrHelperView.assignment("Use `read_csv` for *tmp* <input>\nπ `unpaired")
    #expect(String(task.characters) == "Use read_csv for *tmp* <input>\nπ `unpaired")
    #expect(task.runs.filter { $0.inlinePresentationIntent == .code }.map { String(task.characters[$0.range]) } == ["read_csv"])
}

@Test @MainActor func nativePromotionKeepsSiblingHistorySeparateAndCollectsTheFinalRecord() async throws {
    let store = helperStore(), parent = Bot(name: "Patch", backend: .herdr)
    store.bots = [parent]
    let finished = LockedValue(false)
    let raw = """
        {"core":"c","parent":{"address":"p","created_ms":4},"helpers":[],"opencode_threads":[
        {"id":"a","runtime":"opencode","parent":"root","name":"Reader","model":"child-model","created_ms":1,"state":"working","task":"A","reply":""},
        {"id":"b","runtime":"opencode","parent":"root","name":"Reader","model":"child-model","created_ms":2,"state":"answered","task":"B","reply":"B finished"}]}
        """
    let list = try decoded(HerdrClient.Helpers.self, raw)
    let http = MockHTTPProtocol.serve { request in
        let path = request.url!.path
        if path == "/api/workspace" {
            return (200, ["core":"c","agents":[],"templates":[
                ["name":"other","runtime":["harness":"Antigravity","display_name":"Gemini"]],
                ["name":"opencode","model_agent":"OpenCode","runtime":["harness":"OpenCode"]]]])
        }
        guard request.url?.query == "core=c" else { return (400, [:]) }
        switch path {
        case "/api/agents/p/4/helpers": return (200, try! JSONSerialization.jsonObject(with: Data(raw.utf8)))
        case "/api/agents/p/4/opencode-threads/a":
            return (200, ["state": finished.current ? "answered":"working", "transcript":finished.current ? "A finished":"A in progress"])
        case "/api/agents/p/4/opencode-threads/b": return (200, ["state":"answered","transcript":"B finished"])
        default: return (404, [:])
        }
    }
    let server = HerdrServer(id: HerdrServer.defaultID,name:"Test",kind:.address,address:"http://\(http.host)")
    store.saveHerdrServer(server,token:"t")
    store.herdrClientSetup = { $0.session = http.session }
    func selected(_ thread: HerdrClient.NativeThread) -> HerdrHelperSelection {
        .init(botID:parent.id, helperID:thread.id, native:.init(thread:thread,core:list.core,owner:list.parent,server:server))
    }
    store.herdrHelpers[parent.id] = list
    let a = selected(list.nativeThreads[0]), b = selected(list.nativeThreads[1])
    let first = try await store.promoteNativeHelper(a, of:parent)
    let second = try await store.promoteNativeHelper(b, of:parent)
    #expect(first !== second && first.name == "Reader" && second.name == "Reader 2")
    #expect(store.herdrTemplate(for:first) == "opencode" && store.herdrModel(for:first) == "child-model")
    #expect(try await store.promoteNativeHelper(a, of:parent) === first)
    #expect(store.promotedBot(for:list.parent,core:list.core,parent:parent) == nil)
    #expect(first.promotedHelper?.awaitsReply == true && second.promotedHelper?.awaitsReply == false)
    let restored = try JSONDecoder().decode(Bot.self, from: JSONEncoder().encode(first))
    #expect(restored.promotedHelper == first.promotedHelper)
    let user = ChatMessage(role:.user,content:"Continue in my new chat")
    first.messages.append(user)
    _ = finished.swap(true)
    let client = try store.herdrClient(for:server), workspace = try await client.workspace()
    await store.collectPromotedReplies(on:server,workspace:workspace,client:client)
    await store.collectPromotedReplies(on:server,workspace:workspace,client:client)
    #expect(first.promotedHelper?.awaitsReply == false && first.promotedHelper?.handoffID != nil)
    #expect(first.messages.filter { $0.role != .system }.map(\.content) == ["A","A in progress","A finished","Continue in my new chat"])
    #expect(second.messages.filter { $0.role != .system }.map(\.content) == ["B","B finished"])
    let handoff = try #require(await store.herdrCarryHandoff(for:first.id,status:{ _ in }))
    #expect(handoff.note(bytes:1600,withFiles:true).contains("A finished"))
    #expect(handoff.note(bytes:1600,withFiles:false).contains("A finished"))
    #expect(!handoff.note(bytes:1600,withFiles:true).contains("B finished"))
    #expect(first.messages.last === user && store.herdrCarryLines(of:first).contains { $0.text == "A finished" })
}

@MainActor @Test func nativeHelperSteeringIdentifiesSameNameSiblingsAndRejectsReplacedParent() async throws {
    let backend = ScriptedTurnBackend()
    let (store, bot) = steerStore(backend)
    try await startSteerableTurn(store, backend, running: true)
    store.drafts.set("A separate question", for: bot.id)
    let server = store.herdrServer(for: bot)
    let owner = HerdrClient.AgentRef(address: "t7", createdMs: 10)
    let threads = ["left", "right"].map {
        HerdrClient.NativeThread(id: $0, parent: "root", name: "Review", model: "Sol", createdMs: 2,
                                 state: "working", task: "Read the diff", reply: "")
    }
    let list = HerdrClient.Helpers(core: "test-core", parent: owner, helpers: [], codexThreads: threads)
    store.herdrHelpers[bot.id] = list
    let target = HerdrHelperSelection(botID: bot.id, helperID: "right",
        native: .init(thread: threads[1], core: list.core, owner: owner, server: server))
    store.open(bot, helper: target)
    #expect(store.beginHelperSteering(target, of: bot))
    #expect(store.openHerdrHelper == nil)
    let draft = try #require(store.helperSteeringDrafts[bot.id])
    draft.text = "Check malformed rows first"
    store.herdrHelpers[bot.id] = .init(core: list.core, parent: .init(address: "t7", createdMs: 11), helpers: [], codexThreads: threads)
    #expect(!store.submitHelperSteering(in: bot.id))
    #expect(store.helperSteeringDrafts[bot.id]?.text == draft.text)
    store.herdrHelpers[bot.id] = list
    #expect(store.submitHelperSteering(in: bot.id))
    try await backend.calls.wait { calls in calls.contains {
        $0.hasPrefix("steer:") && $0.contains("Codex thread right, owner t7/10, core test-core")
            && !$0.contains("thread left") && $0.contains("Check malformed rows first")
    } }
    #expect(store.helperSteeringDrafts[bot.id] == nil && store.drafts.text(for: bot.id) == "A separate question")
    #expect(store.latestGuidance(for: target, of: bot)?.content == "Check malformed rows first")
    let sibling = HerdrHelperSelection(botID: bot.id, helperID: "left",
        native: .init(thread: threads[0], core: list.core, owner: owner, server: server))
    #expect(store.latestGuidance(for: sibling, of: bot) == nil)
    await backend.end()
}

@MainActor @Test func workspaceHelperGuidanceIsInterleavedWithTheJournalWithoutReorderingUndatedEvents() {
    var task = HerdrClient.Item(id: 10, kind: "task", text: "Review")
    task.atMs = 1_000
    let undated = HerdrClient.Item(id: 11, kind: "artifact", text: "Published image")
    var reply = HerdrClient.Item(id: 12, kind: "reply", text: "Checked")
    reply.atMs = 3_000
    let first = ChatMessage(role: .user, content: "Look at the margins", createdAt: Date(timeIntervalSince1970: 2))
    let second = ChatMessage(role: .user, content: "Then check the footer", createdAt: Date(timeIntervalSince1970: 4))

    let events = HelperConversationEvent.timeline(journal: [reply, task, undated], guidance: [first, second])
    #expect(events.map(\.id) == [.journal(10), .journal(11), .guidance(first.id), .journal(12), .guidance(second.id)])
}

@Test func helperStepUsesTheIndividualCallClock() {
    let elapsed = HelperStepDuration.milliseconds
    #expect(elapsed(1000, nil, nil, 2400) == 1400)
    #expect(elapsed(1000, 2300, nil, 9000) == 1300)
    #expect(elapsed(nil, 2300, 0, nil) == 0)
    #expect(elapsed(nil, 2300, nil, nil) == nil)
    #expect(elapsed(1000, nil, nil, nil) == nil)
    #expect(elapsed(2400, nil, nil, 2300) == nil)
}

@Test func helperPolicyReviewerCanBeSetAndClearedOnSupportingServers() throws {
    let settings = try decoded(HerdrHelperSettings.self, #"{"supports_review":true,"policy":null}"#)
    var draft = HerdrHelperPolicyDraft(settings)
    #expect(settings.supportsReview == true && draft.supportsReview)
    #expect(draft.policy.body["review"] is NSNull)

    draft.setReviewTemplate("codex", offered: [])
    #expect(draft.problem == "Choose a model for the reviewer after helper.")
    let offered = [HerdrClient.Template.Model(id: "gpt-5.4", label: nil),
                   HerdrClient.Template.Model(id: "gpt-5.3-codex", label: nil)]
    draft.setReviewTemplate("codex", offered: offered)
    #expect(draft.review?.model == "gpt-5.4")
    draft.setReviewModel("gpt-5.3-codex")
    draft.setReviewTemplate("codex", offered: offered)
    #expect(draft.problem == nil)
    #expect(draft.policy.body["review"] as? [String: String] == ["template": "codex", "model": "gpt-5.3-codex"])

    draft.setReviewTemplate("", offered: [])
    #expect(draft.review == nil && draft.problem == nil)
    #expect(draft.policy.body["review"] is NSNull)
}

@Test func helperPolicySendsReviewOnlyWhenSupported() throws {
    let older = try decoded(HerdrHelperSettings.self, #"{"policy":{"max_running":1,"stop_after_seconds":60,"difficulties":{}}}"#)
    let oldDraft = HerdrHelperPolicyDraft(older)
    #expect(older.supportsReview == nil && !oldDraft.supportsReview)
    #expect(oldDraft.policy.body["review"] == nil)

    let withPin = try decoded(HerdrHelperSettings.self, #"{"policy":{"max_running":1,"stop_after_seconds":60,"difficulties":{},"review":{"template":"claude","model":"sonnet"}}}"#)
    var pinnedDraft = HerdrHelperPolicyDraft(withPin)
    #expect(withPin.supportsReview == nil && pinnedDraft.supportsReview)
    #expect(pinnedDraft.review == .init(template: "claude", model: "sonnet"))
    #expect(pinnedDraft.policy.body["review"] as? [String: String] == ["template": "claude", "model": "sonnet"])
    pinnedDraft.setReviewTemplate("", offered: [])
    #expect(pinnedDraft.policy.body["review"] is NSNull)
}

@Test func helperPolicyBodySendsPopulatedReviewAndDistinguishesClearingFromOmission() throws {
    let choice = HerdrHelperPolicy.Tier(template: "claude", model: "haiku")
    let expected = ["template": "claude", "model": "haiku"]
    var policy = HerdrHelperPolicy(maxRunning: 1, stopAfterSeconds: 60, difficulties: [:], review: choice, sendReview: false)
    #expect(policy.body["review"] as? [String: String] == expected)

    let fromServer = try decoded(HerdrHelperPolicy.self, #"{"max_running":1,"stop_after_seconds":60,"difficulties":{},"review":{"template":"claude","model":"haiku"}}"#)
    #expect(!fromServer.sendReview)
    #expect(fromServer.body["review"] as? [String: String] == expected)

    policy.review = nil
    #expect(policy.body["review"] == nil)
    policy.sendReview = true
    #expect(policy.body["review"] is NSNull)
}

@Test func helperPolicyReviewerChoicesAcceptAnyCatalogModel() {
    let offered = ["opus", "claude-opus-5-5", "gemini-4-carbon-low", "gpt-6.2-astra", "haiku", "sonnet"]
        .map { HerdrClient.Template.Model(id: $0, label: nil) }

    var draft = HerdrHelperPolicyDraft()
    draft.setReviewTemplate("mixed", offered: offered)
    #expect(draft.review?.model == "opus")
    draft.setReviewModel("gemini-4-carbon-low")
    draft.setReviewTemplate("mixed", offered: offered)
    #expect(draft.review?.model == "gemini-4-carbon-low")
    draft.setReviewTemplate("empty", offered: [])
    #expect(draft.review?.model == "")
}
