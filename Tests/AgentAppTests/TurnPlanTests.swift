import Foundation
import Testing
@testable import AgentApp

private let steps: [TodoStep] = [.init(title: "Collect the offers", status: .done), .init(title: "Compare them", status: .inProgress)]

@Test func theStreamCarriesThePlanAndItsEnd() throws {
    let json = #"{"intro":"You get a comparison.","steps":[{"title":"Collect the offers","status":"done"},{"title":"Compare them","status":"in_progress"}],"state":"live"}"#
    let plan = TurnPlan(intro: "You get a comparison.", steps: steps)
    #expect(HerdrEvent.decode(name: "plan", data: json) == .plan(plan))
    #expect(HerdrEvent.decode(name: "plan", data: "null") == .plan(nil))
    guard case .snapshot(let snapshot)? = HerdrEvent.decode(name: "snapshot", data: #"{"core":"core","plan":\#(json)}"#) else {
        Issue.record("no snapshot"); return
    }
    #expect(snapshot.plan == plan)
    let row = try JSONDecoder().decode(HerdrClient.Item.self, from: Data(#"{"id":4,"kind":"reply","text":"Done.","plan":7}"#.utf8))
    #expect(row.text == "Done." && row.plan?.isEmpty != false)
}

@MainActor @Test func aPlanStaysLiveUntilItsWorkIsOverAndThenBelongsToTheAnswer() {
    let store = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
    let bot = Bot(name: "Atlas", backend: .herdr)
    let answer = ChatMessage(role: .assistant, content: "Here it is.")
    bot.messages = [ChatMessage(role: .user, content: "Compare the offers"), answer]
    store.bots = [bot]

    store.showLivePlan(TurnPlan(steps: steps), over: false, botID: bot.id)
    #expect(store.herdrPolling.botBox(for: bot.id).livePlan?.currentIndex == 1 && answer.turnPlan == nil)
    store.showLivePlan(nil, over: true, botID: bot.id)
    #expect(store.livePlans[bot.id] == nil && answer.turnPlan?.steps.map(\.status) == [.done, .unfinished])

    // An older list that only is no longer there says nothing about the newest message.
    answer.metadata[AppStore.turnPlanKey] = nil
    store.showLivePlan(TurnPlan(steps: steps, phase: .waiting, helpers: 1), over: false, botID: bot.id)
    store.showLivePlan(nil, over: false, botID: bot.id)
    #expect(store.livePlans[bot.id] == nil && answer.turnPlan == nil)
}

@MainActor @Test func aMessageKeepsThePlanTheHistoryGivesItAndNoOther() {
    let answer = ChatMessage(role: .assistant, content: "Here it is.", metadata: ["herdrJournal": "s:12"])
    let older = ChatMessage(role: .assistant, content: "Earlier.", metadata: ["herdrJournal": "s:3"])
    older.metadata[AppStore.turnPlanKey] = TurnPlan(steps: steps, phase: .ended).stored
    var row = HerdrClient.Item(id: 12, kind: "reply", text: "Here it is.")
    row.plan = TurnPlan(steps: steps, phase: .ended)
    #expect(AppStore.keepPlans(from: [row], in: [older, answer], serverID: "s") && answer.turnPlan == row.plan)
    #expect(!AppStore.keepPlans(from: [row], in: [older, answer], serverID: "s"))
    #expect(older.turnPlan != nil)
    row.plan = nil
    #expect(AppStore.keepPlans(from: [row], in: [older, answer], serverID: "s") && answer.turnPlan == nil)
}
