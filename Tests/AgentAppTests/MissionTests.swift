import Foundation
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
    #expect(mission.isLive && !mission.isPaused && mission.intervalSeconds == 14_400 && mission.dailyBudgetUsd == nil)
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
    for (state, pause, text) in [("paused", "\"person\"", "Paused"), ("paused", "\"budget\"", "Paused until tomorrow (UTC). Raise the daily budget to resume today."),
                                 ("paused", "\"silent\"", "Paused: its agent gave no results"), ("stopped", "null", "Stopped")] {
        let json = missionJSON.replacingOccurrences(of: #""state":"active","pause":null"#, with: "\"state\":\"\(state)\",\"pause\":\(pause)")
        let changed = try decodedMission(HerdrClient.ServerMission.self, json)
        #expect(MissionCopy.status(changed, now: now) == text && changed.isLive == (state != "stopped"))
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
