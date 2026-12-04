import Foundation

/// How a message the person sent is drawn. Every sent message has the one bubble fill and outline, whatever its state
/// (queued, steered, held, delivered, uncertain): the small status line under it says the state. Only a steer that
/// certainly failed keeps its own outline, in the caution colour.
struct UserBubbleStyle: Equatable {
    enum Fill: Equatable { case sent }
    enum Outline: Equatable { case standard, failed }
    let fill: Fill
    let outline: Outline

    init(_ message: ChatMessage) {
        fill = .sent
        outline = message.metadata[SteerKey.steer] == "failed" ? .failed : .standard
    }
}
