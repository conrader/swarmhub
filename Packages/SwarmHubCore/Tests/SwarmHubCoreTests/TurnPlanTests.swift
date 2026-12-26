import Foundation
import Testing
@testable import SwarmHubCore

private func plan(_ json: String) throws -> TurnPlan {
    try JSONDecoder().decode(TurnPlan.self, from: Data(json.utf8))
}

@Test func readsAPlanAsTheWorkspaceSendsIt() throws {
    let live = try plan(#"{"intro":"You get a comparison.","steps":[{"title":"Collect","status":"done"},{"title":"Compare","status":"in_progress"},{"title":"Write","status":"pending"}],"state":"live"}"#)
    #expect(live.intro == "You get a comparison." && live.isShownLive && live.currentIndex == 1)
    #expect(live.position(of: 1, locale: "en") == "Step 2 of 3, In progress")
    let waiting = try plan(#"{"steps":[{"title":"Collect","status":"in_progress"}],"state":"waiting","helpers":1}"#)
    #expect(waiting.isShownLive && waiting.position(of: 0, locale: "en") == "Step 1 of 1, Waiting for a helper")
}

@Test func theEndOfTheWorkFinishesNoStep() {
    let steps: [TodoStep] = [.init(title: "Collect", status: .done), .init(title: "Compare", status: .failed),
                             .init(title: "Check", status: .skipped), .init(title: "Write", status: .inProgress), .init(title: "Send", status: .pending)]
    let ended = TurnPlan(intro: "You get a report.", steps: steps).ended()
    #expect(ended.steps.map(\.status) == [.done, .failed, .skipped, .unfinished, .unfinished])
    #expect(!ended.isShownLive && ended.currentIndex == nil && !ended.isComplete)
    #expect(ended.summary(locale: "en") == "5 steps · 1 of 5 done")
    // Even a list that says otherwise draws no turning ring once it is over.
    #expect(TurnPlan(steps: steps, phase: .ended).status(at: 3) == .unfinished)
}

@Test func aFinishedListIsNamedByItsLength() {
    func done(_ count: Int) -> TurnPlan { TurnPlan(steps: Array(repeating: .init(title: "Step", status: .done), count: count), phase: .ended) }
    #expect(done(7).summary(locale: "en") == "7 steps")
    #expect(done(7).summary(locale: "pl") == "7 kroków" && done(3).summary(locale: "pl") == "3 kroki" && done(1).summary(locale: "pl") == "1 krok")
}

@Test func aPlanThatCannotBeReadIsHiddenAndNeverTurns() throws {
    for json in ["[]", "7", "{}", #"{"steps":"none","state":"live"}"#] { #expect(try plan(json).isEmpty) }
    #expect(try !plan(#"{"steps":[{"title":"Collect","status":"in_progress"}],"state":"later"}"#).isShownLive)
}

@Test func aPlanSurvivesBeingKeptWithAMessage() throws {
    let ended = TurnPlan(intro: "You get a report.", steps: [.init(title: "Collect", status: .done), .init(title: "Write", status: .unfinished)], phase: .ended)
    #expect(TurnPlan(stored: ended.stored) == ended && ended.stored == ended.stored)
    #expect(TurnPlan(stored: nil) == nil && TurnPlan(stored: "broken") == nil)
}
