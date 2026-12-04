import AppKit
import Combine
import SwiftUI

/// The one clock the working sidebar rows read their "working" line from: a single timer that ticks every `interval`
/// seconds, instead of a one-second timer per row. Each row subscribes while it is shown; the timer runs while at
/// least one subscription lives and stops when the last one ends, so no count has to be kept in step by hand.
@MainActor final class SidebarClock {
    static let shared = SidebarClock()
    static let interval: TimeInterval = 5
    let ticks: AnyPublisher<Date, Never>

    init(interval: TimeInterval = SidebarClock.interval) {
        ticks = Timer.publish(every: interval, tolerance: 1, on: .main, in: .common).autoconnect().share().eraseToAnyPublisher()
    }
}

/// Redraws `content` with the shared sidebar clock's time while it is on screen; it reads the time when it appears.
struct SidebarTicking<Content: View>: View {
    @State private var now = Date()
    let content: (Date) -> Content
    init(@ViewBuilder content: @escaping (Date) -> Content) { self.content = content }
    var body: some View {
        content(now).onReceive(SidebarClock.shared.ticks) { now = $0 }.onAppear { now = Date() }
    }
}

/// How often a live timer in a step or a working header ticks: every second while a window of the app can be seen,
/// rarely while every window is hidden (`AppVisibility`).
enum LiveTick {
    static func interval(inFront: Bool) -> TimeInterval { inFront ? 1 : 60 }
}
