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

    var isUncertain: Bool {
        if case .uncertain = self { return true }
        return false
    }

    var isConfirmedFailure: Bool {
        if case .failed(let reason) = self { return reason != Self.recoveredDraft }
        return false
    }

    var label: String {
        switch self {
        case .waiting: "Draft on this iPhone · awaiting workspace confirmation"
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
        enum ChoiceState: Equatable, Sendable {
            case open(error: String? = nil)
            case submitting(option: String)
            case answered(option: String)
            case unconfirmed(option: String, reason: String)
            case closed(reason: String)

            var isInteractive: Bool {
                if case .open = self { return true }
                return false
            }
        }

        struct ChoiceSubmission: Codable, Equatable, Sendable {
            enum Phase: String, Codable, Equatable, Sendable {
                case submitting
                case answered
                case unconfirmed
            }
            var option: String
            var phase: Phase
            var outboxID: String? = nil
            var error: String? = nil
        }

        struct Outgoing: Codable, Equatable, Sendable {
            let id: String
            let text: String
            var attachments: [TaskAttachment] = []
            let atMs: Int64
            var draftRevision: Int
            var delivery: MessageDelivery = .waiting
            var session: SessionRef?
            var taskID: Int?
            var baseline: Int?
            var reviewed = false
            var choiceLineID: String? = nil
            var clearedDraft = false
            var tracksReceipt: Bool {
                if session?.core == "", taskID == nil { return needsReview }
                return session != nil && taskID != nil && !delivery.isFailure
            }
            var needsReview: Bool {
                if case .uncertain = delivery { return !reviewed }
                return false
            }

            enum CodingKeys: String, CodingKey {
                case id, text, attachments, atMs, draftRevision, delivery, session, taskID, baseline, reviewed, choiceLineID, clearedDraft
            }

            init(id: String, text: String, attachments: [TaskAttachment] = [], atMs: Int64, draftRevision: Int,
                 delivery: MessageDelivery = .waiting, session: SessionRef? = nil, taskID: Int? = nil,
                 baseline: Int? = nil, reviewed: Bool = false, choiceLineID: String? = nil, clearedDraft: Bool = false) {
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
                self.choiceLineID = choiceLineID
                self.clearedDraft = clearedDraft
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
                choiceLineID = try c.decodeIfPresent(String.self, forKey: .choiceLineID)
                clearedDraft = try c.decodeIfPresent(Bool.self, forKey: .clearedDraft) ?? false
            }
        }

        var session: SessionRef?
        var botName = ""
        var loaded = false
        /// The visit to the front (`MobileStore.front`) in which the server last confirmed these messages. `loaded` alone
        /// also holds for the copy kept on this phone, which may be old.
        var confirmedFront: Int?
        /// The visit to the front in which the server last said that this session is running.
        var liveFront: Int?
        var problem: String?
        var hasStopProblem = false
        var clearStopProblemWhenIdle = false
        var draft = ""
        var draftAttachments: [TaskAttachment] = []
        var draftRevision = 0
        var lastCompletedWrite: String?
        var outbox: [Outgoing] = []
        var choiceSubmissions: [String: ChoiceSubmission] = [:]
        var choiceErrors: [String: String] = [:]
        var dismissedSendFailures: Set<String> = []
        private var serverCardClosures: [Int: String] = [:]
        var sending: Bool { outbox.contains { $0.delivery == .waiting || $0.delivery == .sending } }
        var hasConfirmedSendFailure: Bool { lines.contains { showsSendFailureBadge(for: $0) } }
        var loadingOlder: UUID?
        var lastOlderPage: UUID?
        var readTarget: Int?
        var lastNoticeID: Int?
        var acknowledgedThrough = 0
        private(set) var latestPage: HistoryPage?
        private var ranges: [ClosedRange<Int>] = []
        // A disjoint tail (e.g. after a long absence) leaves its gap pageable too.
        var before: Int? { ranges.last(where: { $0.lowerBound != Int.min })?.lowerBound }
        var newestID: Int? { ranges.last?.upperBound }
        var newestHistoryID: Int? { rawHistoryItems.keys.max() }
        private static let inFlightTaskStates: Set<String> = [
            "pending", "queued", "sending", "running", "working",
        ]

        var oldestPendingTaskID: Int? {
            taskStates.compactMap { id, state in
                Self.inFlightTaskStates.contains(state.lowercased()) ? id : nil
            }.min()
        }

        /// Computes the exclusive `after` cursor for an incremental delta fetch, or `nil` when a full newest-tail fetch is needed.
        /// Never lets a stale pending task drag the cursor more than `maxPendingLag` rows behind `newestHistoryID`.
        func deltaCursor(maxPendingLag: Int = MobileStore.maxDeltaPendingLag) -> Int? {
            guard let newest = newestHistoryID else { return nil }
            if let pendingID = oldestPendingTaskID,
               pendingID <= newest,
               newest - pendingID <= maxPendingLag {
                return pendingID > 1 ? pendingID - 1 : nil
            }
            return newest
        }
        private var history: [Int: [ChatLine]] = [:]
        private var rawHistoryItems: [Int: HistoryPage.Item] = [:]
        private var taskStates: [Int: String] = [:]
        private var notices: [ChatLine] = []
        private var rawNoticeEntries: [Int: BotHistory.Entry] = [:]
        private(set) var lines: [ChatLine] = []
        private(set) var entries: [ChatTimeline.Entry] = []

        var hasServerMessages: Bool { !history.isEmpty || !notices.isEmpty || before != nil }
        var newestServerAtMs: Int64 {
            max(rawHistoryItems.values.map(\.atMs).max() ?? 0, rawNoticeEntries.values.map(\.atMs).max() ?? 0)
        }

        /// Only what this phone still has to hand over, or could not: shown while the current messages load.
        func outgoingOnly() -> Chat {
            var waiting = Chat()
            waiting.session = session
            waiting.botName = botName
            waiting.draft = draft
            waiting.draftAttachments = draftAttachments
            waiting.outbox = outbox
            waiting.dismissedSendFailures = dismissedSendFailures
            waiting.rebuild()
            return waiting
        }

        /// Resolves a server journal row ID to its rendered timeline entry ID, handling both
        /// normal history lines (`h<id>`) and locally-sent bubbles (`local...`).
        func entryID(forJournalID id: Int) -> String? {
            if let entry = entries.first(where: { $0.line?.journalID == id && $0.line?.role == .person })
                ?? entries.first(where: { $0.line?.journalID == id }) {
                return entry.id
            }
            if let lines = history[id],
               let line = lines.first(where: { $0.role == .person }) ?? lines.first,
               entries.contains(where: { $0.id == line.displayID }) {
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

        mutating func updateEmailDraftState(messageID: Int, state: String) {
            guard var item = rawHistoryItems[messageID], item.emailDraft != state else { return }
            item.emailDraft = state
            rawHistoryItems[messageID] = item
            let parsed = Transcript.lines(from: item, receiverName: botName)
            history[messageID] = parsed.isEmpty ? nil : parsed
            rebuild()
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
            confirmedFront = nil
            liveFront = nil
            latestPage = nil
            ranges.removeAll()
            history.removeAll()
            rawHistoryItems.removeAll()
            taskStates.removeAll()
            notices.removeAll()
            choiceSubmissions.removeAll()
            choiceErrors.removeAll()
            serverCardClosures.removeAll()
            rawNoticeEntries.removeAll()
            lastNoticeID = nil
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
            if let maxNotice = saved.notices.map(\.id).max() {
                lastNoticeID = max(lastNoticeID ?? 0, maxNotice)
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
            var itemsChanged = false
            for item in page.items {
                // A late older read can overlap a newer poll, even for an item the
                // transcript now hides. Only fill the part we didn't already know.
                if cursor != nil, previousRanges.contains(where: { $0.contains(item.id) }) { continue }
                if rawHistoryItems[item.id] == item { continue }
                if let known = taskStates[item.id] {
                    if known == "sent", history[item.id]?.contains(where: { $0.localID != nil }) == true, item.state != "sent" { continue }
                    if known == "not_sent", item.state != "not_sent", item.state != "sent" { continue }
                }
                var parsed = Transcript.lines(from: item, receiverName: botName)
                if let existingLocalID = history[item.id]?.first(where: { $0.localID != nil })?.localID,
                   let targetIndex = parsed.firstIndex(where: { $0.role == .person }) ?? parsed.indices.first {
                    parsed[targetIndex].localID = existingLocalID
                }
                history[item.id] = parsed.isEmpty ? nil : parsed
                rawHistoryItems[item.id] = item
                taskStates[item.id] = item.kind == "task" ? item.state : nil
                itemsChanged = true
            }
            let rangesChanged = ranges != previousRanges
            if cursor == nil {
                latestPage = page
            }
            if itemsChanged || rangesChanged {
                rebuild()
            }
        }

        /// Merges an incremental `after=<cursor>` delta response without rebuilding the transcript when nothing changed.
        /// Handles older servers that ignore `after` and return overlapping/duplicate rows idempotently.
        mutating func applyDelta(_ page: HistoryPage, after cursor: Int) {
            guard !page.items.isEmpty else { return }
            var changed = false
            var maxSeenID = cursor
            for item in page.items {
                if item.id > maxSeenID { maxSeenID = item.id }
                if rawHistoryItems[item.id] == item { continue }
                if let known = taskStates[item.id] {
                    if known == "sent", history[item.id]?.contains(where: { $0.localID != nil }) == true, item.state != "sent" { continue }
                    if known == "not_sent", item.state != "not_sent", item.state != "sent" { continue }
                }
                var parsed = Transcript.lines(from: item, receiverName: botName)
                if let existingLocalID = history[item.id]?.first(where: { $0.localID != nil })?.localID,
                   let targetIndex = parsed.firstIndex(where: { $0.role == .person }) ?? parsed.indices.first {
                    parsed[targetIndex].localID = existingLocalID
                }
                history[item.id] = parsed.isEmpty ? nil : parsed
                rawHistoryItems[item.id] = item
                taskStates[item.id] = item.kind == "task" ? item.state : nil
                changed = true
            }
            if maxSeenID > cursor {
                // Server `after=<cursor>` is strictly exclusive (`id > cursor`), so the covered range
                // starts at `cursor + 1` and never absorbs `cursor` itself.
                let lowerBound = cursor < Int.max ? cursor + 1 : maxSeenID
                let deltaRange = lowerBound...maxSeenID
                var merged: [ClosedRange<Int>] = []
                for range in (ranges + [deltaRange]).sorted(by: { $0.lowerBound < $1.lowerBound }) {
                    if let last = merged.last,
                       range.lowerBound <= last.upperBound || range.lowerBound - 1 == last.upperBound {
                        merged[merged.count - 1] = last.lowerBound...max(last.upperBound, range.upperBound)
                    } else {
                        merged.append(range)
                    }
                }
                ranges = merged
                latestPage = nil
            }
            if changed {
                rebuild()
            }
        }

        /// Upserts a single history item delivered by the agent SSE `history` event.
        /// Idempotent on duplicate items and preserves existing local outbox associations.
        @discardableResult
        mutating func upsertHistoryItem(_ item: HistoryPage.Item) -> Bool {
            if rawHistoryItems[item.id] == item {
                return false
            }
            if let known = taskStates[item.id] {
                if known == "sent", history[item.id]?.contains(where: { $0.localID != nil }) == true, item.state != "sent" {
                    return false
                }
                if known == "not_sent", item.state != "not_sent", item.state != "sent" {
                    return false
                }
            }
            var parsed = Transcript.lines(from: item, receiverName: botName)
            if let existingLocalID = history[item.id]?.first(where: { $0.localID != nil })?.localID,
               let targetIndex = parsed.firstIndex(where: { $0.role == .person }) ?? parsed.indices.first {
                parsed[targetIndex].localID = existingLocalID
            }
            history[item.id] = parsed.isEmpty ? nil : parsed
            rawHistoryItems[item.id] = item
            taskStates[item.id] = item.kind == "task" ? item.state : nil
            let itemRange = item.id...item.id
            var merged: [ClosedRange<Int>] = []
            for range in (ranges + [itemRange]).sorted(by: { $0.lowerBound < $1.lowerBound }) {
                if let last = merged.last,
                   range.lowerBound <= last.upperBound || range.lowerBound - 1 == last.upperBound {
                    merged[merged.count - 1] = last.lowerBound...max(last.upperBound, range.upperBound)
                } else {
                    merged.append(range)
                }
            }
            ranges = merged
            latestPage = nil
            rebuild()
            return true
        }

        mutating func applyNotices(_ items: [BotHistory.Entry], cards: [BotHistory.Card]? = nil, botID: String? = nil) {
            if let cards {
                var nextClosures: [Int: String] = [:]
                for card in cards where card.kind != "draft" && card.state != "open" {
                    if let botID, card.bot.caseInsensitiveCompare(botID) != .orderedSame { continue }
                    let reason = card.reason.trimmingCharacters(in: .whitespacesAndNewlines)
                    nextClosures[card.journal] = reason.isEmpty ? "Closed" : reason
                }
                serverCardClosures = nextClosures
            }
            let since = history.values.flatMap { $0 }.map(\.atMs).min() ?? 0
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

        /// Authoritative interaction state for a choice card on `lineID`.
        /// Local submissions always take precedence over stale server/history polls so a tapped card never re-opens.
        func choiceState(for lineID: String) -> ChoiceState {
            if let submission = choiceSubmissions[lineID] {
                switch submission.phase {
                case .submitting:
                    return .submitting(option: submission.option)
                case .answered:
                    return .answered(option: submission.option)
                case .unconfirmed:
                    return .unconfirmed(option: submission.option, reason: submission.error ?? "Delivery unconfirmed.")
                }
            }
            if let index = lines.firstIndex(where: { $0.id == lineID }),
               let choices = lines[index].choices {
                let reviewedOutboxIDs = Set(outbox.filter(\.reviewed).map(\.id))
                var wroteInChat = false
                var replaced = false
                for later in lines.dropFirst(index + 1) {
                    if later.role == .person {
                        if later.delivery?.isFailure == true || reviewedOutboxIDs.contains(later.displayID) {
                            continue
                        }
                        if let answering = later.answering {
                            let matched = Transcript.matchesChoiceQuote(answering, prompt: choices.prompt)
                                || (choices.prompt.isEmpty && choices.options.contains(later.text))
                            if matched {
                                if later.delivery == .waiting || later.delivery == .sending {
                                    return .submitting(option: later.text)
                                }
                                if case .uncertain(let reason) = later.delivery {
                                    return .unconfirmed(option: later.text, reason: reason)
                                }
                                return .answered(option: later.text)
                            }
                        } else {
                            wroteInChat = true
                        }
                    } else if later.role == .bot, let laterChoices = later.choices {
                        if !choices.prompt.isEmpty,
                           Transcript.normalizedQuestion(laterChoices.prompt) == Transcript.normalizedQuestion(choices.prompt),
                           laterChoices.options == choices.options {
                            replaced = true
                        }
                    }
                }
                if wroteInChat { return .closed(reason: "Answered in chat") }
                if replaced { return .closed(reason: "Replaced by a newer question") }
                if let journalID = lines[index].journalID, let reason = serverCardClosures[journalID] {
                    return .closed(reason: reason)
                }
            }
            return .open(error: choiceErrors[lineID])
        }

        mutating func applyChoiceDelivery(_ delivery: MessageDelivery, for lineID: String, outboxID: String, option fallbackOption: String, reviewed: Bool = false) {
            if let existing = choiceSubmissions[lineID] {
                if existing.phase == .answered && existing.outboxID != outboxID {
                    return
                }
                if let existingOutboxID = existing.outboxID, existingOutboxID != outboxID {
                    return
                }
            }
            let option = choiceSubmissions[lineID]?.option ?? fallbackOption
            switch delivery {
            case .waiting, .sending:
                choiceSubmissions[lineID] = ChoiceSubmission(option: option, phase: .submitting, outboxID: outboxID, error: nil)
                choiceErrors.removeValue(forKey: lineID)
            case .queued, .accepted:
                choiceSubmissions[lineID] = ChoiceSubmission(option: option, phase: .answered, outboxID: outboxID, error: nil)
                choiceErrors.removeValue(forKey: lineID)
            case .failed(let reason):
                choiceSubmissions.removeValue(forKey: lineID)
                choiceErrors[lineID] = reason
            case .uncertain(let reason):
                if reviewed {
                    choiceSubmissions.removeValue(forKey: lineID)
                    choiceErrors.removeValue(forKey: lineID)
                } else {
                    choiceSubmissions[lineID] = ChoiceSubmission(option: option, phase: .unconfirmed, outboxID: outboxID, error: reason)
                    choiceErrors.removeValue(forKey: lineID)
                }
            }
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
                var parsed = Transcript.lines(from: row, receiverName: botName)
                if let targetIndex = parsed.firstIndex(where: { $0.role == .person }) ?? parsed.indices.first {
                    parsed[targetIndex].localID = item.id
                }
                history[row.id] = parsed.isEmpty ? nil : parsed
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

        /// Restores the cleared composer draft when an immediate send fails or ends unconfirmed,
        /// as long as the user has not started composing a newer draft in the meantime.
        /// Updates the outbox item's `draftRevision` so a subsequent server receipt confirmation can
        /// still clear the restored draft cleanly.
        mutating func restoreDraftIfUnchanged(for itemID: String) {
            guard let index = outbox.firstIndex(where: { $0.id == itemID }) else { return }
            let item = outbox[index]
            guard item.clearedDraft,
                  item.choiceLineID == nil,
                  item.draftRevision == draftRevision,
                  draft.isEmpty,
                  draftAttachments.isEmpty else { return }
            draft = item.text
            draftAttachments = item.attachments
            draftRevision += 1
            outbox[index].draftRevision = draftRevision
            outbox[index].clearedDraft = false
        }

        mutating func rebuild() {
            // A response from a newer server names the exact journal row, including queued/uncertain rows.
            // Legacy success receipts can coalesce with a new, matching task in the acknowledged session.
            // Never infer success for an uncertain write from somebody else's identical words.
            var hidden = Set<String>()
            var hiddenRefusals = Set<Int>()
            var answeredChoiceLineIDs = Set<String>()
            var remaining: [Outgoing] = []
            for item in outbox {
                var match = item.taskID
                if item.taskID == nil, item.delivery == .accepted, item.session == session,
                   let baseline = item.baseline {
                    let display = Transcript.task(item.text, id: "", at: 0, state: "sent", fileNames: item.attachments.map(\.name))
                    match = history.keys.filter { id in
                        guard id > baseline, taskStates[id] == "sent", let rows = history[id] else { return false }
                        return rows.contains { row in
                            row.localID == nil && row.role == .person && row.delivery == nil
                                && row.text == display?.text && row.answering == display?.answering
                        }
                    }.min()
                }
                // Bot-scoped receipts follow a globally unique journal ID across launches.
                if let match, item.session == session || item.session?.core == "", let state = taskStates[match] {
                    if var rows = history[match],
                       let targetIndex = rows.firstIndex(where: { $0.role == .person }) ?? rows.indices.first {
                        rows[targetIndex].localID = item.id
                        history[match] = rows
                    }
                    if item.delivery.isFailure && state != "sent" {
                        // A poll started before the refusal may still describe a pending row.
                        hiddenRefusals.insert(match)
                        if let lineID = item.choiceLineID {
                            let option = Transcript.splitAnswerQuote(item.text)?.body ?? item.text
                            applyChoiceDelivery(item.delivery, for: lineID, outboxID: item.id, option: option, reviewed: item.reviewed)
                        }
                        remaining.append(item)
                        continue
                    }
                    switch state {
                    case "sent":
                        clearAcknowledgedDraft(item)
                        if let lineID = item.choiceLineID {
                            let option = choiceSubmissions[lineID]?.option ?? Transcript.splitAnswerQuote(item.text)?.body ?? item.text
                            choiceSubmissions[lineID] = ChoiceSubmission(option: option, phase: .answered, outboxID: nil, error: nil)
                            choiceErrors.removeValue(forKey: lineID)
                            answeredChoiceLineIDs.insert(lineID)
                        }
                    case "not_sent":
                        var failed = item
                        let historyFailure = history[match]?.first(where: { $0.role == .person })?.delivery
                            ?? history[match]?.first?.delivery
                        if let failure = historyFailure ?? MessageDelivery(journalState: state) {
                            failed.delivery = failure
                        }
                        if let lineID = failed.choiceLineID {
                            let option = Transcript.splitAnswerQuote(failed.text)?.body ?? failed.text
                            applyChoiceDelivery(failed.delivery, for: lineID, outboxID: failed.id, option: option, reviewed: failed.reviewed)
                        }
                        remaining.append(failed)
                        hiddenRefusals.insert(match)
                    default:
                        // Keep the draft and retry interlock until a later refresh settles this row.
                        var tracked = item
                        tracked.delivery = MessageDelivery(journalState: state) ?? item.delivery
                        if let lineID = tracked.choiceLineID {
                            let option = Transcript.splitAnswerQuote(tracked.text)?.body ?? tracked.text
                            applyChoiceDelivery(tracked.delivery, for: lineID, outboxID: tracked.id, option: option, reviewed: tracked.reviewed)
                        }
                        remaining.append(tracked)
                        if let rows = history[match], !rows.isEmpty { hidden.insert(item.id) }
                    }
                } else {
                    if let lineID = item.choiceLineID {
                        let option = Transcript.splitAnswerQuote(item.text)?.body ?? item.text
                        applyChoiceDelivery(item.delivery, for: lineID, outboxID: item.id, option: option, reviewed: item.reviewed)
                    }
                    remaining.append(item)
                }
            }
            if !answeredChoiceLineIDs.isEmpty {
                remaining.removeAll { item in
                    guard let lineID = item.choiceLineID, answeredChoiceLineIDs.contains(lineID) else { return false }
                    if item.delivery.isFailure { return true }
                    if case .uncertain = item.delivery { return true }
                    return false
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
                .flatMap { _, originals in
                    originals.map { original in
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
                }
            let visibleNotices = notices.filter { !consumedNoticeIDs.contains($0.id) }
            var visible = historyLines + visibleNotices
            visible += remaining.filter { !hidden.contains($0.id) }.map { item in
                let split = Transcript.splitAnswerQuote(item.text)
                return ChatLine(id: item.id, role: .person, text: split?.body ?? item.text, atMs: item.atMs,
                                answering: split?.answering,
                                pending: item.delivery != .accepted, delivery: item.delivery,
                                journalID: item.session == session ? item.taskID : nil,
                                attachments: item.attachments)
            }
            visible.sort { $0.atMs < $1.atMs }
            if visible != lines {
                lines = visible
                entries = ChatTimeline.entries(visible)
            }
        }
    }
}

extension MobileStore.Chat {
    init(lines: [ChatLine]) {
        self.init()
        self.lines = lines
    }
}
