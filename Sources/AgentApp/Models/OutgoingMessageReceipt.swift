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
    /// Root user message ID when an outgoing message was sent while the previous outgoing bubble was still unread.
    static let attachedToKey = "outgoingBubbleGroup"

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

        // 4. Read (double BLUE ✓✓): bot actively working, streaming output/tools, or replied.
        if message.metadata[readKey] == "1"
            || hasFollowingAssistantReply
            || message.workspaceStatus?.state == "working"
            || HerdrMessageDelivery(message) == .delivered
            || answerShowsRead(answerMessage) {
            return .read
        }

        // 3. Delivered (double grey ✓✓): dispatched/delivered into the bot runtime turn.
        if message.metadata[deliveredKey] == "1"
            || HerdrMessageDelivery(message) == .sent
            || message.workspaceStatus?.state == "steer_accepted"
            || message.metadata[SteerKey.steer] == "delivered"
            || message.metadata[SteerKey.steer] == "server"
            || answerShowsDelivered(answerMessage) {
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

        // 1. Pending (subtle clock): still held locally or in-flight pre-ack.
        return .pending
    }

    /// Resolves the aggregate receipt for a coalesced outgoing bubble containing one or more messages.
    /// Uses the least-advanced member receipt so newly attached unread text never overstates delivery/read.
    static func resolve(
        for group: [ChatMessage],
        answerByQuestionID: [UUID: ChatMessage] = [:],
        hasFollowingAssistantReply: Bool = false
    ) -> OutgoingMessageReceipt? {
        let receipts = group.compactMap { msg in
            resolve(
                for: msg,
                answerMessage: answerByQuestionID[msg.id],
                hasFollowingAssistantReply: hasFollowingAssistantReply
            )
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

/// Coalesces consecutive outgoing user messages into one expanding bubble until the bubble is read (blue ✓✓)
/// or a bot reply appears after it. Works identically for optimistic local sends and reconciled journal items.
enum OutgoingBubbleCoalescer {
    struct Projection {
        var followersByLeadID: [UUID: [ChatMessage]] = [:]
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

    /// Returns the root outgoing user message to attach a newly sent message to, if the latest outgoing bubble
    /// is still unread (pending / sent / delivered) and no bot reply has appeared after it.
    static func unreadGroupRoot(
        in messages: [ChatMessage],
        replyToID: UUID? = nil
    ) -> String? {
        guard replyToID == nil else { return nil }
        for message in messages.reversed() {
            if message.isSilent || message.hidesQueuedReplyPlaceholder { continue }
            if message.role == .system {
                if message.metadata[TurnWaitCopy.key] == "line" { continue }
                // A warning/status system line breaks coalescing.
                return nil
            }
            if message.role == .assistant {
                if isVisibleAssistantReply(message) { return nil }
                // Empty pre-read streaming placeholder: if it already entered working/finishing, the trigger is read.
                if let agent = message.metadata[TurnKey.agent].flatMap(HerdrTurnStatus.init(code:)) {
                    switch agent {
                    case .working, .finishing: return nil
                    default: break
                    }
                }
                continue
            }
            guard OutgoingMessageReceipt.isHumanOutgoing(message),
                  !OutgoingMessageReceipt.isFailed(message),
                  message.replyToID == nil else { return nil }
            let receipt = OutgoingMessageReceipt.resolve(for: message)
            guard receipt != nil, receipt != .read else { return nil }
            return message.metadata[OutgoingMessageReceipt.attachedToKey] ?? message.id.uuidString
        }
        return nil
    }

    /// Projects display coalescing over a transcript in O(N).
    static func project(
        _ transcript: [ChatMessage],
        answerByQuestionID: [UUID: ChatMessage]
    ) -> Projection {
        var result = Projection()

        // Pass 1 (reverse): find every user message that has a visible assistant reply after it.
        var seenAssistantReply = false
        for message in transcript.reversed() {
            if isVisibleAssistantReply(message) {
                seenAssistantReply = true
            } else if message.role == .user && seenAssistantReply {
                result.hasFollowingAssistantReplyByID.insert(message.id)
            }
        }

        // Pass 2 (forward): coalesce consecutive outgoing user messages while the lead bubble is unread,
        // or when explicitly attached before read (preserving the merged bubble after it turns blue ✓✓),
        // or when reconciled journal tasks share the exact same bot reply.
        var lead: ChatMessage?
        var leadGroupID: String?
        var leadMembers: [ChatMessage] = []

        func resetLead() {
            lead = nil
            leadGroupID = nil
            leadMembers = []
        }

        for message in transcript {
            if message.role == .assistant {
                if isVisibleAssistantReply(message) { resetLead() }
                continue
            }
            if message.role == .system {
                if message.metadata[TurnWaitCopy.key] != "line" { resetLead() }
                continue
            }
            guard OutgoingMessageReceipt.isHumanOutgoing(message),
                  !OutgoingMessageReceipt.isFailed(message) else {
                resetLead()
                continue
            }

            if let currentLead = lead, let currentGroupID = leadGroupID {
                let explicitMatch = message.metadata[OutgoingMessageReceipt.attachedToKey] == currentGroupID
                let sharedAnswerMatch: Bool = {
                    guard message.replyToID == nil, currentLead.replyToID == nil,
                          let a1 = answerByQuestionID[currentLead.id],
                          let a2 = answerByQuestionID[message.id] else { return false }
                    return a1.id == a2.id
                }()
                let implicitUnreadMatch: Bool = {
                    guard message.replyToID == nil, currentLead.replyToID == nil else { return false }
                    // Reconciled or local consecutive outgoing user messages before any read/reply:
                    return leadMembers.allSatisfy { member in
                        let r = OutgoingMessageReceipt.resolve(
                            for: member,
                            answerMessage: answerByQuestionID[member.id],
                            hasFollowingAssistantReply: result.hasFollowingAssistantReplyByID.contains(member.id)
                        )
                        return r != nil && r != .read
                    }
                }()

                if explicitMatch || sharedAnswerMatch || implicitUnreadMatch {
                    result.followersByLeadID[currentLead.id, default: []].append(message)
                    result.hiddenIDs.insert(message.id)
                    leadMembers.append(message)
                    continue
                }
            }

            lead = message
            leadGroupID = message.metadata[OutgoingMessageReceipt.attachedToKey] ?? message.id.uuidString
            leadMembers = [message]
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
        if !accepted {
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
