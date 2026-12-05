import Foundation

enum MessageDelivery: Equatable, Sendable {
    case waiting, sending, queued, accepted, failed(String), uncertain(String)

    init?(journalState: String) {
        switch journalState {
        case "sent": return nil
        case "pending": self = .queued
        case "not_sent": self = .failed("The server recorded that the message was not sent.")
        default: self = .uncertain("The server has not confirmed delivery.")
        }
    }

    var label: String {
        switch self {
        case .waiting: "Waiting to send"
        case .sending: "Sending…"
        case .queued: "Queued on server"
        case .accepted: "Accepted by server"
        case .failed(let reason): "Not sent. " + reason
        case .uncertain(let reason): "Delivery unconfirmed. " + reason
        }
    }
}

extension MobileStore {
    struct Chat: Equatable {
        struct Outgoing: Equatable {
            let id: String
            let text: String
            let atMs: Int64
            let draftRevision: Int
            var delivery: MessageDelivery = .waiting
            var session: SessionRef?
            var taskID: Int?
            var baseline: Int?
        }

        var session: SessionRef?
        var loaded = false
        var problem: String?
        var draft = ""
        var draftRevision = 0
        var lastCompletedWrite: String?
        var outbox: [Outgoing] = []
        var sending: Bool { outbox.contains { $0.delivery == .waiting || $0.delivery == .sending } }
        var loadingOlder: UUID?
        var readTarget: Int?
        var acknowledgedThrough = 0
        private var latestPage: HistoryPage?
        private var ranges: [ClosedRange<Int>] = []
        // A disjoint tail (e.g. after a long absence) leaves its gap pageable too.
        var before: Int? { ranges.last(where: { $0.lowerBound != Int.min })?.lowerBound }
        var newestID: Int? { ranges.last?.upperBound }
        private var history: [Int: ChatLine] = [:]
        private var taskStates: [Int: String] = [:]
        private var notices: [ChatLine] = []
        private(set) var lines: [ChatLine] = []
        private(set) var entries: [ChatTimeline.Entry] = []

        mutating func select(_ newSession: SessionRef?) {
            guard newSession != session else { return }
            session = newSession
            loaded = false
            latestPage = nil
            ranges.removeAll()
            history.removeAll()
            taskStates.removeAll()
            notices.removeAll()
            loadingOlder = nil
            rebuild()
        }

        mutating func apply(_ page: HistoryPage, before cursor: Int? = nil) {
            if cursor == nil {
                guard page != latestPage else { return }
                latestPage = page
            }
            // The server returns rows oldest first. Its exclusive before cursor is the
            // oldest returned ID, or nil when the beginning of the session is known.
            let pageRange = (page.before ?? Int.min)...(cursor ?? page.items.last?.id ?? 0)
            let previousRanges = ranges
            var merged: [ClosedRange<Int>] = []
            for range in (ranges + [pageRange]).sorted(by: { $0.lowerBound < $1.lowerBound }) {
                if let last = merged.last,
                   range.lowerBound <= last.upperBound || range.lowerBound - 1 == last.upperBound {
                    merged[merged.count - 1] = last.lowerBound...max(last.upperBound, range.upperBound)
                } else {
                    merged.append(range)
                }
            }
            ranges = merged
            for item in page.items {
                // A late older read can overlap a newer poll, even for an item the
                // transcript now hides. Only fill the part we didn't already know.
                if cursor != nil, previousRanges.contains(where: { $0.contains(item.id) }) { continue }
                var line = Transcript.line(item)
                line?.localID = history[item.id]?.localID
                history[item.id] = line
                taskStates[item.id] = item.kind == "task" ? item.state : nil
            }
            rebuild()
        }

        mutating func applyNotices(_ items: [BotHistory.Entry]) {
            let since = history.values.map(\.atMs).min() ?? 0
            let fresh = items.filter { $0.atMs >= since }.compactMap(Transcript.line)
            let ids = Set(fresh.map(\.id))
            let merged = notices.filter { !ids.contains($0.id) && $0.atMs >= since } + fresh
            guard merged != notices else { return }
            notices = merged
            rebuild()
        }

        func canSend(_ text: String) -> Bool {
            let message = text.trimmingCharacters(in: .whitespacesAndNewlines)
            return !message.isEmpty && !outbox.contains {
                guard $0.text == message else { return false }
                switch $0.delivery {
                case .waiting, .sending, .uncertain, .queued: return true
                case .failed, .accepted: return false
                }
            }
        }

        mutating func clearAcknowledgedDraft(_ item: Outgoing) {
            guard item.draftRevision == draftRevision,
                  draft.trimmingCharacters(in: .whitespacesAndNewlines) == item.text else { return }
            draft = ""
            draftRevision += 1
        }

        mutating func rebuild() {
            // A response from a newer server names the exact journal row, including queued/uncertain rows.
            // Legacy success receipts can coalesce with a new, matching task in the acknowledged session.
            // Never infer success for an uncertain write from somebody else's identical words.
            var hidden = Set<String>()
            var remaining: [Outgoing] = []
            for item in outbox {
                var match = item.taskID
                if item.taskID == nil, item.delivery == .accepted, item.session == session,
                   let baseline = item.baseline {
                    let display = Transcript.task(item.text, id: "", at: 0, state: "sent")
                    match = history.keys.filter { id in
                        guard id > baseline, taskStates[id] == "sent", let row = history[id], row.localID == nil else { return false }
                        return row.role == .person && row.delivery == nil && row.text == display?.text && row.answering == display?.answering
                    }.min()
                }
                if let match, item.session == session, let state = taskStates[match], history[match] != nil {
                    history[match]?.localID = item.id
                    switch state {
                    case "sent":
                        clearAcknowledgedDraft(item)
                    case "not_sent":
                        break
                    default:
                        // Keep the draft and retry interlock until a later refresh settles this row.
                        var tracked = item
                        tracked.delivery = MessageDelivery(journalState: state) ?? item.delivery
                        remaining.append(tracked)
                        hidden.insert(item.id)
                    }
                } else {
                    remaining.append(item)
                }
            }
            outbox = remaining
            var visible = history.sorted { $0.key < $1.key }.map(\.value) + notices
            visible += remaining.filter { !hidden.contains($0.id) }.map {
                ChatLine(id: $0.id, role: .person, text: $0.text, atMs: $0.atMs,
                         pending: $0.delivery != .accepted, delivery: $0.delivery)
            }
            visible.sort { $0.atMs < $1.atMs }
            if visible != lines {
                lines = visible
                entries = ChatTimeline.entries(visible)
            }
        }
    }
}
