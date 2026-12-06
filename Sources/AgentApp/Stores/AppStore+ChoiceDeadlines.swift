import AppKit
import Foundation
import UserNotifications

extension ChoiceReply {
    /// On the person's answer row: the workspace server sent the card's default for them, this many minutes after
    /// the card came. The app itself never answers a card.
    static let automaticKey = "answeredChoiceAutomatically"
    /// The team history code of a default the server sent (`bots/card_defaults.rs`).
    static let serverDefaultCode = "choice_default"
    /// How the server words that history line: "Chosen automatically after 45 min: Revert #382".
    static let serverDefaultLead = "Chosen automatically after "

    /// "Chosen automatically after 45 min", for an answer the server sent when its card's deadline passed.
    static func automaticCaption(_ message: ChatMessage) -> String? {
        guard message.role == .user, let minutes = message.metadata[automaticKey].flatMap(Int.init) else { return nil }
        return "Chosen automatically after \(ChoiceFallback.span(minutes))"
    }

    /// The minutes and the option of a server's "Chosen automatically after 45 min: Revert #382" line.
    static func serverDefault(_ text: String) -> (minutes: Int, option: String)? {
        guard text.hasPrefix(serverDefaultLead) else { return nil }
        let rest = text.dropFirst(serverDefaultLead.count)
        guard let colon = rest.range(of: ": "), let minutes = ChoiceFallback.duration(String(rest[..<colon.lowerBound])) else { return nil }
        let option = String(rest[colon.upperBound...]).trimmingCharacters(in: .whitespacesAndNewlines)
        return option.isEmpty ? nil : (minutes, option)
    }
}

extension ChoiceFallback {
    /// The server level that answers a card's default by itself (`API` 4 in `update.rs`).
    static let serverLevel = 4
    /// The server level from which bots name a `recommended:` option (a mark only, never a default).
    static let recommendationLevel = 5
    /// The recommendation a card marks: none on an older server, whose bots were never told what it means.
    static func marked(_ recommended: String?, serverLevel: Int?) -> String? {
        (serverLevel ?? 0) >= recommendationLevel ? recommended : nil
    }

    /// When the server counts the deadline from: the reply's end, not its start (a long turn would eat into it).
    static func posted(_ message: ChatMessage) -> Date {
        message.createdAt.addingTimeInterval(TimeInterval(message.runSummary?.seconds ?? 0))
    }
}

extension AppStore {
    /// Whether the workspace server of the bot a card belongs to sends the card's default when nobody answers.
    /// An older (or not yet checked) server does not: the card then promises no countdown.
    /// Only direct bot chats support server-sent choice defaults; group chats keep default delivery gated off.
    func serverAnswersChoiceDefaults(_ target: ConversationActionTarget?, updates: SoftwareUpdateModel = .shared) -> Bool {
        guard case .bot? = target else { return false }
        return (serverLevel(target, updates: updates) ?? 0) >= ChoiceFallback.serverLevel
    }

    /// The API level of the workspace server of the bot a card belongs to (direct or group author), once checked.
    func serverLevel(_ target: ConversationActionTarget?, updates: SoftwareUpdateModel = .shared) -> Int? {
        let botID: UUID
        switch target {
        case .bot(let id): botID = id
        case .group(_, let id): botID = id
        case nil: return nil
        }
        guard let bot = bots.first(where: { $0.id == botID }), bot.backend == .herdr else { return nil }
        return updates.state(for: herdrServer(for: bot)).bridge?.api
    }

    /// Shows a default the server sent for the person as their answer to the card: the row a click makes (same
    /// reply, card key and quote), marked "Chosen automatically after N min". `waiting`: the card's reply may still
    /// be on its way (an earlier history line was held back), so a card not found yet is looked for again later.
    /// Returns whether anything changed.
    func applyServerChoiceDefault(_ item: HerdrClient.TeamPage.Entry, entry: String, to bot: Bot, server: HerdrServer,
                                  waiting: Bool) -> Bool {
        guard !bot.messages.contains(where: { $0.metadata["herdrTeamEntry"] == entry }),
              let (minutes, option) = ChoiceReply.serverDefault(item.text) else { return false }
        let journal = item.journal.map { "\(server.id):\($0)" }
        let source = bot.messages.last { row in
            row.role == .assistant && journal.map { row.metadata["herdrJournal"]?.split(separator: " ").contains(Substring($0)) == true } == true
        } ?? bot.messages.last { $0.role == .assistant && ChoiceFallback.blocksWork($0.content) && Self.defaultCard(in: $0, option: option) != nil }
        var metadata = ["herdrTeamEntry": entry, ChoiceReply.automaticKey: String(minutes)]
        var replyTo: UUID?
        if let source, let (index, question) = Self.defaultCard(in: source, option: option) {
            let key = "picked.\(index)"
            metadata[ChoiceReply.cardKey] = key
            metadata[ChoiceReply.quoteKey] = "\(bot.name): \(String(question.suffix(1200)))"
            if source.metadata[key] == nil { source.metadata[key] = option }
            replyTo = source.id
        } else if waiting {
            return false
        }
        let row = ChatMessage(role: .user, content: option, createdAt: Date(timeIntervalSince1970: Double(item.atMs) / 1000),
                              metadata: metadata, replyToID: replyTo)
        TranscriptHistory.insert(row, into: &bot.messages, server: server.id, entry: item.id, followup: false, journal: nil, receivedAt: now())
        return true
    }

    /// The block index and question of the reply's card whose default is `option`: the first such card the person
    /// has not answered, else the first such card.
    static func defaultCard(in source: ChatMessage, option: String) -> (index: Int, question: String)? {
        let blocks = ChatCardParser.parseVisibleReply(source.content)
        let cards = blocks.enumerated().compactMap { index, block -> (index: Int, question: String)? in
            guard case .choices(let prompt, let options, let fallback?, _) = block, fallback.option == option else { return nil }
            if !prompt.isEmpty { return (index, prompt) }
            if index > 0, case .markdown(let prose) = blocks[index - 1] { return (index, prose.trimmingCharacters(in: .whitespacesAndNewlines)) }
            return (index, "Choice \(index + 1) (\(options.joined(separator: " / ")))")
        }
        return cards.first { source.metadata["picked.\($0.index)"] == nil } ?? cards.first
    }

    /// A notification for a reply whose card blocks work, even when this bot's (or group's) notifications are off:
    /// the person's global switch still decides, and nothing is shown while the app is in front.
    func notifyBlockingCard(bot: Bot, group: GroupChat? = nil, reply: ChatMessage) {
        guard Bundle.main.bundleIdentifier != nil, UserDefaults.standard.bool(forKey: "notifications"),
              let app = NSApp, !app.isActive else { return }
        let content = UNMutableNotificationContent()
        content.title = group.map { "\(bot.name) in \($0.name) is waiting for you" } ?? "\(bot.name) is waiting for you"
        content.body = String(Self.blockingCardLine(reply.content).prefix(180))
        content.sound = .default
        UNUserNotificationCenter.current().add(.init(identifier: UUID().uuidString, content: content, trigger: nil))
    }

    /// The question of the reply's first card with a default, and what happens without an answer.
    static func blockingCardLine(_ content: String) -> String {
        let blocks = ChatCardParser.parseVisibleReply(content)
        for (index, block) in blocks.enumerated() {
            guard case .choices(let prompt, _, let fallback?, _) = block else { continue }
            var question = prompt
            if question.isEmpty, index > 0, case .markdown(let prose) = blocks[index - 1] {
                question = prose.split(separator: "\n").last.map(String.init) ?? ""
            }
            return [question, "Without an answer: \(fallback.option) after \(ChoiceFallback.span(fallback.minutes))."]
                .filter { !$0.isEmpty }.joined(separator: " ")
        }
        return SwarmhubBlock.visibleText(content)
    }
}
