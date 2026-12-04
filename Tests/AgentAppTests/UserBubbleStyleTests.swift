import Foundation
import Testing
@testable import AgentApp

/// Konrad's own messages had different backgrounds and nothing said why (reported 3 Dec 05:05): a queued, steered or
/// held message was drawn on the card colour with a dashed or grey outline, a delivered one on the bubble colour.
/// Every sent message now has the one bubble fill; its state is the small status line under it. A failed message
/// keeps its own outline.
@Test func everySentMessageHasTheSameBubbleWhateverItsState() {
    let states: [[String: String]] = [
        [:],
        [TurnWaitCopy.key: "waiting"],
        [SteerKey.steer: "sent"], [SteerKey.steer: "queued"], [SteerKey.steer: "next"],
        [SteerKey.steer: "delivered"], [SteerKey.steer: "server"], [SteerKey.steer: "sentNext"], [SteerKey.steer: "goalContext"],
        [SteerKey.correction: "stopping"], [SteerKey.correction: "stopped"], [SteerKey.correction: "followup"],
        [SteerKey.steer: "failed"],
    ]
    let plain = UserBubbleStyle(ChatMessage(role: .user, content: "Hello"))
    for metadata in states {
        let style = UserBubbleStyle(ChatMessage(role: .user, content: "Hello", metadata: metadata))
        #expect(style.fill == plain.fill, "\(metadata) has the sent message's fill")
        if metadata[SteerKey.steer] == "failed" {
            #expect(style.outline == .failed, "a failed message keeps its outline")
        } else {
            #expect(style.outline == plain.outline, "\(metadata) shows its state in the status line, not the outline")
        }
    }
}
