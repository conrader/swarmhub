import AppKit
import Foundation
import Testing
@testable import AgentApp

private let ids = (0..<6).map { _ in UUID() }
private let utc = TimeZone(identifier: "UTC")!
private func at(_ minute: Int) -> Date { Date(timeIntervalSince1970: 1_790_000_000 + Double(minute) * 60) } // 2026-09-21 14:13 UTC
private let appRequest = "[[SWARMHUB_APP_REQUEST_00000000-0000-4000-8000-000000000051]]\n"
    + #"{"action":"execute","tool":"GITHUB_GET_THE_AUTHENTICATED_USER","arguments":{}}"#

/// Records the text input's native Copy action without touching the user's pasteboard.
@MainActor private final class CopyingTextView: NSTextView {
    var copied: String?
    override func copy(_ sender: Any?) { copied = (string as NSString).substring(with: selectedRange()) }
}

struct MessageSelectionTests {
    // ⌘-click toggles a row and makes it the anchor; ⇧-click runs from the anchor.
    @Test func commandClickTogglesRowsAndSetsTheAnchor() {
        var selection = MessageSelectionState()
        #expect(selection.isEmpty && selection.anchor == nil)
        selection.toggle(ids[1]); selection.toggle(ids[4])
        #expect(selection.selected == [ids[1], ids[4]] && selection.anchor == ids[4])
        selection.toggle(ids[1]); #expect(selection.selected == [ids[4]] && selection.anchor == ids[4], "deselecting another row keeps the anchor")
        selection.toggle(ids[4]); #expect(selection.isEmpty && selection.anchor == nil)
    }

    @Test func shiftClickSelectsTheRunFromTheAnchorAndReplacesThePreviousRun() {
        var selection = MessageSelectionState()
        selection.toggle(ids[2])
        selection.extend(to: ids[4], order: ids); #expect(selection.selected == Set(ids[2...4]))
        selection.extend(to: ids[0], order: ids); #expect(selection.selected == Set(ids[0...2]), "upwards, and the earlier run is replaced")
        selection.extend(to: ids[2], order: ids); #expect(selection.selected == [ids[2]] && selection.anchor == ids[2])
    }

    @Test func shiftClickKeepsCommandPickedRowsOutsideTheRun() {
        var selection = MessageSelectionState()
        selection.toggle(ids[0]); selection.toggle(ids[3])
        selection.extend(to: ids[5], order: ids)
        #expect(selection.selected == [ids[0], ids[3], ids[4], ids[5]])
        selection.toggle(ids[1]); selection.extend(to: ids[2], order: ids)
        #expect(selection.selected == [ids[0], ids[1], ids[2], ids[3], ids[4], ids[5]], "a ⌘-click commits the run, a new run starts at the new anchor")
    }

    @Test func shiftClickWithoutAnAnchorPicksTheClickedRowAndClearEmpties() {
        var selection = MessageSelectionState()
        selection.extend(to: ids[3], order: ids); #expect(selection.selected == [ids[3]] && selection.anchor == ids[3])
        selection.extend(to: ids[5], order: ids); #expect(selection.selected == Set(ids[3...5]))
        selection.clear(); #expect(selection == MessageSelectionState())
        selection.toggle(ids[1]); selection.extend(to: UUID(), order: ids)
        #expect(selection.selected.count == 2, "a row not in the transcript order is added without a run")
    }

    @Test func copiedTextIsChronologicalWithAuthorAndTimestamp() {
        let rows = [CopiedMessage(author: "Atlas", date: at(2), text: "Second"),
                    CopiedMessage(author: "Konrad", date: at(0), text: "First\nline two"),
                    CopiedMessage(author: "SwarmHub", date: at(2), text: "Same minute, later in the transcript")]
        #expect(MessageCopy.text(rows, timeZone: utc) == """
        Konrad · 2026-09-21 14:13
        First
        line two

        Atlas · 2026-09-21 14:15
        Second

        SwarmHub · 2026-09-21 14:15
        Same minute, later in the transcript
        """)
        #expect(MessageCopy.text([], timeZone: utc).isEmpty)
        #expect(MessageCopy.text([CopiedMessage(author: "Atlas", date: at(0), text: "")], timeZone: utc) == "Atlas · 2026-09-21 14:13")
    }

    @Test func copiedBodyIsTrimmedAndListsAttachments() {
        #expect(MessageCopy.body("  hello \n\n") == "hello")
        #expect(MessageCopy.body("See this", attachmentNames: ["plan.pdf", "shot.png"]) == "See this\n[Attachment: plan.pdf]\n[Attachment: shot.png]")
        #expect(MessageCopy.body(" ", attachmentNames: ["shot.png"]) == "[Attachment: shot.png]")
        #expect(MessageCopy.menuTitle(count: 1) == "Copy Message" && MessageCopy.menuTitle(count: 3) == "Copy 3 Messages")
    }

    @MainActor @Test func selectionCopiesOnlyPickedRowsStillShownOldestFirst() {
        let messages = [ChatMessage(role: .user, content: "Question", createdAt: at(0)), ChatMessage(role: .assistant, content: "Answer", createdAt: at(1)),
                        ChatMessage(role: .user, content: "Thanks", createdAt: at(3)), ChatMessage(role: .assistant, content: "Arrival", createdAt: at(2))]
        let selection = MessageSelection()
        let describe: (ChatMessage) -> CopiedMessage = { CopiedMessage(author: $0.role == .user ? "Konrad" : "Atlas", date: $0.createdAt, text: $0.content) }
        selection.show(rows: messages, describe: describe)
        #expect(selection.count == 0 && selection.copiedText.isEmpty)
        selection.toggle(messages[2].id); selection.toggle(messages[0].id); selection.toggle(messages[3].id)
        #expect(selection.isSelected(messages[3].id) && !selection.isSelected(messages[1].id) && selection.count == 3)
        let text = selection.copiedText
        #expect(text.components(separatedBy: "\n\n").map { $0.components(separatedBy: "\n").last ?? "" } == ["Question", "Arrival", "Thanks"])
        #expect(text.hasPrefix("Konrad · ") && !text.contains("Answer"))

        selection.extend(to: messages[1].id); #expect(selection.count == 4, "the run from the anchor (Arrival) up to Answer joins the ⌘-picked rows")
        selection.show(rows: Array(messages.prefix(2)), describe: describe)
        #expect(selection.count == 2 && !selection.copiedText.contains("Thanks"), "a row no longer shown is not copied")
        selection.clear(); #expect(selection.count == 0 && selection.state.isEmpty)
    }

    @MainActor @Test func commandCopyDefersToFocusedTextAndFieldEditorsWithoutClearingMessages() throws {
        var copied: [String] = []
        let selection = MessageSelection(copyText: { copied.append($0) })
        let (window, reader) = copyWindow(selection)
        defer { window.contentView = nil; window.close() }
        let row = ChatMessage(role: .assistant, content: "Selected message")
        selection.show(rows: [row]) { CopiedMessage(author: "Atlas", date: $0.createdAt, text: $0.content) }
        selection.toggle(row.id)
        let editor = CopyingTextView(frame: NSRect(x: 0, y: 110, width: 200, height: 80))
        editor.string = "Composer text"; window.contentView?.addSubview(editor)
        #expect(window.makeFirstResponder(editor)); editor.setSelectedRange(NSRange(location: 0, length: 8))
        let event = try commandCopyEvent(in: window)
        #expect(selection.handle(event, in: window) === event && copied.isEmpty)
        #expect(editor.tryToPerform(#selector(NSText.copy(_:)), with: nil))
        #expect(editor.copied == "Composer" && selection.count == 1)
        editor.setSelectedRange(NSRange(location: 3, length: 0))
        #expect(!selection.copyIfAllowed(in: window), "text input keeps Copy even with an insertion point")
        editor.isEditable = false; editor.setSelectedRange(NSRange(location: 0, length: 8))
        #expect(!selection.canCopy(in: window), "read-only selectable text also keeps Copy")

        let field = NSTextField(string: "Field text"); field.frame = NSRect(x: 0, y: 200, width: 200, height: 24)
        window.contentView?.addSubview(field)
        #expect(window.makeFirstResponder(field)); field.selectText(nil)
        let fieldEditor = try #require(field.currentEditor())
        #expect(window.firstResponder === fieldEditor && fieldEditor.selectedRange.length > 0)
        #expect(selection.handle(event, in: window) === event && copied.isEmpty && selection.count == 1)

        #expect(window.makeFirstResponder(reader))
        #expect(selection.handle(event, in: nil) === event && copied.isEmpty, "an event without a window is not the transcript's")
        #expect(selection.handle(event, in: window) == nil && copied == [selection.copiedText])
    }

    @MainActor @Test func messageClickFocusesTheNativeCopyTargetAndMenuValidationTracksSelection() throws {
        var copied: [String] = []
        let selection = MessageSelection(copyText: { copied.append($0) })
        let (window, reader) = copyWindow(selection)
        defer { window.contentView = nil; window.close() }
        let row = ChatMessage(role: .assistant, content: "Selected message")
        selection.show(rows: [row]) { CopiedMessage(author: "Atlas", date: $0.createdAt, text: $0.content) }
        selection.place(row.id, reader.bounds); selection.hoverTranscript(true)
        let editor = CopyingTextView(frame: NSRect(x: 0, y: 110, width: 200, height: 80))
        window.contentView?.addSubview(editor); #expect(window.makeFirstResponder(editor))
        let click = try #require(NSEvent.mouseEvent(with: .leftMouseDown, location: reader.convert(NSPoint(x: 10, y: 10), to: nil),
                                                   modifierFlags: .command, timestamp: 0, windowNumber: window.windowNumber,
                                                   context: nil, eventNumber: 0, clickCount: 1, pressure: 1))
        #expect(selection.handle(click, in: window) == nil && window.firstResponder === reader && selection.count == 1)
        let item = NSMenuItem(title: "Copy", action: #selector(MessageSelectionReader.copy(_:)), keyEquivalent: "c")
        #expect(reader.validateUserInterfaceItem(item))
        #expect(window.firstResponder?.tryToPerform(item.action!, with: item) == true)
        #expect(copied == [selection.copiedText], "Edit > Copy and Cmd-C use the same message formatter")
        #expect(window.makeFirstResponder(editor))
        #expect(!reader.validateUserInterfaceItem(item)); reader.copy(item)
        #expect(copied.count == 1, "a stale menu action cannot override text focus")
        #expect(window.makeFirstResponder(reader)); selection.clear()
        #expect(!reader.validateUserInterfaceItem(item)); reader.copy(item)
        #expect(copied.count == 1)
        selection.toggle(row.id)
        let (otherWindow, _) = copyWindow(MessageSelection())
        defer { otherWindow.contentView = nil; otherWindow.close() }
        let otherEvent = try commandCopyEvent(in: otherWindow)
        #expect(selection.handle(otherEvent, in: otherWindow) === otherEvent && !selection.copyIfAllowed(in: otherWindow))
        #expect(copied.count == 1, "other windows cannot copy this transcript's selection")
    }

    @MainActor @Test func commandCopyWorksForHighlightedTranscriptTextEvenWhenWindowOwnsFocus() throws {
        var copied: [String] = []
        let selection = MessageSelection(copyText: { copied.append($0) })
        let (window, _) = copyWindow(selection)
        defer { window.contentView = nil; window.close() }
        let row = ChatMessage(role: .assistant, content: "Hello SwarmHub copy test")
        selection.characters.show(UUID(), rows: [row.id]) { _ in row.content }
        selection.characters.selectAll()
        #expect(selection.characters.hasText)
        // Simulate SwiftUI dropping firstResponder back to the window during a re-render.
        window.makeFirstResponder(nil)
        #expect(window.firstResponder === window)
        let event = try commandCopyEvent(in: window)
        #expect(selection.handle(event, in: window) == nil && copied == ["Hello SwarmHub copy test"])

        // An editable text view (composer) still keeps Cmd+C to itself.
        let editor = CopyingTextView(frame: NSRect(x: 0, y: 110, width: 200, height: 80))
        window.contentView?.addSubview(editor)
        #expect(window.makeFirstResponder(editor))
        #expect(selection.handle(event, in: window) === event && copied.count == 1)
    }

    @MainActor @Test func plainClickOutsideTranscriptEmptySpaceAndEscapeAllClearSelection() throws {
        let selection = MessageSelection()
        let (window, reader) = copyWindow(selection)
        defer { window.contentView = nil; window.close() }

        let row = ChatMessage(role: .assistant, content: "Hello world")
        selection.show(rows: [row], conversation: UUID(), body: { $0.content }) {
            CopiedMessage(author: "Atlas", date: $0.createdAt, text: $0.content)
        }
        let sidebar = NSView(frame: NSRect(x: 210, y: 0, width: 90, height: 300))
        window.contentView?.addSubview(sidebar)
        let composer = CopyingTextView(frame: NSRect(x: 0, y: 120, width: 200, height: 80))
        window.contentView?.addSubview(composer)

        func leftClick(at point: NSPoint, flags: NSEvent.ModifierFlags = []) throws -> NSEvent {
            try #require(NSEvent.mouseEvent(with: .leftMouseDown, location: point, modifierFlags: flags, timestamp: 0,
                                            windowNumber: window.windowNumber, context: nil, eventNumber: 0, clickCount: 1, pressure: 1))
        }
        func escapeKey() throws -> NSEvent {
            try #require(NSEvent.keyEvent(with: .keyDown, location: .zero, modifierFlags: [], timestamp: 0,
                                          windowNumber: window.windowNumber, context: nil, characters: "\u{1B}",
                                          charactersIgnoringModifiers: "\u{1B}", isARepeat: false, keyCode: 53))
        }

        // 1. Plain click outside transcript (sidebar) when inTranscript == false clears selection.
        selection.hoverTranscript(false)
        selection.characters.selectAll()
        #expect(selection.characters.hasText)
        let sidebarClick = try leftClick(at: NSPoint(x: 250, y: 50))
        #expect(selection.handle(sidebarClick, in: window) === sidebarClick)
        #expect(!selection.characters.hasText)

        // 2. Plain click in composer when inTranscript == false clears both text and row selection.
        selection.characters.selectAll()
        selection.toggle(row.id)
        let composerClick = try leftClick(at: NSPoint(x: 50, y: 150))
        #expect(selection.handle(composerClick, in: window) === composerClick)
        #expect(!selection.characters.hasText && selection.state.isEmpty)

        // 3. Plain click in empty transcript space (even when inTranscript == false) clears selection.
        selection.characters.selectAll()
        let emptyClick = try leftClick(at: reader.convert(NSPoint(x: 10, y: 10), to: nil))
        #expect(selection.handle(emptyClick, in: window) === emptyClick)
        #expect(!selection.characters.hasText)

        // 4. Plain click in title bar (outside contentView) clears selection.
        selection.characters.selectAll()
        let titleClick = try leftClick(at: NSPoint(x: 50, y: 310))
        #expect(selection.handle(titleClick, in: window) === titleClick)
        #expect(!selection.characters.hasText)

        // 5. Escape clears TranscriptSelection.
        selection.characters.selectAll()
        #expect(selection.handle(try escapeKey(), in: window) == nil)
        #expect(!selection.characters.hasText)

        // 6. Escape clears an orphaned native TranscriptTextView selection even when characters.hasText is false.
        let run = TranscriptTextView(frame: NSRect(x: 0, y: 0, width: 180, height: 24))
        run.string = "Orphaned native text"
        run.row = .message(row.id)
        run.selection = selection.characters
        selection.characters.attach(run)
        window.contentView?.addSubview(run)
        run.setSelectedRange(NSRange(location: 0, length: 8))
        #expect(!selection.characters.hasText && selection.characters.hasNativeSelection)
        #expect(selection.handle(try escapeKey(), in: window) == nil)
        #expect(run.selectedRange().length == 0)

        // 7. Moving focus to composer clears character selection.
        selection.characters.selectAll()
        #expect(selection.characters.hasText)
        #expect(window.makeFirstResponder(composer))
        #expect(!selection.characters.hasText)
    }

    @MainActor @Test func shiftClickInsideTextExtendsCharactersWhileCmdClickTogglesRows() throws {
        let selection = MessageSelection()
        let (window, reader) = copyWindow(selection)
        defer { window.contentView = nil; window.close() }

        let row1 = ChatMessage(role: .assistant, content: "Alpha beta")
        let row2 = ChatMessage(role: .assistant, content: "Gamma delta")
        let conversation = UUID()
        selection.show(rows: [row1, row2], conversation: conversation, body: { $0.content }) {
            CopiedMessage(author: "Atlas", date: $0.createdAt, text: $0.content)
        }

        let run1 = TranscriptTextView(frame: NSRect(x: 0, y: 60, width: 200, height: 24))
        run1.string = row1.content; run1.row = .message(row1.id); run1.selection = selection.characters
        let run2 = TranscriptTextView(frame: NSRect(x: 0, y: 20, width: 200, height: 24))
        run2.string = row2.content; run2.row = .message(row2.id); run2.selection = selection.characters
        selection.characters.attach(run1); selection.characters.attach(run2)
        window.contentView?.addSubview(run1); window.contentView?.addSubview(run2)
        selection.place(row1.id, NSRect(x: 0, y: 0, width: 200, height: 50))
        selection.place(row2.id, NSRect(x: 0, y: 50, width: 200, height: 50))
        selection.hoverTranscript(true)

        // Start a word selection in row1 via double-click.
        let p1 = run1.convert(NSPoint(x: 4, y: 12), to: nil)
        let dbl = try #require(NSEvent.mouseEvent(with: .leftMouseDown, location: p1, modifierFlags: [], timestamp: 0,
                                                  windowNumber: window.windowNumber, context: nil, eventNumber: 0, clickCount: 2, pressure: 1))
        run1.mouseDown(with: dbl)
        selection.characters.end(at: p1)
        #expect(selection.characters.copiedText == "Alpha")

        // Shift+click on run2 passes through MessageSelection.handle to TranscriptTextView (does NOT select rows).
        let p2 = run2.convert(NSPoint(x: 100, y: 12), to: nil)
        let shiftClick = try #require(NSEvent.mouseEvent(with: .leftMouseDown, location: p2, modifierFlags: .shift, timestamp: 0,
                                                         windowNumber: window.windowNumber, context: nil, eventNumber: 0, clickCount: 1, pressure: 1))
        #expect(selection.handle(shiftClick, in: window) === shiftClick, "Shift+click on text with active character selection defers to TranscriptTextView")
        #expect(selection.state.isEmpty)
        run2.mouseDown(with: shiftClick)
        selection.characters.end(at: p2)
        #expect(selection.characters.copiedText.hasPrefix("Alpha beta\n\nGamma"))

        // Cmd+click on row1 clears character selection and toggles row selection.
        let cmdPoint = reader.convert(NSPoint(x: 10, y: 10), to: nil)
        let cmdClick = try #require(NSEvent.mouseEvent(with: .leftMouseDown, location: cmdPoint, modifierFlags: .command, timestamp: 0,
                                                       windowNumber: window.windowNumber, context: nil, eventNumber: 0, clickCount: 1, pressure: 1))
        #expect(selection.handle(cmdClick, in: window) == nil)
        #expect(!selection.characters.hasText)
        #expect(selection.isSelected(row1.id))
    }

    @MainActor @Test func clearingOrStartingSelectionClearsOtherNonEditableTextInTranscriptScrollView() throws {
        _ = NSApplication.shared
        let selection = MessageSelection()
        let window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 300, height: 300), styleMask: [.borderless], backing: .buffered, defer: true)
        window.isReleasedWhenClosed = false
        defer { window.contentView = nil; window.close() }

        let scroll = NSScrollView(frame: NSRect(x: 0, y: 0, width: 300, height: 300))
        let doc = NSView(frame: NSRect(x: 0, y: 0, width: 300, height: 300))
        let reader = MessageSelectionReader(frame: doc.bounds)
        reader.selection = selection
        doc.addSubview(reader)

        // Simulate a SwiftUI .textSelection(.enabled) non-editable NSTextView inside a chat bubble.
        let swiftUIText = NSTextView(frame: NSRect(x: 10, y: 10, width: 200, height: 24))
        swiftUIText.isEditable = false
        swiftUIText.isSelectable = true
        swiftUIText.string = "Disclosure text"
        doc.addSubview(swiftUIText)

        scroll.documentView = doc
        window.contentView = scroll
        selection.reader = reader

        swiftUIText.setSelectedRange(NSRange(location: 0, length: 10))
        #expect(swiftUIText.selectedRange().length == 10)
        #expect(selection.characters.hasNativeSelection)

        selection.clear()
        #expect(swiftUIText.selectedRange().length == 0, "clearing transcript selection also clears other non-editable NSText in transcript")
    }

    @MainActor @Test func scrollWheelFastPathAvoidsContentViewHitTest() throws {
        final class HitCountingContentView: NSView {
            var hitTestCount = 0
            override func hitTest(_ point: NSPoint) -> NSView? {
                hitTestCount += 1
                return super.hitTest(point)
            }
        }
        _ = NSApplication.shared
        let selection = MessageSelection()
        let scrollModel = ChatScrollModel()
        let viewport = ChatViewport()
        let conversationID = UUID()
        viewport.show(conversationID, order: [], model: scrollModel, rows: [])

        let window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 400, height: 300), styleMask: [.borderless], backing: .buffered, defer: false)
        window.isReleasedWhenClosed = false
        defer { window.contentView = nil; window.close() }

        let content = HitCountingContentView(frame: NSRect(x: 0, y: 0, width: 400, height: 300))
        let sidebar = NSView(frame: NSRect(x: 0, y: 0, width: 120, height: 300))
        let scroll = NSScrollView(frame: NSRect(x: 120, y: 0, width: 280, height: 300))
        let doc = NSView(frame: NSRect(x: 0, y: 0, width: 280, height: 600))
        let reader = MessageSelectionReader(frame: doc.bounds)
        reader.selection = selection
        doc.addSubview(reader)
        scroll.documentView = doc
        content.addSubview(sidebar)
        content.addSubview(scroll)
        window.contentView = content
        window.setFrameOrigin(NSPoint(x: -10_000, y: -10_000))
        window.orderFrontRegardless()
        window.displayIfNeeded()
        window.layoutIfNeeded()
        try #require(!scroll.visibleRect.isEmpty)
        selection.reader = reader
        selection.viewport = viewport

        func scrollEvent(at point: NSPoint, deltaY: Int32 = 8) throws -> NSEvent {
            guard let cg = CGEvent(scrollWheelEvent2Source: nil, units: .pixel, wheelCount: 1, wheel1: deltaY, wheel2: 0, wheel3: 0) else {
                Issue.record("Failed to create CGEvent")
                throw CancellationError()
            }
            // `NSEvent(cgEvent:)` has windowNumber == 0, so `locationInWindow` equals AppKit global display coordinates
            // derived from Quartz top-left `cg.location`, regardless of `window.frame.origin`.
            let mainHeight = CGDisplayBounds(CGMainDisplayID()).height
            cg.location = CGPoint(x: point.x, y: mainHeight - point.y)
            guard let event = NSEvent(cgEvent: cg) else {
                Issue.record("Failed to wrap CGEvent in NSEvent")
                throw CancellationError()
            }
            try #require(abs(event.locationInWindow.x - point.x) < 2 && abs(event.locationInWindow.y - point.y) < 2,
                         "Expected scrollEvent locationInWindow near \(point), got \(event.locationInWindow)")
            return event
        }

        // 1. Scroll over sidebar (outside transcript) -> passes through, 0 contentView hitTest calls.
        let outside = try scrollEvent(at: NSPoint(x: 40, y: 150))
        #expect(selection.handle(outside, in: window) === outside)
        #expect(content.hitTestCount == 0)
        #expect(!scrollModel.scrolledUp(conversationID))

        // 2. Scroll over transcript -> updates viewport scroll pin, 0 contentView hitTest calls.
        let inside = try scrollEvent(at: NSPoint(x: 240, y: 150))
        #expect(selection.handle(inside, in: window) === inside)
        #expect(content.hitTestCount == 0)
        #expect(scrollModel.scrolledUp(conversationID))

        // 3. Overlapping sibling overlay above transcript -> blocks transcript fast-path while still avoiding contentView.hitTest.
        let overlay = NSView(frame: NSRect(x: 180, y: 100, width: 140, height: 100))
        content.addSubview(overlay)
        let scrollModel2 = ChatScrollModel()
        let viewport2 = ChatViewport()
        viewport2.show(conversationID, order: [], model: scrollModel2, rows: [])
        selection.viewport = viewport2
        let overOverlay = try scrollEvent(at: NSPoint(x: 240, y: 150))
        #expect(selection.handle(overOverlay, in: window) === overOverlay)
        #expect(content.hitTestCount == 0)
        #expect(!scrollModel2.scrolledUp(conversationID))
        overlay.removeFromSuperview()

        // 4. Vertically scrollable nested NSScrollView inside transcript -> excluded from fast-path while avoiding contentView.hitTest.
        let nestedScroll = NSScrollView(frame: NSRect(x: 20, y: 100, width: 200, height: 100))
        nestedScroll.documentView = NSView(frame: NSRect(x: 0, y: 0, width: 200, height: 300))
        doc.addSubview(nestedScroll)
        let scrollModel3 = ChatScrollModel()
        let viewport3 = ChatViewport()
        viewport3.show(conversationID, order: [], model: scrollModel3, rows: [])
        selection.viewport = viewport3
        let overNested = try scrollEvent(at: NSPoint(x: 220, y: 150))
        #expect(selection.handle(overNested, in: window) === overNested)
        #expect(content.hitTestCount == 0)
        #expect(!scrollModel3.scrolledUp(conversationID))
    }

    @MainActor @Test func inactivePooledMessageSelectionIgnoresWheelKeyAndMouseEvents() throws {
        _ = NSApplication.shared
        var copied: [String] = []
        let selection = MessageSelection(copyText: { copied.append($0) })
        let scrollModel = ChatScrollModel()
        let viewport = ChatViewport()
        let conversationID = UUID()
        let row = ChatMessage(role: .assistant, content: "Pooled row content")
        viewport.show(conversationID, order: [row.id], model: scrollModel, rows: [row])

        let window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 400, height: 300), styleMask: [.borderless], backing: .buffered, defer: false)
        window.isReleasedWhenClosed = false
        defer { window.contentView = nil; window.close() }

        let scroll = NSScrollView(frame: NSRect(x: 0, y: 0, width: 400, height: 300))
        let doc = NSView(frame: NSRect(x: 0, y: 0, width: 400, height: 600))
        let reader = MessageSelectionReader(frame: doc.bounds)
        reader.selection = selection
        doc.addSubview(reader)
        scroll.documentView = doc
        window.contentView = scroll
        window.setFrameOrigin(NSPoint(x: -10_000, y: -10_000))
        window.orderFrontRegardless()
        window.displayIfNeeded()
        window.layoutIfNeeded()

        selection.reader = reader
        selection.viewport = viewport
        selection.show(rows: [row], conversation: conversationID, body: { $0.content }) {
            CopiedMessage(author: "Atlas", date: $0.createdAt, text: $0.content)
        }
        selection.place(row.id, reader.bounds)
        selection.toggle(row.id)
        #expect(window.makeFirstResponder(reader))

        // Deactivate pool slot even while reader itself isn't hidden yet.
        selection.setPoolActive(false)
        #expect(!selection.isPoolActive)
        #expect(!selection.canCopy(in: window))

        // 1. Wheel event must pass through untouched without calling personScrolled.
        let cg = try #require(CGEvent(scrollWheelEvent2Source: nil, units: .pixel, wheelCount: 1, wheel1: 12, wheel2: 0, wheel3: 0))
        let mainHeight = CGDisplayBounds(CGMainDisplayID()).height
        cg.location = CGPoint(x: 200, y: mainHeight - 150)
        let wheel = try #require(NSEvent(cgEvent: cg))
        #expect(selection.handle(wheel, in: window) === wheel)
        #expect(!scrollModel.scrolledUp(conversationID), "Inactive pooled MessageSelection must not intercept scrollWheel")

        // 2. Key events (Escape, Cmd+C, Cmd+A, PageUp) must pass through untouched.
        let esc = try #require(NSEvent.keyEvent(with: .keyDown, location: .zero, modifierFlags: [], timestamp: 0,
                                                windowNumber: window.windowNumber, context: nil, characters: "\u{1B}",
                                                charactersIgnoringModifiers: "\u{1B}", isARepeat: false, keyCode: 53))
        #expect(selection.handle(esc, in: window) === esc)
        #expect(selection.isSelected(row.id), "Inactive pooled MessageSelection must not handle Escape")

        let copyEv = try commandCopyEvent(in: window)
        #expect(selection.handle(copyEv, in: window) === copyEv)
        #expect(copied.isEmpty, "Inactive pooled MessageSelection must not handle Cmd+C")

        let pageUp = try #require(NSEvent.keyEvent(with: .keyDown, location: .zero, modifierFlags: [], timestamp: 0,
                                                   windowNumber: window.windowNumber, context: nil, characters: "",
                                                   charactersIgnoringModifiers: "", isARepeat: false, keyCode: 116))
        #expect(selection.handle(pageUp, in: window) === pageUp)
        #expect(!scrollModel.scrolledUp(conversationID))

        // 3. Mouse events (Cmd+click) must pass through untouched.
        let cmdClick = try #require(NSEvent.mouseEvent(with: .leftMouseDown, location: NSPoint(x: 100, y: 100),
                                                       modifierFlags: .command, timestamp: 0, windowNumber: window.windowNumber,
                                                       context: nil, eventNumber: 1, clickCount: 1, pressure: 1))
        #expect(selection.handle(cmdClick, in: window) === cmdClick)
        #expect(selection.isSelected(row.id), "Inactive pooled MessageSelection must not toggle selection on Cmd+click")

        // 4. Reactivating restores handling cleanly and clears stale wheel cache.
        selection.setPoolActive(true)
        #expect(selection.isPoolActive)
        #expect(selection.canCopy(in: window))
        #expect(selection.handle(wheel, in: window) === wheel)
        #expect(scrollModel.scrolledUp(conversationID))
    }

    @MainActor private func copyWindow(_ selection: MessageSelection) -> (NSWindow, MessageSelectionReader) {
        _ = NSApplication.shared
        let window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 300, height: 300), styleMask: [.borderless], backing: .buffered, defer: true)
        window.isReleasedWhenClosed = false
        let content = NSView(frame: NSRect(x: 0, y: 0, width: 300, height: 300))
        let reader = MessageSelectionReader(frame: NSRect(x: 0, y: 0, width: 200, height: 100))
        reader.selection = selection; selection.reader = reader
        content.addSubview(reader); window.contentView = content
        return (window, reader)
    }

    @MainActor private func commandCopyEvent(in window: NSWindow) throws -> NSEvent {
        try #require(NSEvent.keyEvent(with: .keyDown, location: .zero, modifierFlags: .command, timestamp: 0,
                                    windowNumber: window.windowNumber, context: nil, characters: "c", charactersIgnoringModifiers: "c", isARepeat: false, keyCode: 8))
    }
}
