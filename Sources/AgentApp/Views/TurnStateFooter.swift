import SwiftUI

/// The status and recovery actions beneath an interrupted reply.
struct TurnStateFooter: View {
    let message: ChatMessage

    static func isShown(for message: ChatMessage) -> Bool {
        guard message.role == .assistant, !message.isStreaming else { return false }
        return text(for: message) != nil
    }

    static func text(for message: ChatMessage) -> String? {
        if message.hidesQueuedReplyPlaceholder { return nil }
        if message.turnState == .incomplete {
            if message.deliveryReceipt?.personQueued == true {
                if let warning = message.metadata[HerdrMessageDelivery.runtimeWarningKey] { return warning }
                if message.metadata[HerdrMessageDelivery.workspaceWarningKey] == "1" {
                    return L10n.tr("Workspace connection was interrupted. Provider connection status is unknown.")
                }
            } else if message.checkingSavedReply {
                return L10n.tr("Checking the workspace for your reply…")
            }
        }
        let empty = message.content.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
        let base = TurnOutcome.footer(state: message.turnState, why: message.metadata[TurnKey.why], ambiguous: message.metadata[TurnKey.ambiguous] == "1", empty: empty)
        return base
    }

    static func retryTitle(for message: ChatMessage) -> String {
        if message.metadata[TurnKey.retry] == "confirm" { return L10n.tr("Send again (it may arrive twice)") }
        if message.turnState == .incomplete { return L10n.tr("Send again") }
        return L10n.tr("Retry")
    }

    var body: some View {
        StoreAware { relay in
            TurnStateFooterBody(store: relay.store, message: message)
        }
    }
}

private struct TurnStateFooterBody: View {
    let store: AppStore
    @ObservedObject var message: ChatMessage

    var body: some View {
        HStack(alignment: .firstTextBaseline, spacing: 8) {
            if let text = TurnStateFooter.text(for: message) {
                if message.isConfirmedSendFailure {
                    Label(text, systemImage: "exclamationmark.circle").foregroundStyle(AppColor.failure)
                } else {
                    Text(text)
                }
            }
            if (message.metadata[TurnKey.deliveryRetryTarget] == nil || message.authorID != nil), store.canRetry(message) {
                Button { store.retry(message) } label: {
                    Text(TurnStateFooter.retryTitle(for: message)).fontWeight(.medium).foregroundStyle(Color.accentColor)
                }
                    .onChange(of: message.metadata[TurnKey.retry]) { _, step in
                        if step == "confirm" { AccessibilityNotification.Announcement(TurnStateFooter.retryTitle(for: message)).post() }
                    }
            }
        }
        .buttonStyle(.plain).font(.caption).foregroundStyle(AppColor.secondaryText)
    }
}

extension ChatMessage {
    var needsTurnAttention: Bool {
        !isStreaming && (stopUnconfirmed || turnState == .notSent || (turnState == .incomplete && !checkingSavedReply))
    }

    /// How Needs Attention names a delivery or reply that needs the person.
    var turnAttentionDetail: String {
        if failedSteerRecipient != nil { return TurnKey.notSentLabel }
        if stopUnconfirmed { return L10n.tr("Stop unconfirmed") }
        if turnState == .notSent && metadata[TurnKey.ambiguous] == "1" { return L10n.tr("Delivery unconfirmed") }
        return turnState == .notSent ? TurnKey.notSentLabel : L10n.tr("Reply is incomplete")
    }
}

extension AppStore {
    /// Also used by the sidebar when a confirmed failure takes the badge slot.
    func needsAttention(_ bot: Bot) -> Bool {
        let chat = SidebarChat.bot(bot)
        // An agent that waits for an answer in its terminal needs the person, whatever its last reply says.
        if let prompt = herdrPrompts[bot.id], !isDismissed(.prompt(prompt, of: bot, in: chat)) { return true }
        if pendingHerdrSleepRequests(for: bot).contains(where: { !isDismissed(.sleep($0, in: chat)) }) { return true }
        // A question, draft message or Page draft that waits for an answer, anywhere in the chat.
        if attentionCache.openCards(in: chat).contains(where: { !isDismissed(.card($0, in: chat)) }) { return true }
        return attentionCache.turnAttentionRows(in: chat).contains { !isDismissed(.turn($0, in: chat)) }
    }

    func hasConfirmedSendFailure(_ bot: Bot) -> Bool {
        func hasFailure(in chat: SidebarChat, author: UUID? = nil) -> Bool {
            attentionCache.turnAttentionRows(in: chat).contains {
                $0.isConfirmedSendFailure && (author == nil || ($0.failedSteerRecipient ?? $0.authorID) == author)
                    && !isDismissed(.turn($0, in: chat))
            }
        }
        if hasFailure(in: .bot(bot)) { return true }
        return groups.contains { !$0.isHidden && $0.memberIDs.contains(bot.id) && hasFailure(in: .group($0), author: bot.id) }
    }
}
