import Foundation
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
    #expect(sections.map(\.title) == ["Pinned", "Infra", "Unsectioned"], "an empty section is left out")
    #expect(sections.map(\.collapsed) == [false, true, false])
    #expect(sections.map { $0.bots.map(\.name) } == [["Jarvis"], ["OVH", "DMT"], ["Zed", "Apex"]], "newest first inside a section, like the Mac")
    // A fold the person opens on the phone stays open there.
    #expect(BotListModel.sections(bots, layout: layout, folds: ["S1": false])[1].collapsed == false)
    #expect(layout.bots["d"]?.avatarMark == PhoneLayout.Mark(shape: "blob", colour: "green"))
}

@Test func withoutALayoutTheListIsNewestFirstWithNoHeaders() {
    let bots = [bot("a", "Apex", at: 10), bot("j", "Jarvis", main: true), bot("z", "Zed", at: 40)]
    let sections = BotListModel.sections(bots, layout: nil, folds: [:])
    #expect(sections.count == 1 && sections[0].title == nil && !sections[0].collapsed)
    #expect(sections[0].bots.map(\.name) == ["Zed", "Apex", "Jarvis"])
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

@Test func theBannerWaitsForTwoFailuresOrTenSecondsAndShowsWhenTheDataIsFrom() {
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
    #expect(health.banner(at: at(50.5)) == .unreachable(updated: at(25.1)), "ten seconds without an answer")
    health.failed(at: at(60))
    #expect(health.banner(at: at(60)) == .unreachable(updated: at(25.1)))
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
    #expect(BotListModel.preview(last("notice", "Goal completed.")) == "Goal completed.")
    #expect(BotListModel.preview(nil) == nil)
}

@Test func aMarkFromTheMacIsDrawnWithTheKitsBodyAndTheSwatch() {
    let look = PhoneLayout.Look(avatarName: "faceSky", avatarMark: .init(shape: "gem", colour: "violet"), colour: nil)
    let mark = BotListModel.mark(look, botID: "x")
    #expect(mark?.type == .hexagon && mark?.hex == "#9159FE")
    #expect(BotListModel.mark(PhoneLayout.Look(avatarName: "robot", avatarMark: nil, colour: "#FF0000"), botID: "x") == nil, "a classic avatar falls back")
    #expect(BotListModel.mark(nil, botID: "x") == nil)
    let odd = BotListModel.mark(PhoneLayout.Look(avatarName: nil, avatarMark: .init(shape: "nonsense", colour: "nonsense"), colour: nil), botID: "seed")
    let derived = GrokDefaultLook.mark(for: "seed")
    #expect(odd?.type == AvatarKitMap.body(for: derived.shape).type && odd?.hex == AvatarColour(rawValue: derived.colour)?.hex)
}
