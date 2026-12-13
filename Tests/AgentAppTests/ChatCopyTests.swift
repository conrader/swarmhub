import AppKit
import SwiftUI
import Testing
@testable import AgentApp

@Suite(.serialized) @MainActor struct ChatCopyTests {
    private func verifyCopy(_ view: some View, action: String, confirmation: String, expected: String,
                            click: @MainActor (AnyObject, NSView) throws -> Void = { button, _ in
                                try #require(button.accessibilityPerformPress?() == true)
                            }) async throws {
        // The regular suite captures the AppKit item without touching the user's clipboard.
        // Set SWARM_CHAT_SYSTEM_PASTEBOARD=1 to round-trip through the macOS pasteboard server.
        let board: NSPasteboard?
        if ProcessInfo.processInfo.environment["SWARM_CHAT_SYSTEM_PASTEBOARD"] == "1" {
            // AppKit can return nil across its nonnull Objective-C API in an SSH-only session.
            let named: NSPasteboard? = NSPasteboard.withUniqueName()
            board = try #require(named, "The macOS pasteboard service requires a logged-in desktop")
        } else {
            board = nil
        }
        defer { board?.releaseGlobally() }
        var written: NSPasteboardItem?
        let writer: @MainActor (NSPasteboardItem) -> Bool = { item in
            written = item
            return board.map { ChatClipboard.write(item, to: $0) } ?? true
        }
        let fixture = ServerFixture { _ in (404, [:]) }
        fixture.store.launchWorkEnabled = false
        try await withAccessibleBlock(view.environment(\.writeChatClipboard, writer).environment(\.showTranscriptActions, true), fixture: fixture) { host in
            func waitForButton(_ name: String) async throws {
                do {
                    try await waitUntil(timeout: .seconds(8)) {
                        host.layoutSubtreeIfNeeded()
                        host.window?.displayIfNeeded()
                        return element(name, role: .button, in: host) != nil
                    }
                } catch {
                    Issue.record("Expected the mounted button to read ‘\(name)’")
                    throw error
                }
            }
            try await waitForButton(action)
            let button = try #require(element(action, role: .button, in: host))
            let clock = ContinuousClock()
            let pressed = clock.now
            try click(button, host)
            try await waitUntil(timeout: .seconds(2)) { written != nil }
            try #require(written?.string(forType: .string) == expected, "The button must write its plain text")
            if let board {
                let reader: NSPasteboard? = NSPasteboard(name: board.name)
                try #require(reader?.string(forType: .string) == expected, "macOS pasteboard round-trip")
            }
            try await waitForButton(confirmation)
            let visible = try await mountedText(host)
            #expect(visible.contains("Copied"), "Rendered text: \(visible)")
            try await waitForButton(action)
            #expect(pressed.duration(to: clock.now) >= .seconds(1.5))
            #expect(element(confirmation, role: .button, in: host) == nil)
        }
    }

    @Test func replyCopiesVisibleTextAndResets() async throws {
        let message = ChatMessage(role: .assistant, content: "Visible reply.\n\n```swarmhub\n{}\n```")
        try await verifyCopy(MessageView(message: message), action: "Copy reply",
                             confirmation: "Copied reply", expected: "Visible reply.")
    }

    @Test func draftCopiesAddressSubjectAndBodyAndResets() async throws {
        let draft = DraftCard(to: "Sam", subject: "Review", body: "First line\nSecond line")
        let message = ChatMessage(role: .assistant, content: "```email\nTo: Sam\nSubject: Review\n\nFirst line\nSecond line\n```")
        let card = DraftCardView(message: message, target: nil, index: 0, draft: draft, shownContent: message.content)
        try await verifyCopy(card, action: "Copy draft", confirmation: "Copied draft",
                             expected: "To: Sam\nSubject: Review\nFirst line\nSecond line")
    }

    @Test func copyButtonCopiesVerbatimAndResets() async throws {
        let value = "  echo 'hello'\n"
        try await verifyCopy(CopyButton(text: value), action: "Copy", confirmation: "Copied", expected: value)
    }

    @Test func codeCopyReceivesPointerAboveLongLineAndResets() async throws {
        let code = "https://example.test/" + String(repeating: "segment/", count: 40) + "?q=hello%20world"
        let message = ChatMessage(role: .assistant, content: "```text\n" + code + "\n```")
        let selection = MessageSelection()
        selection.show(rows: [message], conversation: UUID(), body: { _ in code }) {
            CopiedMessage(author: "Fixture", date: $0.transcriptDate, text: code)
        }
        let row = ScrollView {
            MessageView(message: message).selectableMessage(message.id, in: selection)
                .messageSelectionContent(selection)
        }.messageSelection(selection).frame(width: 350, height: 190)
        try await verifyCopy(row, action: "Copy code", confirmation: "Copied code", expected: code) { button, host in
            let window = try #require(host.window)
            let buttonFrame = try #require(button.accessibilityFrame?())
            let textView = try #require(self.codeView(in: host, matching: code))
            let visible = window.convertToScreen(textView.convert(textView.visibleRect.intersection(textView.bounds), to: nil))
            #expect(!visible.isEmpty)
            #expect(visible.maxY <= buttonFrame.minY)
            #expect(visible.width > 250)

            selection.hoverTranscript(true)
            selection.toggle(message.id)
            let point = window.convertPoint(fromScreen: CGPoint(x: buttonFrame.midX, y: buttonFrame.midY))
            let event = try #require(NSEvent.mouseEvent(with: .leftMouseDown, location: point, modifierFlags: [],
                timestamp: ProcessInfo.processInfo.systemUptime, windowNumber: window.windowNumber,
                context: nil, eventNumber: 0, clickCount: 1, pressure: 1))
            try #require(selection.handle(event, in: window) === event)
            let hit = try #require(host.hitTest(host.convert(point, from: nil)))
            #expect(!(hit is TranscriptTextView))
            window.sendEvent(event)
            let release = try #require(NSEvent.mouseEvent(with: .leftMouseUp, location: point, modifierFlags: [],
                timestamp: ProcessInfo.processInfo.systemUptime, windowNumber: window.windowNumber,
                context: nil, eventNumber: 0, clickCount: 1, pressure: 0))
            try #require(selection.handle(release, in: window) === release)
            window.sendEvent(release)
            #expect(!selection.isSelected(message.id))
            #expect(!selection.characters.tracking)
        }
    }

    private func codeView(in view: NSView, matching code: String) -> TranscriptTextView? {
        if let text = view as? TranscriptTextView, text.string == code { return text }
        for child in view.subviews {
            if let text = codeView(in: child, matching: code) { return text }
        }
        return nil
    }
}
