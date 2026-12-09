import Foundation

enum MessageDelivery: Codable, Equatable, Sendable {
    case waiting, sending, queued, accepted, failed(String), uncertain(String)
    static let failureLabel = "Message wasn’t sent"
    static let recoveredDraft = "Recovered an earlier draft."

    init?(journalState: String, detail: String? = nil) {
        switch journalState {
        case "sent": return nil
        case "pending": self = .queued
        case "not_sent": self = .failed(detail.flatMap { $0.isEmpty ? nil : $0 } ?? "The server recorded that the message was not sent.")
        default: self = .uncertain("The server has not confirmed delivery.")
        }
    }

    var isFailure: Bool {
        if case .failed = self { return true }
        return false
    }

    var isConfirmedFailure: Bool {
        if case .failed(let reason) = self { return reason != Self.recoveredDraft }
        return false
    }

    var label: String {
        switch self {
        case .waiting: "Waiting to send"
        case .sending: "Sending…"
        case .queued: "Queued on server"
        case .accepted: "Accepted by server"
        case .failed(let reason): isConfirmedFailure ? Self.failureLabel + ". " + reason : reason
        case .uncertain(let reason): "Delivery unconfirmed. " + reason
        }
    }
}

extension MobileStore {
    struct Chat: Equatable {
        struct Outgoing: Codable, Equatable, Sendable {
            let id: String
            let text: String
            var attachments: [TaskAttachment] = []
            let atMs: Int64
            let draftRevision: Int
            var delivery: MessageDelivery = .waiting
            var session: SessionRef?
            var taskID: Int?
            var baseline: Int?
            var reviewed = false
            var tracksReceipt: Bool {
                session != nil && taskID != nil && !delivery.isFailure
            }
            var needsReview: Bool {
                if case .uncertain = delivery { return !reviewed }
                return false
            }

            enum CodingKeys: String, CodingKey {
                case id, text, attachments, atMs, draftRevision, delivery, session, taskID, baseline, reviewed
            }

            init(id: String, text: String, attachments: [TaskAttachment] = [], atMs: Int64, draftRevision: Int,
                 delivery: MessageDelivery = .waiting, session: SessionRef? = nil, taskID: Int? = nil,
                 baseline: Int? = nil, reviewed: Bool = false) {
                self.id = id
                self.text = text
                self.attachments = attachments
                self.atMs = atMs
                self.draftRevision = draftRevision
                self.delivery = delivery
                self.session = session
                self.taskID = taskID
                self.baseline = baseline
                self.reviewed = reviewed
            }

            init(from decoder: Decoder) throws {
                let c = try decoder.container(keyedBy: CodingKeys.self)
                id = try c.decode(String.self, forKey: .id)
                text = try c.decode(String.self, forKey: .text)
                attachments = try c.decodeIfPresent([TaskAttachment].self, forKey: .attachments) ?? []
                atMs = try c.decode(Int64.self, forKey: .atMs)
                draftRevision = try c.decode(Int.self, forKey: .draftRevision)
                delivery = try c.decodeIfPresent(MessageDelivery.self, forKey: .delivery) ?? .waiting
                session = try c.decodeIfPresent(SessionRef.self, forKey: .session)
                taskID = try c.decodeIfPresent(Int.self, forKey: .taskID)
                baseline = try c.decodeIfPresent(Int.self, forKey: .baseline)
                reviewed = try c.decodeIfPresent(Bool.self, forKey: .reviewed) ?? false
            }
        }

        var session: SessionRef?
        var botName = ""
        var loaded = false
        var problem: String?
        var hasStopProblem = false
        var clearStopProblemWhenIdle = false
        var draft = ""
        var draftAttachments: [TaskAttachment] = []
        var draftRevision = 0
        var lastCompletedWrite: String?
        var outbox: [Outgoing] = []
        var dismissedSendFailures: Set<String> = []
        var sending: Bool { outbox.contains { $0.delivery == .waiting || $0.delivery == .sending } }
        var hasConfirmedSendFailure: Bool { lines.contains { showsSendFailureBadge(for: $0) } }
        var loadingOlder: UUID?
        var lastOlderPage: UUID?
        var readTarget: Int?
        var acknowledgedThrough = 0
        private var latestPage: HistoryPage?
        private var ranges: [ClosedRange<Int>] = []
        // A disjoint tail (e.g. after a long absence) leaves its gap pageable too.
        var before: Int? { ranges.last(where: { $0.lowerBound != Int.min })?.lowerBound }
        var newestID: Int? { ranges.last?.upperBound }
        private var history: [Int: ChatLine] = [:]
        private var rawHistoryItems: [Int: HistoryPage.Item] = [:]
        private var taskStates: [Int: String] = [:]
        private var notices: [ChatLine] = []
        private var rawNoticeEntries: [Int: BotHistory.Entry] = [:]
        private(set) var lines: [ChatLine] = []
        private(set) var entries: [ChatTimeline.Entry] = []

        /// Resolves a server journal row ID to its rendered timeline entry ID, handling both
        /// normal history lines (`h<id>`) and locally-sent bubbles (`local...`).
        func entryID(forJournalID id: Int) -> String? {
            if let entry = entries.first(where: { $0.line?.journalID == id }) {
                return entry.id
            }
            if let line = history[id], entries.contains(where: { $0.id == line.displayID }) {
                return line.displayID
            }
            if let outgoing = outbox.first(where: { $0.session == session && $0.taskID == id }),
               entries.contains(where: { $0.id == outgoing.id }) {
                return outgoing.id
            }
            return nil
        }

        /// Entry IDs of user messages strictly after the latest bot reply that are genuinely awaiting an answer.
        /// Excludes older pre-migration user messages that predate `reply_to` tracking.
        func awaitingAnswerEntryIDs() -> Set<String> {
            let start = entries.lastIndex(where: { $0.line?.role == .bot }).map { $0 + 1 } ?? 0
            guard start < entries.count else { return [] }
            return Set(entries[start...].compactMap { entry in
                guard let line = entry.line, line.role == .person, line.answerID == nil,
                      !line.pending, line.delivery == nil else { return nil }
                return entry.id
            })
        }

        func showsSendFailureBadge(for line: ChatLine) -> Bool {
            line.delivery?.isConfirmedFailure == true && !dismissedSendFailures.contains(line.displayID)
        }

        mutating func dismissSendFailure(_ id: String) -> Bool {
            guard let line = lines.first(where: { $0.displayID == id }), showsSendFailureBadge(for: line) else { return false }
            return dismissedSendFailures.insert(id).inserted
        }

        mutating func setStopProblem(_ message: String, clearWhenIdle: Bool) {
            problem = message
            hasStopProblem = true
            clearStopProblemWhenIdle = clearWhenIdle
        }

        mutating func clearStopProblem() {
            guard hasStopProblem else { return }
            problem = nil
            hasStopProblem = false
            clearStopProblemWhenIdle = false
        }

        mutating func select(_ newSession: SessionRef?) {
            guard newSession != session else { return }
            session = newSession
            loaded = false
            latestPage = nil
            ranges.removeAll()
            history.removeAll()
            rawHistoryItems.removeAll()
            taskStates.removeAll()
            notices.removeAll()
            rawNoticeEntries.removeAll()
            loadingOlder = nil
            rebuild()
        }

        mutating func applyCached(_ saved: ChatHistoryCache.SavedBot) {
            if let name = saved.botName, !name.isEmpty {
                botName = name
            }
            select(saved.session)
            apply(HistoryPage(items: saved.items, before: saved.before))
            if !saved.notices.isEmpty {
                applyNotices(saved.notices)
            }
            if let target = saved.readTarget {
                readTarget = max(readTarget ?? 0, target)
            }
            loaded = true
        }

        func cachedHistorySnapshot() -> ChatHistoryCache.SavedBot? {
            guard let session else { return nil }
            let sortedItems = rawHistoryItems.values.sorted { $0.id < $1.id }
            let keptItems: [HistoryPage.Item]
            let cachedBefore: Int?
            if sortedItems.count > ChatHistoryCache.maxItemsPerBot {
                keptItems = Array(sortedItems.suffix(ChatHistoryCache.maxItemsPerBot))
                cachedBefore = keptItems.first?.id
            } else {
                keptItems = sortedItems
                cachedBefore = before
            }
            let sortedNotices = rawNoticeEntries.values.sorted { $0.id < $1.id }
            let keptNotices = sortedNotices.count > ChatHistoryCache.maxNoticesPerBot
                ? Array(sortedNotices.suffix(ChatHistoryCache.maxNoticesPerBot))
                : sortedNotices
            guard !keptItems.isEmpty || !keptNotices.isEmpty else { return nil }
            return ChatHistoryCache.SavedBot(
                session: session,
                botName: botName.isEmpty ? nil : botName,
                items: keptItems,
                before: cachedBefore,
                notices: keptNotices,
                readTarget: readTarget
            )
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
                if let known = taskStates[item.id] {
                    if known == "sent", history[item.id]?.localID != nil, item.state != "sent" { continue }
                    if known == "not_sent", item.state != "not_sent", item.state != "sent" { continue }
                }
                var line = Transcript.line(item, receiverName: botName)
                line?.localID = history[item.id]?.localID
                history[item.id] = line
                rawHistoryItems[item.id] = item
                taskStates[item.id] = item.kind == "task" ? item.state : nil
            }
            rebuild()
        }

        mutating func applyNotices(_ items: [BotHistory.Entry]) {
            let since = history.values.map(\.atMs).min() ?? 0
            for entry in items where entry.atMs >= since && (entry.kind == "notice" || (entry.kind == "message" && entry.message != nil)) {
                rawNoticeEntries[entry.id] = entry
            }
            rawNoticeEntries = rawNoticeEntries.filter { $0.value.atMs >= since }
            let fresh = items.filter { $0.atMs >= since }.compactMap(Transcript.line)
            let ids = Set(fresh.map(\.id))
            let merged = notices.filter { !ids.contains($0.id) && $0.atMs >= since } + fresh
            guard merged != notices else { return }
            notices = merged
            rebuild()
        }

        func canSend(_ text: String, attachments: [TaskAttachment] = []) -> Bool {
            let message = text.trimmingCharacters(in: .whitespacesAndNewlines)
            guard !message.isEmpty || !attachments.isEmpty else { return false }
            return !outbox.contains {
                guard $0.text.trimmingCharacters(in: .whitespacesAndNewlines) == message,
                      $0.attachments == attachments else { return false }
                switch $0.delivery {
                case .waiting, .sending, .queued: return true
                case .uncertain: return !$0.reviewed
                case .failed, .accepted: return false
                }
            }
        }

        /// Apply only the tracked task. An older session's history must never enter this transcript.
        mutating func settle(_ item: Outgoing, with row: HistoryPage.Item) -> Bool {
            guard let index = outbox.firstIndex(where: { $0.id == item.id }),
                  outbox[index].tracksReceipt, outbox[index].taskID == row.id, outbox[index].session == item.session else { return false }
            if item.session == session {
                var line = Transcript.line(row, receiverName: botName)
                line?.localID = item.id
                history[row.id] = line
                rawHistoryItems[row.id] = row
                taskStates[row.id] = row.state
            } else if row.state == "sent" {
                clearAcknowledgedDraft(outbox[index])
                outbox.remove(at: index)
            } else if row.state == "not_sent", let failure = MessageDelivery(journalState: row.state, detail: row.detail) {
                // Keep the refused text editable even when its journal isn't visible.
                outbox[index].delivery = failure
            } else if let delivery = MessageDelivery(journalState: row.state) {
                outbox[index].delivery = delivery
            }
            rebuild()
            return true
        }

        /// Stops tracking a receipt whose session or core has died before the task settled,
        /// keeping the user's message visible as a delivery failure instead of removing it.
        mutating func clearStaleReceipt(_ item: Outgoing) -> Bool {
            guard let index = outbox.firstIndex(where: { $0.id == item.id }),
                  outbox[index].tracksReceipt, outbox[index].taskID == item.taskID, outbox[index].session == item.session else { return false }
            outbox[index].delivery = .failed("The session ended before delivery was confirmed.")
            rebuild()
            return true
        }

        mutating func clearAcknowledgedDraft(_ item: Outgoing) {
            guard item.draftRevision == draftRevision,
                  draft == item.text,
                  draftAttachments == item.attachments else { return }
            draft = ""
            draftAttachments = []
            draftRevision += 1
        }

        mutating func rebuild() {
            // A response from a newer server names the exact journal row, including queued/uncertain rows.
            // Legacy success receipts can coalesce with a new, matching task in the acknowledged session.
            // Never infer success for an uncertain write from somebody else's identical words.
            var hidden = Set<String>()
            var hiddenRefusals = Set<Int>()
            var remaining: [Outgoing] = []
            for item in outbox {
                var match = item.taskID
                if item.taskID == nil, item.delivery == .accepted, item.session == session,
                   let baseline = item.baseline {
                    let display = Transcript.task(item.text, id: "", at: 0, state: "sent", fileNames: item.attachments.map(\.name))
                    match = history.keys.filter { id in
                        guard id > baseline, taskStates[id] == "sent", let row = history[id], row.localID == nil else { return false }
                        return row.role == .person && row.delivery == nil && row.text == display?.text && row.answering == display?.answering
                    }.min()
                }
                if let match, item.session == session, let state = taskStates[match] {
                    history[match]?.localID = item.id
                    if item.delivery.isFailure && state != "sent" {
                        // A poll started before the refusal may still describe a pending row.
                        hiddenRefusals.insert(match)
                        remaining.append(item)
                        continue
                    }
                    switch state {
                    case "sent":
                        clearAcknowledgedDraft(item)
                    case "not_sent":
                        var failed = item
                        if let failure = history[match]?.delivery ?? MessageDelivery(journalState: state) {
                            failed.delivery = failure
                        }
                        remaining.append(failed)
                        hiddenRefusals.insert(match)
                    default:
                        // Keep the draft and retry interlock until a later refresh settles this row.
                        var tracked = item
                        tracked.delivery = MessageDelivery(journalState: state) ?? item.delivery
                        remaining.append(tracked)
                        if history[match] != nil { hidden.insert(item.id) }
                    }
                } else {
                    remaining.append(item)
                }
            }
            outbox = remaining
            var noticeExchangesByKey: [BotExchangeInfo.DedupeKey: (lineID: String, info: BotExchangeInfo)] = [:]
            for notice in notices {
                guard let info = notice.exchange else { continue }
                for key in info.dedupeKeys {
                    noticeExchangesByKey[key] = (notice.id, info)
                }
            }
            var consumedNoticeIDs = Set<String>()
            let historyLines: [ChatLine] = history
                .filter { !hiddenRefusals.contains($0.key) }
                .sorted { $0.key < $1.key }
                .map { _, original in
                    var line = original
                    if let exchange = line.exchange {
                        if let matched = exchange.dedupeKeys.compactMap({ noticeExchangesByKey[$0] }).first {
                            line.exchange = matched.info
                            consumedNoticeIDs.insert(matched.lineID)
                        } else if !botName.isEmpty {
                            line.exchange = exchange.withFallbackReceiver(botName)
                        }
                    }
                    return line
                }
            let visibleNotices = notices.filter { !consumedNoticeIDs.contains($0.id) }
            var visible = historyLines + visibleNotices
            visible += remaining.filter { !hidden.contains($0.id) }.map {
                ChatLine(id: $0.id, role: .person, text: $0.text, atMs: $0.atMs,
                         pending: $0.delivery != .accepted, delivery: $0.delivery,
                         journalID: $0.session == session ? $0.taskID : nil,
                         attachments: $0.attachments)
            }
            visible.sort { $0.atMs < $1.atMs }
            if visible != lines {
                lines = visible
                entries = ChatTimeline.entries(visible)
            }
        }
    }
}
