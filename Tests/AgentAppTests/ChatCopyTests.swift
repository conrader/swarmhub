import AppKit
import SwiftUI
import Testing
@testable import AgentApp

@Suite(.serialized) @MainActor struct ChatCopyTests {
    private func verifyCopy(_ view: some View, action: String, confirmation: String, expected: String,
                            click: @MainActor (AnyObject, NSView) throws -> Void = { button, _ in
                                try #require(button.accessibilityPerformPress?() == true)
                            }) async throws {
        let board = NSPasteboard.withUniqueName()
        defer { board.releaseGlobally() }
        let fixture = ServerFixture { _ in (404, [:]) }
        fixture.store.launchWorkEnabled = false
        try await withAccessibleBlock(view.environment(\.chatCopyPasteboardName, board.name), fixture: fixture) { host in
            try await waitUntil(timeout: .seconds(5)) {
                host.layoutSubtreeIfNeeded()
                return element(action, role: .button, in: host) != nil
            }
            let button = try #require(element(action, role: .button, in: host))
            let clock = ContinuousClock()
            let pressed = clock.now
            try click(button, host)
            try await waitUntil(timeout: .seconds(5)) {
                element(confirmation, role: .button, in: host) != nil
            }
            #expect(board.string(forType: .string) == expected)
            #expect(try await mountedText(host).contains("Copied"))
            try await waitUntil(timeout: .seconds(5)) { element(action, role: .button, in: host) != nil }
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

    @Test func codeCopyReceivesPointerBesideLongLineAndResets() async throws {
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
            let visible = window.convertToScreen(textView.convert(textView.visibleRect, to: nil))
            #expect(!visible.isEmpty)
            #expect(visible.maxX <= buttonFrame.minX)

            selection.hoverTranscript(true)
            selection.toggle(message.id)
            let point = window.convertPoint(fromScreen: CGPoint(x: buttonFrame.midX, y: buttonFrame.midY))
            try self.click(point, in: window, selection: selection)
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

    private func click(_ point: CGPoint, in window: NSWindow, selection: MessageSelection) throws {
        func event(_ type: NSEvent.EventType) throws -> NSEvent {
            try #require(NSEvent.mouseEvent(with: type, location: point, modifierFlags: [],
                timestamp: ProcessInfo.processInfo.systemUptime, windowNumber: window.windowNumber,
                context: nil, eventNumber: 0, clickCount: 1, pressure: type == .leftMouseDown ? 1 : 0))
        }
        let down = try event(.leftMouseDown), up = try event(.leftMouseUp)
        try #require(selection.handle(down, in: window) === down)
        // Native buttons can track the release inside sendEvent even in SwiftPM's test host.
        NSApp.postEvent(up, atStart: true)
        window.sendEvent(down)
        if let pending = NSApp.nextEvent(matching: .leftMouseUp, until: .distantPast, inMode: .default, dequeue: false),
           pending.windowNumber == window.windowNumber,
           let release = NSApp.nextEvent(matching: .leftMouseUp, until: .distantPast, inMode: .default, dequeue: true) {
            try #require(selection.handle(release, in: window) === release)
            window.sendEvent(release)
        }
    }
}
