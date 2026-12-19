import SwiftUI

/// WhatsApp-style receipt progression for an outgoing user message.
enum OutgoingReceiptStatus: Int, Comparable, Equatable, Sendable {
    /// Local outbox item not yet acknowledged by the server (`.waiting` or `.sending`).
    case pending = 0
    /// Server accepted and queued the message in the journal (`.queued` / journal `state == "pending"`).
    case sent = 1
    /// Server dispatched the message to the bot runtime (`.accepted` / journal `state == "sent"`).
    case delivered = 2
    /// Bot began responding (live draft/tools/steps) or replied (`answerID != nil` or a later `.bot` line).
    case read = 3

    static func < (lhs: Self, rhs: Self) -> Bool {
        lhs.rawValue < rhs.rawValue
    }

    var accessibilityLabel: String {
        switch self {
        case .pending: "Sending"
        case .sent: "Sent"
        case .delivered: "Delivered"
        case .read: "Read"
        }
    }

    var accessibilityIdentifierSuffix: String {
        switch self {
        case .pending: "pending"
        case .sent: "sent"
        case .delivered: "delivered"
        case .read: "read"
        }
    }
}

/// Live-turn read cues derived from existing `MobileStore` SSE / workspace state.
struct OutgoingReadSignal: Equatable, Sendable {
    /// True while the bot is actively streaming a reply draft, running tools, or updating live checklist steps.
    var botBeganResponding: Bool = false
    /// Active human task journal ID reported by the live agent, when known.
    var activeHumanTask: Int? = nil
}

/// A rendered transcript row after coalescing consecutive unread outgoing user messages into one expanding bubble.
struct CoalescedTimelineEntry: Identifiable, Equatable {
    /// Stable SwiftUI identity: day header ID, single line `displayID`, or the first line's `displayID` in a coalesced bubble.
    let id: String
    var dayTitle: String? = nil
    /// Representative line for rendering (`text` joins non-empty coalesced texts with `"\n"`).
    var line: ChatLine? = nil
    /// Underlying source lines in chronological order (1 for normal rows, 2+ for coalesced outgoing bubbles).
    var lines: [ChatLine] = []
    /// Non-empty message texts inside a coalesced outgoing bubble (empty for non-coalesced rows).
    var coalescedTexts: [String] = []
    /// Formatted timestamp string (the latest attached message's timestamp for coalesced bubbles).
    var time: String = ""
    /// WhatsApp-style receipt state for outgoing `.person` bubbles (`nil` for bot, system, failed, or uncertain rows).
    var receipt: OutgoingReceiptStatus? = nil
    /// All server journal IDs represented by this rendered entry.
    var journalIDs: [Int] = []
    /// All `displayID`s represented by this rendered entry.
    var displayIDs: [String] = []
}

extension MobileStore.Chat {
    /// Maps an outgoing `.person` line at `index` in `entries` to its WhatsApp-style receipt state.
    /// Returns `nil` for non-person lines and for failed/uncertain deliveries (which show explicit error/review UI).
    func receiptStatus(
        for line: ChatLine,
        at index: Int,
        lastBotIndex: Int?,
        readSignal: OutgoingReadSignal,
        claimedActiveTaskLineExists: Bool
    ) -> OutgoingReceiptStatus? {
        guard line.role == .person else { return nil }
        if let delivery = line.delivery {
            switch delivery {
            case .failed, .uncertain:
                return nil
            case .waiting, .sending:
                return .pending
            case .queued:
                return .sent
            case .accepted:
                break
            }
        } else if line.pending {
            return .sent
        }

        // Delivered to bot runtime (`.accepted` or settled journal `state == "sent"`).
        // Promote to `.read` when a reply exists, `answerID` is linked, or the bot has started responding to this turn.
        if line.answerID != nil {
            return .read
        }
        if let lastBotIndex, index < lastBotIndex {
            return .read
        }
        if readSignal.botBeganResponding {
            if let activeTask = readSignal.activeHumanTask {
                if let journalID = line.journalID {
                    return journalID <= activeTask ? .read : .delivered
                }
                return claimedActiveTaskLineExists ? .delivered : .read
            }
            return .read
        }
        return .delivered
    }

    /// Projects `entries` into display rows with WhatsApp-style receipt statuses and unread-bubble coalescing.
    ///
    /// While the latest outgoing bubble is not yet `.read`, subsequent outgoing messages immediately expand
    /// and attach into that same bubble instead of creating separate bubbles. Once a bubble is `.read`
    /// (or a bot reply follows), the next outgoing message starts a fresh bubble. Already-coalesced bursts
    /// that were read together (same `answerID`, no intervening bot reply) remain grouped so they never
    /// flicker or split on refresh.
    func displayEntries(readSignal: OutgoingReadSignal = OutgoingReadSignal()) -> [CoalescedTimelineEntry] {
        let lastBotIndex = entries.lastIndex(where: { $0.line?.role == .bot })
        let claimedActiveTaskLineExists: Bool
        if let activeTask = readSignal.activeHumanTask {
            claimedActiveTaskLineExists = entries.contains {
                $0.line?.role == .person && $0.line?.journalID == activeTask
            }
        } else {
            claimedActiveTaskLineExists = false
        }

        var result: [CoalescedTimelineEntry] = []
        result.reserveCapacity(entries.count)

        for (index, entry) in entries.enumerated() {
            if let dayTitle = entry.dayTitle {
                result.append(CoalescedTimelineEntry(id: entry.id, dayTitle: dayTitle))
                continue
            }
            guard let line = entry.line else { continue }
            let status = receiptStatus(
                for: line,
                at: index,
                lastBotIndex: lastBotIndex,
                readSignal: readSignal,
                claimedActiveTaskLineExists: claimedActiveTaskLineExists
            )

            if var previous = result.last,
               let prevLine = previous.line,
               let prevStatus = previous.receipt,
               let nextStatus = status,
               Self.shouldCoalesceOutgoing(prevLine: prevLine, prevStatus: prevStatus, nextLine: line, nextStatus: nextStatus) {
                previous.lines.append(line)
                previous.time = entry.time
                previous.receipt = min(prevStatus, nextStatus)
                if let jid = line.journalID, !previous.journalIDs.contains(jid) {
                    previous.journalIDs.append(jid)
                }
                previous.displayIDs.append(line.displayID)

                let texts = previous.lines.map(\.text).filter { !$0.isEmpty }
                previous.coalescedTexts = texts.count > 1 ? texts : []
                let mergedText = texts.joined(separator: "\n")
                let mergedAttachments = previous.lines.flatMap(\.attachments)
                let mergedAttachmentNames = previous.lines.flatMap(\.attachmentNames)
                let first = previous.lines[0]
                let mergedLine = ChatLine(
                    id: first.id,
                    role: .person,
                    text: mergedText,
                    atMs: line.atMs,
                    answering: nil,
                    choices: nil,
                    pending: previous.lines.contains(where: \.pending),
                    delivery: nil,
                    localID: first.localID,
                    journalID: first.journalID,
                    replyToID: nil,
                    replyToExcerpt: nil,
                    answerID: first.answerID ?? line.answerID,
                    attachments: mergedAttachments,
                    attachmentNames: mergedAttachmentNames,
                    exchange: nil,
                    emailDraftState: nil,
                    messageID: nil
                )
                previous.line = mergedLine
                result[result.count - 1] = previous
            } else {
                result.append(CoalescedTimelineEntry(
                    id: entry.id,
                    dayTitle: nil,
                    line: line,
                    lines: [line],
                    coalescedTexts: [],
                    time: entry.time,
                    receipt: status,
                    journalIDs: line.journalID.map { [$0] } ?? [],
                    displayIDs: [line.displayID]
                ))
            }
        }
        return result
    }

    private static func shouldCoalesceOutgoing(
        prevLine: ChatLine,
        prevStatus: OutgoingReceiptStatus,
        nextLine: ChatLine,
        nextStatus: OutgoingReceiptStatus
    ) -> Bool {
        guard prevLine.role == .person, nextLine.role == .person else { return false }
        guard prevLine.answering == nil, nextLine.answering == nil else { return false }
        // Unread outgoing bubble: immediately attach follow-up messages until read.
        if prevStatus != .read && nextStatus != .read {
            return true
        }
        // Keep an already-coalesced burst together once read by the same reply so it never splits on refresh.
        if prevStatus == .read && nextStatus == .read && prevLine.answerID == nextLine.answerID {
            return true
        }
        return false
    }
}

/// Single WhatsApp-style checkmark vector shape.
private struct ReceiptCheckmarkShape: Shape {
    func path(in rect: CGRect) -> Path {
        var path = Path()
        path.move(to: CGPoint(x: rect.minX + rect.width * 0.10, y: rect.minY + rect.height * 0.56))
        path.addLine(to: CGPoint(x: rect.minX + rect.width * 0.38, y: rect.minY + rect.height * 0.85))
        path.addLine(to: CGPoint(x: rect.minX + rect.width * 0.92, y: rect.minY + rect.height * 0.15))
        return path
    }
}

/// Overlapping double WhatsApp-style checkmarks vector shape.
private struct DoubleReceiptCheckmarksShape: Shape {
    func path(in rect: CGRect) -> Path {
        var path = Path()
        // First checkmark (left)
        path.move(to: CGPoint(x: rect.minX + rect.width * 0.05, y: rect.minY + rect.height * 0.56))
        path.addLine(to: CGPoint(x: rect.minX + rect.width * 0.24, y: rect.minY + rect.height * 0.85))
        path.addLine(to: CGPoint(x: rect.minX + rect.width * 0.60, y: rect.minY + rect.height * 0.15))
        // Second checkmark (overlapping right)
        path.move(to: CGPoint(x: rect.minX + rect.width * 0.36, y: rect.minY + rect.height * 0.56))
        path.addLine(to: CGPoint(x: rect.minX + rect.width * 0.55, y: rect.minY + rect.height * 0.85))
        path.addLine(to: CGPoint(x: rect.minX + rect.width * 0.95, y: rect.minY + rect.height * 0.15))
        return path
    }
}

/// Crisp WhatsApp-style outgoing message receipt indicator (`clock` / grey `✓` / grey `✓✓` / blue `✓✓`).
struct OutgoingReceiptTicksView: View, Equatable {
    let status: OutgoingReceiptStatus
    @Environment(\.colorScheme) private var colorScheme

    nonisolated static func == (lhs: Self, rhs: Self) -> Bool {
        lhs.status == rhs.status
    }

    private var readBlue: Color {
        // High-contrast vivid blue on both light (#006EE6) and dark (#38BDF8 sky blue) backgrounds.
        colorScheme == .dark
            ? Color(red: 0.22, green: 0.74, blue: 0.97)
            : Color(red: 0.0, green: 0.43, blue: 0.90)
    }

    var body: some View {
        Group {
            switch status {
            case .pending:
                Image(systemName: "clock")
                    .font(.system(size: 10, weight: .medium))
                    .foregroundStyle(.secondary.opacity(0.75))
            case .sent:
                ReceiptCheckmarkShape()
                    .stroke(Color.secondary.opacity(0.85), style: StrokeStyle(lineWidth: 1.5, lineCap: .round, lineJoin: .round))
                    .frame(width: 11, height: 9)
            case .delivered:
                DoubleReceiptCheckmarksShape()
                    .stroke(Color.secondary.opacity(0.85), style: StrokeStyle(lineWidth: 1.5, lineCap: .round, lineJoin: .round))
                    .frame(width: 16, height: 9)
            case .read:
                DoubleReceiptCheckmarksShape()
                    .stroke(readBlue, style: StrokeStyle(lineWidth: 1.7, lineCap: .round, lineJoin: .round))
                    .frame(width: 16, height: 9)
            }
        }
        .accessibilityElement(children: .ignore)
        .accessibilityLabel(status.accessibilityLabel)
        .accessibilityIdentifier("line.receipt.\(status.accessibilityIdentifierSuffix)")
    }
}
