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

/// A rendered transcript row: a day header or exactly one line. Two messages never share a bubble here; lines typed
/// before anything was sent are joined earlier, in `MobileStore.HeldBurst`, and go out as one message.
struct TimelineDisplayEntry: Identifiable, Equatable {
    /// Stable SwiftUI identity: day header ID or the line's `displayID`.
    let id: String
    var dayTitle: String? = nil
    var line: ChatLine? = nil
    var time: String = ""
    /// WhatsApp-style receipt state for outgoing `.person` bubbles (`nil` for bot, system, failed, or uncertain rows).
    var receipt: OutgoingReceiptStatus? = nil
}

extension MobileStore.Chat {
    private static func targetedReplyUpperBound(for botLine: ChatLine) -> Int? {
        var upper: Int? = botLine.replyToID
        for id in botLine.replyToIDs {
            upper = upper.map { max($0, id) } ?? id
        }
        return upper
    }

    private static func hasCoveringBotReply(
        for line: ChatLine,
        after index: Int,
        in botEntries: [(index: Int, line: ChatLine)]
    ) -> Bool {
        for candidate in botEntries where candidate.index > index {
            if let targetUpper = targetedReplyUpperBound(for: candidate.line) {
                // Targeted bot reply: only marks persisted person lines up through its reply target(s) as read.
                if let lineJournalID = line.journalID, targetUpper >= lineJournalID {
                    return true
                }
            } else {
                // Untargeted bot reply (`replyToId == nil`): marks delivered lines before it as read
                // provided journal ordering (when present on both) is consistent.
                if let lineJournalID = line.journalID, let botJournalID = candidate.line.journalID {
                    if lineJournalID <= botJournalID {
                        return true
                    }
                } else {
                    return true
                }
            }
        }
        return false
    }

    /// Maps an outgoing `.person` line at `index` in `entries` to its WhatsApp-style receipt state.
    /// Returns `nil` for non-person lines and for failed/uncertain deliveries (which show explicit error/review UI).
    private func receiptState(
        for line: ChatLine,
        at index: Int,
        botEntries: [(index: Int, line: ChatLine)],
        readSignal: OutgoingReadSignal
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
        // Promote to `.read` when `answerID` is linked, a covering bot reply follows,
        // `activeHumanTask` covers this task, or the bot began responding on a persisted task.
        if line.answerID != nil || Self.hasCoveringBotReply(for: line, after: index, in: botEntries) {
            return .read
        }
        if let activeTask = readSignal.activeHumanTask {
            if let journalID = line.journalID, journalID <= activeTask {
                return .read
            }
            return .delivered
        }
        if readSignal.botBeganResponding, line.journalID != nil {
            return .read
        }
        return .delivered
    }

    /// Projects `entries` into display rows with WhatsApp-style receipt statuses, one row per message. Each line was
    /// sent on its own, so consecutive messages stay in separate bubbles whatever their receipts say.
    func displayEntries(readSignal: OutgoingReadSignal = OutgoingReadSignal()) -> [TimelineDisplayEntry] {
        let botEntries: [(index: Int, line: ChatLine)] = entries.enumerated().compactMap { index, entry in
            guard let line = entry.line, line.role == .bot else { return nil }
            return (index, line)
        }
        return entries.enumerated().compactMap { index, entry in
            if let dayTitle = entry.dayTitle {
                return TimelineDisplayEntry(id: entry.id, dayTitle: dayTitle)
            }
            guard let line = entry.line else { return nil }
            return TimelineDisplayEntry(
                id: entry.id,
                line: line,
                time: entry.time,
                receipt: receiptState(for: line, at: index, botEntries: botEntries, readSignal: readSignal)
            )
        }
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
