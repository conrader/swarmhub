import Combine
import SwiftUI

/// The transcript's queue projection, rebuilt when the rows change or a row's structure changes. Each row is watched
/// once: when rows are appended or removed, only those rows gain or lose their watch.
final class ChatTranscriptCache {
    private var revision: Int?
    /// Keyed by row identity; each entry holds its row, so no other row can take that identity while it is kept.
    private var subscriptions: [ObjectIdentifier: (row: ChatMessage, watch: AnyCancellable)] = [:]
    private struct SidebarDateKey: Equatable {
        let revision: Int
        let count: Int
        let lastID: UUID?
        let lastDate: Date?
        let lastContentRevision: Int
        let firstTime: Date?
    }

    private struct SidebarFragmentKey: Equatable {
        let revision: Int
        let count: Int
        let lastID: UUID?
        let draft: String
        let isWorking: Bool
        let archiveID: String?
        let working: String?
    }

    private struct FragmentRowStamp {
        let row: ChatMessage
        let contentRevision: Int
    }

    private var cached: ChatQueuePresentation?
    private var cachedSidebarDate: Date?
    private var sidebarDateKey: SidebarDateKey?
    private var cachedFragment: String?
    private var fragmentKey: SidebarFragmentKey?
    private var fragmentInspected: [FragmentRowStamp] = []
    private(set) var builds = 0
    /// Rows watched now, and watches made in all (tests read them).
    var watching: Int { subscriptions.count }
    private(set) var watchesMade = 0

    func sidebarFragment(messages: [ChatMessage], revision: Int, draft: String?, isWorking: Bool,
                         archiveNewest: ArchivedMessage?, working: String? = nil) -> String {
        let key = SidebarFragmentKey(
            revision: revision, count: messages.count, lastID: messages.last?.id,
            draft: draft ?? "", isWorking: isWorking,
            archiveID: archiveNewest?.dedupeKey, working: working
        )
        if let cachedFragment, fragmentKey == key, fragmentInspectedMatches(messages) {
            return cachedFragment
        }
        let result = SidebarFragment.textWithInspectedCount(
            messages: messages, draft: draft, isWorking: isWorking,
            archiveNewest: archiveNewest, working: working
        )
        cachedFragment = result.text
        fragmentKey = key
        fragmentInspected = messages.suffix(result.inspectedCount).map {
            FragmentRowStamp(row: $0, contentRevision: $0.contentRevision)
        }
        return result.text
    }

    private func fragmentInspectedMatches(_ messages: [ChatMessage]) -> Bool {
        let suffixStart = messages.count - fragmentInspected.count
        guard suffixStart >= 0 else { return false }
        for (offset, stamp) in fragmentInspected.enumerated() {
            let row = messages[suffixStart + offset]
            if row !== stamp.row || row.contentRevision != stamp.contentRevision {
                return false
            }
        }
        return true
    }

    func latestSidebarDate(_ messages: [ChatMessage], revision: Int) -> Date {
        let last = messages.last
        let key = SidebarDateKey(revision: revision, count: messages.count, lastID: last?.id, lastDate: last?.transcriptDate,
                                 lastContentRevision: last?.contentRevision ?? 0, firstTime: messages.first?.transcriptDate)
        if let cachedSidebarDate, sidebarDateKey == key {
            return cachedSidebarDate
        }
        var latest = Date.distantPast
        for message in messages.reversed() where message.transcriptDate > latest && message.contributesToSidebarDate {
            latest = message.transcriptDate
        }
        cachedSidebarDate = latest
        sidebarDateKey = key
        return latest
    }

    func projection(_ messages: [ChatMessage], revision: Int) -> ChatQueuePresentation {
        if self.revision != revision {
            var kept: [ObjectIdentifier: (row: ChatMessage, watch: AnyCancellable)] = [:]
            kept.reserveCapacity(messages.count)
            for message in messages {
                let id = ObjectIdentifier(message)
                guard kept[id] == nil else { continue }
                if let watch = subscriptions.removeValue(forKey: id) { kept[id] = watch; continue }
                watchesMade += 1
                kept[id] = (message, message.structureDidChange.sink { [weak self] in self?.cached = nil })
            }
            // What is left belongs to rows that are gone; dropping it ends their watch.
            subscriptions = kept
            self.revision = revision
            cached = nil
        }
        if let cached { return cached }
        let queue = ChatQueuePresentation(messages)
        cached = queue
        builds += 1
        return queue
    }
}

/// Queue markers stay in the saved transcript for delivery and recovery. Present their reason once per conversation.
struct ChatQueuePresentation {
    var transcript: [ChatMessage] = []
    private(set) var byID: [UUID: ChatMessage] = [:]
    var waiting: [ChatMessage] = []
    var reason: String?
    private(set) var order: [UUID] = []
    private(set) var answerByQuestionID: [UUID: ChatMessage] = [:]
    private(set) var awaitingAnswerIDs: Set<UUID> = []

    init(_ messages: [ChatMessage]) {
        transcript.reserveCapacity(messages.count)
        order.reserveCapacity(messages.count)
        var previousWasWaiting = false
        var lastAssistantIndex = -1
        for message in messages {
            if byID[message.id] == nil { byID[message.id] = message }
            if previousWasWaiting, message.role == .system, message.metadata[TurnWaitCopy.key] == "line" {
                if waiting.count == 1, message.content != TurnWaitCopy.behind {
                    reason = message.content
                }
                previousWasWaiting = false
                continue
            }
            previousWasWaiting = message.isQueuedUserMessage
            if previousWasWaiting { waiting.append(message) }
            if !message.isSilent && !message.hidesQueuedReplyPlaceholder {
                if message.role == .assistant { lastAssistantIndex = transcript.count }
                transcript.append(message)
                order.append(message.id)
                if message.role == .assistant, let questionID = message.replyToID, answerByQuestionID[questionID] == nil {
                    answerByQuestionID[questionID] = message
                }
            }
        }
        let start = lastAssistantIndex >= 0 ? lastAssistantIndex + 1 : 0
        if start < transcript.count {
            awaitingAnswerIDs = Set(transcript[start...].compactMap { $0.role == .user ? $0.id : nil })
        }
    }
}

extension ChatMessage {
    var isQueuedUserMessage: Bool { role == .user && metadata[TurnWaitCopy.key] == "waiting" }
}

struct ChatQueueSummary: View {
    let queue: ChatQueuePresentation

    var body: some View {
        StoreAware { relay in
            ChatQueueSummaryBody(store: relay.store, queue: queue)
        }
    }
}

private struct ChatQueueSummaryBody: View {
    let store: AppStore
    let queue: ChatQueuePresentation
    @State private var expanded = false

    var body: some View {
        if !queue.waiting.isEmpty {
            Button { expanded.toggle() } label: {
                HStack(spacing: 6) {
                    Image(systemName: "clock")
                    Text("\(queue.waiting.count) queued").fontWeight(.semibold)
                    if let reason = queue.reason {
                        Text(reason).foregroundStyle(.secondary).lineLimit(1)
                    }
                    Image(systemName: "chevron.up").imageScale(.small)
                }
                .font(.caption).contentShape(Rectangle())
            }
            .buttonStyle(.plain).help("View queued messages")
            .padding(.horizontal, 20).padding(.vertical, 4)
            .frame(maxWidth: 720, alignment: .leading)
            .popover(isPresented: $expanded, arrowEdge: .top) {
                VStack(alignment: .leading, spacing: 10) {
                    Text("Queued messages").font(.headline)
                    if let reason = queue.reason { Text(reason).font(.caption).foregroundStyle(.secondary) }
                    ScrollView {
                        VStack(alignment: .leading, spacing: 10) {
                            ForEach(queue.waiting) { message in
                                HStack(alignment: .firstTextBaseline, spacing: 10) {
                                    Text(verbatim: SidebarFragment.preview(message))
                                        .lineLimit(3).frame(maxWidth: .infinity, alignment: .leading)
                                    if let claim = store.waitingDirectClaim(for: message) {
                                        Button("Cancel") { store.cancelQueuedSend(claim) }
                                            .controlSize(.small).accessibilityLabel("Cancel queued send")
                                    }
                                }
                            }
                        }
                    }.frame(maxHeight: 240).fixedSize(horizontal: false, vertical: true)
                }.padding(14).frame(width: 320)
            }
            .onDisappear { expanded = false }
        }
    }
}
