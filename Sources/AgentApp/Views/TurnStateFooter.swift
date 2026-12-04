import SwiftUI

/// P16: the line under a reply row that did not simply finish: its state, Refresh (incomplete rows), Retry (not-sent rows),
/// Plain, no animation.
struct TurnStateFooter: View {
    @EnvironmentObject private var store: AppStore
    @ObservedObject var message: ChatMessage

    static func isShown(for message: ChatMessage) -> Bool {
        guard message.role == .assistant, !message.isStreaming else { return false }
        return text(for: message) != nil
    }

    static func text(for message: ChatMessage) -> String? {
        if message.checkingSavedReply && message.turnState == .incomplete { return "Checking the workspace for your reply…" }
        let empty = message.content.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
        let base = TurnOutcome.footer(state: message.turnState, why: message.metadata[TurnKey.why], ambiguous: message.metadata[TurnKey.ambiguous] == "1", empty: empty)
        return base
    }

    static func retryTitle(for message: ChatMessage) -> String {
        message.metadata[TurnKey.retry] == "confirm" ? "Send again (it may arrive twice)" : "Retry"
    }

    var body: some View {
        HStack(spacing: 10) {
            if let text = Self.text(for: message) { Text(text) }
            if message.turnState == .notSent, store.canRetry(message) {
                Button(Self.retryTitle(for: message)) { store.retry(message) }
                    .onChange(of: message.metadata[TurnKey.retry]) { _, step in
                        if step == "confirm" { AccessibilityNotification.Announcement(Self.retryTitle(for: message)).post() }
                    }
            }
        }
        .buttonStyle(.plain).font(.caption2).foregroundStyle(.secondary)
    }
}

extension ChatMessage {
    var needsTurnAttention: Bool {
        !isStreaming && (stopUnconfirmed || turnState == .notSent || (turnState == .incomplete && !checkingSavedReply))
    }
}

extension AppStore {
    /// The sidebar badge covers undelivered messages, incomplete replies, unconfirmed stops and unanswered cards.
    func needsAttention(_ bot: Bot) -> Bool {
        // An agent that waits for an answer in its terminal needs the person, whatever its last reply says.
        if herdrPrompts[bot.id] != nil || !pendingHerdrSleepRequests(for: bot).isEmpty { return true }
        // A question, draft message or Page draft that waits for an answer, anywhere in the chat.
        if !attentionCache.openCards(in: .bot(bot)).isEmpty { return true }
        return bot.messages.last(where: { $0.role == .assistant })?.needsTurnAttention == true
    }
}
