import SwiftUI

struct ChatViewport {
    private(set) var following = true
    private(set) var interacting = false
    var showsJump: Bool { !following }

    static func nearBottom(_ geometry: ScrollGeometry) -> Bool {
        geometry.contentSize.height + geometry.contentInsets.bottom - geometry.visibleRect.maxY <= 32
    }

    static func nearTop(_ geometry: ScrollGeometry, threshold: CGFloat = 140) -> Bool {
        geometry.contentSize.height > geometry.containerSize.height
            && (geometry.contentOffset.y + geometry.contentInsets.top) <= threshold
    }

    mutating func phaseChanged(_ phase: ScrollPhase, nearBottom: Bool) {
        switch phase {
        case .tracking, .interacting, .decelerating:
            interacting = true
            following = nearBottom
        case .idle:
            following = nearBottom
            interacting = false
        default: break
        }
    }

    mutating func readEarlier() { following = false }

    mutating func jump() { following = true; interacting = false }
}
