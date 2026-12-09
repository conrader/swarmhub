import Combine
import Foundation

/// P20: the grey second line of a sidebar row, from the local store only (never the server).
/// Order: unsent composer text ("Draft: …"), the running reply's phase, the newest visible live message,
/// the newest line of the Grok archive, else "" (the empty line keeps rows even).
enum SidebarFragment {
    /// Only the head of a long message is cleaned; the row shows one truncated line anyway.
    static let scanLimit = 400

    /// `author` is set for group chats only: it names the bot that wrote a live reply ("<Member>: …"), and archived
    /// lines then use their own author. One-bot chats show the bot's lines bare.
    /// `working`: the running reply's Thinking, Typing or Working line.
    static func text(messages: [ChatMessage], draft: String?, isWorking: Bool, archiveNewest: @autoclosure () -> ArchivedMessage?,
                     author: ((UUID?) -> String?)? = nil, working: String? = nil) -> String {
        textWithInspectedCount(messages: messages, draft: draft, isWorking: isWorking,
                               archiveNewest: archiveNewest(), author: author, working: working).text
    }

    static func textWithInspectedCount(messages: [ChatMessage], draft: String?, isWorking: Bool, archiveNewest: @autoclosure () -> ArchivedMessage?,
                                       author: ((UUID?) -> String?)? = nil, working: String? = nil) -> (text: String, inspectedCount: Int) {
        if let draft, case let value = plain(draft), !value.isEmpty { return ("Draft: " + value, 0) }
        if isWorking { return (working ?? ChatActivityPhase.thinking.label, 0) }
        var inspectedCount = 0
        for message in messages.reversed() {
            inspectedCount += 1
            guard message.role != .system && !message.isSilent, message.metadata[HerdrIntro.Key.kind] == nil else { continue }
            let passedOn = message.role == .user && message.metadata[HerdrBotRelay.Key.kind] != nil
            let body = plain(preview(message))
            let value = body.isEmpty ? (message.attachments.first.map { "Attachment: " + $0.name } ?? "") : body
            guard !value.isEmpty else { continue }
            return (prefixed(value, isUser: message.role == .user && !passedOn, author: message.role == .assistant ? author?(message.authorID) : nil), inspectedCount)
        }
        if let line = archiveNewest(), case let value = plain(line.text), !value.isEmpty {
            return (prefixed(value, isUser: line.role == "user", author: author == nil ? nil : line.author), inspectedCount)
        }
        return ("", inspectedCount)
    }

    /// The text a row reads as outside its transcript: a reply without its ```swarmhub fences, or, when the reply is
    /// only such a fence, that fence's line; any other row's own text.
    static func line(_ message: ChatMessage) -> String {
        // The note that asks the main bot to introduce itself is the agent's to read: a copied row or a quote says so.
        if message.role == .user, let intro = message.metadata[HerdrIntro.Key.kind] { return HerdrIntro.caption(bot: "the bot", again: intro == HerdrIntro.again) }
        // A message the app passed on for the agent reads as the words in it, without the lines for the agent.
        if message.role == .user, message.metadata[HerdrBotRelay.Key.kind] != nil {
            let shown = HerdrPassedOn(message.content)
            return shown.botName.map { "Asks for a new bot: \($0)" } ?? shown.body
        }
        guard message.role == .assistant else { return message.content }
        let visible = SwarmhubBlock.visibleText(message.finalText)
        if visible.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty, let block = SwarmhubSummary.lines(in: message.finalText).last { return block.summary }
        return visible
    }

    static func preview(_ message: ChatMessage) -> String {
        let visible = line(message)
        guard message.role == .assistant, visible.prefix(scanLimit).lowercased().contains("page-draft"),
              case .pageDraft(let draft) = ChatCardParser.parse(visible).first else { return visible }
        return draft.quotedText
    }

    private static func prefixed(_ value: String, isUser: Bool, author: String?) -> String {
        if isUser { return "You: " + value }
        if let author, !author.isEmpty { return author + ": " + value }
        return value
    }

    /// Markdown reduced to plain text with whitespace collapsed to single spaces.
    private static let plainRules: [(regex: NSRegularExpression, template: String)] = {
        let specs: [(String, String)] = [
            (#"```[^\n]*"#, " "),                       // code fence lines (language tag included)
            (#"!\[([^\]]*)\]\([^)]*\)"#, "$1"),          // images → alt text
            (#"\[([^\]]+)\]\([^)]*\)"#, "$1"),           // links → label
            (#"(?m)^\s{0,3}#{1,6}\s+"#, ""),             // headings
            (#"(?m)^\s{0,3}>\s?"#, ""),                  // block quotes
            (#"(?m)^\s*(?:[-*+]|\d+[.)])\s+"#, ""),      // list markers
            (#"(\*\*|__|~~)(.+?)\1"#, "$2"),             // bold, strikethrough
            (#"(?<![\w*])\*(?!\s)([^*\n]+?)\*(?![\w*])"#, "$1"), // *italic*
            (#"(?<!\w)_(?!\s)([^_\n]+?)_(?!\w)"#, "$1"),          // _italic_
            (#"`([^`]*)`"#, "$1"),                       // inline code
        ]
        return specs.compactMap { pattern, template in
            guard let regex = try? NSRegularExpression(pattern: pattern) else { return nil }
            return (regex, template)
        }
    }()

    private final class PlainCache: @unchecked Sendable {
        private let lock = NSLock()
        private var entries: [String: String] = [:]

        func get(_ key: String) -> String? {
            lock.lock(); defer { lock.unlock() }
            return entries[key]
        }

        func set(_ value: String, for key: String) {
            lock.lock(); defer { lock.unlock() }
            if entries.count >= 256 { entries.removeAll(keepingCapacity: true) }
            entries[key] = value
        }
    }

    private static let plainCache = PlainCache()

    static func plain(_ markdown: String) -> String {
        let key = markdown.count <= scanLimit ? markdown : String(markdown.prefix(scanLimit))
        if let cached = plainCache.get(key) { return cached }
        var text = key
        for (regex, template) in plainRules {
            let range = NSRange(location: 0, length: (text as NSString).length)
            text = regex.stringByReplacingMatches(in: text, options: [], range: range, withTemplate: template)
        }
        let cleaned = text.split(whereSeparator: { $0.isWhitespace }).joined(separator: " ")
        plainCache.set(cleaned, for: key)
        return cleaned
    }
}

/// Unsent composer text per chat (bot or group id), shared by the composers and the sidebar's "Draft:" line.
/// Its own object so typing re-renders the composer and only the edited chat's sidebar row, not the whole fleet.
@MainActor final class ComposerDrafts: ObservableObject {
    @MainActor final class Entry: ObservableObject {
        @Published fileprivate(set) var text: String
        init(_ text: String = "") { self.text = text }
    }

    @Published private(set) var texts: [UUID: String] = [:]
    private var entries: [UUID: Entry] = [:]

    func entry(for id: UUID) -> Entry {
        if let existing = entries[id] { return existing }
        let created = Entry(texts[id] ?? "")
        entries[id] = created
        return created
    }

    func text(for id: UUID) -> String { texts[id] ?? "" }
    func set(_ value: String, for id: UUID) {
        guard texts[id, default: ""] != value else { return }
        texts[id] = value.isEmpty ? nil : value
        if let entry = entries[id], entry.text != value {
            entry.text = value
        }
    }
}
