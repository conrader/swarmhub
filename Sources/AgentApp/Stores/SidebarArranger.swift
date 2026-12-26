import Foundation
import Observation
import SwiftUI

/// Keeps the order of the list from one drawing to the next, and holds every row where it is while the pointer moves
/// over the list. What a row says still changes at once; only its place waits.
@MainActor @Observable final class SidebarArranger {
    /// The pointer counts as moving for this long after its last movement.
    static let settle: TimeInterval = 1

    /// Changes when held rows may move, so that the list is drawn again.
    private(set) var releases = 0
    @ObservationIgnored private var order = ListOrder()
    @ObservationIgnored private var lastMove: Date?
    @ObservationIgnored private var waits = false
    @ObservationIgnored private var release: Task<Void, Never>?

    func isHeld(at date: Date) -> Bool { lastMove.map { date.timeIntervalSince($0) < Self.settle } ?? false }

    /// The order to draw now. Asking twice with the same chats gives the same answer.
    func arrange(_ now: [ListOrder.Entry], at date: Date = .now) -> ListOrder {
        var next = order
        next.take(now)
        guard isHeld(at: date), !order.rows.isEmpty else { order = next; waits = false; return order }
        waits = next != order
        order.drop(allBut: Set(now.map(\.id)))
        return order
    }

    func pointerMoved(at date: Date = .now) {
        lastMove = date
        guard release == nil else { return }
        release = Task { [weak self] in
            while let self, let last = self.lastMove {
                let left = Self.settle - Date.now.timeIntervalSince(last)
                if left <= 0 { break }
                try? await Task.sleep(for: .seconds(left + 0.02))
                if Task.isCancelled { return }
            }
            self?.letGo()
        }
    }

    func pointerLeft() { release?.cancel(); letGo() }

    /// The archive of an imported chat was read after the list was first drawn: sort by the newest message once more.
    func startAgain() { order = ListOrder(); releases &+= 1 }

    private func letGo() {
        release = nil; lastMove = nil
        guard waits else { return }
        waits = false
        withMotion(.settle) { releases &+= 1 }
    }
}
