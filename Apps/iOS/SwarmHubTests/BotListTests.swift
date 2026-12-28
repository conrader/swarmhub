import Foundation
import SwiftUI
import Testing
@testable import SwarmHub
import BotAvatarsKit

// The bot list as the Mac arranges it, each bot's state and helpers, the times it shows, and the connection banner.

private func bot(_ id: String, _ name: String, main: Bool = false, at: Int64? = nil, unread: Int = 0) -> Bot {
    var bot = Bot(id: id, name: name, agentName: "\(name.lowercased())-\(id)", main: main, template: "", model: "", instructions: "", unread: unread)
    if let at { bot.last = .init(kind: "reply", state: "received", text: "Reply of \(name)", atMs: at) }
    return bot
}

private let warsaw: Calendar = {
    var calendar = Calendar(identifier: .gregorian)
    calendar.timeZone = TimeZone(identifier: "Europe/Warsaw")!
    calendar.locale = Locale(identifier: "en_GB")
    return calendar
}()

/// 2026-12-03 15:00 in Warsaw.
private let now = Date(timeIntervalSince1970: 1_796_306_400)
private func ms(_ date: Date) -> Int64 { Int64(date.timeIntervalSince1970 * 1000) }

@Test func theListFollowsTheMacsPinsSectionsAndFolds() throws {
    let layout = try PhoneLayout.decode(Data(#"""
    {"pinned":["j"],"sections":[{"id":"S1","name":"Infra","collapsed":true,"bots":["d","o","gone"]},{"id":"S2","name":"Only Mac groups","collapsed":false,"bots":[]}],
     "unsectioned_collapsed":false,"bots":{"d":{"avatar_name":"faceSky","avatar_mark":{"shape":"blob","colour":"green"},"colour":null}},"later":1}
    """#.utf8))
    let bots = [bot("a", "Apex", at: 10), bot("d", "DMT", at: 30), bot("j", "Jarvis", main: true, at: 5), bot("o", "OVH", at: 50), bot("z", "Zed", at: 40)]
    let sections = BotListModel.sections(bots, layout: layout, folds: [:])
    #expect(sections.map(\.kind) == [.main, .place(.resting), .folder], "an empty folder is left out")
    #expect(sections.map(\.title) == [nil, "Resting", "Infra"])
    #expect(sections.map(\.collapsed) == [false, false, true])
    #expect(sections.map { $0.bots.map(\.name) } == [["Jarvis"], ["Zed", "Apex"], ["OVH", "DMT"]], "newest first inside a place, the main bot over all")
    // A fold the person opens on the phone stays open there.
    #expect(BotListModel.sections(bots, layout: layout, folds: ["S1": false])[2].collapsed == false)
    #expect(layout.bots["d"]?.avatarMark == PhoneLayout.Mark(shape: "blob", colour: "green"))
}

@Test func withoutALayoutTheMainBotLeadsAndTheRestAreNewestFirst() {
    let bots = [bot("a", "Apex", at: 10), bot("j", "Jarvis", main: true), bot("z", "Zed", at: 40)]
    let sections = BotListModel.sections(bots, layout: nil, folds: [:])
    #expect(sections.map(\.kind) == [.main, .place(.resting)] && sections.allSatisfy { !$0.collapsed })
    #expect(sections.map { $0.bots.map(\.name) } == [["Jarvis"], ["Zed", "Apex"]])
}

@Test func theListIsSortedByWhereEachBotStandsWithTheMacsPinsFirst() throws {
    let layout = try PhoneLayout.decode(Data(#"""
    {"pinned":["p","w2"],"sections":[{"id":"S1","name":"Infra","collapsed":false,"bots":["p","w1","r1","s"]}],"unsectioned_collapsed":true,"bots":{}}
    """#.utf8))
    let bots = [bot("m", "Main", main: true, at: 1), bot("n", "Needs", at: 2), bot("w1", "Works", at: 90), bot("w2", "PinWorks", at: 3),
                bot("f", "News", at: 4), bot("r1", "InFolder", at: 5), bot("r2", "Loose", at: 6), bot("p", "Pin", at: 1), bot("s", "Sleeper", at: 99)]
    var places: [String: ListPlace] = ["m": .working, "n": .needsYou, "w1": .working, "w2": .working, "f": .finished,
                                       "r1": .resting, "r2": .resting, "p": .resting, "s": .sleeping]
    let sections = BotListModel.sections(bots, layout: layout, folds: ["working": true], mainBot: "m", places: places)
    #expect(sections.map(\.kind) == [.main, .place(.needsYou), .place(.working), .place(.finished), .place(.resting), .folder, .place(.sleeping)])
    #expect(sections.map { $0.bots.map(\.id) } == [["m"], ["n"], ["w2", "w1"], ["f"], ["p", "r2"], ["r1"], ["s"]],
            "pins first in their place; a folder holds a bot only while it rests, and never a pinned one")
    #expect(sections.map(\.collapsed) == [false, false, true, false, true, false, false], "the Mac keeps the fold of Resting")
    // A main bot that needs the person is the first of those that do.
    places["m"] = .needsYou
    let asking = BotListModel.sections(bots, layout: layout, folds: [:], mainBot: "m", places: places)
    #expect(asking.first?.kind == .place(.needsYou) && asking.first?.bots.map(\.id) == ["m", "n"])
}

@Test func questionsAndFailedSendsNeedThePerson() throws {
    let asks = "Ready?\n\n```choices\nWhich one?\n- A\n- B\n```"
    func snapshot(_ bot: Bot, failed: Set<String> = [], questions: [String: BotListModel.Question] = [:]) -> BotListModel.Snapshot {
        BotListModel.snapshot(bots: [bot], mainBot: nil, browserBot: nil, missions: [:], layout: nil, folds: [:], workspace: nil, helperLists: [:],
                              approvals: [], failedSendBots: failed, questions: questions,
                              avatarProvider: { BotListModel.avatar(nil, botID: $0.id) }, now: now, calendar: warsaw)
    }
    let plain = bot("a", "Apex", at: 10)
    #expect(snapshot(plain).rowsByBot["a"]?.place == .resting)
    let failed = try #require(snapshot(plain, failed: ["a"]).rowsByBot["a"])
    #expect(failed.place == .needsYou && BotRow(row: failed).needLabel == MessageDelivery.failureLabel)
    let open = try #require(snapshot(plain, questions: ["a": .init(open: true, atMs: 10)]).rowsByBot["a"])
    #expect(open.place == .needsYou && open.activity == .idle && BotRow(row: open).needLabel == "Waiting for you")
    // What the phone read decides while it is as new as the server's newest line; a newer task closes the question.
    var answered = plain
    answered.last = .init(kind: "reply", state: "received", text: asks, atMs: 10)
    #expect(snapshot(answered).rowsByBot["a"]?.place == .needsYou, "a question the phone has only as the bot's newest line")
    #expect(snapshot(answered, questions: ["a": .init(open: false, atMs: 10)]).rowsByBot["a"]?.place == .resting)
    var asked = plain
    asked.last = .init(kind: "task", state: "sent", text: "A", atMs: 20)
    #expect(snapshot(asked, questions: ["a": .init(open: true, atMs: 10)]).rowsByBot["a"]?.place == .resting)
}

@Test func aWindowOpenForAnHourMarksItsBot() throws {
    func decode(_ window: String) throws -> Bot {
        try WorkspaceAPI.decoder.decode(Directory.self, from: Data(#"{"bots":[{"id":"a","name":"Apex","agent_name":"apex-a","main":false,"template":"","model":"","instructions":""\#(window)}]}"#.utf8)).bots[0]
    }
    func stuck(_ bot: Bot) -> Date? {
        BotListModel.snapshot(bots: [bot], mainBot: nil, browserBot: nil, missions: [:], layout: nil, folds: [:], workspace: nil, helperLists: [:],
                              approvals: [], failedSendBots: [], avatarProvider: { BotListModel.avatar(nil, botID: $0.id) },
                              now: now, calendar: warsaw).rowsByBot["a"]?.stuckSince
    }
    let hour = ms(now) - 3_600_000
    #expect(stuck(try decode(#","blocked_window":{"since_ms":\#(hour),"terminal":{"address":"t1","created_ms":1}}"#)) == now.addingTimeInterval(-3600))
    #expect(stuck(try decode(#","blocked_window":{"since_ms":\#(hour + 1000)}"#)) == nil, "not an hour yet")
    #expect(stuck(try decode(#","blocked_window":null"#)) == nil)
    #expect(stuck(try decode("")) == nil, "an older server")
    #expect(try decode(#","blocked_window":"odd""#).name == "Apex", "an unreadable window loses no bot")
    #expect(StuckWindowMark.label("Apex", since: now.addingTimeInterval(-7200), now: now, locale: "en") == "Apex has been waiting at a window in its terminal for 2 hours.")
}

@Test func aBotIsWorkingWaitingOrIdleFromTheServersAgentsHelpersAndApprovals() throws {
    let jarvis = bot("j", "Jarvis")
    func workspace(_ status: String?, ready: Bool? = nil) throws -> Workspace {
        let state = status.map { #","status":{"state":"\#($0)"}"# } ?? ""
        let readiness = ready.map { #","ready":\#($0)"# } ?? ""
        return try WorkspaceAPI.decoder.decode(Workspace.self, from: Data(#"{"core":"c","agents":[{"address":"t1","name":"jarvis-j","state":"live","created_ms":1\#(state)\#(readiness)}],"templates":[]}"#.utf8))
    }
    #expect(BotListModel.activity(jarvis, workspace: try workspace("working"), helpers: nil, approvals: []) == .working)
    #expect(BotListModel.activity(jarvis, workspace: try workspace("blocked"), helpers: nil, approvals: []) == .waiting)
    #expect(BotListModel.activity(jarvis, workspace: try workspace("idle"), helpers: nil, approvals: []) == .idle)
    #expect(BotListModel.activity(jarvis, workspace: try workspace(nil, ready: false), helpers: nil, approvals: []) == .working, "starting")
    #expect(BotListModel.activity(jarvis, workspace: nil, helpers: nil, approvals: []) == .idle)
    let asking = Approvals.Pending(id: "1", agent: "jarvis-j", tool: "Bash")
    #expect(BotListModel.activity(jarvis, workspace: try workspace("working"), helpers: nil, approvals: [asking]) == .waiting)
    let helpers = try WorkspaceAPI.decoder.decode(HelperList.self, from: Data(#"{"core":"c","parent":{"address":"t1","created_ms":1},"helpers":[{"address":"t9","created_ms":2,"name":"Fix CI","state":"live","status":{"state":"working"}}]}"#.utf8))
    #expect(BotListModel.activity(jarvis, workspace: try workspace("idle"), helpers: helpers, approvals: []) == .working, "a working helper counts, like the Mac")
}

/// #todo-6682: a bot stood in Working for hours with no helper at work and its own turn answered.
@Test func aBotDoesNotWorkForAStaleHelperOrALeftOverBackgroundCommand() throws {
    let oskar = bot("o", "Oskar")
    func workspace(_ status: String, extra: String = "") throws -> Workspace {
        try WorkspaceAPI.decoder.decode(Workspace.self, from: Data(#"{"core":"c","agents":[{"address":"t1","name":"oskar-o","state":"live","created_ms":1,"status":{"state":"\#(status)"}\#(extra)}],"templates":[]}"#.utf8))
    }
    func helpers(_ fields: String) throws -> HelperList {
        try WorkspaceAPI.decoder.decode(HelperList.self, from: Data(#"{"core":"c","parent":{"address":"t1","created_ms":1},"helpers":[{"address":"t9","created_ms":2,"name":"Fix CI","state":"live","answered":false,\#(fields)}]}"#.utf8))
    }
    let idle = try workspace("idle")
    for stale in [#""open_task":false,"status":{"state":"done"}"#, #""status":{"state":"blocked"}"#, #""status":{"state":"error"}"#] {
        #expect(BotListModel.activity(oskar, workspace: idle, helpers: try helpers(stale), approvals: []) == .idle)
    }
    #expect(BotListModel.activity(oskar, workspace: idle, helpers: try helpers(#""open_task":true,"status":{"state":"done"}"#), approvals: []) == .working)

    let leftOver = try workspace("working", extra: #","background_only":true"#)
    #expect(BotListModel.activity(oskar, workspace: leftOver, helpers: nil, approvals: []) == .idle)
    #expect(leftOver.agents[0].isSteerableWorking == false, "its turn is over, so a message starts the next one")
    let busy = try workspace("working")
    #expect(BotListModel.activity(oskar, workspace: busy, helpers: nil, approvals: []) == .working && busy.agents[0].isSteerableWorking)
}

/// #todo-6702: scripts are listed apart from helpers and leave the bot at rest.
@MainActor @Test func backgroundCommandsAreListedUnderAnIdleBot() throws {
    let workspace = try WorkspaceAPI.decoder.decode(Workspace.self, from: Data(#"""
        {"core":"c","templates":[],"agents":[{"address":"t1","created_ms":1,"name":"oskar-o","state":"live","status":{"state":"working"},"background_only":true,
          "background_commands":[{"id":"b1","command":"npm run dev","started_ms":7},{"id":"b2","command":""},
                                 {"id":"b3","command":"cd web && npm test","summary":"Test the web app"}]}]}
        """#.utf8))
    let snapshot = BotListModel.snapshot(bots: [bot("o", "Oskar")], mainBot: nil, browserBot: nil, missions: [:], layout: nil, folds: [:],
                                         workspace: workspace, helperLists: [:], approvals: [], failedSendBots: [],
                                         avatarProvider: { BotListModel.avatar(nil, botID: $0.id) })
    #expect(snapshot.commandsByBot["o"]?.map(\.label) == ["Running npm run dev", "Background command", "Test the web app"],
            "#todo-7026: what it does, also from a server that sends the command alone")
    #expect(snapshot.commandsByBot["o"]?.map(\.command) == ["npm run dev", "", "cd web && npm test"])
    #expect(snapshot.commandsByBot["o"]?.map(\.startedMs) == [7, nil, nil])
    #expect(snapshot.helperRowsByBot["o"] == nil && snapshot.activitiesByBot["o"] == .idle)
}

@MainActor @Test func aBackgroundCommandTakesUpToTwoLines() {
    func height(_ summary: String) -> CGFloat {
        let command = Agent.BackgroundCommand(id: "b1", command: "make", startedMs: 1_000, summary: summary)
        return UIHostingController(rootView: CommandRowView(command: command)).sizeThatFits(in: CGSize(width: 340, height: 1_000)).height
    }
    let sentence = "Check the release on the Mac mini before it goes out to everyone"
    let one = height("Dev server"), two = height(sentence)
    #expect(two > one + 6, "\(one) \(two)")
    #expect(height(Array(repeating: sentence, count: 6).joined(separator: ", ")) == two, "never a third line")
}

@Test func helpersShowWhileRunningAndForFiveMinutesAfterTheyFinish() throws {
    let at = ms(now)
    let list = try WorkspaceAPI.decoder.decode(HelperList.self, from: Data(#"""
    {"core":"c","parent":{"address":"t1","created_ms":1},
     "helpers":[{"address":"t2","created_ms":\#(at - 60_000),"name":"Fix CI","model":"sonnet","model_label":"Sonnet 5.5","state":"live","status":{"state":"working"}},
                {"address":"t3","created_ms":\#(at - 900_000),"name":"Answered now","state":"live","status":{"state":"idle"},"answered":true,"reply":{"id":4,"text":"ok","at_ms":\#(at - 120_000)}}],
     "last_result":{"address":"t4","created_ms":\#(at - 900_000),"name":"Old answer","state":"gone","answered":true,"reply":{"id":3,"text":"ok","at_ms":\#(at - 600_000)}},
     "codex_threads":[{"id":"x1","parent":"root","name":"Review","model":"gpt-6","created_ms":\#(at - 30_000),"state":"working","task":"","reply":""},
                      {"id":"x2","parent":"x1","name":"Lint","model":null,"created_ms":\#(at - 30_000),"completed_ms":\#(at - 400_000),"state":"answered","task":"","reply":""}]}
    """#.utf8))
    let rows = BotListModel.helperRows(list, now: now)
    #expect(rows.map(\.name) == ["Review", "Fix CI", "Answered now"], "finished more than five minutes ago: hidden")
    #expect(rows.map(\.state) == ["Working", "Working", "Answered"])
    #expect(rows.map(\.model) == ["gpt-6", "Sonnet 5.5", ""])
    #expect(rows[0].transcript == nil && rows[1].transcript == SessionRef(core: "c", address: "t2", createdMs: at - 60_000))
    #expect(rows[0].working && rows[1].working && !rows[2].working)
    #expect(rows.map(\.mark) == [.working, .working, .answered], "the ring or badge on the bot's small face")
    #expect(rows.map { $0.timeText(now: now) } == ["30s", "1m 0s", "13m 0s"], "so far, or how long the finished one took")
    #expect(ElapsedText.short(3_900) == "1h 5m" && ElapsedText.short(-4) == "0s")
}

@MainActor @Test func aHelpersRowIsDrawnAgainWhenItsBotsLookOrItsStateChanges() {
    func helper(_ mark: HelperMark) -> HelperRow { HelperRow(id: "h", name: "Fix CI", state: "", model: "", mark: mark, depth: 0, transcript: nil) }
    let face = BotListModel.avatar(nil, botID: "j"), other = BotListModel.Avatar(look: .mark(shape: "blob", colour: .red), seed: "j", accent: nil)
    let row = HelperRowView(helper: helper(.working), botID: "j", avatar: face)
    #expect(row == HelperRowView(helper: helper(.working), botID: "j", avatar: face))
    #expect(row != HelperRowView(helper: helper(.working), botID: "j", avatar: other))
    #expect(row != HelperRowView(helper: helper(.answered), botID: "j", avatar: face))
}

@Test func listTimesAreTheClockTodayThenTheWeekdayThenTheDate() {
    func time(_ offset: TimeInterval) -> String { BotListModel.listTime(ms(now.addingTimeInterval(offset)), now: now, calendar: warsaw) }
    #expect(time(-3_300) == "14:05")
    #expect(time(-86_400) == "Yesterday")
    #expect(time(-3 * 86_400) == "Mon")
    #expect(time(-20 * 86_400) == "13 Nov")
    #expect(time(-400 * 86_400) == "29/10/2025")
}

@Test func chatLinesCarryTheirTimeAndADayLineWhenTheDateChanges() {
    let yesterday = ms(now.addingTimeInterval(-86_400)), today = ms(now.addingTimeInterval(-600))
    let lines = [ChatLine(id: "1", role: .person, text: "Hi", atMs: yesterday), ChatLine(id: "2", role: .bot, text: "Hello", atMs: yesterday + 1_000),
                 ChatLine(id: "3", role: .person, text: "Again", atMs: today)]
    let entries = ChatTimeline.entries(lines, now: now, calendar: warsaw)
    #expect(entries.map(\.id) == ["day-2026-12-02", "1", "2", "day-2026-12-03", "3"])
    #expect(entries.first?.dayTitle == "Yesterday" && entries[3].dayTitle == "Today")
    #expect(entries[4].time == "14:50")
}

@Test func theBannerDistinguishesSlowInFlightFromUnreachableFailures() {
    var health = ConnectionHealth()
    let start = now
    func at(_ seconds: TimeInterval) -> Date { start.addingTimeInterval(seconds) }
    health.began(at: start); health.succeeded(at: start)
    #expect(health.banner(at: at(1)) == nil)
    health.began(at: at(15)); health.failed(at: at(15.5))
    #expect(health.banner(at: at(15.5)) == nil, "one quick failure is not shown")
    health.began(at: at(20)); health.failed(at: at(20.2))
    #expect(health.banner(at: at(20.2)) == .unreachable(updated: start), "two in a row")
    health.began(at: at(25)); health.succeeded(at: at(25.1))
    #expect(health.banner(at: at(25.1)) == nil, "hidden on success")
    health.began(at: at(40))
    #expect(health.banner(at: at(45)) == nil, "a refresh on its way")
    #expect(health.banner(at: at(50.5)) == .slow(updated: at(25.1)), "ten seconds in flight with 0 failures shows slow, not unreachable")
    health.failed(at: at(60))
    #expect(health.banner(at: at(60)) == .unreachable(updated: at(25.1)), "actual failure past ten seconds shows unreachable")
    health.began(at: at(70)); health.succeeded(at: at(70.1))
    health.began(at: at(80)); health.cancelled()
    #expect(health.banner(at: at(95)) == nil, "cancelled in-flight refresh clears pending state")
    var fresh = ConnectionHealth()
    fresh.began(at: start); fresh.failed(at: at(1))
    #expect(fresh.banner(at: at(5)) == nil && fresh.banner(at: at(11)) == .unreachable(updated: nil), "never reached")
    #expect(ConnectionHealth.updatedText(start, calendar: warsaw) == "Updated 15:00")
}

@Test func thePreviewIsWhatThePersonWouldReadInTheChat() {
    func last(_ kind: String, _ text: String) -> Bot.Last { .init(kind: kind, state: "sent", text: text, atMs: 1) }
    #expect(BotListModel.preview(last("task", "[SwarmHub person profile] tz [/SwarmHub person profile]\nCheck  the\ndisk")) == "You: Check the disk")
    #expect(BotListModel.preview(last("reply", "Done.\n\n```choices\nShip it?\n- Yes\n- No\n```")) == "Done.")
    #expect(BotListModel.preview(last("reply", "```choices\nShip it?\n- Yes\n- No\n```")) == "Ship it?")
    #expect(BotListModel.preview(last("task", "[Mission cycle 4, from SwarmHub] Your standing mission: x")) == "Mission cycle 4")
    #expect(BotListModel.preview(last("task", "Continue #todo-4992 [in_progress] Fix CarMemory sync\nCheck todo_list.")) == "Todo nudge · #todo-4992 Fix CarMemory sync")
    #expect(BotListModel.preview(last("task", "[From SwarmHub] Continue #todo-4992 [queued] Verify build\nCheck todo_list.")) == "Todo nudge · #todo-4992 Verify build")
    #expect(BotListModel.preview(last("task", "Daily Todo cleanup: audit todo_list against verified reality.")) == "Daily Todo cleanup")
    #expect(BotListModel.preview(last("task", "[From SwarmHub] Daily Todo cleanup: audit todo_list against verified reality.\n\nContinue #todo-4992 [queued] Verify build")) == "Daily Todo cleanup · #todo-4992 Verify build")
    #expect(BotListModel.preview(last("task", "Please check #todo-4992")) == "You: Please check #todo-4992")
    #expect(BotListModel.preview(last("notice", "Goal completed.")) == "Goal completed.")
    #expect(BotListModel.preview(nil) == nil)
}

@Test func everyBotHasTheMacsAvatarWithOrWithoutAStoredLook() {
    let id = "6C1F0A52-8B0E-4A53-9A43-0D1D3B2F9E01"
    let seed = id.lowercased()
    let chosen = PhoneLayout.Look(avatarName: "faceSky", avatarMark: .init(shape: "gem", colour: "violet"), colour: nil)
    #expect(BotListModel.avatar(chosen, botID: id) == .init(look: .mark(shape: "gem", colour: .violet), seed: seed, accent: nil))
    let classic = PhoneLayout.Look(avatarName: "robot", avatarMark: nil, colour: "#FF0000")
    #expect(BotListModel.avatar(classic, botID: id) == .init(look: .classic(.robot), seed: seed, accent: "#FF0000"))
    let derived = GrokDefaultLook.mark(for: seed)
    #expect(BotListModel.avatar(nil, botID: id).look == .mark(shape: derived.shape, colour: AvatarColour(rawValue: derived.colour)!),
            "no layout: the mark the Mac gives a new bot, never a placeholder")
    let imported = PhoneLayout.Look(avatarName: "faceCoral", avatarMark: .init(shape: "nonsense", colour: "nonsense"), colour: nil, avatarSeed: "AbC")
    let grok = GrokDefaultLook.mark(for: "AbC")
    #expect(BotListModel.avatar(imported, botID: id) == .init(look: .mark(shape: grok.shape, colour: AvatarColour(rawValue: grok.colour)!), seed: "AbC", accent: nil))
}

@Test func theLayoutCarriesAGrokImportsSeed() throws {
    let json = #"{"bots":{"d":{"avatar_name":"faceSky","avatar_mark":{"shape":"blob","colour":"green"},"colour":null,"avatar_seed":"AbC"}}}"#
    let layout = try PhoneLayout.decode(Data(json.utf8))
    #expect(layout.bots["d"]?.avatarSeed == "AbC")
}

@Test func aBotWhoseCodeJobIsWorkingIsWorkingLikeOnTheMac() throws {
    let id = "6c1f0a52-8b0e-4a53-9a43-0d1d3b2f9e01"
    let infra = bot(id, "Infra")
    func workspace(_ state: String, provider: String?) throws -> Workspace {
        let provider = provider.map { #""\#($0)""# } ?? "null"
        return try WorkspaceAPI.decoder.decode(Workspace.self, from: Data(#"""
        {"core":"c","agents":[],"templates":[],
         "codejob_activity":[{"host":"build","complete":true,"jobs":[{"owner":"\#(id.uppercased())","job":"j1","state":"\#(state)","provider":\#(provider)}]}]}
        """#.utf8))
    }
    #expect(BotListModel.activity(infra, workspace: try workspace("working", provider: "codex"), helpers: nil, approvals: []) == .working,
            "no agent running, but its code job works")
    #expect(BotListModel.activity(infra, workspace: try workspace("queued", provider: nil), helpers: nil, approvals: []) == .idle)
    #expect(BotListModel.activity(infra, workspace: try workspace("ended", provider: "codex"), helpers: nil, approvals: []) == .idle)
    #expect(BotListModel.activity(bot("other", "Other"), workspace: try workspace("working", provider: "codex"), helpers: nil, approvals: []) == .idle)
    // A feed this app can't read does not stop the agents.
    let odd = try WorkspaceAPI.decoder.decode(Workspace.self, from: Data(#"{"core":"c","agents":[],"templates":[],"codejob_activity":{"x":1}}"#.utf8))
    #expect(odd.codejobs.isEmpty)
}

@Test func thePreviewShowsOnlyWhatTheChatShows() {
    func last(_ kind: String, _ text: String) -> Bot.Last { .init(kind: kind, state: "", text: text, atMs: 1) }
    #expect(BotListModel.preview(last("said", "An internal copy")) == nil)
    #expect(BotListModel.preview(last("message", "From another bot")) == nil)
    #expect(BotListModel.preview(last("notice", "Goal  completed.")) == "Goal completed.")
}

@Test func timesSayYesterdayInThePhonesLanguageAndASlightlyLaterClockShowsTheTime() {
    var polish = warsaw
    polish.locale = Locale(identifier: "pl_PL")
    #expect(BotListModel.listTime(ms(now.addingTimeInterval(-86_400)), now: now, calendar: polish) == "Wczoraj")
    #expect(ChatTimeline.dayTitle(now.addingTimeInterval(-86_400), now: now, calendar: polish) == "Wczoraj")
    #expect(ChatTimeline.dayTitle(now, now: now, calendar: polish) == "Dzisiaj")
    // A server clock a little ahead of the phone's, just before midnight: the time, not tomorrow's date.
    let lateEvening = Date(timeIntervalSince1970: 1_796_338_770) // 2026-12-03 23:59:30 in Warsaw
    #expect(BotListModel.listTime(ms(lateEvening.addingTimeInterval(90)), now: lateEvening, calendar: warsaw) == "00:01")
    #expect(BotListModel.listTime(ms(now.addingTimeInterval(120)), now: now, calendar: warsaw) == "15:02")
}

@Test func dateFormattersAreMadeOncePerFormat() {
    let first = DateFormats.formatter("jjmm", calendar: warsaw), again = DateFormats.formatter("jjmm", calendar: warsaw)
    #expect(first === again)
    var polish = warsaw
    polish.locale = Locale(identifier: "pl_PL")
    #expect(DateFormats.formatter("jjmm", calendar: polish) !== first, "another language is another formatter")
}

/// A workspace that answers everything at once except a bot's helpers, which wait until let go.
private final class SlowHelpers: URLProtocol, @unchecked Sendable {
    nonisolated(unsafe) static var held: [SlowHelpers] = []
    nonisolated(unsafe) static var paths: [String] = []
    nonisolated(unsafe) static var helperTimeout: TimeInterval?
    static let lock = NSLock()

    static func release() {
        let waiting = lock.withLock { let all = held; held = []; return all }
        for request in waiting { request.answer(200, #"{"core":"c","parent":{"address":"t1","created_ms":1},"helpers":[]}"#) }
    }

    override class func canInit(with request: URLRequest) -> Bool { true }
    override class func canonicalRequest(for request: URLRequest) -> URLRequest { request }
    override func stopLoading() {}
    override func startLoading() {
        let url = request.url!
        Self.lock.withLock { Self.paths.append(url.path + (url.query.map { "?" + $0 } ?? "")) }
        if url.path.hasSuffix("/helpers") {
            Self.lock.withLock { Self.held.append(self); Self.helperTimeout = request.timeoutInterval }
            return
        }
        switch url.path {
        case "/api/bots": answer(200, #"{"bots":[{"id":"j","name":"Jarvis","agent_name":"jarvis-j","main":true,"template":"","model":"","instructions":"","projects":[],"unread":0,"read_through":0}],"main":"j"}"#)
        case "/api/approvals": answer(200, #"{"pending":[]}"#)
        case "/api/bots/history": answer(200, #"{"items":[],"more":false}"#)
        case "/api/workspace": answer(200, #"{"core":"c","agents":[{"address":"t1","name":"jarvis-j","state":"live","created_ms":1}],"templates":[]}"#)
        default: answer(404, #"{"error":"no route"}"#)
        }
    }

    private func answer(_ status: Int, _ body: String) {
        let response = HTTPURLResponse(url: request.url!, statusCode: status, httpVersion: "HTTP/1.1", headerFields: ["Content-Type": "application/json"])!
        client?.urlProtocol(self, didReceive: response, cacheStoragePolicy: .notAllowed)
        client?.urlProtocol(self, didLoad: Data(body.utf8))
        client?.urlProtocolDidFinishLoading(self)
    }
}

@MainActor @Test func aSlowHelperReadDoesNotSayTheServerCantBeReached() async throws {
    let configuration = URLSessionConfiguration.ephemeral
    configuration.protocolClasses = [SlowHelpers.self]
    var api = WorkspaceAPI(base: URL(string: "https://studio.test")!, token: String(repeating: "a", count: 64))
    api.session = URLSession(configuration: configuration)
    let store = MobileStore(defaults: UserDefaults(suiteName: "slow-\(UUID().uuidString)")!, api: api)
    let connection = store.connectionID
    let refresh = Task { await store.refresh(in: connection) }
    for _ in 0..<200 where SlowHelpers.lock.withLock({ SlowHelpers.held.isEmpty }) { try await Task.sleep(for: .milliseconds(10)) }
    #expect(SlowHelpers.lock.withLock { !SlowHelpers.held.isEmpty }, "the helpers were asked for")
    #expect(store.health.lastSuccess != nil, "the directory answered: the server is reachable")
    #expect(store.health.banner(at: Date().addingTimeInterval(30)) == nil, "however long the helpers take")
    #expect(SlowHelpers.lock.withLock { SlowHelpers.helperTimeout } == 8)
    #expect(SlowHelpers.lock.withLock { SlowHelpers.paths }.contains("/api/workspace?codejobs=true"), "code jobs are read with the agents")
    SlowHelpers.release()
    await refresh.value
    #expect(store.bots.map(\.id) == ["j"] && store.helperLists["j"] != nil)
}

@Test func onlyTheBrowserBotWearsTheGlobe() throws {
    let jarvis = bot("j", "Jarvis", main: true), apex = bot("a", "Apex")
    #expect(BotListModel.isBrowserBot(apex, holder: "a") && !BotListModel.isBrowserBot(jarvis, holder: "a"))
    // Not known yet, no main bot, or an older server without the route: no globe anywhere.
    #expect(!BotListModel.isBrowserBot(jarvis, holder: nil) && !BotListModel.isBrowserBot(apex, holder: nil))
    #expect(try JSONDecoder().decode(BrowserHolder.self, from: Data(#"{"bot":"a"}"#.utf8)).bot == "a")
    #expect(try JSONDecoder().decode(BrowserHolder.self, from: Data(#"{"bot":null}"#.utf8)).bot == nil)
    #expect(BrowserBotBadge.symbol == "globe" && BrowserBotBadge.label == "Browser bot")
}

@Test func localActivityBumpsBotsNewestFirstInsideSectionsWhileKeepingPinsInPinOrder() throws {
    let layout = try PhoneLayout.decode(Data(#"""
    {"pinned":["p1","p2"],
     "sections":[{"id":"S1","name":"Infra","collapsed":false,"bots":["d","o"]}],
     "unsectioned_collapsed":false,"bots":{}}
    """#.utf8))
    let bots = [
        bot("p1", "Pin One", at: 10),
        bot("p2", "Pin Two", at: 90),
        bot("d", "DMT", at: 30),
        bot("o", "OVH", at: 50),
        bot("a", "Apex", at: 15),
        bot("r", "RunStage", at: 20),
    ]
    // Local send/reply on DMT (60 > OVH 50) and Apex (80 > RunStage 20); Pin Two has higher timestamp than Pin One.
    let local: [String: BotListModel.LocalActivity] = [
        "d": .init(atMs: 60, preview: "You: Restart nginx"),
        "a": .init(atMs: 80, preview: "Deploy finished"),
        "r": .init(atMs: 5, preview: "Older local cache"),
    ]
    let snapshot = BotListModel.snapshot(
        bots: bots,
        mainBot: nil,
        browserBot: nil,
        missions: [:],
        layout: layout,
        folds: [:],
        workspace: nil,
        helperLists: [:],
        approvals: [],
        failedSendBots: [],
        localActivity: local,
        avatarProvider: { BotListModel.avatar(nil, botID: $0.id) },
        now: now,
        calendar: warsaw
    )
    #expect(snapshot.sections.map(\.title) == ["Resting", "Infra"])
    #expect(snapshot.sections[0].bots.map(\.name) == ["Pin One", "Pin Two", "Apex", "RunStage"],
            "pins stay in pin order; local activity beats older server last after them")
    #expect(snapshot.sections[1].bots.map(\.name) == ["DMT", "OVH"], "local activity beats older server last inside a folder")
    #expect(snapshot.rowsByBot["d"]?.preview == "You: Restart nginx")
    #expect(snapshot.rowsByBot["a"]?.preview == "Deploy finished")
    #expect(snapshot.rowsByBot["r"]?.preview == "Reply of RunStage", "newer server last wins over older local cache")
    #expect(snapshot.latestAtMsByBot["d"] == 60 && snapshot.latestAtMsByBot["r"] == 20)
}

/// Mock workspace server for verifying immediate bot-list resorting on local send and reply load.
private final class SortActivityProtocol: URLProtocol, @unchecked Sendable {
    struct State {
        var botsJSON: String
        var workspaceJSON: String
        var historyByAddress: [String: String] = [:]
        var holdEnqueue = false
        var heldEnqueues: [SortActivityProtocol] = []
    }
    static let lock = NSLock()
    nonisolated(unsafe) static var states: [String: State] = [:]

    static func configure(host: String, state: State) {
        lock.withLock { states[host] = state }
    }

    static func setHistory(host: String, address: String, json: String) {
        lock.withLock { states[host]?.historyByAddress[address] = json }
    }

    static func releaseEnqueues(host: String) {
        let waiting: [SortActivityProtocol] = lock.withLock {
            guard var state = states[host] else { return [] }
            let all = state.heldEnqueues
            state.heldEnqueues = []
            state.holdEnqueue = false
            states[host] = state
            return all
        }
        for req in waiting {
            req.answer(200, #"{"task_id":42,"state":"pending"}"#)
        }
    }

    override class func canInit(with request: URLRequest) -> Bool {
        guard let host = request.url?.host else { return false }
        return lock.withLock { states[host] != nil }
    }
    override class func canonicalRequest(for request: URLRequest) -> URLRequest { request }
    override func stopLoading() {}
    override func startLoading() {
        let url = request.url!
        let host = url.host ?? ""
        let snapshot = Self.lock.withLock { Self.states[host] }
        guard let snapshot else { answer(404, #"{"error":"no host"}"#); return }
        if url.path == "/api/bots" {
            answer(200, snapshot.botsJSON)
        } else if url.path == "/api/workspace" {
            answer(200, snapshot.workspaceJSON)
        } else if url.path == "/api/approvals" {
            answer(200, #"{"pending":[]}"#)
        } else if url.path == "/api/bots/history" {
            answer(200, #"{"items":[],"more":false}"#)
        } else if url.path.hasPrefix("/api/history/") {
            let parts = url.path.split(separator: "/").map(String.init)
            let address = parts.count >= 4 ? parts[3] : ""
            answer(200, snapshot.historyByAddress[address] ?? #"{"items":[],"before":null}"#)
        } else if url.path.hasSuffix("/messages") && request.httpMethod == "POST" {
            let held = Self.lock.withLock { () -> Bool in
                guard var state = Self.states[host], state.holdEnqueue else { return false }
                state.heldEnqueues.append(self)
                Self.states[host] = state
                return true
            }
            if !held {
                answer(200, #"{"task_id":42,"state":"pending"}"#)
            }
        } else {
            answer(404, #"{"error":"no route"}"#)
        }
    }

    private func answer(_ status: Int, _ body: String) {
        let response = HTTPURLResponse(url: request.url!, statusCode: status, httpVersion: "HTTP/1.1", headerFields: ["Content-Type": "application/json"])!
        client?.urlProtocol(self, didReceive: response, cacheStoragePolicy: .notAllowed)
        client?.urlProtocol(self, didLoad: Data(body.utf8))
        client?.urlProtocolDidFinishLoading(self)
    }
}

@MainActor @Test func sendingAMessageAndReceivingAReplyImmediatelyBumpTheBotToTopOfListSnapshot() async throws {
    let host = "sort-\(UUID().uuidString.lowercased()).test"
    let baseMs = Int64(Date.now.timeIntervalSince1970 * 1000)
    let older: Int64 = baseMs - 60_000
    let newer: Int64 = baseMs - 30_000
    let replyMs: Int64 = baseMs - 10_000
    let botsJSON = #"""
    {"bots":[
      {"id":"a","name":"Apex","agent_name":"apex-a","main":false,"template":"","model":"","instructions":"","projects":[],"unread":0,"read_through":0,
       "last":{"kind":"reply","state":"received","text":"Recent on Apex","at_ms":\#(newer)}},
      {"id":"r","name":"RunStage","agent_name":"runstage-542eaa","main":false,"template":"","model":"","instructions":"","projects":[],"unread":0,"read_through":0,
       "last":{"kind":"reply","state":"received","text":"Earlier on RunStage","at_ms":\#(older)}}
    ],"main":null}
    """#
    let workspaceJSON = #"""
    {"core":"c","bot_message_queue":true,
     "agents":[
       {"address":"t1","name":"apex-a","state":"live","created_ms":1},
       {"address":"t2","name":"deapi-studio-542eaa","state":"live","created_ms":2}
     ],"templates":[]}
    """#
    SortActivityProtocol.configure(host: host, state: .init(botsJSON: botsJSON, workspaceJSON: workspaceJSON, holdEnqueue: true))
    let config = URLSessionConfiguration.ephemeral
    config.protocolClasses = [SortActivityProtocol.self]
    var api = WorkspaceAPI(base: URL(string: "https://\(host)")!, token: String(repeating: "c", count: 64))
    api.session = URLSession(configuration: config)
    let dir = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
    let store = MobileStore(defaults: UserDefaults(suiteName: host)!, api: api, journalDirectory: dir)
    let connection = store.connectionID

    await store.refresh(in: connection)
    #expect(store.listSnapshot.sections.first?.bots.map(\.id) == ["a", "r"])

    let runstage = try #require(store.bots.first { $0.id == "r" })
    // Typing a draft alone must NOT reorder the list.
    store.setDraft("Unsent draft", for: runstage, in: connection)
    #expect(store.listSnapshot.sections.first?.bots.map(\.id) == ["a", "r"])

    // Receiving a newer reply in RunStage's chat (before /api/bots refreshes) bumps RunStage to the top immediately.
    SortActivityProtocol.setHistory(host: host, address: "t2", json: #"""
    {"items":[{"id":10,"kind":"reply","state":"received","text":"Fresh reply from RunStage","at_ms":\#(replyMs)}],"before":null}
    """#)
    await store.loadChat(runstage, in: connection)
    #expect(store.listSnapshot.sections.first?.bots.map(\.id) == ["r", "a"])
    #expect(store.listSnapshot.rowsByBot["r"]?.preview == "Fresh reply from RunStage")

    // Sending a message to Apex bumps Apex back above RunStage immediately while the POST is still in flight.
    let apex = try #require(store.bots.first { $0.id == "a" })
    let sendTask = store.submit("Check status now", to: apex, in: connection)
    #expect(store.listSnapshot.sections.first?.bots.map(\.id) == ["a", "r"])
    #expect(store.listSnapshot.rowsByBot["a"]?.preview == "You: Check status now")

    SortActivityProtocol.releaseEnqueues(host: host)
    await sendTask?.value
    #expect(store.listSnapshot.sections.first?.bots.map(\.id) == ["a", "r"])
}

@MainActor @Test func attachmentOnlyBotReplyUsesAttachmentPreviewInSyncWithTimeText() throws {
    let layout = try PhoneLayout.decode(Data(#"{"pinned":[],"sections":[],"unsectioned_collapsed":false,"bots":{}}"#.utf8))
    let replyAtMs: Int64 = 1_760_090_000_000
    let chat = MobileStore.Chat(lines: [
        ChatLine(id: "r1", role: .bot, text: "", atMs: replyAtMs, attachmentNames: ["screenshot.png"])
    ])

    let activity = BotListModel.localActivity(chat: chat, heldBurst: nil)
    #expect(activity?.atMs == replyAtMs)
    #expect(activity?.preview == "Attachment")

    let snapshot = BotListModel.snapshot(
        bots: [bot("a", "Apex", at: replyAtMs - 60_000)],
        mainBot: nil,
        browserBot: nil,
        missions: [:],
        layout: layout,
        folds: [:],
        workspace: nil,
        helperLists: [:],
        approvals: [],
        failedSendBots: [],
        localActivity: activity.map { ["a": $0] } ?? [:],
        avatarProvider: { BotListModel.avatar(nil, botID: $0.id) },
        now: Date(timeIntervalSince1970: TimeInterval(replyAtMs) / 1000),
        calendar: warsaw
    )
    let row = snapshot.rowsByBot["a"]
    #expect(row?.preview == "Attachment")
    #expect(row?.timeText == BotListModel.listTime(replyAtMs, now: Date(timeIntervalSince1970: TimeInterval(replyAtMs) / 1000), calendar: warsaw))
}

@Test func sleepingBotsStandInTheirOwnSectionAtTheEnd() throws {
    let layout = try PhoneLayout.decode(Data(#"{"pinned":["p"],"sections":[{"id":"S1","name":"Infra","collapsed":false,"bots":["d","o"]}],"unsectioned_collapsed":false,"bots":{}}"#.utf8))
    func asleep(_ bot: Bot) -> Bot { var bot = bot; bot.sleeping = true; return bot }
    func list(_ bots: [Bot], layout: PhoneLayout?, folds: [String: Bool] = [:]) -> [BotListSection] {
        BotListModel.snapshot(bots: bots, mainBot: "m", browserBot: nil, missions: [:], layout: layout, folds: folds, workspace: nil,
                              helperLists: [:], approvals: [], failedSendBots: [], avatarProvider: { BotListModel.avatar(nil, botID: $0.id) },
                              now: now, calendar: warsaw).sections
    }
    let bots = [asleep(bot("p", "Pin", at: 90)), bot("d", "DMT", at: 30), asleep(bot("o", "OVH", at: 95)), bot("a", "Apex", at: 15),
                asleep(bot("m", "Main", main: true, at: 10)), asleep(bot("u", "News", at: 5, unread: 2))]
    let sections = list(bots, layout: layout)
    #expect(sections.map(\.title) == [nil, "Finished", "Resting", "Infra", "Sleeping"])
    #expect(sections.map { $0.bots.map(\.name) } == [["Main"], ["News"], ["Apex"], ["DMT"], ["Pin", "OVH"]], "unread news and the main bot stay in sight")
    #expect(sections.last?.collapsed == false && list(bots, layout: layout, folds: ["sleeping": true]).last?.collapsed == true)
    // Nothing arranged on the Mac: the same places, without folders.
    #expect(list(bots, layout: nil).map(\.title) == [nil, "Finished", "Resting", "Sleeping"])
    #expect(list([asleep(bot("p", "Pin"))], layout: nil).map(\.title) == ["Sleeping"])
    // Nobody sleeps: no such section.
    #expect(list([bot("d", "DMT"), bot("a", "Apex")], layout: nil).map(\.title) == ["Resting"])
    #expect(!list([bot("d", "DMT"), bot("a", "Apex")], layout: layout).contains { $0.kind == .place(.sleeping) })
}
