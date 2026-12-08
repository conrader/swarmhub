import Foundation

/// The suggested next message of each direct chat, cached by the id of the message it was made for.
@MainActor final class SuggestionCache: ObservableObject {
    struct Entry: Equatable { let lastID: UUID; let text: String? }
    @Published fileprivate(set) var entries: [UUID: Entry] = [:]
    /// The message each bot was last asked about (answered or not), so one message is asked about once.
    var asked: [UUID: UUID] = [:]
    var missionTried: Set<UUID> = []
}

enum SuggestedMessage {
    static let lineLimit = 6, lineCharacters = 1000, missionLimit = 2000, sentenceLimit = 200
    static let choiceCount = 8, choiceCharacters = 300
}

extension AppStore {
    /// The suggestion for what the chat ends with now (nil: none, or it is for an older message).
    func suggestion(for bot: Bot) -> String? {
        guard let entry = suggestions.entries[bot.id], entry.lastID == suggestionLast(bot)?.id else { return nil }
        return entry.text
    }

    /// Asks the server for a suggestion when the chat shows a finished bot reply nobody has asked about yet. Called when
    /// the chat becomes visible (`opened`) and when a turn ends in it. Never for a group, a sample or a mock bot, while
    /// the bot streams, or when the composer has text; a failure leaves no suggestion and says nothing.
    func refreshSuggestion(for bot: Bot, opened: Bool = false) {
        guard bot.backend == .herdr, bot.sampleProfile == nil, !bot.isReadOnlyArchive, !bot.isDemo,
              selectedGroup == nil, selectedBot === bot, openConversation != nil,
              drafts.text(for: bot.id).trimmingCharacters(in: .whitespacesAndNewlines).isEmpty,
              turn(in: bot) == nil, !bot.messages.reversed().contains(where: \.isStreaming),
              let last = suggestionLast(bot), last.role == .assistant, last.turnState == nil || last.turnState == .finished,
              suggestions.asked[bot.id] != last.id,
              let client = try? herdrClient(for: herdrServer(for: bot)) else { return }
        suggestions.asked[bot.id] = last.id
        if opened { suggestions.missionTried.remove(bot.id) }
        let before = suggestionRows(bot).suffix(SuggestedMessage.lineLimit).map {
            (role: $0.role == .user ? "person" : "bot", text: Self.cut($0.content, SuggestedMessage.lineCharacters))
        }
        let choice = suggestionChoice(last, in: bot)
        let lastID = last.id, botID = bot.id
        Task { [weak self] in
            guard let self else { return }
            if self.herdrMissions[botID] == nil, !self.suggestions.missionTried.contains(botID) {
                self.suggestions.missionTried.insert(botID)
                _ = await self.loadMission(in: bot)
            }
            let mission = self.liveMission(for: bot).map { Self.cut($0.objective.trimmingCharacters(in: .whitespacesAndNewlines), SuggestedMessage.missionLimit) }
            let answer: String?
            do {
                answer = try await client.suggest(bot: botID, lastID: lastID, mission: mission?.isEmpty == false ? mission : nil, before: before, choice: choice)
            } catch {
                // A failure may be passing: the next trigger asks again. An empty answer is an answer and stays asked.
                if self.suggestions.asked[botID] == lastID { self.suggestions.asked[botID] = nil }
                return
            }
            let line = answer?.trimmingCharacters(in: .whitespacesAndNewlines)
            let usable = line.flatMap { $0.isEmpty || $0.count > SuggestedMessage.sentenceLimit || $0.contains(where: \.isNewline) ? nil : $0 }
            // Only the message that was asked about may be shown, and only if the chat still ends with it.
            guard self.suggestionLast(bot)?.id == lastID else { return }
            self.suggestions.entries[botID] = SuggestionCache.Entry(lastID: lastID, text: usable)
            // The composer reads the cache through the store, which nothing else observes: tell the views.
            self.objectWillChange.send()
        }
    }

    /// At most `limit` Unicode scalars (the server counts `chars()`).
    private static func cut(_ text: String, _ limit: Int) -> String {
        text.unicodeScalars.count <= limit ? text : String(String.UnicodeScalarView(text.unicodeScalars.prefix(limit)))
    }

    /// Forgets what was cached for a bot that is gone.
    func forgetSuggestion(for bot: Bot) { objectWillChange.send(); suggestions.entries[bot.id] = nil; suggestions.asked[bot.id] = nil; suggestions.missionTried.remove(bot.id) }

    private func suggestionKept(_ row: ChatMessage) -> Bool {
        (row.role == .user || row.role == .assistant) && !row.isSteer && row.metadata[TurnWaitCopy.key] != "line" && !row.content.isEmpty
    }

    /// The newest row `suggestionRows` keeps, found from the end without filtering the chat.
    private func suggestionLast(_ bot: Bot) -> ChatMessage? { bot.messages.last(where: suggestionKept) }

    /// The person/bot messages of the chat, without steers and the app's own waiting lines (newest `limit` only).
    private func suggestionRows(_ bot: Bot) -> [ChatMessage] {
        var rows: [ChatMessage] = []
        rows.reserveCapacity(SuggestedMessage.lineLimit)
        for message in bot.messages.reversed() where suggestionKept(message) {
            rows.append(message)
            if rows.count == SuggestedMessage.lineLimit { break }
        }
        rows.reverse()
        return rows
    }

    /// The options of the open choice card in the bot's last reply, if it has one.
    private func suggestionChoice(_ row: ChatMessage, in bot: Bot) -> [String]? {
        // Nothing before `row` can open or close a choice card emitted by `row`.
        guard let index = bot.messages.lastIndex(where: { $0 === row }) else { return nil }
        let tail = Array(bot.messages[index...])
        let open = OpenCardIndex().cards(in: tail, revision: 1).filter { $0.messageID == row.id && $0.kind.isChoice }
        guard let card = open.first else { return nil }
        var options: [String] = []
        if card.kind == .inferredChoice {
            options = ChatChoiceInference.options(in: row.content)?.map(\.label) ?? []
        } else if let index = Int(card.key.dropFirst("picked.".count)) {
            let blocks = ChatCardParser.parseVisibleReply(row.content)
            guard blocks.indices.contains(index) else { return nil }
            switch blocks[index] {
            case .choices(_, let list, _, _): options = list
            case .multiChoices(_, let list): options = list
            default: break
            }
        }
        let cut = options.prefix(SuggestedMessage.choiceCount).map { Self.cut($0, SuggestedMessage.choiceCharacters) }
        return cut.isEmpty ? nil : cut
    }
}
