import Foundation
import Testing
@testable import AgentApp

/// Every `choices` card names the option its bot recommends. The card marks it (on a server from level 5 on); it is
/// never a default: only an explicit `default:` line is sent at a deadline (`card_defaults.rs` on the server).
@MainActor struct RecommendedChoiceTests {
    @Test func theRecommendationIsParsedAndHiddenButNeverADefault() {
        let card = "```choices\nMerge #412 now?\n- Merge #412\n- Hold #412\nRecommended: hold #412\ndefault: Hold #412\ndeadline: 45m\n```"
        #expect(ChatCardParser.parse(card) == [.choices(prompt: "Merge #412 now?", options: ["Merge #412", "Hold #412"],
                                                        fallback: ChoiceFallback(option: "Hold #412", minutes: 45), recommended: "Hold #412")])
        // By number, and with no deadline: marked, never sent.
        #expect(ChatCardParser.parse("```choices\nGo?\n- A\n- B\nrecommended: 2\n```") == [.choices(prompt: "Go?", options: ["A", "B"], recommended: "B")])
        // A safe recommendation with a deadline and no `default:` is no default: "Revert #382" never reverts by itself.
        let revert = "```choices\nPush or revert?\n- Push it\n- Revert #382\nrecommended: Revert #382\ndeadline: 45m\n```"
        #expect(ChatCardParser.parse(revert) == [.choices(prompt: "Push or revert? deadline: 45m", options: ["Push it", "Revert #382"], recommended: "Revert #382")])
        #expect(!ChoiceFallback.blocksWork(revert))
        // The last `recommended:` line counts, as on the server, even one that names no option.
        #expect(ChatCardParser.parse("```choices\nGo?\n- A\n- B\nrecommended: A\nrecommended: Maybe\n```") == [.choices(prompt: "Go? recommended: A recommended: Maybe", options: ["A", "B"])])
        #expect(ChatCardParser.parse("```choices\nGo?\n- A\n- B\nrecommended: Maybe\nrecommended: 1\n```") == [.choices(prompt: "Go?", options: ["A", "B"], recommended: "A")])
        // A multiple-choice card has no recommendation: the raw line does not show.
        #expect(ChatCardParser.parse("```choices-multiple\nWhich?\n- A\n- B\nrecommended: A\n```") == [.multiChoices(prompt: "Which?", options: ["A", "B"])])
        // Extreme integers (including Int.min) must never trap when parsing recommendation/default indices.
        let extreme = "```choices\nPick?\n- A\n- B\nrecommended: \(Int.min)\ndefault: \(Int.min)\ndeadline: 10m\n```"
        let parsedExtreme = ChatCardParser.parse(extreme)
        #expect(parsedExtreme.count == 1)
        if case .choices(_, let opts, let fallback, let recommended) = parsedExtreme[0] {
            #expect(opts == ["A", "B"] && fallback == nil && recommended == nil)
        } else {
            Issue.record("Expected choices block")
        }
    }

    @Test func groupRecommendationsResolveAuthorServerLevelWhileGatingDefaults() {
        let store = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
        let bot = Bot(name: "Infra", backend: .herdr)
        let group = GroupChat(name: "Ops", memberIDs: [bot.id])
        store.bots = [bot]; store.groups = [group]
        let server = store.herdrServer(for: bot)
        var state = HerdrServerUpdate()
        state.take(.answered(bridge: HerdrBridgeInfo(version: "0.2.65", api: 5, apiMin: 1, target: nil, updates: nil), core: nil))
        let updates = SoftwareUpdateModel(servers: [server.id: state])
        let groupTarget = ConversationActionTarget.group(groupID: group.id, botID: bot.id)
        let directTarget = ConversationActionTarget.bot(botID: bot.id)
        #expect(store.serverLevel(groupTarget, updates: updates) == 5)
        #expect(ChoiceFallback.marked("Hold", serverLevel: store.serverLevel(groupTarget, updates: updates)) == "Hold")
        #expect(!store.serverAnswersChoiceDefaults(groupTarget, updates: updates), "automatic choice defaults are disabled")
        #expect(!store.serverAnswersChoiceDefaults(directTarget, updates: updates), "automatic choice defaults are disabled")
    }

    @Test func theCardMarksTheRecommendedOptionOnlyOnAServerThatKnowsIt() {
        #expect(ChoicesCard.accessibilityLabel("Hold #412", recommended: "Hold #412") == "Hold #412, recommended")
        #expect(ChoicesCard.accessibilityLabel("Merge #412", recommended: "Hold #412") == "Merge #412")
        #expect(ChoiceFallback.recommendationLevel == 5 && HerdrCompatibility.level >= ChoiceFallback.recommendationLevel)
        #expect(ChoiceFallback.marked("Hold", serverLevel: 5) == "Hold")
        #expect(ChoiceFallback.marked("Hold", serverLevel: 4) == nil && ChoiceFallback.marked("Hold", serverLevel: nil) == nil)
    }

    @Test func botsAreToldToNameARecommendationOnEveryCard() {
        let note = HerdrBackend.choiceNote
        #expect(note.contains("recommended: Start now"))
        #expect(note.contains("your pick on a `recommended:` line"))
    }
}
