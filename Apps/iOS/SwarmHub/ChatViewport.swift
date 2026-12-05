import SwiftUI

struct ChatViewport {
    private(set) var following = true
    private(set) var interacting = false
    private var near = true
    var showsJump: Bool { !following && !near }

    static func nearBottom(_ geometry: ScrollGeometry) -> Bool {
        geometry.contentSize.height + geometry.contentInsets.bottom - geometry.visibleRect.maxY <= 32
    }

    struct Layout: Equatable {
        let near: Bool
        let contentHeight: CGFloat
        let viewportHeight: CGFloat

        init(_ geometry: ScrollGeometry) {
            near = ChatViewport.nearBottom(geometry)
            contentHeight = geometry.contentSize.height
            viewportHeight = geometry.visibleRect.height
        }
    }

    mutating func layoutChanged(from old: Layout, to new: Layout) {
        // Accessibility scrolling can move the viewport without a touch phase.
        if old.near && !new.near && old.contentHeight == new.contentHeight && old.viewportHeight == new.viewportHeight {
            following = false
        }
        visibleBottomChanged(new.near)
    }

    mutating func phaseChanged(_ phase: ScrollPhase, nearBottom: Bool) {
        switch phase {
        case .tracking, .interacting, .decelerating:
            interacting = true
            visibleBottomChanged(nearBottom)
        case .idle:
            if interacting { following = nearBottom }
            interacting = false
            near = nearBottom
        default: break
        }
    }

    mutating func visibleBottomChanged(_ value: Bool) {
        near = value
        if interacting || value { following = value }
    }

    mutating func jump() { following = true; interacting = false }
}
