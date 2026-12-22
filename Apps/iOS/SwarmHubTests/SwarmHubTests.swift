import Foundation
import Testing
@testable import SwarmHub

@Test func addressesBecomeHttpsUnlessLoopback() {
    #expect(WorkspaceAPI.address("myserver.example.ts.net:8444/")?.absoluteString == "https://myserver.example.ts.net:8444")
    #expect(WorkspaceAPI.address(" https://a.ts.net ")?.absoluteString == "https://a.ts.net")
    #expect(WorkspaceAPI.address("http://127.0.0.1:8787")?.absoluteString == "http://127.0.0.1:8787")
    #expect(WorkspaceAPI.address("http://a.ts.net") == nil, "plain http leaves the phone only for loopback")
    #expect(WorkspaceAPI.address("https://a.ts.net/api") == nil && WorkspaceAPI.address("") == nil)
}

@Test func theServersBotsAndHistoryDecode() throws {
    let bots = try WorkspaceAPI.decoder.decode(Directory.self, from: Data("""
    {"bots":[{"id":"801d2dcf-307e-4371-9db6-799d5a39544e","name":"DMT","agent_name":"dmt-801d2d","main":false,"template":"swarmhub-claude","model":"","instructions":"Be brief.","projects":[3],"may_message":true,"takes_messages":true,"takes_initiative":true,"notifications":true,"read_through":12,"created_ms":1,"updated_ms":2,"unread":2,"checkins":0,"promises":1,"open_exchanges":0}],"main":null,"settings":{},"command":"swarmhub-herdr"}
    """.utf8))
    #expect(bots.bots.first?.agentName == "dmt-801d2d" && bots.bots.first?.unread == 2 && bots.bots.first?.projects == [3])
    let page = try WorkspaceAPI.decoder.decode(HistoryPage.self, from: Data(#"{"items":[{"id":5,"kind":"task","state":"sent","text":"Hi","detail":null,"at_ms":10}],"before":3}"#.utf8))
    #expect(page.items.first?.text == "Hi" && page.before == 3)
    let profiles = try WorkspaceAPI.decoder.decode([Profile].self, from: Data(#"[{"id":4,"name":"DMT","runtime_name":"dmt-801d2d","sessions":[{"core":"c","address":"t15s","created_ms":42,"template":"x","runtime":"y"}]}]"#.utf8))
    #expect(profiles.first?.sessions.first == SessionRef(core: "c", address: "t15s", createdMs: 42))
}

@Test func thePersonsMessagesLoseTheAppsWrapping() {
    let first = Transcript.firstTask("Hello", instructions: "Be brief.")
    #expect(first == "Standing instructions for this whole conversation:\nBe brief.\n\nMy first message:\nHello")
    #expect(Transcript.firstTask("Hello", instructions: "  ") == "Hello")
    let line = Transcript.task(first, id: "h1", at: 1, state: "sent")
    #expect(line?.role == .person && line?.text == "Hello" && line?.pending == false)
    let answer = Transcript.task(Transcript.answer("Yes", to: "Sign it?", from: "SwarmHub"), id: "h2", at: 1, state: "pending")
    #expect(answer?.text == "Yes" && answer?.answering == "SwarmHub: Sign it?" && answer?.pending == true)
}

@Test func whatTheWorkspaceTypedIsAShortSystemLine() {
    #expect(Transcript.task("[Mission cycle 4, from SwarmHub] Your standing mission: x", id: "a", at: 1, state: "sent")
        == ChatLine(id: "a", role: .system, text: "Mission cycle 4", atMs: 1))
    #expect(Transcript.task("[Message from the bot Boppy, passed on by SwarmHub] tell #868\nBoppy: done", id: "b", at: 1, state: "sent")?.text == "Message from the bot Boppy")
    #expect(Transcript.task("[From SwarmHub] Your helper x finished its assignment.", id: "c", at: 1, state: "sent")?.text == "Your helper x finished its assignment.")
    // The standing notes before a new agent's first task are skipped; what follows them is shown.
    let noted = "[SwarmHub notes for the bot \"DMT\"] These hold for this whole conversation.\n- Do what the person asks.\n\n- Plan a check-in.\n\n[Goal step 1, from SwarmHub] Tidy"
    #expect(Transcript.task(noted, id: "d", at: 1, state: "sent")?.text == "Goal step 1")
    #expect(Transcript.task("[draft] my own words", id: "e", at: 1, state: "sent")?.role == .person)
}

@Test func repliesHideBlocksAndReportLinesAndOfferQuestionCards() {
    let raw = """
    Signed and notarized.

    ```choices
    Publish 0.8.146 now?
    - Yes
    - No
    ```

    ```swarmhub
    {"op":"create_bot","name":"X"}
    ```

    ```bash
    ls
    ```
    {"cycle":"abc","outcome":"progress","did":"x"}
    """
    let (text, choices) = Transcript.reply(raw)
    #expect(text == "Signed and notarized.\n\n\n\n```bash\nls\n```")
    #expect(choices == ChatLine.Choices(prompt: "Publish 0.8.146 now?", options: ["Yes", "No"]))
    #expect(Transcript.reply("One option\n```choices\nPick\n- A\n```").1 == nil, "a card needs two options")
    #expect(!Transcript.isReportLine("{\"note\":1}") && Transcript.isReportLine(" {\"iteration\":\"x\"} "))
}

@Test func aBotsAgentIsFoundByNameOrBySuffixAfterARename() throws {
    let bot = Bot(id: "801d2dcf-307e-4371-9db6-799d5a39544e", name: "DMT", agentName: "dmt-801d2d", main: false, template: "swarmhub-claude", model: "", instructions: "Rules")
    let workspace = try WorkspaceAPI.decoder.decode(Workspace.self, from: Data("""
    {"core":"core1","agents":[
      {"address":"t1","name":"old-801d2d","state":"live","created_ms":5},
      {"address":"t2","name":"dmt-801d2d","state":"live","created_ms":6,"parent":{}},
      {"address":"t3","name":"dmt-801d2d","state":"finished","created_ms":7}],
     "templates":[{"name":"broken","error":"missing"},{"name":"swarmhub-codex","model_agent":"Codex","models":[{"id":"gpt-6"}]},{"name":"swarmhub-claude","model_agent":"Claude","models":[{"id":"opus"}]}]}
    """.utf8))
    #expect(MobileStore.liveAgent(of: bot, in: workspace)?.address == "t1", "a helper (with a parent) and a finished agent are not the bot")
    let body = try MobileStore.launchBody(for: bot, text: "Hi", workspace: workspace, profiles: [Profile(id: 9, runtimeName: "dmt-801d2d")])
    #expect(body["name"] as? String == "dmt-801d2d" && body["template"] as? String == "swarmhub-claude" && body["profile_id"] as? Int == 9)
    #expect(body["model_id"] as? String == "opus" && body["workspace_id"] as? String == bot.id && body["expected_core"] as? String == "core1")
    #expect((body["task"] as? String)?.hasSuffix("My first message:\nHi") == true && body["projects"] == nil)
}

@Test func theListPutsTheMainBotAndUnreadChatsFirst() {
    func bot(_ id: String, _ name: String, unread: Int = 0) -> Bot {
        Bot(id: id, name: name, agentName: name.lowercased(), main: false, template: "", model: "", instructions: "", unread: unread)
    }
    let ordered = MobileStore.ordered([bot("a", "Zed"), bot("b", "Apex"), bot("c", "Motion", unread: 1), bot("d", "Jarvis")], main: "d")
    #expect(ordered.map(\.name) == ["Jarvis", "Motion", "Apex", "Zed"])
}

@Test func missionsAndApprovalsReadPlainly() throws {
    let mission = try WorkspaceAPI.decoder.decode(Mission.self, from: Data("""
    {"id":3,"bot":"b","objective":"Make the app known","state":"active","pause":null,"interval_seconds":14400,"spent_today_usd":0,"cycle":12,"next_ms":7200000,"running":false,"stalls":0,"missed":0,"detail":"","next_step":"","report_due_ms":0,"created_ms":0,"updated_ms":0,"metrics":[{"name":"Stars","unit":"stars","first":9,"latest":15,"week_ago":12,"readings":3,"latest_ms":1}]}
    """.utf8))
    #expect(MissionText.status(mission, now: Date(timeIntervalSince1970: 0)) == "Cycle 12 · next in 2 h")
    #expect(MissionText.metric(mission.metrics![0]) == "15 stars (12 a week ago)" && MissionText.span(86_400) == "day")
    #expect(ApprovalText.arguments(#"{"command":"ls -la"}"#) == "ls -la")
    #expect(ApprovalText.arguments("not json") == "not json" && ApprovalText.arguments(nil) == nil)
}

@Test func missionWakeModeAndBackoffFormatting() throws {
    func decodeMission(_ extra: String, cycle: Int = 19, nextMs: Int64 = 0, running: Bool = false) throws -> Mission {
        let json = """
        {"id":3,"bot":"b","objective":"Make the app known","state":"active","pause":null,"interval_seconds":14400,"cycle":\(cycle),"next_ms":\(nextMs),"running":\(running),"stalls":0,"detail":"","next_step":""\(extra)}
        """
        return try WorkspaceAPI.decoder.decode(Mission.self, from: Data(json.utf8))
    }

    let now = Date(timeIntervalSince1970: 1_000)

    let mainZero = try decodeMission(#","wake_mode":"main_directed","last_value":"productive""#, cycle: 0, nextMs: 0)
    #expect(mainZero.isMainDirected && mainZero.effectiveWakeMode == "main_directed" && mainZero.lastValue == "productive")
    #expect(MissionText.status(mainZero, now: now) == "Main-directed · standing by")
    #expect(MissionText.rhythm(mainZero) == "Main-directed")

    let mainStale = try decodeMission(#","wake_mode":"main_directed""#, cycle: 19, nextMs: 500)
    #expect(MissionText.status(mainStale, now: now) == "Main-directed · cycle 19")
    #expect(!MissionText.status(mainStale, now: now).contains("next"))

    let selfTimerActive = try decodeMission(#","wake_mode":"self_timer""#, cycle: 12, nextMs: 8_200_000)
    #expect(!selfTimerActive.isMainDirected)
    #expect(MissionText.status(selfTimerActive, now: now) == "Cycle 12 · next in 2 h")
    #expect(MissionText.rhythm(selfTimerActive) == "Every 4 hours")

    let selfTimerNoNext = try decodeMission(#","wake_mode":"self_timer""#, cycle: 12, nextMs: 0)
    #expect(MissionText.status(selfTimerNoNext, now: now) == "Cycle 12")

    let selfTimerBackoff = try decodeMission(#","wake_mode":"self_timer","backoff_until_ms":4600000"#, cycle: 12, nextMs: 8_200_000)
    #expect(MissionText.status(selfTimerBackoff, now: now) == "Cycle 12 · backoff in 1 h")

    let runningMain = try decodeMission(#","wake_mode":"main_directed""#, cycle: 19, nextMs: 0, running: true)
    #expect(MissionText.status(runningMain, now: now) == "Working on cycle 19")
}

@Test func repliesBecomeHeadingsItemsParagraphsAndCode() {
    let blocks = Transcript.blocks("## Planning notes\n\nStart with **two** owners.\nThen publish.\n\n- One\n* Two\n1. Kept as text\n```\nls -la\n```")
    #expect(blocks == [.heading("Planning notes"), .text("Start with **two** owners.\nThen publish."), .item("One"), .item("Two"), .text("1. Kept as text"), .code("ls -la")])
    #expect(Transcript.blocks("#hashtag") == [.text("#hashtag")])
}

@Test func thePersonProfileTheWorkspaceAddsIsNotShown() {
    let raw = "Phone check\n\n[SwarmHub person profile] The user's time zone is Europe/Warsaw. [/SwarmHub person profile]"
    #expect(Transcript.task(raw, id: "x", at: 1, state: "sent")?.text == "Phone check")
}

@Test func theMacsPairingCodeReadsAsAnAddressAndToken() throws {
    let token = String(repeating: "ab", count: 32)
    let pairing = try #require(Pairing("swarmhub://connect?v=1&address=https://myserver.example.ts.net:8444&token=\(token)"))
    #expect(pairing.address.absoluteString == "https://myserver.example.ts.net:8444" && pairing.token == token)
    #expect(Pairing("swarmhub://connect?v=1&address=https%3A%2F%2Fa.ts.net%3A8444&token=\(token)")?.address.absoluteString == "https://a.ts.net:8444")
    #expect(Pairing("swarmhub://connect?v=2&address=https://a.ts.net&token=\(token)") == nil, "a newer code format is refused")
    #expect(Pairing("swarmhub://connect?v=1&address=http://a.ts.net&token=\(token)") == nil, "plain http leaves the phone only for loopback")
    #expect(Pairing("swarmhub://connect?v=1&address=https://a.ts.net&token=short") == nil)
    #expect(Pairing("https://example.com/?address=https://a.ts.net&token=\(token)") == nil)
}

@Test func pendingApprovalsDecodeWithTheServersNumericIDs() throws {
    let page = try WorkspaceAPI.decoder.decode(Approvals.self, from: Data(#"{"pending":[{"id":42,"agent":"dmt-801d2d","tool":"Bash","provider":"claude","cwd":"/root","arguments":"{\"command\":\"ls\"}","expires_ms":5,"can_remember_read":false,"core":"c","address":"t1","created_ms":3}]}"#.utf8))
    #expect(page.pending.first?.id == "42" && page.pending.first?.tool == "Bash" && page.pending.first?.expiresMs == 5)
    #expect(try WorkspaceAPI.decoder.decode(Approvals.self, from: Data(#"{"pending":[{"id":"x1","agent":"a","tool":"t"}]}"#.utf8)).pending.first?.id == "x1")
}

@Test func aBotWhoseTemplateIsGoneIsNotStartedOnAnotherOne() throws {
    let workspace = try WorkspaceAPI.decoder.decode(Workspace.self, from: Data(#"{"core":"c","agents":[],"templates":[{"name":"swarmhub-codex","model_agent":"Codex","models":[{"id":"gpt-6"}]}]}"#.utf8))
    let gone = Bot(id: "b", name: "DMT", agentName: "dmt-b", main: false, template: "swarmhub-claude", model: "", instructions: "")
    #expect(throws: WorkspaceAPI.Failure.self) { try MobileStore.launchBody(for: gone, text: "Hi", workspace: workspace, profiles: []) }
    let unset = Bot(id: "b", name: "DMT", agentName: "dmt-b", main: false, template: "", model: "", instructions: "")
    #expect(try MobileStore.launchBody(for: unset, text: "Hi", workspace: workspace, profiles: [])["template"] as? String == "swarmhub-codex")
}

@Test func markingReadGoesToTheNewestLineAndNeverBack() throws {
    var bot = try WorkspaceAPI.decoder.decode(Bot.self, from: Data(#"{"id":"b","name":"B","agent_name":"b","main":false,"template":"","model":"","instructions":"","projects":[],"read_through":12,"unread":2}"#.utf8))
    #expect(MobileStore.readMark(newest: 20, of: bot) == 20)
    #expect(MobileStore.readMark(newest: nil, of: bot) == 12)
    bot.readThrough = 30
    #expect(MobileStore.readMark(newest: 20, of: bot) == 30)
}

@Test func markAllReadNamesEveryBotItCouldNotMark() {
    #expect(MobileStore.markAllProblem(failed: ["Ana", "Bo"], reason: "Offline") == "Couldn’t mark Ana, Bo as read: Offline")
}

@Test func historyPageItemAndTranscriptLineMapReplyToAndAnswerFields() throws {
    let page = try WorkspaceAPI.decoder.decode(HistoryPage.self, from: Data("""
    {"items":[
      {"id":10,"kind":"task","state":"sent","text":"Ship the release?","at_ms":100,"answer_id":12},
      {"id":12,"kind":"reply","state":"sent","text":"Shipped!","at_ms":200,"reply_to_id":10,"reply_to_excerpt":"Ship the release?","reply_to_ids":[10,11]},
      {"id":13,"kind":"reply","state":"sent","text":"Batched reply","at_ms":300,"reply_to_ids":[10,11],"reply_to_excerpt":"Ship the release?"},
      {"id":14,"kind":"task","state":"sent","text":"Legacy task","at_ms":400},
      {"id":15,"kind":"reply","state":"sent","text":"Legacy reply","at_ms":500}
    ],"before":10}
    """.utf8))

    #expect(page.items.count == 5)
    #expect(page.items[0].answerId == 12 && page.items[0].replyToId == nil)
    #expect(page.items[1].replyToId == 10 && page.items[1].replyToExcerpt == "Ship the release?" && page.items[1].replyToIds == [10, 11])
    #expect(page.items[3].answerId == nil && page.items[4].replyToId == nil && page.items[4].replyToExcerpt == nil)

    let lines = Transcript.lines(from: page.items)
    #expect(lines.count == 5)
    #expect(lines[0].journalID == 10 && lines[0].answerID == 12 && lines[0].replyToID == nil)
    #expect(lines[1].journalID == 12 && lines[1].replyToID == 10 && lines[1].replyToExcerpt == "Ship the release?" && lines[1].answerID == nil)
    #expect(lines[2].journalID == 13 && lines[2].replyToID == 10 && lines[2].replyToExcerpt == "Ship the release?")
    #expect(lines[3].journalID == 14 && lines[3].answerID == nil)
    #expect(lines[4].journalID == 15 && lines[4].replyToID == nil && lines[4].replyToExcerpt == nil)
}

@Test func automatedTodoNudgesAndCleanupsRenderAsConciseSystemLinesNeverPersonBubbles() {
    let legacyNudge = """
    Continue #todo-4992 [in_progress] Fix CarMemory sync
    Parent #todo-4990 Mobile polish
    Check todo_list and execute the current ready leaf. Use helpers for work over 30s.
    """
    let taggedNudge = "[From SwarmHub] " + legacyNudge
    let legacyCleanup = "Daily Todo cleanup: audit todo_list against verified reality (repo, commits, live state). Mark completed or shipped items todo_done."
    let taggedCleanup = "[From SwarmHub] " + legacyCleanup
    let legacyCombined = legacyCleanup + "\n\n" + legacyNudge
    let taggedCombined = taggedCleanup + "\n\n" + legacyNudge

    #expect(Transcript.task(legacyNudge, id: "t1", at: 1, state: "sent")
        == ChatLine(id: "t1", role: .system, text: "Todo nudge · #todo-4992 Fix CarMemory sync", atMs: 1))
    #expect(Transcript.task(taggedNudge, id: "t2", at: 2, state: "sent")
        == ChatLine(id: "t2", role: .system, text: "Todo nudge · #todo-4992 Fix CarMemory sync", atMs: 2))
    #expect(Transcript.task(legacyCleanup, id: "t3", at: 3, state: "sent")
        == ChatLine(id: "t3", role: .system, text: "Daily Todo cleanup", atMs: 3))
    #expect(Transcript.task(taggedCleanup, id: "t4", at: 4, state: "sent")
        == ChatLine(id: "t4", role: .system, text: "Daily Todo cleanup", atMs: 4))
    #expect(Transcript.task(legacyCombined, id: "t5", at: 5, state: "sent")
        == ChatLine(id: "t5", role: .system, text: "Daily Todo cleanup · #todo-4992 Fix CarMemory sync", atMs: 5))
    #expect(Transcript.task(taggedCombined, id: "t6", at: 6, state: "sent")
        == ChatLine(id: "t6", role: .system, text: "Daily Todo cleanup · #todo-4992 Fix CarMemory sync", atMs: 6))

    // Deferred rider batch containing both a combined cleanup+continue and a standalone legacy nudge.
    let deferred = """
    SwarmHub notices (no reply needed):

    \(taggedCombined)

    \(legacyNudge)
    """
    let deferredLines = Transcript.tasks(deferred, id: "d1", at: 7, state: "sent")
    #expect(deferredLines.count == 2)
    #expect(deferredLines[0].role == .system && deferredLines[0].text == "Daily Todo cleanup · #todo-4992 Fix CarMemory sync")
    #expect(deferredLines[1].role == .system && deferredLines[1].text == "Todo nudge · #todo-4992 Fix CarMemory sync")

    // Real user messages mentioning #todo- stay .person blue bubbles.
    let userMsg1 = Transcript.task("Please continue #todo-4992 and tell me once done", id: "u1", at: 8, state: "sent")
    #expect(userMsg1?.role == .person && userMsg1?.text == "Please continue #todo-4992 and tell me once done")
    let userMsg2 = Transcript.task("Continue #todo-4992 please", id: "u2", at: 9, state: "sent")
    #expect(userMsg2?.role == .person && userMsg2?.text == "Continue #todo-4992 please")
    let userMsg3 = Transcript.task("Daily Todo cleanup: can we disable this?", id: "u3", at: 10, state: "sent")
    #expect(userMsg3?.role == .person && userMsg3?.text == "Daily Todo cleanup: can we disable this?")
}
