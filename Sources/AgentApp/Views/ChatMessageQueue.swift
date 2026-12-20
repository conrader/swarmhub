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

    /// Invoked whenever any watched row emits `structureDidChange` (after invalidating `cached`).
    var onStructureChange: (() -> Void)?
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
                kept[id] = (message, message.structureDidChange.sink { [weak self] in
                    self?.cached = nil
                    self?.onStructureChange?()
                })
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
    private(set) var receiptAnswerByQuestionID: [UUID: ChatMessage] = [:]
    private(set) var awaitingAnswerIDs: Set<UUID> = []
    private(set) var coalescing = OutgoingBubbleCoalescer.Projection()
    var coalescedFollowersByLeadID: [UUID: [ChatMessage]] { coalescing.followersByLeadID }
    var coalescedLeadByFollowerID: [UUID: UUID] { coalescing.leadIDByFollowerID }
    var coalescedHiddenIDs: Set<UUID> { coalescing.hiddenIDs }
    var hasFollowingAssistantReplyByID: Set<UUID> { coalescing.hasFollowingAssistantReplyByID }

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
                if message.role == .assistant {
                    for questionID in message.answeredQuestionIDs where answerByQuestionID[questionID] == nil {
                        answerByQuestionID[questionID] = message
                    }
                    if let forUser = message.metadata[TurnKey.forUser].flatMap(UUID.init(uuidString:)) {
                        receiptAnswerByQuestionID[forUser] = message
                    }
                }
            }
        }
        for (questionID, answer) in answerByQuestionID {
            receiptAnswerByQuestionID[questionID] = answer
        }
        let start = lastAssistantIndex >= 0 ? lastAssistantIndex + 1 : 0
        if start < transcript.count {
            awaitingAnswerIDs = Set(transcript[start...].compactMap { $0.role == .user ? $0.id : nil })
        }
        coalescing = OutgoingBubbleCoalescer.project(transcript, answerByQuestionID: answerByQuestionID)
    }
}

extension ChatMessage {
    var answeredQuestionIDs: [UUID] {
        (replyToID.map { [$0] } ?? []) + sharedWorkspaceQuestionIDs
    }

    var isQueuedUserMessage: Bool { role == .user && metadata[TurnWaitCopy.key] == "waiting" }
}

struct ChatComposerDockState: Equatable {
    let waitingCount: Int
    let hasDecision: Bool
    let hasNotice: Bool

    /// Sent and queued messages stay in the transcript as bubbles and never dock into the composer.
    var isJoined: Bool { hasDecision || hasNotice }
    var defaultQueueExpanded: Bool { false }
    var composerShape: UnevenRoundedRectangle {
        UnevenRoundedRectangle(topLeadingRadius: isJoined ? 0 : ReadingMetrics.editorRadius, bottomLeadingRadius: ReadingMetrics.editorRadius,
                               bottomTrailingRadius: ReadingMetrics.editorRadius, topTrailingRadius: isJoined ? 0 : ReadingMetrics.editorRadius)
    }
    var dockShape: UnevenRoundedRectangle {
        UnevenRoundedRectangle(topLeadingRadius: ReadingMetrics.editorRadius, bottomLeadingRadius: 0,
                               bottomTrailingRadius: 0, topTrailingRadius: ReadingMetrics.editorRadius)
    }
}

struct ChatComposerDecision {
    let summary: String
    let deliveryBlocked: Bool
    var actionTitle = "Review"
    var action: (() -> Void)? = nil
    var refreshPromptSince: Date? = nil
    var refreshPrompt: (() async -> Void)? = nil
    var details: AnyView? = nil
}

struct ChatComposerDock: View {
    let queue: ChatQueuePresentation
    let decision: ChatComposerDecision?
    @State private var reviewing = false

    var body: some View {
        if let decision {
            VStack(alignment: .leading, spacing: 0) {
                HStack(spacing: 8) {
                    Image(systemName: "hand.raised.fill").foregroundStyle(AppColor.caution).accessibilityHidden(true)
                    VStack(alignment: .leading, spacing: 2) {
                        Text("Needs your decision").fontWeight(.semibold).foregroundStyle(AppColor.caution)
                        Text(decision.summary).lineLimit(1)
                        Text(decision.deliveryBlocked
                             ? "You can keep drafting. Answer the prompt to send."
                             : "You can still draft and queue messages.")
                            .foregroundStyle(.secondary)
                    }.frame(maxWidth: .infinity, alignment: .leading)
                    Button(reviewing && decision.action == nil ? "Hide details" : decision.actionTitle) {
                        if let action = decision.action { action() } else { reviewing.toggle() }
                    }.controlSize(.small)
                }.font(.caption).padding(.horizontal, 12).padding(.vertical, 7)
                if reviewing, let details = decision.details {
                    ScrollView { details }.frame(maxHeight: 220)
                        .fixedSize(horizontal: false, vertical: true)
                        .padding(.horizontal, 8).padding(.bottom, 6)
                }
            }
            .background(AppColor.caution.opacity(0.06))
            .task(id: decision.refreshPromptSince) {
                guard let refresh = decision.refreshPrompt else { return }
                while !Task.isCancelled {
                    await refresh()
                    do { try await Task.sleep(for: .seconds(4)) } catch { return }
                }
            }
        }
    }
}
