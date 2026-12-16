import AppKit
import SwiftUI
import Testing
@testable import AgentApp

private func decodedMission<T: Decodable>(_ type: T.Type, _ json: String) throws -> T {
    let decoder = JSONDecoder()
    decoder.keyDecodingStrategy = .convertFromSnakeCase
    return try decoder.decode(type, from: Data(json.utf8))
}

private let missionJSON = """
{"id":3,"bot":"0b2801ec-41db-4b43-8731-4be91848b4e2","objective":"Make the app known","state":"active","pause":null,
 "interval_seconds":14400,"spent_today_usd":0.0,"cycle":12,"next_ms":1796100000000,"running":false,"stalls":0,"missed":0,
 "detail":"Listed the repo in 2 directories","next_step":"Write the launch post","report_due_ms":1796600000000,
 "created_ms":1796000000000,"updated_ms":1796090000000,
 "metrics":[{"name":"GitHub stars","unit":"stars","first":9,"latest":15,"week_ago":12,"readings":22,"latest_ms":1796090000000}]}
"""

@Test func aMissionFromTheServerDecodesWithItsNumbersAndJournal() throws {
    let page = try decodedMission(HerdrClient.MissionPage.self, """
    {"mission":\(missionJSON),"journal":[{"id":7,"cycle":12,"kind":"learned","text":"Directories answer within a day","at_ms":1796090000000}]}
    """)
    let mission = try #require(page.mission)
    #expect(mission.isLive && !mission.isOverBudget && mission.intervalSeconds == 14_400 && mission.dailyBudgetUsd == nil)
    #expect(mission.metrics?.first?.weekAgo == 12 && page.journal?.first?.kind == "learned")
    // A bot without a mission, and a feed of a workspace that keeps them.
    #expect(try decodedMission(HerdrClient.MissionPage.self, #"{"mission":null,"journal":[]}"#).mission == nil)
    let feed = try decodedMission(HerdrClient.TeamPage.self, "{\"items\":[],\"more\":false,\"goals\":[],\"missions\":[\(missionJSON)]}")
    #expect(feed.missions?.map(\.id) == [3])
    #expect(try decodedMission(HerdrClient.TeamPage.self, #"{"items":[],"more":false}"#).missions == nil, "an older workspace sends none")
}

@Test func aMissionReadsAsOneLineOfStatus() throws {
    var mission = try decodedMission(HerdrClient.ServerMission.self, missionJSON)
    let now = Date(timeIntervalSince1970: 1_796_100_000 - 2 * 3_600)
    #expect(MissionCopy.status(mission, now: now) == "Active · cycle 12 · next in 2 h")
    #expect(MissionCopy.until(mission.nextMs, now: now.addingTimeInterval(2 * 3_600 - 25 * 60)) == "in 25 min")
    #expect(MissionCopy.until(mission.nextMs, now: now.addingTimeInterval(3 * 3_600)) == "now")
    #expect(MissionCopy.metric(mission.metrics![0]) == "GitHub stars: 15 stars (12 a week ago)")
    mission = try decodedMission(HerdrClient.ServerMission.self, missionJSON.replacingOccurrences(of: #""running":false"#, with: #""running":true"#))
    #expect(MissionCopy.status(mission, now: now) == "Working on cycle 12")
    // Active + daily budget reached shows clean non-paused status copy.
    let overBudgetJSON = missionJSON
        .replacingOccurrences(of: #""spent_today_usd":0.0"#, with: #""daily_budget_usd":5.0,"spent_today_usd":5.0"#)
    let overBudget = try decodedMission(HerdrClient.ServerMission.self, overBudgetJSON)
    #expect(overBudget.isLive && overBudget.isOverBudget)
    #expect(MissionCopy.status(overBudget, now: now) == "Active · daily budget reached (waits until tomorrow UTC)")
    #expect(!MissionCopy.status(overBudget, now: now).localizedCaseInsensitiveContains("paused"))
    #expect(MissionCopy.cadenceSummary(overBudget, now: now) == "Daily budget reached")

    // Older servers sending state=="paused" degrade cleanly without showing "Paused" copy.
    for (state, pause, expected) in [
        ("paused", "\"person\"", "Active · cycle 12 · next in 2 h"),
        ("paused", "\"budget\"", "Active · daily budget reached (waits until tomorrow UTC)"),
        ("paused", "\"silent\"", "Active · cycle 12 · next in 2 h"),
        ("stopped", "null", "Stopped"),
    ] {
        let json = missionJSON.replacingOccurrences(of: #""state":"active","pause":null"#, with: "\"state\":\"\(state)\",\"pause\":\(pause)")
        let changed = try decodedMission(HerdrClient.ServerMission.self, json)
        #expect(MissionCopy.status(changed, now: now) == expected && changed.isLive == (state != "stopped"))
        #expect(!MissionCopy.status(changed, now: now).localizedCaseInsensitiveContains("paused"))
    }
}

@MainActor @Test func sleepingMissionWarningRequiresBothSleepAndAnActiveMission() throws {
    let store = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
    let active = try decodedMission(HerdrClient.ServerMission.self, missionJSON)
    let bot = Bot(id: try #require(UUID(uuidString: active.bot)), name: "Scout", backend: .herdr)
    store.bots = [bot]
    let server = store.herdrServer(for: bot)
    store.applySleepingBots([active.bot], on: server)
    #expect(!store.sleepingWithActiveMission(bot))
    store.applyServerMissions([active], server: server)
    #expect(store.sleepingWithActiveMission(bot))
    store.applySleepingBots([], on: server)
    #expect(!store.sleepingWithActiveMission(bot))
    store.applySleepingBots([active.bot], on: server)
    for state in ["paused", "stopped"] {
        let mission = try decodedMission(HerdrClient.ServerMission.self, missionJSON.replacingOccurrences(of: "active", with: state))
        store.applyServerMissions([mission], server: server)
        #expect(!store.sleepingWithActiveMission(bot))
    }
}

@Test func missionRhythmsAndBudgetsReadAndParsePlainly() {
    #expect(MissionCopy.rhythms.map(MissionCopy.rhythm) == ["Every 30 minutes", "Every hour", "Every 2 hours", "Every 4 hours", "Every 8 hours", "Every 12 hours", "Every day"])
    #expect(MissionCopy.rhythm(172_800) == "Every 2 days" && MissionCopy.rhythm(900) == "Every 15 minutes")
    #expect(MissionCopy.budget("") == .some(nil) && MissionCopy.budget(" 2,50 ") == .some(2.5) && MissionCopy.budget("5") == .some(5))
    #expect(MissionCopy.budget("0") == nil && MissionCopy.budget("abc") == nil && MissionCopy.budget("1.234") == nil && MissionCopy.budget("20000") == nil)
    #expect(MissionCopy.number(15) == "15" && MissionCopy.number(2.5) == "2.50")
    #expect(MissionCopy.kind("did") == "Did" && MissionCopy.kind("signal") == "Arrived" && MissionCopy.kind("other") == "Other")
}

@Test func aCreateBotBlockCarriesTheNewBotsMission() {
    let block = "```swarmhub\n{\"op\":\"create_bot\",\"name\":\"Growth\",\"instructions\":\"You grow the app.\",\"mission\":\" Make the app known among Mac developers \"}\n```"
    #expect(HerdrBotRequest.requests(in: block).first?.mission == "Make the app known among Mac developers")
    let none = "```swarmhub\n{\"op\":\"create_bot\",\"name\":\"Growth\"}\n```"
    #expect(HerdrBotRequest.requests(in: none).first?.mission == nil)
    // The main bot is told to give every new bot one, and its own example does.
    let note = HerdrBotRequest.note(shapes: ["star"], colours: ["blue"])
    #expect(note.contains("Always add \"mission\"") && HerdrBotRequest.requests(in: note).first?.mission != nil)
}

@MainActor private func withMountedMission<V: View>(
    width: CGFloat, height: CGFloat = 600, @ViewBuilder view: (Bot) -> V,
    check: @MainActor (NSView, AppStore, Bot, HerdrClient.ServerMission) async throws -> Void
) async throws {
    let app = NSApplication.shared
    // Ask this test process to publish its accessibility tree for the offscreen window.
    let enhanced = NSAccessibility.Attribute(rawValue: "AXEnhancedUserInterface")
    let original = app.accessibilityAttributeValue(enhanced)
    app.accessibilitySetValue(true, forAttribute: enhanced)
    defer { app.accessibilitySetValue(original ?? false, forAttribute: enhanced) }
    let store = AppStore(storeURL: temporaryStore(), autoStart: false, readOnly: true, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
    let mission = try decodedMission(HerdrClient.ServerMission.self, missionJSON)
    let bot = Bot(id: try #require(UUID(uuidString: mission.bot)), name: "Fixture", backend: .herdr)
    store.bots = [bot]
    store.selectedBot = bot
    store.applyServerMissions([mission], server: store.herdrServer(for: bot))
    store.showInfo = true

    let size = CGSize(width: width, height: height)
    let host = NSHostingView(rootView: view(bot).environmentObject(store).defaultAppStorage(store.defaults)
        .environment(\.colorScheme, .light).frame(width: size.width, height: size.height))
    let window = NSWindow(contentRect: CGRect(origin: .zero, size: size), styleMask: [.borderless], backing: .buffered, defer: true)
    window.isReleasedWhenClosed = false
    window.contentView = host
    window.setFrameOrigin(NSPoint(x: -10_000, y: -10_000))
    window.orderFrontRegardless()
    defer { window.contentView = nil; window.close() }
    try await check(host, store, bot, mission)
}

// SwiftUI’s virtual accessibility elements implement these selectors alongside native views.
@MainActor private func missionElement(_ id: String, in element: AnyObject) -> AnyObject? {
    if element.accessibilityIdentifier?() == id { return element }
    for child in element.accessibilityChildren?() ?? [] {
        if let match = missionElement(id, in: child as AnyObject) { return match }
    }
    return nil
}

@Suite(.serialized) @MainActor struct MissionPlacementTests {
    @Test func activeMissionOpensFromChatHeaderWithoutComposerCard() async throws {
        try await withMountedMission(width: 500) { ChatView(bot: $0) } check: { host, store, bot, mission in
            let text = try await mountedText(host)
            #expect(!text.contains(mission.objective) && !text.contains("cycle 12"))
            #expect(missionElement("chat.mission.details", in: host) == nil)
            let button = try #require(missionElement("chat.actions", in: host))
            let state: String? = button.accessibilityValue?()
            #expect(state == "Active")
            let frame = try #require(button.accessibilityFrame?())
            let window = try #require(host.window)
            let bounds = window.convertToScreen(host.convert(host.bounds, to: nil))
            #expect(!frame.isEmpty && bounds.contains(frame) && frame.midY >= bounds.maxY - 54)
            let actions = button.accessibilityCustomActions?() ?? []
            let missionAction = try #require(actions.first { $0.name == "Mission…" })
            #expect(missionAction.handler?() == true)
            #expect(store.missionEditor?.bot == bot.id)
        }
    }

    @Test func activeMissionDetailsOpenFromNarrowInspector() async throws {
        try await withMountedMission(width: ChromeMetrics.infoWidth.min) { InfoPanel(bot: $0) } check: { host, store, bot, mission in
            let text = try await mountedText(host)
            #expect(text.contains("Active") && text.contains(mission.objective))
            #expect(text.contains("15 stars"))
            let details = try #require(missionElement("chat.mission.details", in: host))
            let frame = try #require(details.accessibilityFrame?())
            let window = try #require(host.window)
            #expect(!frame.isEmpty && window.convertToScreen(host.convert(host.bounds, to: nil)).contains(frame))
            try clickMountedButton("Details", in: host)
            try await waitUntil(timeout: .seconds(5)) { store.missionEditor?.bot == bot.id }
        }
    }

    @Test func attentionInspectorPresentsMissionSheet() async throws {
        try await withMountedMission(width: 1120) { _ in ContentView() } check: { host, store, bot, _ in
            store.showOnlyAttention = true
            try await waitUntil(timeout: .seconds(5)) {
                host.layoutSubtreeIfNeeded()
                return missionElement("chat.bot.mission", in: host) == nil
                    && missionElement("chat.mission.details", in: host) != nil
            }
            let details = try #require(missionElement("chat.mission.details", in: host))
            #expect(details.accessibilityPerformPress?() == true)
            try await waitUntil(timeout: .seconds(5)) {
                NSApp.windows.contains { window in
                    guard window.isVisible, window.isSheet, let content = window.contentView else { return false }
                    return missionElement("mission.save", in: content) != nil
                }
            }
            #expect(store.missionEditor?.bot == bot.id)
            store.missionEditor = nil
        }
    }

    @Test func missionStatusAndSheetOmitPauseAndResumeButtons() async throws {
        try await withMountedMission(width: 600, height: 720) { MissionSheet(bot: $0, draft: "") } check: { host, _, _, _ in
            let text = try await mountedText(host)
            #expect(text.contains("Run a cycle now"))
            #expect(!text.contains("Pause"))
            #expect(!text.contains("Resume"))
            #expect(!text.contains("Stop mission"))
        }
        try await withMountedMission(width: ChromeMetrics.infoWidth.min) { InfoPanel(bot: $0) } check: { host, _, _, _ in
            let text = try await mountedText(host)
            #expect(text.contains("Details"))
            #expect(!text.contains("Pause"))
            #expect(!text.contains("Resume"))
        }
    }
}

@MainActor @Test func coldMissionSavePreservesServerCap() async throws {
    let reads = AwaitableLog<String>()
    let fixture = ServerFixture(readOnly: true) { request in
        let method = request.httpMethod ?? ""
        reads.append(method)
        if reads.all.count > 3 { return (503, ["error": "Refresh unavailable"]) }
        let cap = reads.all.count == 1 ? 12 : 4
        let mission = missionJSON.replacingOccurrences(of: #""interval_seconds":14400"#,
            with: #""interval_seconds":3600,"daily_budget_usd":"# + String(cap))
        return (200, Data("{\"mission\":\(mission)}".utf8))
    }
    let store = fixture.store
    let bot = Bot(name: "Mission", backend: .herdr)
    store.bots = [bot]
    #expect(store.liveMission(for: bot) == nil)
    var form = MissionForm(editedObjective: "Edited direction")
    form.baseline = try #require(await store.loadMission(in: bot)?.mission)
    #expect(form.budget == "12" && form.rhythm == 3_600 && form.objective == "Edited direction")
    #expect(await store.saveMission(in: bot, form: form) == nil)
    let post = try #require(MockHTTPProtocol.recorded(fixture.host).last?.bodyData)
    let body = try #require(JSONSerialization.jsonObject(with: post) as? [String: String])
    #expect(body == ["objective": "Edited direction"])
    #expect(store.liveMission(for: bot)?.dailyBudgetUsd == 4)
    #expect(await store.saveMission(in: bot, form: form) != nil)
    #expect(reads.all == ["GET", "GET", "POST", "GET"])
}

@Test func hybridMissionDecodesWakeModeCycleValueAndBackoffCleanly() throws {
    let now = Date(timeIntervalSince1970: 1_796_100_000)
    let backoffMs = Int64((now.timeIntervalSince1970 + 12 * 3_600) * 1000)
    let hybridJSON = """
    {"id":9,"bot":"0b2801ec-41db-4b43-8731-4be91848b4e2","objective":"Optimize ROAS","state":"active","pause":null,
     "interval_seconds":14400,"spent_today_usd":0.0,"cycle":4,"next_ms":1796114400000,"running":false,"stalls":1,"missed":0,
     "detail":"Checked ad spend","next_step":"Wait for campaign approval","report_due_ms":1796600000000,
     "created_ms":1796000000000,"updated_ms":1796090000000,
     "wake_mode":"main_directed","last_cycle_value":"no_op","consecutive_low_value":2,"backoff_until_ms":\(backoffMs)}
    """
    let mission = try decodedMission(HerdrClient.ServerMission.self, hybridJSON)
    #expect(mission.wakeMode == "main_directed" && mission.isMainDirected)
    #expect(mission.lastCycleValue == "no_op" && mission.consecutiveLowValue == 2)
    #expect(mission.isBackedOff(now: now))
    #expect(!mission.isBackedOff(now: now.addingTimeInterval(13 * 3_600)))
    #expect(MissionCopy.status(mission, now: now) == "Active · main-directed · cycle 4 · backoff in 12 h")
    #expect(MissionCopy.cadenceSummary(mission, now: now) == "Main-directed · Last: No-op · Backoff in 12 h (2× low-value)")
    #expect(MissionCopy.kind("skipped_all_quiet") == "Skipped (quiet)")
    #expect(MissionCopy.wakeMode("main_directed") == "Main-directed")
    #expect(MissionCopy.wakeMode("self_timer") == "Self-timer")
    #expect(MissionCopy.cycleValue("productive") == "Productive")
    #expect(MissionCopy.cycleValue("blocked") == "Blocked")

    // Older server payloads without wake_mode still decode cleanly with safe defaults.
    let legacy = try decodedMission(HerdrClient.ServerMission.self, missionJSON)
    #expect(legacy.wakeMode == nil && legacy.effectiveWakeMode == "self_timer" && !legacy.isMainDirected)
    #expect(MissionCopy.cadenceSummary(legacy, now: now) == nil)
}

@MainActor @Test func missionFormDetectsWakeModeConflictAndSendsOverrideOnSave() async throws {
    let fixture = ServerFixture(readOnly: true) { request in
        let mission = missionJSON.replacingOccurrences(of: #""missed":0"#, with: #""missed":0,"wake_mode":"main_directed""#)
        if request.httpMethod == "POST" {
            let updated = missionJSON.replacingOccurrences(of: #""missed":0"#, with: #""missed":0,"wake_mode":"self_timer""#)
            return (200, Data("{\"mission\":\(updated)}".utf8))
        }
        return (200, Data("{\"mission\":\(mission)}".utf8))
    }
    let store = fixture.store
    let bot = Bot(name: "Worker", backend: .herdr)
    store.bots = [bot]
    var form = MissionForm()
    form.baseline = try #require(await store.loadMission(in: bot)?.mission)
    #expect(form.wakeMode == "main_directed")
    form.wakeMode = "self_timer"
    #expect(await store.saveMission(in: bot, form: form) == nil)
    let post = try #require(MockHTTPProtocol.recorded(fixture.host).last?.bodyData)
    let body = try #require(JSONSerialization.jsonObject(with: post) as? [String: String])
    #expect(body["wake_mode"] == "self_timer")
    #expect(store.liveMission(for: bot)?.wakeMode == "self_timer")

    // Conflict detection fires when server wakeMode changed concurrently.
    let serverChanged = try decodedMission(
        HerdrClient.ServerMission.self,
        missionJSON.replacingOccurrences(of: #""missed":0"#, with: #""missed":0,"wake_mode":"self_timer""#)
    )
    #expect(form.conflicts(with: serverChanged))
}

@MainActor @Test func newMissionDefaultsWakeModeForMainBotAndSendsDisplayedSelection() async throws {
    #expect(MissionForm().wakeMode == "main_directed")
    #expect(MissionForm(isMainBot: true).wakeMode == "self_timer")
    #expect(MissionForm(isMainBot: true, editedWakeMode: "main_directed").wakeMode == "main_directed")

    let fixture = ServerFixture(readOnly: true) { request in
        if request.httpMethod == "POST" {
            let payload = request.bodyData.flatMap { try? JSONSerialization.jsonObject(with: $0) as? [String: Any] }
            let mode = payload?["wake_mode"] as? String ?? "main_directed"
            let created = missionJSON.replacingOccurrences(of: #""missed":0"#, with: #""missed":0,"wake_mode":"\#(mode)""#)
            return (200, Data("{\"mission\":\(created)}".utf8))
        }
        return (200, Data(#"{"mission":null,"journal":[]}"#.utf8))
    }
    let store = fixture.store
    let mainBot = Bot(name: "Jarvis", backend: .herdr)
    mainBot.canManageBots = true
    let workerBot = Bot(name: "Worker", backend: .herdr)
    store.bots = [mainBot, workerBot]

    // Creating a new mission for the main bot defaults to self_timer and sends it explicitly.
    let mainForm = MissionForm(isMainBot: store.createsHerdrBots(mainBot), editedObjective: "Coordinate fleet")
    #expect(mainForm.wakeMode == "self_timer")
    #expect(await store.saveMission(in: mainBot, form: mainForm) == nil)
    let mainPost = try #require(MockHTTPProtocol.recorded(fixture.host).last?.bodyData)
    let mainBody = try #require(JSONSerialization.jsonObject(with: mainPost) as? [String: String])
    #expect(mainBody["wake_mode"] == "self_timer")
    #expect(store.liveMission(for: mainBot)?.wakeMode == "self_timer")

    // Explicitly choosing main_directed for the main bot sends main_directed.
    var mainOverride = MissionForm(isMainBot: store.createsHerdrBots(mainBot), editedObjective: "Coordinate fleet")
    mainOverride.wakeMode = "main_directed"
    #expect(await store.saveMission(in: mainBot, form: mainOverride) == nil)
    let overridePost = try #require(MockHTTPProtocol.recorded(fixture.host).last?.bodyData)
    let overrideBody = try #require(JSONSerialization.jsonObject(with: overridePost) as? [String: String])
    #expect(overrideBody["wake_mode"] == "main_directed")

    // Creating a new mission for a worker bot defaults to main_directed and sends it explicitly.
    let workerForm = MissionForm(isMainBot: store.createsHerdrBots(workerBot), editedObjective: "Ship tasks")
    #expect(workerForm.wakeMode == "main_directed")
    #expect(await store.saveMission(in: workerBot, form: workerForm) == nil)
    let workerPost = try #require(MockHTTPProtocol.recorded(fixture.host).last?.bodyData)
    let workerBody = try #require(JSONSerialization.jsonObject(with: workerPost) as? [String: String])
    #expect(workerBody["wake_mode"] == "main_directed")
}

@Test func missionActionsExcludePauseAndResume() {
    #expect(HerdrClient.MissionAction.allCases == [.run, .stop])
    #expect(HerdrClient.MissionAction.allCases.map(\.rawValue) == ["run", "stop"])
}

@MainActor @Test func clearingDirectionInMissionFormRemovesExistingMissionOnSave() async throws {
    // New mission (no baseline): empty direction cannot be saved.
    let emptyNew = MissionForm(editedObjective: "   ")
    #expect(!emptyNew.willClearMission)
    #expect(!emptyNew.canSave())

    // Existing mission: clearing the Direction field enables Save and clears the mission on the server.
    let fixture = ServerFixture(readOnly: true) { request in
        if request.httpMethod == "POST" {
            let payload = request.bodyData.flatMap { try? JSONSerialization.jsonObject(with: $0) as? [String: Any] }
            let objective = payload?["objective"] as? String ?? ""
            if objective.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
                let stopped = missionJSON.replacingOccurrences(of: #""state":"active""#, with: #""state":"stopped""#)
                return (200, Data("{\"mission\":\(stopped)}".utf8))
            }
        }
        return (200, Data("{\"mission\":\(missionJSON),\"journal\":[]}".utf8))
    }
    let store = fixture.store
    let bot = Bot(name: "Growth", backend: .herdr)
    store.bots = [bot]
    var form = MissionForm()
    form.baseline = try #require(await store.loadMission(in: bot)?.mission)
    #expect(store.liveMission(for: bot) != nil)
    #expect(!form.willClearMission)

    form.objective = "   \n "
    #expect(form.willClearMission)
    #expect(form.canSave())
    #expect(await store.saveMission(in: bot, form: form) == nil)
    let post = try #require(MockHTTPProtocol.recorded(fixture.host).last?.bodyData)
    let body = try #require(JSONSerialization.jsonObject(with: post) as? [String: String])
    #expect(body == ["objective": ""])
    #expect(store.liveMission(for: bot) == nil)
}

@MainActor @Test func clearingDirectionFallsBackToStopEndpointOnOlderServers() async throws {
    let paths = AwaitableLog<String>()
    let fixture = ServerFixture(readOnly: true) { request in
        let path = request.url?.path ?? ""
        paths.append("\(request.httpMethod ?? "") \(path)")
        if request.httpMethod == "POST", path.hasSuffix("/mission") {
            return (422, ["error": "Give the mission in plain text"])
        }
        if request.httpMethod == "POST", path.hasSuffix("/mission/stop") {
            let stopped = missionJSON.replacingOccurrences(of: #""state":"active""#, with: #""state":"stopped""#)
            return (200, Data("{\"mission\":\(stopped)}".utf8))
        }
        return (200, Data("{\"mission\":\(missionJSON),\"journal\":[]}".utf8))
    }
    let store = fixture.store
    let bot = Bot(name: "Legacy", backend: .herdr)
    store.bots = [bot]
    var form = MissionForm()
    form.baseline = try #require(await store.loadMission(in: bot)?.mission)
    form.objective = ""
    #expect(await store.saveMission(in: bot, form: form) == nil)
    #expect(store.liveMission(for: bot) == nil)
    #expect(paths.all.contains { $0.hasPrefix("POST ") && $0.hasSuffix("/mission/stop") })
}
