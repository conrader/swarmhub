import AppKit
import SwiftUI

/// The one clock the working sidebar rows read their "working" line from: it ticks every `interval` seconds while at
/// least one row watches it (`join`/`leave`), instead of a one-second timer per row.
@MainActor final class SidebarClock: ObservableObject {
    static let shared = SidebarClock()
    static let interval: TimeInterval = 5
    @Published private(set) var now: Date
    private let clock: () -> Date
    private var timer: Timer?
    private var watchers = 0
    var isRunning: Bool { timer != nil }

    init(now: @escaping () -> Date = { .now }) { clock = now; self.now = now() }

    /// A row starts watching; it reads the time at once.
    func join() {
        watchers += 1
        now = clock()
        guard timer == nil else { return }
        let timer = Timer(timeInterval: Self.interval, repeats: true) { [weak self] _ in MainActor.assumeIsolated { self?.tick() } }
        timer.tolerance = 1
        RunLoop.main.add(timer, forMode: .common)
        self.timer = timer
    }

    func leave() {
        watchers = max(0, watchers - 1)
        guard watchers == 0 else { return }
        timer?.invalidate(); timer = nil
    }

    func tick() { now = clock() }
}

/// Redraws `content` with the shared sidebar clock's time while it is on screen.
struct SidebarTicking<Content: View>: View {
    @ObservedObject private var clock = SidebarClock.shared
    let content: (Date) -> Content
    init(@ViewBuilder content: @escaping (Date) -> Content) { self.content = content }
    var body: some View {
        content(clock.now).onAppear { clock.join() }.onDisappear { clock.leave() }
    }
}

/// How often a live timer in a step or a working header ticks: every second while the app is in front, rarely while
/// it is behind (`AvatarActivity.canIdle`).
enum LiveTick {
    static func interval(inFront: Bool) -> TimeInterval { inFront ? 1 : 60 }
}
