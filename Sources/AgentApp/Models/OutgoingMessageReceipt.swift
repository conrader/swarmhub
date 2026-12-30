import Foundation

/// WhatsApp-style outgoing message receipt state for human-authored user bubbles.
/// Strictly ordered so state progression is monotonic:
/// `pending` (clock) -> `sent` (single grey ✓) -> `delivered` (double grey ✓✓) -> `read` (double blue ✓✓).
enum OutgoingMessageReceipt: Int, Comparable, Equatable, Sendable {
    /// In-flight on this Mac before the SwarmHub server persists/acknowledges the message.
    case pending = 0
    /// Accepted/persisted by the SwarmHub server or queued in the workspace journal (single grey ✓).
    case sent = 1
    /// Dispatched/delivered into the bot runtime turn (double grey ✓✓).
    case delivered = 2
    /// Bot is actively processing, streaming, or has replied/acknowledged (double blue ✓✓).
    case read = 3

    static func < (lhs: Self, rhs: Self) -> Bool { lhs.rawValue < rhs.rawValue }

    /// Additive, backwards-compatible metadata keys persisted on outgoing user `ChatMessage` rows.
    static let deliveredKey = "herdrReceiptDelivered"
    static let readKey = "herdrReceiptRead"

    var accessibilityLabel: String {
        switch self {
        case .pending: "Sending"
        case .sent: "Sent"
        case .delivered: "Delivered"
        case .read: "Read"
        }
    }

    var accessibilityIdentifier: String {
        switch self {
        case .pending: "message.receipt.pending"
        case .sent: "message.receipt.sent"
        case .delivered: "message.receipt.delivered"
        case .read: "message.receipt.read"
        }
    }

    /// True for a human-authored outgoing message (excludes system rows and app-written relays/goals/intros).
    static func isHumanOutgoing(_ message: ChatMessage) -> Bool {
        message.role == .user
            && message.metadata[GoalKey.attempt] == nil
            && message.metadata[HerdrBotRelay.Key.kind] == nil
            && message.metadata[HerdrIntro.Key.kind] == nil
    }

    /// True when the message definitively failed to send (no false checkmark should be shown).
    static func isFailed(_ message: ChatMessage) -> Bool {
        HerdrMessageDelivery(message) == .failed
            || message.metadata[SteerKey.steer] == "failed"
            || message.metadata[AppStore.Submission.problem] != nil
            || message.turnState == .notSent
    }

    /// Resolves the receipt state for a single outgoing user message from real server/journal/SSE state.
    static func resolve(
        for message: ChatMessage,
        answerMessage: ChatMessage? = nil,
        hasFollowingAssistantReply: Bool = false
    ) -> OutgoingMessageReceipt? {
        guard isHumanOutgoing(message), !isFailed(message) else { return nil }
        if answerMessage?.turnState == .notSent { return nil }

        // 4. Read (double BLUE ✓✓): bot actively working, streaming output/tools, or explicitly replied.
        if message.metadata[readKey] == "1"
            || message.workspaceStatus?.state == "working"
            || HerdrMessageDelivery(message) == .delivered
            || answerShowsRead(answerMessage) {
            return .read
        }

        // 3. Delivered (double grey ✓✓): dispatched/delivered into the bot runtime turn.
        let isDelivered = message.metadata[deliveredKey] == "1"
            || HerdrMessageDelivery(message) == .sent
            || message.workspaceStatus?.state == "steer_accepted"
            || message.metadata[SteerKey.steer] == "delivered"
            || message.metadata[SteerKey.steer] == "server"
            || message.metadata[SteerKey.steer] == "goalContext"
            || answerShowsDelivered(answerMessage)
        if isDelivered {
            // Only promote to `.read` on a following assistant reply when this message was already
            // delivered (never while still pending locally or queued behind active work).
            if hasFollowingAssistantReply && !message.isQueuedUserMessage {
                return .read
            }
            return .delivered
        }

        // 2. Sent (single grey ✓): persisted by SwarmHub server / queued in server journal.
        if message.metadata[AppStore.herdrTaskIDKey] != nil
            || message.metadata["herdrJournal"] != nil
            || message.workspaceStatus != nil
            || message.workspaceConfirmedAt != nil
            || HerdrMessageDelivery(message) == .queued
            || HerdrMessageDelivery(message) == .acknowledged
            || message.metadata[SteerKey.steer] == "queued" {
            return .sent
        }

        // Local/non-Herdr turns stopped or cancelled before delivery should not stay stuck on a pending clock.
        if message.turnState == .stopped || answerMessage?.turnState == .stopped {
            return nil
        }

        // 1. Pending (subtle clock): still held locally or in-flight pre-ack.
        return .pending
    }

    /// Resolves the aggregate receipt for a coalesced outgoing bubble containing one or more messages.
    /// Uses the least-advanced member receipt so newly attached unread text never overstates delivery/read.
    /// Burst followers sharing the exact same `QuickAckKey.held` burst submission as their lead inherit
    /// the burst lead's resolved receipt when they have no independent submission status of their own.
    static func resolve(
        for group: [ChatMessage],
        answerByQuestionID: [UUID: ChatMessage] = [:],
        hasFollowingAssistantReply: Bool = false
    ) -> OutgoingMessageReceipt? {
        var burstLeadReceipts: [String: OutgoingMessageReceipt] = [:]
        var receipts: [OutgoingMessageReceipt] = []
        receipts.reserveCapacity(group.count)
        for msg in group {
            guard var resolved = resolve(
                for: msg,
                answerMessage: answerByQuestionID[msg.id],
                hasFollowingAssistantReply: hasFollowingAssistantReply
            ) else { continue }
            if let burstToken = msg.metadata[QuickAckKey.held], !burstToken.isEmpty {
                if let leadReceipt = burstLeadReceipts[burstToken] {
                    if resolved == .pending && leadReceipt > .pending {
                        resolved = leadReceipt
                    }
                } else {
                    burstLeadReceipts[burstToken] = resolved
                }
            }
            receipts.append(resolved)
        }
        return receipts.min()
    }

    private static func answerShowsRead(_ answer: ChatMessage?) -> Bool {
        guard let answer, answer.role == .assistant else { return false }
        if answer.turnState == .finished { return true }
        if !answer.content.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty { return true }
        if answer.activity != nil || answer.publishedResults != nil || !answer.attachments.isEmpty { return true }
        if let agent = answer.metadata[TurnKey.agent].flatMap(HerdrTurnStatus.init(code:)) {
            switch agent {
            case .working, .finishing: return true
            default: break
            }
        }
        return false
    }

    private static func answerShowsDelivered(_ answer: ChatMessage?) -> Bool {
        guard let answer, answer.role == .assistant else { return false }
        if let agent = answer.metadata[TurnKey.agent].flatMap(HerdrTurnStatus.init(code:)) {
            switch agent {
            case .delivered, .blocked, .personSent: return true
            default: break
            }
        }
        return false
    }
}

extension ChatMessage {
    /// Monotonically marks an outgoing user message as delivered to the bot runtime turn (double grey ✓✓).
    func markReceiptDelivered() {
        guard role == .user, metadata[OutgoingMessageReceipt.deliveredKey] != "1" else { return }
        metadata[OutgoingMessageReceipt.deliveredKey] = "1"
    }

    /// Monotonically marks an outgoing user message as read/actively processed by the bot (double blue ✓✓).
    func markReceiptRead() {
        guard role == .user else { return }
        let needsDelivered = metadata[OutgoingMessageReceipt.deliveredKey] != "1"
        let needsRead = metadata[OutgoingMessageReceipt.readKey] != "1"
        guard needsDelivered || needsRead else { return }
        var updated = metadata
        updated[OutgoingMessageReceipt.deliveredKey] = "1"
        updated[OutgoingMessageReceipt.readKey] = "1"
        metadata = updated
    }
}

/// Draws the lines of one held burst (not sent yet, going out together as one message) as one bubble. A message that
/// was sent on its own always keeps its own bubble, whether or not the bot has received, read or answered it.
enum OutgoingBubbleCoalescer {
    struct Projection {
        var followersByLeadID: [UUID: [ChatMessage]] = [:]
        var leadIDByFollowerID: [UUID: UUID] = [:]
        var hiddenIDs: Set<UUID> = []
        var hasFollowingAssistantReplyByID: Set<UUID> = []
    }

    /// True when an assistant row represents an actual reply (not an empty pre-read streaming placeholder).
    static func isVisibleAssistantReply(_ message: ChatMessage) -> Bool {
        guard message.role == .assistant else { return false }
        if message.turnState == .finished { return true }
        if !message.content.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty { return true }
        if message.activity != nil || message.publishedResults != nil || !message.attachments.isEmpty { return true }
        return false
    }

    /// True when both rows are lines of the same held burst. Receipts, a shared answer and the group stamps that
    /// earlier versions saved (`outgoingBubbleGroup`) say nothing about being sent together, so they never count.
    static func isSameUnsentBurst(_ lead: ChatMessage, _ next: ChatMessage) -> Bool {
        guard let burst = lead.metadata[QuickAckKey.held], !burst.isEmpty else { return false }
        return next.metadata[QuickAckKey.held] == burst && next.replyToID == lead.replyToID
    }

    /// Projects display coalescing over a transcript in O(N).
    static func project(_ transcript: [ChatMessage]) -> Projection {
        var result = Projection()

        // Pass 1 (reverse): find every user message that has a visible assistant reply after it.
        var seenAssistantReply = false
        for message in transcript.reversed() {
            if message.role == .assistant {
                if isVisibleAssistantReply(message) { seenAssistantReply = true }
            } else if message.role == .user && seenAssistantReply {
                result.hasFollowingAssistantReplyByID.insert(message.id)
            }
        }

        // Pass 2 (forward): join consecutive lines of one held burst.
        var lead: ChatMessage?
        for message in transcript {
            if message.role == .assistant {
                if isVisibleAssistantReply(message) { lead = nil }
                continue
            }
            if message.role == .system {
                if message.metadata[TurnWaitCopy.key] != "line" { lead = nil }
                continue
            }
            guard OutgoingMessageReceipt.isHumanOutgoing(message),
                  !OutgoingMessageReceipt.isFailed(message) else {
                lead = nil
                continue
            }
            if let lead, isSameUnsentBurst(lead, message) {
                result.followersByLeadID[lead.id, default: []].append(message)
                result.leadIDByFollowerID[message.id] = lead.id
                result.hiddenIDs.insert(message.id)
            } else {
                lead = message
            }
        }

        return result
    }

    /// Constrains a full-transcript coalescing projection to a mounted page so a follower is NEVER hidden
    /// when its lead message lies outside the currently mounted page (promoting the first in-page member
    /// of that group as the visible lead for the remaining in-page members).
    static func project(
        page: ArraySlice<ChatMessage>,
        from full: Projection
    ) -> Projection {
        guard !full.hiddenIDs.isEmpty else { return full }
        var pageIDs = Set<UUID>()
        pageIDs.reserveCapacity(page.count)
        for msg in page { pageIDs.insert(msg.id) }

        var result = Projection()
        result.hasFollowingAssistantReplyByID = full.hasFollowingAssistantReplyByID

        var handledGroups = Set<UUID>()
        for message in page {
            let groupRootID = full.leadIDByFollowerID[message.id] ?? message.id
            guard full.followersByLeadID[groupRootID] != nil else { continue }
            guard handledGroups.insert(groupRootID).inserted else { continue }

            let inPageFollowers = (full.followersByLeadID[groupRootID] ?? []).filter { pageIDs.contains($0.id) }
            if pageIDs.contains(groupRootID) {
                if !inPageFollowers.isEmpty {
                    result.followersByLeadID[groupRootID] = inPageFollowers
                    for f in inPageFollowers {
                        result.hiddenIDs.insert(f.id)
                        result.leadIDByFollowerID[f.id] = groupRootID
                    }
                }
            } else if let promotedLead = inPageFollowers.first {
                let remaining = Array(inPageFollowers.dropFirst())
                if !remaining.isEmpty {
                    result.followersByLeadID[promotedLead.id] = remaining
                    for f in remaining {
                        result.hiddenIDs.insert(f.id)
                        result.leadIDByFollowerID[f.id] = promotedLead.id
                    }
                }
            }
        }
        return result
    }
}

/// WhatsApp-style composer submission coordinator: clears draft & attachments immediately on submit,
/// restoring them ONLY if sending fails and no newer draft was typed in the meantime.
enum ComposerSendCoordinator {
    @MainActor
    @discardableResult
    static func submit(
        text: String,
        attachments: [ChatAttachment],
        clear: () -> Void,
        dispatch: (String, [ChatAttachment]) -> Bool,
        restore: (String, [ChatAttachment]) -> Void
    ) -> Bool {
        clear()
        let accepted = dispatch(text, attachments)
        if accepted {
            UIInteractionLog.shared.noteComposerSent()
        } else {
            restore(text, attachments)
        }
        return accepted
    }

    /// Restores a failed send's draft ONLY when the user has not started typing or attaching a newer message.
    @MainActor
    static func restoreIfEmpty(
        text: String,
        attachments: [ChatAttachment],
        into draft: inout String,
        attachments targetAttachments: inout [ChatAttachment]
    ) {
        guard draft.isEmpty && targetAttachments.isEmpty else { return }
        draft = text
        targetAttachments = attachments
    }
}
