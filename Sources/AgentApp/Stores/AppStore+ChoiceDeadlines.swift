import AppKit
import Foundation
import UserNotifications

extension ChoiceReply {
    /// On the person's answer row: the card's default was sent for them, this many minutes after the card came.
    static let automaticKey = "answeredChoiceAutomatically"

    /// "Chosen automatically after 45 min", for an answer the app sent when its card's deadline passed.
    static func automaticCaption(_ message: ChatMessage) -> String? {
        guard message.role == .user, let minutes = message.metadata[automaticKey].flatMap(Int.init) else { return nil }
        return "Chosen automatically after \(ChoiceFallback.span(minutes))"
    }
}

extension AppStore {
    /// How many of a conversation's newest messages are looked at for a card whose default is due. A default's
    /// deadline is minutes or hours away, so its card is among the newest rows.
    static let choiceDeadlineWindow = 80

    /// Answers each `choices` card whose `default:` deadline has passed with nobody answering it: the default goes
    /// out exactly as the person's click on it would (same reply, same card key), marked "chosen automatically".
    /// An answer the person gave first, by click or by a reply to the card, leaves the card alone. A card more than
    /// `ChoiceFallback.lateLimit` past its deadline (the Mac was off) is left for the person. Returns how many it answered.
    @discardableResult func answerOverdueChoices() -> Int {
        guard storeRestoreOffer == nil else { return 0 }
        let now = now()
        var answered = 0
        let conversations: [(any Conversation, (ChatMessage) -> ConversationActionTarget?)] =
            bots.map { bot in (bot, { _ in .bot(botID: bot.id) }) } +
            groups.map { group in (group, { message in message.authorID.map { .group(groupID: group.id, botID: $0) } }) }
        for (conversation, target) in conversations {
            for source in conversation.messages.suffix(Self.choiceDeadlineWindow)
            where source.role == .assistant && ChoiceFallback.blocksWork(source.content) {
                // An agent waiting at a prompt takes no answer: a click would show an error, the loop would repeat it.
                guard let target = target(source),
                      let (bot, _) = actionConversation(target), !herdrWaits(bot, in: conversation as? GroupChat).waits else { continue }
                let shown = source.content
                for (index, block) in ChatCardParser.parseVisibleReply(shown).enumerated() {
                    guard case .choices(_, let options, let fallback?) = block else { continue }
                    let due = fallback.deadline(after: source.createdAt)
                    guard now >= due, now.timeIntervalSince(due) <= ChoiceFallback.lateLimit,
                          choiceStatus(source, target: target, key: "picked.\(index)", binary: ChoiceReply.isYesNo(options)).enabled,
                          performCardAction(target: target, sourceID: source.id, index: index, expected: block,
                                            choice: .option(fallback.option), shownContent: shown, automatically: fallback)
                    else { continue }
                    answered += 1
                }
            }
        }
        return answered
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
            guard case .choices(let prompt, _, let fallback?) = block else { continue }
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
