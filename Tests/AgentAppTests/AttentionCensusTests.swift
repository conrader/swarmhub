import Foundation
import Testing
@testable import AgentApp

/// Opt-in, read-only census of a real store: `ATTENTION_CENSUS=/path/to/store.json swift test --filter AttentionCensus`.
/// Prints bot names and counts only. The store is copied first and opened read-only.
@Suite(.serialized) @MainActor struct AttentionCensusTests {
    @Test func census() throws {
        guard let path = ProcessInfo.processInfo.environment["ATTENTION_CENSUS"] else { return }
        let copy = temporaryStore()
        try FileManager.default.createDirectory(at: copy.deletingLastPathComponent(), withIntermediateDirectories: true)
        try FileManager.default.copyItem(at: URL(fileURLWithPath: path), to: copy)
        let store = AppStore(storeURL: copy, autoStart: false, readOnly: true, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
        var lines: [String] = []
        func census(_ name: String, _ conversation: any Conversation, target: (ChatMessage) -> ConversationActionTarget?) {
            var counts: [String: Int] = [:]
            let lastUser = conversation.messages.lastIndex { $0.role == .user } ?? -1
            for (position, message) in conversation.messages.enumerated() where message.role == .assistant {
                guard let target = target(message) else { continue }
                let blocks = ChatCardParser.parseVisibleReply(message.content)
                var explicit = false
                for (index, block) in blocks.enumerated() {
                    switch block {
                    case .choices(_, let options, _, _):
                        explicit = true
                        let open = store.choiceStatus(message, target: target, key: "picked.\(index)", binary: ChoiceReply.isYesNo(options)).enabled
                        counts["choices." + (open ? "open" : "answered"), default: 0] += 1
                    case .multiChoices:
                        explicit = true
                        let open = store.choiceStatus(message, target: target, key: "picked.\(index)", binary: false).enabled
                        counts["multi." + (open ? "open" : "answered"), default: 0] += 1
                    case .pageDraft:
                        explicit = true
                        let open = store.choiceStatus(message, target: target, key: "pageReview.\(index)", binary: false).enabled
                        counts["page." + (open ? "open" : "answered"), default: 0] += 1
                    case .draft(let draft):
                        explicit = true
                        let open = message.metadata["draftSent.\(index)"] == nil
                        counts["draft[\(draft.channel ?? "-")]." + (open ? "open" : "sent"), default: 0] += 1
                    default: break
                    }
                }
                if !explicit, let options = ChatChoiceInference.options(in: message.content) {
                    let open = store.choiceStatus(message, target: target, key: ChatChoiceInference.answerKey,
                                                  binary: ChoiceReply.isYesNo(options.map(\.label))).enabled
                    counts["inferred." + (open ? (position > lastUser ? "open.latest" : "open.superseded") : "answered"), default: 0] += 1
                }
            }
            if !counts.isEmpty {
                lines.append("\(name) rows=\(conversation.messages.count) " + counts.sorted { $0.key < $1.key }.map { "\($0.key)=\($0.value)" }.joined(separator: " "))
            }
        }
        for bot in store.bots where !bot.isHidden { census(bot.name, bot) { _ in .bot(botID: bot.id) } }
        for group in store.groups where !group.isHidden {
            census("group:" + group.name, group) { message in message.authorID.map { .group(groupID: group.id, botID: $0) } }
        }
        let clock = ContinuousClock()
        var attention: [WorkspaceActivityItem] = []
        let first = clock.measure { attention = store.attentionCache.snapshot([:]).attention }
        store.objectWillChange.send()
        let second = clock.measure { _ = store.attentionCache.snapshot([:]) }
        let before = attention.filter { $0.actionCount - $0.cards.count > 0 }
        lines.append("BEFORE (without cards) rows=\(before.count) count=\(before.reduce(0) { $0 + $1.actionCount - $1.cards.count })")
        lines.append("AFTER rows=\(attention.count) count=\(attention.reduce(0) { $0 + $1.actionCount }) first=\(first) rebuild=\(second) parsed=\(store.attentionCache.parsedRows)")
        for row in attention {
            let kinds = Dictionary(grouping: row.cards, by: \.kind.rawValue).mapValues(\.count).sorted { $0.key < $1.key }
            lines.append("  \(row.chat.displayName): other=\(row.actionCount - row.cards.count) cards " + kinds.map { "\($0.key)=\($0.value)" }.joined(separator: " "))
        }
        lines.append("ATTENTION end")
        print("CENSUS\n" + lines.joined(separator: "\n"))
    }
}
