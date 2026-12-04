import Combine
import Foundation

/// How often background reads run. While the app is in front every interval is as it always was; while it is inactive
/// or every window is hidden (`AppForeground`), each is `backgroundFactor` times longer.
enum PollCadence {
    static let backgroundFactor = 6

    static func interval(_ base: Duration, background: Bool) -> Duration { background ? base * backgroundFactor : base }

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

/// Whether the app is in front: active, with a main window visible (`AvatarActivity.canIdle`). A pause taken while it
/// is behind is stretched, and ends as soon as the app comes back to the front.
@MainActor final class AppForeground {
    static let shared = AppForeground(visible: AvatarActivity.shared.$canIdle.eraseToAnyPublisher())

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

    /// Sleeps `base` in front; behind, `base` stretched, or until the app is in front again. Throws when cancelled.
    func pause(_ base: Duration) async throws {
        guard isBackground else { try await Task.sleep(for: base); return }
        let id = UUID(), stretched = PollCadence.interval(base, background: true)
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
