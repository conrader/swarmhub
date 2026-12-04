import Combine
import SwiftUI

/// The transcript's queue projection, rebuilt when the rows change or a row's structure changes. Each row is watched
/// once: when rows are appended or removed, only those rows gain or lose their watch.
final class ChatTranscriptCache {
    private var revision: Int?
    /// Keyed by row identity; each entry holds its row, so no other row can take that identity while it is kept.
    private var subscriptions: [ObjectIdentifier: (row: ChatMessage, watch: AnyCancellable)] = [:]
    private var cached: ChatQueuePresentation?
    private(set) var builds = 0
    /// Rows watched now, and watches made in all (tests read them).
    var watching: Int { subscriptions.count }
    private(set) var watchesMade = 0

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

    init(_ messages: [ChatMessage]) {
        transcript.reserveCapacity(messages.count)
        var previousWasWaiting = false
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
            if !message.isSilent { transcript.append(message); order.append(message.id) }
        }
    }
}

extension ChatMessage {
    var isQueuedUserMessage: Bool { role == .user && metadata[TurnWaitCopy.key] == "waiting" }
}

struct ChatQueueSummary: View {
    @EnvironmentObject private var store: AppStore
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
