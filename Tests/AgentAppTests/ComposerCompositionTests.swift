import AppKit
import Testing
@testable import AgentApp

@MainActor
@Suite(.serialized)
struct ComposerCompositionTests {
    private let window: NSWindow
    private let editor: NSTextView

    init() throws {
        window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 300, height: 100), styleMask: [.titled], backing: .buffered, defer: false)
        window.isReleasedWhenClosed = false
        let content = try #require(window.contentView)
        editor = NSTextView(frame: content.bounds)
        content.addSubview(editor)
        try #require(window.makeFirstResponder(editor))
    }

    private let end = NSRange(location: NSNotFound, length: 0)

    @Test func aSendDiscardsTheWordsStillBeingComposed() {
        defer { window.close() }
        editor.setMarkedText("check the server", selectedRange: NSRange(location: 16, length: 0), replacementRange: end)
        #expect(editor.hasMarkedText())
        ComposerComposition.discard(in: window)
        #expect(!editor.hasMarkedText())
        #expect(editor.string == "")
        #expect(window.firstResponder === editor, "The editor keeps the keyboard")
        editor.insertText("next", replacementRange: end)
        #expect(editor.string == "next")
    }

    @Test func finishedTextIsLeftToTheDraft() {
        defer { window.close() }
        editor.string = "typed"
        ComposerComposition.discard(in: window)
        #expect(editor.string == "typed")
    }
}
