import Foundation

/// A message-local UTF-16 coordinate space, shared by TextKit and the clipboard. Only
/// rendered text contributes offsets. Layout, Markdown syntax and control labels do not.
struct TranscriptText {
    struct Run {
        let value: AttributedString
        let offset: Int
    }
    indirect enum Prose {
        case paragraph(Run), heading(Int, Run), quote([Prose]), rule
        case list([(depth: Int, marker: Run, text: Run)])
        case table([[Run]])
    }
    struct Links {
        let bare: [String]
        let all: [String]
        let media: [ReplyMediaLink]

        init(_ text: String, prose: [Prose]) {
            bare = ChatCardParser.proseBareURLs(in: text)
            all = ChatCardParser.links(in: text)
            media = ReplyMediaLink.links(in: prose)
        }

        /// The links of prose that was rendered in pieces (`ReplyRenderCache`), the same as `init(_:prose:)` on the
        /// whole when `composable` holds for it: no link, URL or inline code spans a line, so each piece's links are
        /// the whole's in order, and only the repeats across pieces go.
        init(pieces: [ReplyRenderCache.Piece]) {
            func unique(_ urls: [String]) -> [String] { var seen: Set<String> = []; return urls.filter { seen.insert($0).inserted } }
            bare = unique(pieces.flatMap(\.bare))
            all = unique(pieces.flatMap(\.linked) + bare)
            var seen: Set<URL> = []
            media = pieces.flatMap(\.media).filter { seen.insert($0.url).inserted }
        }

        /// Prose whose links `ChatCardParser.links(in:)` reads as one block: an image, a trailing choices list,
        /// or a fenced code block (` ``` ` / `~~~`) would make it split or hide links across lines.
        static func composable(_ text: String) -> Bool {
            !text.contains("![") && !text.contains(ChatCardParser.choicesMarker)
                && !text.contains("```") && !text.contains("~~~")
        }
    }

    struct Block {
        let card: ChatBlock
        var prose: [Prose] = []
        var links: Links?
        var run: Run?
    }

    private(set) var string = ""
    private var length = 0
    private(set) var parts: [[Block]] = []
    /// Set only while a streaming reply is rendered: the pieces of prose its earlier renders already parsed.
    private var cache: ReplyRenderCache?

    init() {}

    init(reply: String, segments: [ReplySegment]?, includeLinks: Bool = false, cache: ReplyRenderCache? = nil) {
        self.cache = cache
        for segment in segments ?? [.text(reply)] {
            guard case let .text(source) = segment else { parts.append([]); continue }
            if let cache, includeLinks {
                let (cards, settled) = cache.cards(source)
                addPart(cards, includeLinks: true, settled: settled)
            } else {
                addPart(ChatCardParser.parseVisibleReply(source), includeLinks: includeLinks)
            }
        }
        self.cache = nil
    }

    init(user: String) {
        addPart(ChatCardParser.parse(user, includingTildeFences: true, interpretCards: false))
    }

    /// `settled`: the leading cards an earlier render of this streaming reply already found settled
    /// (`ReplyRenderCache.cards`); their blocks are reused where they start at the same offset.
    private mutating func addPart(_ cards: [ChatBlock], includeLinks: Bool = false, settled: ReplyRenderCache.SettledCards? = nil) {
        var blocks: [Block] = []
        var rest = cards[...]
        if let settled, let cache, settled.count > 0 {
            let start = length, before = string.utf8.count
            if let reused = cache.blocks(settled, start: start) {
                blocks = reused.blocks
                string += reused.string
                length = reused.end
            } else {
                for card in cards.prefix(settled.count) { blocks.append(block(card, includeLinks: includeLinks)) }
                cache.keep(blocks, string: String(Substring(string.utf8.dropFirst(before))), end: length, for: settled, start: start)
            }
            rest = cards.dropFirst(settled.count)
        }
        for card in rest { blocks.append(block(card, includeLinks: includeLinks)) }
        parts.append(blocks)
    }

    private mutating func block(_ card: ChatBlock, includeLinks: Bool) -> Block {
        var block = Block(card: card)
        switch card {
        case .markdown(let text):
            if let cache, includeLinks, Links.composable(text) {
                let pieces = renderPieces(text, cache: cache)
                block.prose = pieces.flatMap(\.prose)
                block.links = Links(pieces: pieces)
            } else {
                block.prose = prose(text)
                if includeLinks { block.links = Links(text, prose: block.prose) }
            }
        case .code(_, let code): block.run = append(AttributedString(code.trimmingCharacters(in: .newlines)))
        case .choices(let prompt, _, _, _), .multiChoices(let prompt, _):
            if !prompt.isEmpty { block.run = append(AttributedString(prompt)) }
        case .pageDraft(let draft):
            block.run = append(AttributedString(draft.title))
            block.prose = prose(draft.markdown)
        case .image, .draft: break // Media and draft editors manage their own focus and copy actions.
        }
        return block
    }

    mutating func prose(_ source: String) -> [Prose] {
        guard let cache else { return format(MarkdownBlockParser.parse(source)) }
        return renderPieces(source, cache: cache).flatMap(\.prose)
    }

    /// `source` rendered piece by piece (`pieces(of:)`), reusing each piece an earlier render of the same reply
    /// already rendered at the same place. A piece's runs carry offsets in the whole text, so it is reused only where
    /// it starts at the same offset; then it is exactly what rendering it again would give.
    private mutating func renderPieces(_ source: String, cache: ReplyRenderCache) -> [ReplyRenderCache.Piece] {
        Self.pieces(of: source).map { slice in
            let text = String(slice)
            if let piece = cache.piece(text, start: length) {
                string += piece.string
                length = piece.end
                return piece
            }
            let start = length, before = string.utf8.count
            let prose = format(MarkdownBlockParser.parse(text))
            let piece = ReplyRenderCache.Piece(prose: prose, string: String(Substring(string.utf8.dropFirst(before))), end: length,
                                               linked: ChatCardParser.markdownLinks(in: text), bare: ChatCardParser.bareURLs(in: text),
                                               media: ReplyMediaLink.links(in: prose))
            cache.keep(piece, text: text, start: start)
            return piece
        }
    }

    /// `source` cut after every blank line (only spaces and tabs, ended by LF or CRLF, after a line that ended so).
    /// No Markdown block runs on past a blank line (`MarkdownBlockParser`), so the pieces parse to exactly the blocks
    /// of the whole, in order. Other line ends (CR alone, U+2028) are never cut at: fewer pieces, the same blocks.
    static func pieces(of source: String) -> [Substring] {
        var text = source
        text.makeContiguousUTF8()
        let cuts: [Int] = text.utf8.withContiguousStorageIfAvailable { bytes in
            var cuts: [Int] = []
            for end in ReplyRenderCache.lineFeeds(in: bytes) where end + 1 < bytes.count {
                var start = end > 0 && bytes[end - 1] == 0x0D ? end - 1 : end
                while start > 0, bytes[start - 1] == 0x20 || bytes[start - 1] == 0x09 { start -= 1 }
                if start == 0 || bytes[start - 1] == 0x0A { cuts.append(end + 1) }
            }
            return cuts
        } ?? []
        var pieces: [Substring] = [], start = text.startIndex
        for cut in cuts {
            let end = text.utf8.index(text.utf8.startIndex, offsetBy: cut)
            pieces.append(text[start..<end])
            start = end
        }
        pieces.append(text[start...])
        return pieces
    }

    private mutating func format(_ blocks: [MarkdownBlock]) -> [Prose] {
        blocks.map { block in
            switch block {
            case .paragraph(let text): return .paragraph(append(Self.inline(text)))
            case .heading(let level, let text): return .heading(level, append(Self.inline(text)))
            case .quote(let children): return .quote(format(children))
            case .rule: return .rule
            case .list(let items):
                return .list(items.enumerated().map { index, item in
                    let marker = item.number.map { $0 + "." } ?? (item.depth == 0 ? "•" : "◦")
                    let bullet = append(AttributedString(marker), separator: index == 0 ? "\n\n" : "\n")
                    return (item.depth, bullet, append(Self.inline(item.text), separator: " "))
                })
            case .table(let header, let rows):
                return .table(([header] + rows).enumerated().map { row, cells in
                    cells.enumerated().map { col, cell in
                        append(Self.inline(cell), separator: col > 0 ? "\t" : row > 0 ? "\n" : "\n\n")
                    }
                })
            }
        }
    }

    static func inline(_ source: String) -> AttributedString {
        // CommonMark inline spans and autolinks only exist when one of these ASCII trigger bytes is present.
        let hasInlineSyntax = source.utf8.contains { byte in
            byte == 0x2A /* * */ || byte == 0x5F /* _ */ || byte == 0x60 /* ` */ ||
            byte == 0x5B /* [ */ || byte == 0x7E /* ~ */ || byte == 0x5C /* \ */ ||
            byte == 0x3C /* < */ || byte == 0x26 /* & */ || byte == 0x3A /* : */
        }
        if !hasInlineSyntax { return AttributedString(source) }
        return (try? AttributedString(markdown: source, options: .init(interpretedSyntax: .inlineOnlyPreservingWhitespace))) ?? AttributedString(source)
    }

    @discardableResult private mutating func append(_ value: AttributedString, separator: String = "\n\n") -> Run {
        if length > 0 { string += separator; length += separator.utf16.count }
        let run = Run(value: value, offset: length)
        let plain = String(value.characters)
        string += plain
        length += plain.utf16.count
        return run
    }
}

/// What the renders of one streaming reply share (`RenderedReply`): every piece of prose already rendered, with its
/// links, and every swarmhub summary already read. A render reuses what has not changed and renders only the piece
/// still being written; what the latest render did not use is let go, so the cache stays the size of the reply.
final class ReplyRenderCache {
    struct Piece {
        let prose: [TranscriptText.Prose]
        /// The text the piece adds to the transcript, its leading separator included, and the length after it.
        let string: String
        let end: Int
        let linked: [String]
        let bare: [String]
        let media: [ReplyMediaLink]
    }

    /// Keys compare the text's bytes: String equality is canonical, so "café" in NFC and NFD would match, though
    /// they render to different UTF-16 lengths.
    private struct Key: Hashable {
        let bytes: [UInt8]
        let start: Int
        init(_ text: String, start: Int) { bytes = Array(text.utf8); self.start = start }
    }

    private var pieces: [Key: Piece] = [:], keptPieces: [Key: Piece] = [:]
    private var summaries: [[UInt8]: String] = [:], keptSummaries: [[UInt8]: String] = [:]
    /// Visible text that ends after a closed fence, with the cards it parses to (`ChatCardParser.parse(settled:)`).
    private struct Settled {
        let text: String
        let cards: [ChatBlock]
    }
    private var settled: [Settled] = [], keptSettled: [Settled] = []

    /// The leading cards of a part that an earlier render found settled: the visible text they come from, and how many.
    struct SettledCards {
        let text: String
        let count: Int
    }
    private var blocks: [Key: (blocks: [TranscriptText.Block], string: String, end: Int)] = [:]
    private var keptBlocks: [Key: (blocks: [TranscriptText.Block], string: String, end: Int)] = [:]

    func blocks(_ settled: SettledCards, start: Int) -> (blocks: [TranscriptText.Block], string: String, end: Int)? {
        let key = Key(settled.text, start: start)
        guard let found = blocks[key] ?? keptBlocks[key] else { return nil }
        keptBlocks[key] = found
        return found
    }

    func keep(_ rendered: [TranscriptText.Block], string: String, end: Int, for settled: SettledCards, start: Int) {
        keptBlocks[Key(settled.text, start: start)] = (rendered, string, end)
    }

    /// `ChatCardParser.parseVisibleReply(source)`, parsing only what follows the longest text an earlier render
    /// already found settled, and those settled cards.
    func cards(_ source: String) -> (cards: [ChatBlock], settled: SettledCards?) {
        var visible = SwarmhubBlock.visibleText(source, preservingWhitespace: true)
        visible.makeContiguousUTF8()
        let known = (settled + keptSettled).filter { Self.bytes(of: visible, start: $0.text) }.max { $0.text.utf8.count < $1.text.utf8.count }
        let tail = String(Substring(visible.utf8.dropFirst(known?.text.utf8.count ?? 0)))
        var mark = (lines: 0, blocks: 0)
        let rest = ChatCardParser.parse(tail, preservingProseWhitespace: true, settled: &mark)
        if mark.lines > 0, let feeds = tail.utf8.withContiguousStorageIfAvailable({ Self.lineFeeds(in: $0, limit: mark.lines) }),
           feeds.count == mark.lines, let last = feeds.last {
            // The settled lines and the line feed after the last of them.
            let settledText = String(Substring(tail.utf8.prefix(last + 1)))
            keptSettled.append(Settled(text: (known?.text ?? "") + settledText, cards: (known?.cards ?? []) + rest.prefix(mark.blocks)))
        } else if let known {
            keptSettled.append(known)
        }
        return ((known?.cards ?? []) + rest, known.map { SettledCards(text: $0.text, count: $0.cards.count) })
    }

    /// Whether `text` starts with the bytes of `prefix` (not `hasPrefix`, which compares canonically equal text).
    private static func bytes(of text: String, start prefix: String) -> Bool {
        var prefix = prefix
        prefix.makeContiguousUTF8()
        guard prefix.utf8.count <= text.utf8.count else { return false }
        let same: Bool?? = text.utf8.withContiguousStorageIfAvailable { whole in
            prefix.utf8.withContiguousStorageIfAvailable { part in
                part.isEmpty || memcmp(whole.baseAddress!, part.baseAddress!, part.count) == 0
            }
        }
        return same == .some(.some(true))
    }

    /// The offsets of the line feeds in `bytes`, at most `limit` of them.
    static func lineFeeds(in bytes: UnsafeBufferPointer<UInt8>, limit: Int = .max) -> [Int] {
        guard let base = bytes.baseAddress else { return [] }
        var found: [Int] = [], start = 0
        while found.count < limit, start < bytes.count, let hit = memchr(base + start, 0x0A, bytes.count - start) {
            let offset = UnsafePointer<UInt8>(hit.assumingMemoryBound(to: UInt8.self)) - base
            found.append(offset)
            start = offset + 1
        }
        return found
    }

    func piece(_ text: String, start: Int) -> Piece? {
        let key = Key(text, start: start)
        guard let piece = pieces[key] ?? keptPieces[key] else { return nil }
        keptPieces[key] = piece
        return piece
    }

    func keep(_ piece: Piece, text: String, start: Int) { keptPieces[Key(text, start: start)] = piece }

    /// `SwarmhubSummary.summary(body:)`, read once per body.
    func summary(_ body: String) -> String {
        let key = Array(body.utf8)
        let summary = summaries[key] ?? keptSummaries[key] ?? SwarmhubSummary.summary(body: body)
        keptSummaries[key] = summary
        return summary
    }

    /// Ends a render: only what it used is kept for the next.
    func finishRender() {
        pieces = keptPieces; keptPieces = [:]
        summaries = keptSummaries; keptSummaries = [:]
        settled = keptSettled; keptSettled = []
        blocks = keptBlocks; keptBlocks = [:]
    }
}
