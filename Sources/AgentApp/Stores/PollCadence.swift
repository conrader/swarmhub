import AppKit
import Combine
import Foundation

/// How often background reads run. While any window of the app can be seen every interval is as it always was; while
/// every window is hidden, occluded or minimised, or the app is hidden (`AppVisibility`), each is `backgroundFactor`
/// times longer, team sync at most 15 s, and approval reads never change.
enum PollCadence {
    static let backgroundFactor = 6

    enum Read { case teamSync, helpers, attention, approvals }

    static func interval(_ base: Duration, background: Bool) -> Duration { background ? base * backgroundFactor : base }

    static func interval(_ base: Duration, for read: Read, background: Bool) -> Duration {
        switch read {
        // The server denies an unanswered approval after 45 s, and approvals send no notification.
        case .approvals: base
        // Notifications of server replies and blocking cards come from team sync.
        case .teamSync: background ? max(base, min(interval(base, background: true), .seconds(15))) : base
        case .helpers, .attention: interval(base, background: background)
        }
    }

    /// Between two reads of the approval inbox: two seconds while something waits or the chat is busy, else eight.
    static func approvalPause(busy: Bool) -> Duration { .seconds(busy ? 2 : 8) }

    /// How long the helper poll sleeps before it looks again. In front it looks every second, as before. Behind, it
    /// sleeps until the soonest read of a watched server not being read now is due (at least a second); with none, a
    /// stretched slow read.
    static func helperPollPause(now: ContinuousClock.Instant, last: [String: ContinuousClock.Instant], reading: Set<String>,
                                watch: [String: Bool], often: Duration, seldom: Duration, background: Bool) -> Duration {
        let tick = Duration.seconds(1)
        guard background else { return tick }
        let due = watch.compactMap { server, busy -> Duration? in
            guard !reading.contains(server) else { return nil }
            guard let read = last[server] else { return .zero }
            return read + interval(busy ? often : seldom, background: true) - now
        }.min()
        guard let due else { return interval(seldom, background: true) }
        return max(due, tick)
    }
}

/// Whether any window of the app can be seen: not hidden, occluded or minimised, and the app not hidden. A window
/// visible behind another active app counts as seen.
@MainActor final class AppVisibility: ObservableObject {
    static let shared = AppVisibility()
    struct Window: Equatable { var visible: Bool, unoccluded: Bool, miniaturized: Bool, main: Bool }

    nonisolated static func anyWindowShown(appHidden: Bool, windows: [Window]) -> Bool {
        !appHidden && windows.contains { $0.visible && $0.unoccluded && !$0.miniaturized && $0.main }
    }

    @Published private(set) var anyWindowShown = true
    private var observers: [NSObjectProtocol] = []

    private init() {
        let names: [Notification.Name] = [NSApplication.didHideNotification, NSApplication.didUnhideNotification,
                                          NSApplication.didBecomeActiveNotification, NSApplication.didResignActiveNotification,
                                          NSWindow.didChangeOcclusionStateNotification, NSWindow.didMiniaturizeNotification,
                                          NSWindow.didDeminiaturizeNotification, NSWindow.willCloseNotification,
                                          NSWindow.didBecomeMainNotification]
        observers = names.map { name in
            NotificationCenter.default.addObserver(forName: name, object: nil, queue: .main) { _ in
                // A closing window is still listed: look once it has gone.
                DispatchQueue.main.async { MainActor.assumeIsolated { AppVisibility.shared.update() } }
            }
        }
        update()
    }

    func update() {
        guard let app = NSApp else { if !anyWindowShown { anyWindowShown = true }; return }
        let windows = app.windows.map { Window(visible: $0.isVisible, unoccluded: $0.occlusionState.contains(.visible),
                                               miniaturized: $0.isMiniaturized, main: $0.canBecomeMain) }
        let shown = Self.anyWindowShown(appHidden: app.isHidden, windows: windows)
        if shown != anyWindowShown { anyWindowShown = shown }
    }
}

/// Whether the app is behind: every window hidden (`AppVisibility`). A pause taken while it is behind is stretched,
/// and ends as soon as a window is shown again.
@MainActor final class AppForeground {
    static let shared = AppForeground(visible: AppVisibility.shared.$anyWindowShown.eraseToAnyPublisher())

    private(set) var isBackground = false
    private var watch: AnyCancellable?
    private var waiters: [UUID: (continuation: CheckedContinuation<Void, Never>, timer: Task<Void, Never>)] = [:]

    init(visible: AnyPublisher<Bool, Never>) {
        watch = visible.removeDuplicates().sink { [weak self] visible in
            MainActor.assumeIsolated { self?.update(background: !visible) }
        }
    }

    private func update(background: Bool) {
        isBackground = background
        if !background { for id in Array(waiters.keys) { wake(id) } }
    }

    /// Sleeps `base` in front; behind, `base` stretched for `read`, or until a window is shown again. Throws when
    /// cancelled.
    func pause(_ base: Duration, for read: PollCadence.Read = .helpers) async throws {
        let stretched = PollCadence.interval(base, for: read, background: true)
        guard isBackground, stretched != base else { try await Task.sleep(for: base); return }
        let id = UUID()
        await withTaskCancellationHandler {
            await withCheckedContinuation { (continuation: CheckedContinuation<Void, Never>) in
                let timer = Task { [weak self] in
                    try? await Task.sleep(for: stretched)
                    self?.wake(id)
                }
                waiters[id] = (continuation, timer)
            }
        } onCancel: {
            Task { @MainActor [weak self] in self?.wake(id) }
        }
        try Task.checkCancellation()
    }

    private func wake(_ id: UUID) {
        guard let waiter = waiters.removeValue(forKey: id) else { return }
        waiter.timer.cancel()
        waiter.continuation.resume()
    }
}
