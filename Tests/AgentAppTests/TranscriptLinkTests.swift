import AppKit
import SwiftUI
import Testing
@testable import AgentApp

@MainActor struct TranscriptLinkTests {
    private let pull = "https://github.com/conrader/swarmhub/pull/389"
    private let tokenPage = "https://github.com/settings/tokens/new?scopes=write:packages,read:packages&description=example-host-ghcr-browser-box"

    private func mounted<Content: View>(_ markdown: String,
                                        target: (AppStore, ChatMessage) -> ConversationActionTarget? = { _, _ in nil },
                                        @ViewBuilder decorate: (MessageView) -> Content)
        -> (MessageSelection, NSWindow) {
        let selection = MessageSelection()
        let message = ChatMessage(role: .assistant, content: markdown)
        let store = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
        selection.show(rows: [message], conversation: UUID(), body: store.transcriptBody) { store.copiedMessage($0, botName: "Test") }
        let row = MessageView(message: message, actionTarget: target(store, message))
        let host = NSHostingView(rootView: ScrollView {
            decorate(row).selectableMessage(message.id, in: selection)
                .messageSelectionContent(selection)
        }.environmentObject(store).defaultAppStorage(store.defaults))
        let window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 360, height: 360), styleMask: [.titled], backing: .buffered, defer: false)
        window.contentView = host
        host.layoutSubtreeIfNeeded()
        selection.hoverTranscript(true)
        return (selection, window)
    }

    private func runs(in root: NSView) -> [TranscriptTextView] {
        ((root as? TranscriptTextView).map { [$0] } ?? []) + root.subviews.flatMap(runs)
    }

    /// The trailing half of the label's last glyph, in window coordinates.
    private func click(_ label: String, selection: MessageSelection, window: NSWindow) throws {
        let content = try #require(window.contentView)
        let view = try #require(runs(in: content).first { $0.string.contains(label) })
        let layout = try #require(view.layoutManager), container = try #require(view.textContainer)
        layout.ensureLayout(for: container)
        let index = NSMaxRange((view.string as NSString).range(of: label)) - 1
        let glyph = layout.glyphIndexForCharacter(at: index)
        let rect = layout.boundingRect(forGlyphRange: NSRange(location: glyph, length: 1), in: container)
        let point = view.convert(CGPoint(x: view.textContainerOrigin.x + rect.midX + rect.width * 0.25,
                                         y: view.textContainerOrigin.y + rect.midY), to: nil)
        let parent = try #require(content.superview)
        let target = try #require(content.hitTest(parent.convert(point, from: nil)) as? TranscriptTextView)
        try #require(target === view)
        func event(_ type: NSEvent.EventType) throws -> NSEvent {
            try #require(NSEvent.mouseEvent(with: type, location: point, modifierFlags: [], timestamp: 0, windowNumber: window.windowNumber,
                                            context: nil, eventNumber: 0, clickCount: 1, pressure: 1))
        }
        let down = try event(.leftMouseDown)
        try #require(selection.handle(down, in: window) === down)
        target.mouseDown(with: down)
        try #require(selection.characters.tracking)
        #expect(selection.handle(try event(.leftMouseUp), in: window) == nil)
    }

    @Test func markdownGlyphClicksReachTheInheritedOpener() throws {
        let source = """
        ## [Heading](\(pull))

        A paragraph with enough words to wrap the final [PR #389](\(pull)).

        - Review [List link](\(pull))
        """
        var opened: [URL] = []
        let (selection, window) = mounted(source) { row in
            row.environment(\.openURL, OpenURLAction { opened.append($0); return .handled })
        }
        defer { window.contentView = nil }
        for label in ["Heading", "PR #389", "List link"] {
            try click(label, selection: selection, window: window)
        }
        #expect(opened.map(\.absoluteString) == Array(repeating: pull, count: 3))
    }

    @Test func bareURLGlyphClickPreservesTheFullQuery() throws {
        let source = "Read \(tokenPage)."
        let inline = TranscriptText.inline(source)
        #expect(inline.runs.compactMap(\.link).map(\.absoluteString) == [tokenPage])
        #expect(ChatCardParser.bareURLs(in: source) == [tokenPage])
        var opened: [URL] = []
        let (selection, window) = mounted(source) { row in
            row.environment(\.openURL, OpenURLAction { opened.append($0); return .handled })
        }
        defer { window.contentView = nil }
        try click(tokenPage, selection: selection, window: window)
        #expect(opened.map(\.absoluteString) == [tokenPage])
    }

    @Test func visibleLinkOpensWhileItsRowIsMissingFromTheSelectionIndex() throws {
        var opened: [URL] = []
        let (selection, window) = mounted("[PR #389](\(pull))") { row in
            row.environment(\.openURL, OpenURLAction { opened.append($0); return .handled })
        }
        defer { window.contentView = nil }
        selection.characters.show(UUID(), rows: []) { _ in "" }
        try click("PR #389", selection: selection, window: window)
        #expect(opened.map(\.absoluteString) == [pull])
        #expect(selection.characters.range == nil)
    }

    @Test func unhandledReplyClickReachesTheGuardedWindowOpener() throws {
        let probe = UUID().uuidString
        let (selection, window) = mounted("[PR #389](\(pull))") { $0.openingExternalLinks(probe: probe) }
        defer { window.contentView = nil }
        try click("PR #389", selection: selection, window: window)
        #expect(TestRunSentinelRecorder.probes.all.filter { $0.hasPrefix(probe) } == ["\(probe) open \(pull)"])
    }

    @Test func fileGlyphClickRequestsTheLinkedFileFromItsBot() async throws {
        let path = "/srv/report.md"
        let bot = Bot(name: "Author", backend: .herdr)
        let http = MockHTTPProtocol.serve { _ in (422, ["error": "Fixture refusal"]) }
        var opened: [URL] = []
        let (selection, window) = mounted("[Report](file://\(path))", target: { store, message in
            let server = HerdrServer(id: "fixture", name: "Fixture", kind: .address, address: "http://\(http.host)")
            store.saveHerdrServer(server, token: "fixture")
            store.herdrClientSetup = { $0.session = http.session }
            store.bots = [bot]
            store.setHerdrServer(server.id, for: bot)
            bot.messages = [message]
            return .bot(botID: bot.id)
        }) { row in
            row.environment(\.openURL, OpenURLAction { opened.append($0); return .handled })
        }
        defer { window.contentView = nil }
        try click("Report", selection: selection, window: window)
        let route = LinkedBotFile(serverID: "fixture", botID: bot.id, path: path).route
        try await waitUntil { MockHTTPProtocol.recorded(http.host).contains { $0.url?.absoluteString == "http://\(http.host)\(route)" } }
        #expect(opened.isEmpty)
    }

    @Test func nativeLinkCallbackUsesTheTranscriptOpener() {
        let view = TranscriptTextView(usingTextLayoutManager: false)
        var opened: [URL] = []
        view.openLink = OpenURLAction { opened.append($0); return .handled }
        view.clicked(onLink: pull, at: 0)
        #expect(opened.map(\.absoluteString) == [pull])
    }
}
