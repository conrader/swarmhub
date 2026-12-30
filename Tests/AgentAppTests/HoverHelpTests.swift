import Foundation
import SwarmHubCore
import Testing
@testable import AgentApp

@Suite struct HoverHelpTests {
    private let english = Locale(identifier: "en_US")
    private let utc = TimeZone(secondsFromGMT: 0)!

    // MARK: Server

    @Test func loadTooltipExplainsTheNumberAndTheShareOfTheCores() {
        let tip = HoverHelp.serverLoad(average: 5.456, cores: 10, server: "mini", locale: english)
        #expect(tip == """
        Server load on mini: 5.46 (1-minute average)
        About 55% of its 10 CPU cores. The server has room to spare.
        How much work was running or waiting for the CPU, averaged over the last minute.
        """)
        #expect(HoverHelp.serverLoad(average: 0.5, cores: 1, server: "mini", locale: english).contains("About 50% of its 1 CPU core."))
        #expect(HoverHelp.serverLoad(average: 1.5, server: "mini", locale: Locale(identifier: "pl_PL")).contains("mini: 1,50 "))
    }

    @Test func loadTooltipSaysHowBusyTheServerIs() {
        func tip(_ average: Double) -> String { HoverHelp.serverLoad(average: average, cores: 10, server: "mini", locale: english) }
        #expect(tip(0).contains("About 0%") && tip(6.9).contains("room to spare"))
        #expect(tip(7).contains("The server is busy.") && tip(9.9).contains("The server is busy."))
        #expect(tip(10).contains("more work than its cores can run") && tip(25).contains("About 250%"))
    }

    @Test func loadTooltipWithoutCoresOrReading() {
        for cores in [nil, 0] as [Int?] {
            let tip = HoverHelp.serverLoad(average: 2, cores: cores, server: "mini", locale: english)
            #expect(tip.hasPrefix("Server load on mini: 2.00 (1-minute average)\n"))
            #expect(tip.contains("closer it gets to the number of CPU cores") && !tip.contains("%"))
        }
        #expect(HoverHelp.serverLoad(average: nil, cores: 10, server: "mini", isLoading: true).hasPrefix("Reading the server load of mini…"))
        #expect(HoverHelp.serverLoad(average: nil, cores: 10, server: "mini").hasPrefix("mini has not reported its server load."))
    }

    @Test func workingAgentsTooltipSpellsOutCountsAndLetters() {
        func first(_ bots: Int, _ helpers: Int) -> String? {
            HoverHelp.workingAgents(.init(bots: bots, helpers: helpers), locale: "en").components(separatedBy: "\n").first
        }
        #expect(first(0, 5) == "Working now: 0 bots, 5 helpers, 5 total")
        #expect(first(1, 0) == "Working now: 1 bot, 0 helpers, 1 total")
        #expect(first(0, 1) == "Working now: 0 bots, 1 helper, 1 total")
        #expect(first(1, 1) == "Working now: 1 bot, 1 helper, 2 total")
        let tip = HoverHelp.workingAgents(.init(bots: 0, helpers: 5), locale: "en")
        #expect(tip.contains("b = bots") && tip.contains("h = helpers"))
        #expect(HoverHelp.workingAgents(.init(bots: 0, helpers: 0), locale: "en") == "Working now: 0 bots, 0 helpers, 0 total",
                "a plain 0 shows no letters to explain")
        // The letters are the ones that language shows.
        #expect(HoverHelp.workingAgents(.init(bots: 2, helpers: 4), locale: "pl").contains("p = pomocnicy"))
        #expect(HoverHelp.workingAgents(.init(bots: 2, helpers: 4), locale: "de").contains("H = Helfer"))
    }

    @Test func sidebarServerCounts() {
        #expect(HoverHelp.serverCount(1, of: .agents, server: "mini") == "A = agents: 1 bot session is working on mini now")
        #expect(HoverHelp.serverCount(0, of: .agents, server: "mini") == "A = agents: 0 bot sessions are working on mini now")
        #expect(HoverHelp.serverCount(1, of: .helpers, server: "mini") == "H = helpers: 1 helper is working for bots on mini now")
        #expect(HoverHelp.serverCount(3, of: .helpers, server: "mini") == "H = helpers: 3 helpers are working for bots on mini now")
        #expect(HoverHelp.serverCount(nil, of: .helpers, server: "mini") == "H = helpers. mini has not reported how many are working.")
    }

    // MARK: Usage limits

    @Test func quotaWindowTooltip() {
        #expect(HoverHelp.quotaWindow(.init(usedPercent: 36, windowMins: 300)) == "5-hour limit: 36% used, 64% left")
        #expect(HoverHelp.quotaWindow(.init(usedPercent: 130)) == "Usage limit: 100% used, 0% left")
        let resets: Int64 = 1_796_400_000
        let reset = ComposerModelQuotaProjection.QuotaReading.formatReset(Date(timeIntervalSince1970: TimeInterval(resets)), locale: english, timeZone: utc)
        #expect(HoverHelp.quotaWindow(.init(usedPercent: 88, windowMins: 10_080, resetsAt: resets), locale: english, timeZone: utc)
            == "Weekly limit: 88% used, 12% left\nResets \(reset)")
    }

    @Test func quotaFooterTooltipNamesTheAccountsItShows() throws {
        let server = HerdrServer(id: "one", name: "Studio", kind: .local, address: "")
        let rows = AIQuota.rows([
            AIQuota(provider: "Codex", secondary: .init(usedPercent: 58, windowMins: 10_080), updatedMs: 1),
            AIQuota(provider: "Claude", primary: .init(usedPercent: 9, windowMins: 300), updatedMs: 1),
        ], server: server, core: "core")
        let all = HoverHelp.quotaFooter(rows, selected: nil)
        #expect(all.contains("Weekly limit: 58% used, 42% left") && all.contains("5-hour limit: 9% used, 91% left"))
        #expect(all.contains(HoverHelp.quotaMeaning) && all.hasSuffix("Click for all AI usage limits"))
        let codex = try #require(rows.first { $0.quota.provider == "Codex" })
        let one = HoverHelp.quotaFooter(rows, selected: codex)
        #expect(one.contains("Codex (\(codex.sourceLabel))") && !one.contains("Claude"))
        #expect(HoverHelp.quotaFooter([], selected: nil) == "AI usage limits\n\(HoverHelp.quotaMeaning)\nClick for all AI usage limits")
    }

    // MARK: Session

    @Test func contextTooltip() {
        let tip = HoverHelp.contextWindow(percent: 45, used: 90_000, window: 200_000, locale: english)
        #expect(tip.hasPrefix("Context window: 45% full\n90,000 of 200,000 tokens\n"))
        for missing in [HoverHelp.contextWindow(percent: 45), HoverHelp.contextWindow(percent: 45, used: 90_000)] {
            #expect(missing.hasPrefix("Context window: 45% full\nHow much") && !missing.contains("tokens"))
        }
    }

    // MARK: Chats

    @Test func placesAndTimesReadInWords() {
        #expect(HoverHelp.place(.sleeping, locale: "en") == "Asleep. Wakes when you write.")
        #expect(HoverHelp.chatTime(.working, moment: "Monday", locale: "en") == "Working since: Monday")
        #expect(HoverHelp.chatTime(.needsYou, moment: "Monday", locale: "en") == "Waiting for you since: Monday")
        for place in [ListPlace.finished, .resting, .sleeping] {
            #expect(HoverHelp.chatTime(place, moment: "Monday", locale: "en") == "Last message: Monday")
        }
        for locale in L10n.supportedLocales where locale != "en" {
            for place in ListPlace.allCases {
                #expect(HoverHelp.place(place, locale: locale) != HoverHelp.place(place, locale: "en"), "\(locale)")
                let time = HoverHelp.chatTime(place, moment: "Monday", locale: locale)
                #expect(time.contains("Monday") && time != HoverHelp.chatTime(place, moment: "Monday", locale: "en"), "\(locale)")
            }
        }
    }

    @Test func standingAddsWhatTheLineLeavesOut() {
        #expect(HoverHelp.standing("Ada is ready", place: .resting, sentence: "Done", waking: false, locale: "en") == "Ada is ready")
        #expect(HoverHelp.standing("Waking up…", place: .resting, sentence: "", waking: true, locale: "en")
            == "Waking up…\nIts session is starting. It begins as soon as it is ready.")
        #expect(HoverHelp.standing("Message queued…", place: .resting, sentence: "", waking: false, queued: true, locale: "en")
            == "Message queued…\nYour message is waiting to be delivered. The bot starts as soon as it has it.")
        #expect(HoverHelp.standing("Ada waits for you", place: .needsYou, sentence: "Which colour?", waking: false) == "Ada waits for you\nWhich colour?")
        #expect(HoverHelp.standing("Ada waits for you", place: .needsYou, sentence: "", waking: false) == "Ada waits for you")
    }

    @Test func sidebarPlaceKeepsItsExplanationAsAnIcon() {
        func tip(_ count: String?, low: Bool) -> String { HoverHelp.sidebarPlace(title: "Todos", count: count, help: "Everything open", low: low) }
        #expect(tip("3", low: false) == "Everything open")
        #expect(tip("3", low: true) == "Todos (3)\nEverything open")
        #expect(tip(nil, low: true) == "Todos\nEverything open")
        #expect(HoverHelp.sidebarPlace(title: "Integrations", count: nil, help: "Integrations (⌘I)", low: true) == "Integrations (⌘I)")
    }

    // MARK: Helpers and scripts

    @Test func scriptTooltipHasTheCommandAndItsStart() {
        let command = HerdrClient.BackgroundCommand(id: "b1", command: "make serve", startedMs: 1_000, summary: "Serves the site")
        #expect(HoverHelp.backgroundCommand(command, started: "Monday", locale: "en")
            == "Runs in the background: Serves the site\n\nmake serve\n\nRunning since: Monday")
        #expect(HoverHelp.backgroundCommand(command, started: nil, locale: "en") == "Runs in the background: Serves the site\n\nmake serve")
        #expect(Date.hoverMoment(ms: nil) == nil && Date.hoverMoment(ms: 0) == nil && Date.hoverMoment(ms: 1_000) != nil)
    }
}
