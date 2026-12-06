import Foundation
import Testing
@testable import AgentApp

/// A reply that streams is rendered piece by piece (`RenderedReply` with a `ReplyRenderCache`); what it shows must be
/// exactly what a full render of the same text shows, and the render once streaming ends must be the full render.
struct StreamingRenderTests {
    struct Seeded: RandomNumberGenerator {
        var state: UInt64
        mutating func next() -> UInt64 {
            state &+= 0x9E37_79B9_7F4A_7C15
            var z = state
            z = (z ^ (z >> 30)) &* 0xBF58_476D_1CE4_E5B9
            z = (z ^ (z >> 27)) &* 0x94D0_49BB_1331_11EB
            return z ^ (z >> 31)
        }
    }

    /// Pieces real replies are made of: prose with inline Markdown and links, lists, tables, quotes, fences of every
    /// kind the app reads, images, swarmhub requests, odd whitespace and line endings.
    static let pieces: [String] = [
        "## Findings",
        "I checked the **queue** and the `worker` logs; see [the run](https://example.org/runs/42) and https://example.com/status for details.",
        "The screenshot is at [shot](/tmp/agent/shot.png) and the report at file:///tmp/agent/report.pdf.",
        "- **Alpha** checks the queue\n- Beta checks [the log](https://example.invalid/log)\n  - nested item with `code`\n  - another one\n- Gamma",
        "1. First step\n2. Second step with *emphasis*\n3. Third step",
        "| Owner | State | Link |\n| --- | :---: | --- |\n| Ada | Ready | https://example.org/a |\n| Bob \\| Co | Waiting | [b](https://example.org/b) |",
        "> A quoted line\n> > nested quote with a [link](https://example.org/q)\n> back out",
        "---",
        "```swift\nlet count = 2\n\nprint(count)\n```",
        "~~~\ntilde fenced\n~~~",
        "```choices\nWhich environment should I deploy to?\n- Staging\n- Production\ndefault: Staging\ndeadline: 10m\nrecommended: Staging\n```",
        "```choices-multiple\nWhich checks should run?\n- Lint\n- Tests\n- Build\n```",
        "```email\nTo: ada@example.org\nSubject: Status\n\nHi Ada,\n\nAll green.\n```",
        "```page-draft\n{\"title\": \"Release notes\", \"markdown\": \"## 0.8.154\\n\\n- Faster streaming\\n- Fewer redraws\"}\n```",
        "```swarmhub\n{\"op\":\"create_bot\",\"name\":\"Research\",\"instructions\":\"Find sources.\"}\n```",
        "```swarmhub\n[{\"op\":\"message_bot\",\"to\":\"Writer\",\"text\":\"Draft it\"},{\"op\":\"about_you\",\"add\":\"likes tea\"}]\n```",
        "![diagram](https://example.org/diagram.png)",
        "Text before ![inline](https://example.org/i.png) and after.",
        "Line one\nline two of the same paragraph\n   \n\t\nAfter whitespace-only lines.",
        "Windows line\r\nendings\r\n\r\nhere.",
        "Unicode: π → ü, emoji 👩‍💻 and a ZWJ family 👨‍👩‍👧 near a [link](https://example.org/ü).",
        "    indented code-looking line\n    another",
        "# Heading with trailing hashes ##",
        "Some text with a lone ``` inside it and a * star.",
        "Café, naïve Ångström: déjà vu at the [café](https://example.org/café) and https://example.org/naïve.",
        "- a\n\n  continued after a blank line\n- b",
        "- item with a fence\n  ```swift\n  let x = 1\n\n  ```\n- next item",
        "First\r\n\r\nSecond after CRLF blank\r\n  \r\nThird\r\n- crlf list\r\n- two",
    ]

    static let endings: [String] = [
        "",
        "Which would you like?\n\n1. Ship it now\n2. Wait for review",
        "Pick one:\n<!-- choices -->\n1. Alpha\n2. Beta\n3. Gamma",
        "Should I go ahead and merge it?",
        "```swift\nlet unfinished = true",
        "```swarmhub\n{\"op\":\"create_bot\",\"name\":\"Half",
    ]

    static func replies(count: Int, seed: UInt64) -> [String] {
        var random = Seeded(state: seed)
        return (0..<count).map { _ in
            let blocks = (0..<Int.random(in: 1...9, using: &random)).map { _ in pieces.randomElement(using: &random)! }
            let separator = ["\n\n", "\n\n\n", "\n  \n", "\n", "\r\n\r\n"].randomElement(using: &random)!
            let ending = endings.randomElement(using: &random)!
            return (blocks + (ending.isEmpty ? [] : [ending])).joined(separator: separator)
        }
    }

    /// The first difference between two renders, or nil when they are the same.
    static func difference(_ a: RenderedReply, _ b: RenderedReply, choices: Bool = true) -> String? {
        if choices, a.inferredChoices != b.inferredChoices { return "choices \(String(describing: a.inferredChoices)) ≠ \(String(describing: b.inferredChoices))" }
        if a.segments != b.segments { return "segments" }
        if a.indexes != b.indexes { return "indexes \(a.indexes) ≠ \(b.indexes)" }
        if a.summaries != b.summaries { return "summaries \(a.summaries) ≠ \(b.summaries)" }
        return difference(a.text, b.text)
    }

    static func difference(_ a: TranscriptText, _ b: TranscriptText) -> String? {
        if a.string != b.string { return "string \(a.string.debugDescription) ≠ \(b.string.debugDescription)" }
        guard a.parts.count == b.parts.count else { return "parts" }
        for (x, y) in zip(a.parts, b.parts) {
            guard x.count == y.count else { return "blocks \(x.map(\.card)) ≠ \(y.map(\.card))" }
            for (p, q) in zip(x, y) {
                if p.card != q.card { return "card \(p.card) ≠ \(q.card)" }
                if let r = difference(p.run, q.run) { return r }
                if let r = difference(p.prose, q.prose) { return r }
                if (p.links == nil) != (q.links == nil) { return "links presence" }
                if let l = p.links, let m = q.links {
                    if l.bare != m.bare { return "bare \(l.bare) ≠ \(m.bare)" }
                    if l.all != m.all { return "all \(l.all) ≠ \(m.all)" }
                    if l.media.map(\.url) != m.media.map(\.url) || l.media.map(\.title) != m.media.map(\.title) { return "media" }
                }
            }
        }
        return nil
    }

    static func difference(_ a: TranscriptText.Run?, _ b: TranscriptText.Run?) -> String? {
        switch (a, b) {
        case (nil, nil): return nil
        case let (x?, y?): return x.value == y.value && x.offset == y.offset ? nil : "run \(String(x.value.characters))@\(x.offset) ≠ \(String(y.value.characters))@\(y.offset)"
        default: return "run presence"
        }
    }

    static func difference(_ a: [TranscriptText.Prose], _ b: [TranscriptText.Prose]) -> String? {
        guard a.count == b.count else { return "prose count \(a.count) ≠ \(b.count)" }
        for (x, y) in zip(a, b) {
            switch (x, y) {
            case let (.paragraph(r), .paragraph(s)): if let d = difference(r, s) { return d }
            case let (.heading(l, r), .heading(m, s)): if l != m { return "heading level" }; if let d = difference(r, s) { return d }
            case let (.quote(r), .quote(s)): if let d = difference(r, s) { return d }
            case (.rule, .rule): break
            case let (.list(r), .list(s)):
                guard r.count == s.count else { return "list count" }
                for (i, j) in zip(r, s) {
                    if i.depth != j.depth { return "list depth" }
                    if let d = difference(i.marker, j.marker) ?? difference(i.text, j.text) { return d }
                }
            case let (.table(r), .table(s)):
                guard r.count == s.count else { return "table rows" }
                for (i, j) in zip(r, s) {
                    guard i.count == j.count else { return "table cells" }
                    for (u, v) in zip(i, j) { if let d = difference(u, v) { return d } }
                }
            default: return "prose kind"
            }
        }
        return nil
    }

    /// Streams `reply` into a message in random pieces, with tool steps starting at random points when `steps`; checks
    /// every render while streaming against a full render of the same text, and the render after it. Now and then the
    /// server replaces the text with its NFD form, or with a shorter text, or the row finishes and streams again.
    static func stream(_ reply: String, steps: Bool, random: inout Seeded) -> String? {
        let message = ChatMessage(role: .assistant, content: "", isStreaming: true)
        var rest = Substring(reply), toolNumber = 0
        while !rest.isEmpty {
            let size = Int.random(in: 1...80, using: &random)
            let piece = rest.prefix(size); rest = rest.dropFirst(piece.count)
            switch Int.random(in: 0..<20, using: &random) {
            case 0: message.content = message.content.decomposedStringWithCanonicalMapping
            case 1: message.content = String(message.content.dropLast(Int.random(in: 1...40, using: &random)))
            case 2:
                message.isStreaming = false
                if let difference = difference(message.replyLayout, RenderedReply(content: message.content, activity: message.activity)) {
                    return "finished mid-way \(message.content.debugDescription): \(difference)"
                }
                message.isStreaming = true
            default: break
            }
            message.content += piece
            if steps, Int.random(in: 0..<6, using: &random) == 0 {
                var activity = message.activity ?? ToolActivity()
                activity.apply(ToolEvent(phase: .started, name: "Bash", callID: "call-\(toolNumber)"), at: .now, textOffset: message.content.utf16.count)
                toolNumber += 1
                message.activity = activity
            }
            let shown = message.replyLayout
            #expect(shown.inferredChoices == nil, "choices are inferred once the reply is complete")
            if let difference = difference(shown, RenderedReply(content: message.content, activity: message.activity), choices: false) {
                return "while streaming \(message.content.debugDescription): \(difference)"
            }
        }
        message.isStreaming = false
        if let difference = difference(message.replyLayout, RenderedReply(content: message.content, activity: message.activity)) {
            return "after streaming \(message.content.debugDescription): \(difference)"
        }
        return nil
    }

    @Test(arguments: [false, true]) func streamedRendersMatchTheFullRender(steps: Bool) {
        var random = Seeded(state: steps ? 7 : 3)
        let pieces = Self.pieces + Self.pieces.map(\.decomposedStringWithCanonicalMapping)
        let fixtures = [SelectionFixture.markdown] + pieces + Self.endings.filter { !$0.isEmpty } + Self.replies(count: 200, seed: steps ? 11 : 5)
        for reply in fixtures {
            if let failure = Self.stream(reply, steps: steps, random: &random) { Issue.record("\(failure)"); return }
        }
    }

    @Test func choicesAndSummariesAppearOnceTheReplyIsComplete() {
        let message = ChatMessage(role: .assistant, content: "", isStreaming: true)
        message.content = "Done.\n\n```swarmhub\n{\"op\":\"create_bot\",\"name\":\"Research\"}\n```\n\nWhich would you like?\n\n1. Ship it now\n2. Wait"
        #expect(message.replyLayout.inferredChoices == nil)
        #expect(message.replyLayout.summaries == [[SwarmhubSummary.Line(summary: "Suggested a new bot: Research", block: "{\"op\":\"create_bot\",\"name\":\"Research\"}")]])
        message.isStreaming = false
        #expect(message.replyLayout.inferredChoices?.map(\.label) == ["Ship it now", "Wait"])
    }

    @Test func aLongReplyStreamsWithinBudget() {
        var random = Seeded(state: 20_000)
        var reply = ""
        while reply.utf8.count < 20_000 { reply += Self.pieces.randomElement(using: &random)! + "\n\n" }
        let message = ChatMessage(role: .assistant, content: "", isStreaming: true)
        let clock = ContinuousClock()
        var rest = Substring(reply)
        let elapsed = clock.measure {
            while !rest.isEmpty {
                message.content += rest.prefix(50); rest = rest.dropFirst(50)
                _ = message.replyLayout
            }
        }
        // What rendering the whole reply at every piece cost before: every tenth of those renders, ten times over.
        let utf8 = Array(reply.utf8)
        let whole = clock.measure {
            for end in stride(from: 500, through: utf8.count, by: 500) {
                _ = RenderedReply(content: String(decoding: utf8.prefix(end), as: UTF8.self), activity: nil)
            }
        } * 10
        print("20 KB streamed in 50-character pieces: \(elapsed); rendering the whole reply at every piece: about \(whole)")
        // A generous ratio, so a busy CI machine does not fail it: on an idle mini it is about five.
        #expect(elapsed * 2 < whole)
    }

    @Test func streamingLinksIgnoreLinksInsideFencedCodeAfterInlineImage() {
        #expect(!TranscriptText.Links.composable(" ```text\n[clip](https://example.org/clip.mp4)\n```"))
        #expect(!TranscriptText.Links.composable(" ~~~text\n[clip](https://example.org/clip.mp4)\n~~~"))
        for reply in [
            "![diagram](https://example.org/diagram.png) ```text\n[clip](https://example.org/clip.mp4)\nhttps://example.org/bare.mp4\n```",
            "![diagram](https://example.org/diagram.png) ~~~text\n[clip](https://example.org/clip.mp4)\nhttps://example.org/bare.mp4\n~~~",
        ] {
            var random = Seeded(state: 42)
            if let failure = Self.stream(reply, steps: false, random: &random) {
                Issue.record("\(failure)")
            }
            let rendered = RenderedReply(content: reply, activity: nil)
            let links = rendered.text.parts.flatMap { $0 }.compactMap(\.links)
            #expect(links.allSatisfy { $0.all.isEmpty && $0.bare.isEmpty }, "fenced URLs must be excluded from prose links")
        }

        let tildeWithImage = "~~~text\n![inside](https://example.org/inside.png)\nhttps://example.org/inside-bare\n~~~"
        var random = Seeded(state: 43)
        if let failure = Self.stream(tildeWithImage, steps: false, random: &random) {
            Issue.record("\(failure)")
        }
        let blocks = ChatCardParser.parseVisibleReply(tildeWithImage)
        #expect(!blocks.contains { if case .image = $0 { true } else { false } }, "images inside tilde fences must not split the fence")
        let renderedTilde = RenderedReply(content: tildeWithImage, activity: nil)
        let tildeLinks = renderedTilde.text.parts.flatMap { $0 }.compactMap(\.links)
        #expect(tildeLinks.allSatisfy { $0.all.isEmpty && $0.bare.isEmpty }, "URLs after images inside tilde fences must remain excluded")
    }
}
