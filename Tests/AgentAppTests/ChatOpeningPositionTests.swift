import AppKit
import QuartzCore
import SwiftUI
import Testing
@testable import AgentApp

/// Switching to a chat draws it already in place: at its earliest unread reply, else where the restore rule says
/// (the newest by default). Every frame after the switch is recorded; the first one that shows the transcript must
/// already be at the destination and no later frame may move it.
///
/// Timing (median and p95 over 20 switches) prints with SWARM_CHAT_OPEN_BENCHMARK=1.
@MainActor struct ChatOpeningHarness {
    let store: AppStore
    let window: NSWindow
    let host: NSView

    init(bots: [Bot]) {
        _ = NSApplication.shared
        store = AppStore(storeURL: temporaryStore(), autoStart: false, readOnly: true,
                         keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
        store.bots = bots
        store.showInfo = false
        let size = CGSize(width: 1100, height: 720)
        let host = NSHostingView(rootView: ContentView().environmentObject(store)
            .defaultAppStorage(store.defaults).frame(width: size.width, height: size.height))
        window = NSWindow(contentRect: CGRect(origin: .zero, size: size), styleMask: [.borderless],
                          backing: .buffered, defer: false)
        window.isReleasedWhenClosed = false
        window.contentView = host
        window.setFrameOrigin(NSPoint(x: -10_000, y: -10_000))
        window.orderFrontRegardless()
        self.host = host
    }

    func close() { window.contentView = nil; window.close() }

    /// One displayed frame of the transcript: the rows on screen, by distance from the visible top.
    struct Frame {
        var scroll: ObjectIdentifier
        var rows: [UUID: CGFloat] = [:]
        var rowBottoms: [UUID: CGFloat] = [:]
        var mounted = 0
        var visibleHeight: CGFloat = 0
        var atBottom = false
        func top(_ id: UUID) -> CGFloat? { rows[id] }
    }

    private func anchors(_ view: NSView, into result: inout [ChatRowAnchorNSView]) {
        guard !view.isHidden else { return }
        if let anchor = view as? ChatRowAnchorNSView, anchor.rowID != nil { result.append(anchor) }
        for sub in view.subviews { anchors(sub, into: &result) }
    }

    private func texts(_ view: NSView, into result: inout [TranscriptTextView]) {
        guard !view.isHidden else { return }
        if let text = view as? TranscriptTextView { result.append(text) }
        for sub in view.subviews { texts(sub, into: &result) }
    }

    /// The transcript as drawn now, for the rows of `bot`; nil while another chat (or nothing) is drawn.
    func sample(_ bot: Bot) -> Frame? {
        let ids = Set(bot.messages.map(\.id))
        var allAnchors: [ChatRowAnchorNSView] = []
        anchors(host, into: &allAnchors)
        let myAnchors = allAnchors.filter { $0.rowID.map(ids.contains) == true && !$0.bounds.isEmpty }
        if let scroll = myAnchors.lazy.compactMap({ $0.enclosingScrollView }).first(where: { $0.documentView != nil }),
           let document = scroll.documentView {
            let clip = scroll.contentView
            let visible = clip.bounds
            var frame = Frame(scroll: ObjectIdentifier(scroll))
            frame.visibleHeight = visible.height
            frame.atBottom = clip.isFlipped ? visible.maxY >= document.frame.height - 1 : visible.minY <= 1
            var seen = Set<UUID>()
            for anchor in myAnchors {
                guard let id = anchor.rowID else { continue }
                let rect = anchor.convert(anchor.bounds, to: clip)
                let top = clip.isFlipped ? rect.minY - visible.minY : visible.maxY - rect.maxY
                let bottom = clip.isFlipped ? rect.maxY - visible.minY : visible.maxY - rect.minY
                if seen.insert(id).inserted { frame.mounted += 1 }
                frame.rows[id] = min(frame.rows[id] ?? .infinity, top)
                frame.rowBottoms[id] = max(frame.rowBottoms[id] ?? -.infinity, bottom)
            }
            return frame
        }
        var all: [TranscriptTextView] = []
        texts(host, into: &all)
        let mine = all.filter { if case .message(let id)? = $0.row { ids.contains(id) } else { false } }
        guard let scroll = mine.lazy.compactMap({ $0.enclosingScrollView }).first(where: { $0.documentView != nil }),
              let document = scroll.documentView else { return nil }
        let clip = scroll.contentView
        let visible = clip.bounds
        var frame = Frame(scroll: ObjectIdentifier(scroll))
        frame.visibleHeight = visible.height
        frame.atBottom = clip.isFlipped ? visible.maxY >= document.frame.height - 1 : visible.minY <= 1
        var seen = Set<UUID>()
        for text in mine {
            guard case .message(let id)? = text.row else { continue }
            // A message can hold several text runs; its row starts at the first.
            let rect = text.convert(text.bounds, to: clip)
            let top = clip.isFlipped ? rect.minY - visible.minY : visible.maxY - rect.maxY
            let bottom = clip.isFlipped ? rect.maxY - visible.minY : visible.maxY - rect.minY
            if seen.insert(id).inserted { frame.mounted += 1 }
            frame.rows[id] = min(frame.rows[id] ?? .infinity, top)
            frame.rowBottoms[id] = max(frame.rowBottoms[id] ?? -.infinity, bottom)
        }
        return frame
    }

    /// Displays one frame, as the window server would after the run loop turn.
    func displayFrame() {
        host.layoutSubtreeIfNeeded()
        window.displayIfNeeded()
        CATransaction.flush()
    }

    struct Switch {
        var frames: [Frame]
        var firstFrameMs: Double
        var positionedMs: Double?
        /// Main-thread CPU time from the selection to the positioned frame: the work, less what a busy machine adds.
        var positionedCPUMs: Double?
        /// Frames drawn until the chat was in place; 1 is the first one.
        var framesToPositioned: Int?
    }

    static func threadCPUMs() -> Double {
        var time = timespec()
        clock_gettime(CLOCK_THREAD_CPUTIME_ID, &time)
        return Double(time.tv_sec) * 1000 + Double(time.tv_nsec) / 1_000_000
    }

    /// Opens `bot` and records every frame for `settle` after the first one that shows it.
    func open(_ bot: Bot, settle: Duration = .milliseconds(350), positioned: (Frame) -> Bool) async throws -> Switch {
        let start = CACurrentMediaTime(), cpuStart = Self.threadCPUMs()
        store.open(bot, remember: false)
        var cpu: Double?, count: Int?
        var frames: [Frame] = []
        var first: Double?, placed: Double?
        let deadline = ContinuousClock.now.advanced(by: .seconds(20))
        var settleEnd: ContinuousClock.Instant?
        let trace = ProcessInfo.processInfo.environment["SWARM_CHAT_OPEN_TRACE"] == "1"
        while true {
            let before = CACurrentMediaTime()
            displayFrame()
            if trace, first == nil { print(String(format: "  display %.1f ms took %.1f ms", (before - start) * 1000, (CACurrentMediaTime() - before) * 1000)) }
            if let frame = sample(bot) {
                let now = (CACurrentMediaTime() - start) * 1000
                if first == nil { first = now; settleEnd = ContinuousClock.now.advanced(by: settle) }
                if placed == nil, positioned(frame) { placed = now; cpu = Self.threadCPUMs() - cpuStart; count = frames.count + 1 }
                if ProcessInfo.processInfo.environment["SWARM_CHAT_OPEN_TRACE"] == "1" {
                    let mountedIDs = bot.messages.indices.filter { frame.rows[bot.messages[$0].id] != nil }
                    let top = frame.rows.min { $0.value < $1.value }.flatMap { t in bot.messages.firstIndex { $0.id == t.key }.map { ($0, t.value) } }
                    print(String(format: "  frame %.1f ms scroll=%@ mounted=%d [%d...%d] topRow=%@ atBottom=%@ placed=%@", now,
                                 String(describing: frame.scroll.hashValue % 1000), frame.mounted, mountedIDs.first ?? -1, mountedIDs.last ?? -1,
                                 top.map { "\($0.0)@\(Int($0.1))" } ?? "-", "\(frame.atBottom)", "\(placed != nil)"))
                }
                frames.append(frame)
            }
            if let settleEnd, ContinuousClock.now >= settleEnd { break }
            try #require(ContinuousClock.now < deadline, "The chat never drew")
            try await Task.sleep(for: .milliseconds(1))
        }
        return Switch(frames: frames, firstFrameMs: first ?? 0, positionedMs: placed, positionedCPUMs: cpu, framesToPositioned: count)
    }
}

@MainActor private func transcript(_ name: String, rows: Int) -> Bot {
    var messages: [ChatMessage] = []
    messages.reserveCapacity(rows)
    for n in 0..<rows {
        let user = n.isMultiple(of: 2)
        let text = user ? "Question \(n) from \(name)" : (n % 6 == 1
            ? "## Reply \(n)\n- first point about \(name)\n- second point\n\nA closing paragraph for \(n) that wraps onto another line when the column is narrow enough."
            : "Reply \(n) from \(name)")
        messages.append(ChatMessage(role: user ? .user : .assistant, content: text))
    }
    return Bot(name: name, backend: .mock, messages: messages)
}

/// The earliest of the last `count` replies: what an unread count of `count` leaves unread.
@MainActor private func earliestUnread(_ bot: Bot, count: Int) -> UUID {
    bot.messages.filter { $0.role != .user }.suffix(count).first!.id
}

/// The unread reply is at the top of the view, or the chat cannot scroll that far and shows its end with the reply in view.
@MainActor func isAtUnread(_ frame: ChatOpeningHarness.Frame, _ anchor: UUID) -> Bool {
    guard let top = frame.top(anchor) else { return false }
    return (top >= 0 && top <= 140) || (frame.atBottom && top >= 0 && top < frame.visibleHeight)
}

/// The first frame shows the unread row near the top; every later frame keeps it where it was.
@MainActor private func expectOpensAtUnread(_ result: ChatOpeningHarness.Switch, anchor: UUID, sourceLocation: SourceLocation = #_sourceLocation) {
    guard let first = result.frames.first else { Issue.record("no frame", sourceLocation: sourceLocation); return }
    let top = first.top(anchor)
    #expect(top != nil, "the first frame shows the earliest unread reply", sourceLocation: sourceLocation)
    if let top { #expect(isAtUnread(first, anchor), "the earliest unread reply is at the top of the first frame, or the chat is at its end with it in view (at \(top))", sourceLocation: sourceLocation) }
    for (n, frame) in result.frames.enumerated().dropFirst() {
        #expect(frame.scroll == first.scroll, "frame \(n) is the same scroll view", sourceLocation: sourceLocation)
        let moved = (frame.top(anchor) ?? .infinity) - (top ?? 0)
        #expect(abs(moved) <= 1, "frame \(n) moved the unread reply by \(moved) pt", sourceLocation: sourceLocation)
        if abs(moved) > 1 { break }
    }
}

@MainActor private func expectOpensAtNewest(_ result: ChatOpeningHarness.Switch, last: UUID, sourceLocation: SourceLocation = #_sourceLocation) {
    guard let first = result.frames.first else { Issue.record("no frame", sourceLocation: sourceLocation); return }
    #expect(first.atBottom && first.rowBottoms[last] != nil, "the first frame is at the newest message", sourceLocation: sourceLocation)
    let bottom = first.rowBottoms[last]
    for (n, frame) in result.frames.enumerated().dropFirst() {
        let moved = (frame.rowBottoms[last] ?? .infinity) - (bottom ?? 0)
        #expect(frame.atBottom && abs(moved) <= 1, "frame \(n) moved the newest message by \(moved) pt", sourceLocation: sourceLocation)
        if abs(moved) > 1 || !frame.atBottom { break }
    }
}

@MainActor @Test func switchingChatsDrawsThemAlreadyAtTheirEarliestUnreadOrNewestMessage() async throws {
    let start = transcript("Start", rows: 6)
    let some = transcript("Some", rows: 60)
    let none = transcript("None", rows: 60)
    let long = transcript("Long", rows: 10_000)
    let harness = ChatOpeningHarness(bots: [start, some, none, long])
    defer { harness.close() }
    harness.store.open(start, remember: false)
    _ = try await harness.open(start, settle: .milliseconds(100)) { _ in true }

    // Some unread: switching chats always opens immediately at the newest message.
    some.unreadCount = 3
    let opened = try await harness.open(some) { $0.atBottom }
    expectOpensAtNewest(opened, last: some.messages.last!.id)

    // None unread: the newest message.
    let newest = try await harness.open(none) { $0.atBottom }
    expectOpensAtNewest(newest, last: none.messages.last!.id)

    // Even with 2,500 unread replies in a 10,000-row transcript, opening lands at the newest message
    // and mounts a bounded tail window (<= maxMountedWindow), never the whole transcript.
    long.unreadCount = 2_500
    let far = try await harness.open(long) { $0.atBottom }
    expectOpensAtNewest(far, last: long.messages.last!.id)
    let mounted = far.frames.map(\.mounted).max() ?? 0
    #expect(mounted >= ChatViewport.initialTailMin && mounted <= ChatViewport.maxMountedWindow,
            "a switch lays out a bounded tail window, not the transcript (\(mounted))")

    // A chat that fits the view with an unread reply: nothing scrolls, and the opening still settles. It is at its
    // newest, so its position is the bottom and no Jump to latest is offered.
    let fits = transcript("Fits", rows: 4)
    harness.store.bots.append(fits)
    fits.unreadCount = 2
    let small = try await harness.open(fits) { $0.top(fits.messages[1].id) != nil }
    #expect(small.frames.first?.top(fits.messages[1].id) != nil)
    // Opened at an unread reply above the newest, the chat counted as away until it settled and reported what it
    // shows: the bottom, saved as no position (the chat follows its newest) with no Jump to latest.
    #expect(harness.store.chatScroll.follows(fits.id), "the opening settled and saved the bottom as its position")
    #expect(harness.store.chatScroll.positions[fits.id] == nil && harness.store.chatScroll.jumpLabel(fits.id) == nil,
            "no saved row and no Jump to latest at the bottom")
}

/// SWARM_CHAT_OPEN_BENCHMARK=1 swift test --no-parallel --filter chatOpeningBenchmark
@MainActor @Test(.enabled(if: ProcessInfo.processInfo.environment["SWARM_CHAT_OPEN_BENCHMARK"] == "1"))
func chatOpeningBenchmark() async throws {
    let cases: [(String, Int, Int)] = [("small", 40, 3), ("2k", 2_000, 5), ("10k", 10_000, 2_500)]
    let other = transcript("Other", rows: 8)
    let bots = cases.map { transcript($0.0, rows: $0.1) }
    let harness = ChatOpeningHarness(bots: [other] + bots)
    defer { harness.close() }
    _ = try await harness.open(other, settle: .milliseconds(100)) { _ in true }
    for (index, (name, rows, unread)) in cases.enumerated() {
        let bot = bots[index]
        for mode in ["unread", "newest"] {
            var placed: [Double] = [], firsts: [Double] = [], cpus: [Double] = [], counts: [Int] = [], jumps = 0
            for _ in 0..<20 {
                let anchor: UUID
                if mode == "unread" {
                    bot.unreadCount = unread; anchor = earliestUnread(bot, count: unread)
                    // The same destination as a saved position, so a build without unread openings compares like for like.
                    harness.store.chatScroll.saw(bot.id, top: anchor, atBottom: false)
                }
                else { harness.store.chatScroll.toBottom(bot.id); anchor = bot.messages.last!.id }
                let placedAt: (ChatOpeningHarness.Frame) -> Bool = mode == "unread"
                    ? { isAtUnread($0, anchor) }
                    : { $0.atBottom && $0.rowBottoms[anchor] != nil }
                let result = try await harness.open(bot, settle: .milliseconds(250), positioned: placedAt)
                firsts.append(result.firstFrameMs)
                placed.append(result.positionedMs ?? .infinity)
                cpus.append(result.positionedCPUMs ?? .infinity)
                counts.append(result.framesToPositioned ?? 0)
                let key: (ChatOpeningHarness.Frame) -> CGFloat? = mode == "unread" ? { $0.top(anchor) } : { $0.rowBottoms[anchor] }
                if let first = result.frames.first.flatMap(key), placedAt(result.frames[0]) {
                    if result.frames.contains(where: { abs((key($0) ?? .infinity) - first) > 1 }) { jumps += 1 }
                } else { jumps += 1 }
                _ = try await harness.open(other, settle: .milliseconds(60)) { _ in true }
            }
            firsts.sort(); placed.sort(); cpus.sort()
            print(String(format: "chatOpening %@ %@ rows=%d first-frame p50=%.1f p95=%.1f ms; positioned p50=%.1f p95=%.1f ms; positioned main-thread CPU p50=%.1f p95=%.1f ms; frames to position max=%d; switches not drawn in place=%d/20",
                         name, mode, rows, firsts[9], firsts[18], placed[9], placed[18], cpus[9], cpus[18], counts.max() ?? 0, jumps))
        }
    }
}
