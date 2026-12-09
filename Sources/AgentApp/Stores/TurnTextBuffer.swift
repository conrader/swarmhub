import Foundation

/// Adjacent text events for one conversation. A full draft supersedes the pending text,
/// and subsequent tokens append to it. Flushes immediately on first visible token when configured,
/// coalesces rapid bursts on a ~60ms cadence, and drains synchronously on saves and turn boundaries.
@MainActor final class TurnTextBuffer {
    static let defaultInterval: Duration = .milliseconds(60)

    struct FlushInfo: Equatable {
        /// `row.contributesToSidebarDate` changed (e.g. first visible non-silent content).
        let sidebarOrderMayChange: Bool
        /// The row transitioned from empty to non-empty content on this flush.
        let becameNonEmpty: Bool
    }

    private var row: ChatMessage?
    private var text = ""
    private var replacesContent = false
    private var lastTextAt: Date?
    private var deadline: Task<Void, Never>?
    private var lastFlushTime: ContinuousClock.Instant?
    private let interval: Duration
    private let flushFirstImmediately: Bool
    private let onFlush: (FlushInfo) -> Void
    private(set) var flushCount = 0

    convenience init(published: @escaping (_ sidebarOrderMayChange: Bool) -> Void) {
        self.init(interval: Self.defaultInterval, flushFirstImmediately: false) { info in
            published(info.sidebarOrderMayChange)
        }
    }

    init(
        interval: Duration = TurnTextBuffer.defaultInterval,
        flushFirstImmediately: Bool = false,
        onFlush: @escaping (FlushInfo) -> Void
    ) {
        self.interval = interval
        self.flushFirstImmediately = flushFirstImmediately
        self.onFlush = onFlush
    }

    func receive(_ value: String, replacing: Bool, row: ChatMessage, at date: Date) {
        if replacing {
            if self.row == nil, value == row.content { return }
            text = value
            replacesContent = true
        } else {
            guard !value.isEmpty else { return }
            text.append(value)
        }
        let isFirstVisible = flushFirstImmediately && row.content.isEmpty && !text.isEmpty
        self.row = row
        lastTextAt = value.isEmpty ? nil : date
        if isFirstVisible {
            flush()
            return
        }
        guard deadline == nil else { return }
        let wait: Duration
        if let lastFlushTime {
            let elapsed = ContinuousClock.now - lastFlushTime
            wait = elapsed >= interval ? .zero : (interval - elapsed)
        } else {
            wait = interval
        }
        deadline = Task { [weak self] in
            if wait > .zero {
                do { try await Task.sleep(for: wait) } catch { return }
            } else {
                await Task.yield()
            }
            guard !Task.isCancelled else { return }
            self?.flush()
        }
    }

    func flush() {
        guard let row else { return }
        deadline?.cancel()
        deadline = nil
        self.row = nil
        let wasEmpty = row.content.isEmpty
        let wasDated = row.contributesToSidebarDate
        let pendingText = text
        let replacing = replacesContent
        let date = lastTextAt
        text = ""
        replacesContent = false
        let changed = row.applyStreamedText(pendingText, replacing: replacing, at: date)
        lastFlushTime = .now
        flushCount += 1
        let becameNonEmpty = wasEmpty && !row.content.isEmpty
        let orderChanged = wasDated != row.contributesToSidebarDate
        if changed || becameNonEmpty || orderChanged {
            onFlush(FlushInfo(sidebarOrderMayChange: orderChanged, becameNonEmpty: becameNonEmpty))
        }
    }
}
