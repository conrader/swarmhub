import AppKit
import SwiftUI
import Testing
@testable import AgentApp

@MainActor
struct HerdrHelperAgentsCardTests {
    let working = HerdrClient.Helper(address: "t176", createdMs: 1, name: "grab-th-rental", task: "# Research Brief: Car Rental Business for Grab Drivers in Thailand",
                                     state: "live", status: .init(state: "working"))
    let waiting = HerdrClient.Helper(address: "t177", createdMs: 2, name: "research", state: "live", status: .init(state: "blocked"))

    @Test func theFoldedCardSaysWhoIsThereInOneLine() {
        #expect(HerdrHelperAgentsCard.summary([working]) == "grab-th-rental · Working")
        #expect(HerdrHelperAgentsCard.summary([working, waiting]) == "2 helpers, 1 working")
        #expect(HerdrHelperAgentsCard.summary([waiting, waiting]) == "2 helpers")
    }

    @Test func rendersOpenAndFolded() async throws {
        let defaults = isolatedDefaults()
        let folder = FileManager.default.temporaryDirectory.appending(path: "AgentAppSnapshots-helperAgents", directoryHint: .isDirectory)
        try FileManager.default.createDirectory(at: folder, withIntermediateDirectories: true)
        let bot = Bot(name: "Jarvis", backend: .herdr)
        for folded in [false, true] {
            defaults.set(folded, forKey: "chat.helperAgents.collapsed")
            let card = HerdrHelperAgentsCard(helpers: [working, waiting], tint: bot.colours, openTerminal: { _ in }, openDetails: { _ in })
                .padding(16).frame(width: 720).defaultAppStorage(defaults)
            let data = try #require(await SnapshotRenderer.png(card, size: NSSize(width: 720, height: folded ? 90 : 220), scale: 2, scheme: .dark))
            try data.write(to: folder.appending(path: folded ? "folded.png" : "open.png"))
        }
    }
}
