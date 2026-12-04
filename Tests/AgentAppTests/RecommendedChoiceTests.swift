import Foundation
import Testing
@testable import AgentApp

/// Every `choices` card names the option its bot recommends; the card marks it, and a card with a deadline and no
/// `default:` line falls back to it only when it needs nobody's consent (`card_defaults.rs` on the server).
@MainActor struct RecommendedChoiceTests {
    @Test func theRecommendationIsParsedHiddenFromTheQuestionAndIsTheDefaultOnlyWhenSafe() {
        let card = "```choices\nMerge #412 now?\n- Merge #412\n- Hold #412\nRecommended: hold #412\ndeadline: 45m\n```"
        #expect(ChatCardParser.parse(card) == [.choices(prompt: "Merge #412 now?", options: ["Merge #412", "Hold #412"],
                                                        fallback: ChoiceFallback(option: "Hold #412", minutes: 45), recommended: "Hold #412")])
        #expect(ChoiceFallback.blocksWork(card))
        // By number, and with no deadline: marked, never sent.
        #expect(ChatCardParser.parse("```choices\nGo?\n- A\n- B\nrecommended: 2\n```") == [.choices(prompt: "Go?", options: ["A", "B"], recommended: "B")])
        // An explicit default wins.
        #expect(ChatCardParser.parse("```choices\nGo?\n- Merge #412\n- Hold\nrecommended: 1\ndefault: Hold\ndeadline: 5m\n```")
                == [.choices(prompt: "Go?", options: ["Merge #412", "Hold"], fallback: ChoiceFallback(option: "Hold", minutes: 5), recommended: "Merge #412")])
        // A recommendation that needs the person's OK is no default: the card stays open.
        let consent = "```choices\nGo?\n- Merge #412\n- Hold\nrecommended: Merge #412\ndeadline: 45m\n```"
        #expect(ChatCardParser.parse(consent) == [.choices(prompt: "Go?", options: ["Merge #412", "Hold"], recommended: "Merge #412")])
        #expect(!ChoiceFallback.blocksWork(consent))
        // A `default:` that names no option is not replaced by the recommendation.
        #expect(ChatCardParser.parse("```choices\nGo?\n- Merge #412\n- Hold\nrecommended: Hold\ndefault: Maybe\ndeadline: 45m\n```")
                == [.choices(prompt: "Go? default: Maybe deadline: 45m", options: ["Merge #412", "Hold"], recommended: "Hold")])
        // A recommendation that names no option is no recommendation, and its line stays visible.
        #expect(ChatCardParser.parse("```choices\nGo?\n- A\n- B\nrecommended: C\n```") == [.choices(prompt: "Go? recommended: C", options: ["A", "B"])])
    }

    @Test func theCardMarksTheRecommendedOption() {
        #expect(ChoicesCard.accessibilityLabel("Hold #412", recommended: "Hold #412") == "Hold #412, recommended")
        #expect(ChoicesCard.accessibilityLabel("Merge #412", recommended: "Hold #412") == "Merge #412")
        #expect(ChoicesCard.accessibilityLabel("Merge #412", recommended: nil) == "Merge #412")
    }

    @Test func botsAreToldToNameARecommendationOnEveryCard() {
        let note = HerdrBackend.choiceNote
        #expect(note.contains("recommended: Start now"))
        #expect(note.contains("your pick on a `recommended:` line"))
    }
}
