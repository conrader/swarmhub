import AppKit
import QuartzCore
import SwiftUI
import Testing
@testable import AgentApp

/// Run with SWARM_CHAT_SWITCH_BENCHMARK=1 swift test --no-parallel --filter mountedRichChatSwitch.
@MainActor @Test(.enabled(if: ProcessInfo.processInfo.environment["SWARM_CHAT_SWITCH_BENCHMARK"] == "1"))
func mountedRichChatSwitch() async throws {
    _ = NSApplication.shared
    let store = AppStore(storeURL: temporaryStore(), autoStart: false, readOnly: true,
                         keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
    let bots = ["Aster", "Birch"].map { name in
        var rows: [ChatMessage] = []
        for n in 0..<32 {
            rows.append(ChatMessage(role: n.isMultiple(of: 5) ? .user : .assistant, content: """
            ## \(name) report \(n)
            - Review [the plan](https://example.org/plan/\(n))
            - Verify the result

            | Phase | Count |
            | --- | --- |
            | Ready | \(n) |

            ```swift
            let count = \(n)
            ```

            ```choices
            What next?
            - Review
            - Continue
            ```
            """, replyToID: rows.last?.id))
        }
        return Bot(name: name, backend: .mock, messages: rows)
    }
    store.bots = bots
    store.showInfo = true
    let destinations = [bots[0].messages.last!.id, bots[1].messages.last!.id]
    store.chatScroll.saw(bots[1].id, top: bots[1].messages[16].id, atBottom: false)
    store.open(bots[0], remember: false)
    let size = CGSize(width: 1280, height: 760)
    let host = NSHostingView(rootView: ContentView().environmentObject(store)
        .defaultAppStorage(store.defaults).frame(width: size.width, height: size.height))
    let window = NSWindow(contentRect: CGRect(origin: .zero, size: size), styleMask: [.borderless],
                          backing: .buffered, defer: false)
    window.isReleasedWhenClosed = false
    window.contentView = host
    window.setFrameOrigin(NSPoint(x: -10_000, y: -10_000))
    window.orderFrontRegardless()
    defer { window.contentView = nil; window.close() }

    func ready(_ view: NSView, row: UUID) -> Bool {
        if let text = view as? TranscriptTextView, text.row == .message(row), !text.visibleRect.intersection(text.bounds).isEmpty { return true }
        return view.subviews.contains { ready($0, row: row) }
    }
    func display(_ row: UUID) async throws {
        let deadline = ContinuousClock.now.advanced(by: .seconds(15))
        while true {
            window.displayIfNeeded()
            host.layoutSubtreeIfNeeded()
            CATransaction.flush()
            if ready(host, row: row) { return }
            try #require(ContinuousClock.now < deadline, "Expected visible destination row \(row)")
            try await Task.sleep(for: .milliseconds(1))
        }
    }
    try await display(destinations[0])
    var times: [Double] = []
    for i in 1...20 {
        let bot = bots[i % bots.count]
        let start = CACurrentMediaTime()
        store.open(bot, remember: false)
        try await display(destinations[i % bots.count])
        times.append((CACurrentMediaTime() - start) * 1000)
        // Let scroll restoration and pending view tasks settle between user actions.
        try await Task.sleep(for: .milliseconds(150))
    }
    times.sort()
    print(String(format: "mountedRichChatSwitch n=20 p50=%.3f ms p95=%.3f ms max=%.3f ms", times[9], times[18], times[19]))
}
