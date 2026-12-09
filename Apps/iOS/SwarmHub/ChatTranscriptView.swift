import SwiftUI

struct ChatTranscriptView: View {
    let chat: MobileStore.Chat
    var draftIsEmpty: Bool? = nil
    var heldBurst: MobileStore.HeldBurst? = nil
    let loadOlder: () -> Void
    let answer: (String, ChatLine.Choices, String) -> Void
    var restore: ((String, [TaskAttachment]) -> Void)? = nil
    var allowAnotherSend: ((String) -> Void)? = nil
    var dismissSendFailure: ((String) -> Void)? = nil
    var sendHeldNow: (() -> Void)? = nil
    var cancelHeld: (() -> Void)? = nil
    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    @AccessibilityFocusState private var focusedLine: String?
    @State private var viewport = ChatViewport()
    @State private var position = ScrollPosition(idType: String.self)

    @State private var page = PageLocation()
    @State private var highlightedEntryID: String?
    @State private var highlightTask: Task<Void, Never>?
    @State private var pendingJumpJournalID: Int?
    @State private var pendingJumpPagesRemaining = 0

    private static let maxJumpOlderPages = 5

    private func jumpToJournalID(_ id: Int) {
        if let entryID = chat.entryID(forJournalID: id) {
            pendingJumpJournalID = nil
            pendingJumpPagesRemaining = 0
            scrollToAndHighlight(entryID)
            return
        }
        guard chat.before != nil else {
            pendingJumpJournalID = nil
            pendingJumpPagesRemaining = 0
            return
        }
        pendingJumpJournalID = id
        pendingJumpPagesRemaining = Self.maxJumpOlderPages
        if chat.loadingOlder == nil {
            pendingJumpPagesRemaining -= 1
            viewport.readEarlier()
            page.capture()
            loadOlder()
        }
    }

    private func scrollToAndHighlight(_ entryID: String) {
        viewport.readEarlier()
        withAnimation(reduceMotion ? nil : .easeInOut(duration: 0.25)) {
            position.scrollTo(id: entryID, anchor: .center)
        }
        focusedLine = entryID
        highlightTask?.cancel()
        withAnimation(reduceMotion ? nil : .easeIn(duration: 0.15)) {
            highlightedEntryID = entryID
        }
        highlightTask = Task {
            try? await Task.sleep(for: .milliseconds(1200))
            guard !Task.isCancelled else { return }
            withAnimation(reduceMotion ? nil : .easeOut(duration: 0.35)) {
                if highlightedEntryID == entryID {
                    highlightedEntryID = nil
                }
            }
        }
    }

    // Snapshot the top visible message and its alignment when the reader requests
    // history. A day header or the paging button can disappear during the prepend.
    private struct Anchor: Equatable {
        let id: String
        let top: CGFloat
        let alignment: CGFloat
    }

    private final class PageLocation {
        var visible: [String: Anchor] = [:]
        var saved: Anchor?
        func capture() {
            saved = visible.values.min { abs($0.top) < abs($1.top) }
        }
    }

    var body: some View {
        ScrollView {
            LazyVStack(alignment: .leading, spacing: 10) {
                if chat.before != nil {
                    Button("Earlier messages") {
                        viewport.readEarlier()
                        page.capture()
                        loadOlder()
                    }
                    .disabled(chat.loadingOlder != nil)
                    .font(.footnote).frame(maxWidth: .infinity)
                }
                let isDraftEmpty = (draftIsEmpty ?? chat.draft.isEmpty) && chat.draftAttachments.isEmpty
                let outboxByID = chat.outbox.isEmpty ? [:] : Dictionary(chat.outbox.map { ($0.id, $0) }, uniquingKeysWith: { first, _ in first })
                let awaitingAnswerIDs = chat.awaitingAnswerEntryIDs()
                ForEach(chat.entries) { entry in
                    VStack(alignment: .leading, spacing: 0) {
                        if let day = entry.dayTitle {
                            DayLine(title: day).equatable()
                        } else if let line = entry.line {
                            let item = outboxByID[line.displayID]
                            LineView(line: line, time: entry.time,
                                     restoreText: item?.text,
                                     restoreAttachments: item?.attachments ?? [],
                                     restore: isDraftEmpty ? restore : nil,
                                     reviewed: item?.reviewed == true,
                                     review: item?.needsReview == true ? { allowAnotherSend?(line.displayID) } : nil,
                                     dismissFailure: chat.showsSendFailureBadge(for: line) ? dismissSendFailure : nil,
                                     isHighlighted: highlightedEntryID == entry.id,
                                     isAwaitingAnswer: awaitingAnswerIDs.contains(entry.id),
                                     choiceState: line.choices != nil ? chat.choiceState(for: line.id) : .open(),
                                     onJump: { jumpToJournalID($0) },
                                     choose: { option, choices in answer(option, choices, line.id) })
                                .equatable()
                                .accessibilityFocused($focusedLine, equals: line.displayID)
                                .onGeometryChange(for: Anchor?.self) { proxy in
                                    guard chat.before != nil, let bounds = proxy.bounds(of: .named("chatTranscript")),
                                          bounds.maxY > 0, bounds.minY < proxy.size.height else { return nil }
                                    let travel = bounds.height - proxy.size.height
                                    let y = travel == 0 ? 0 : -bounds.minY / travel
                                    return Anchor(id: entry.id, top: -bounds.minY, alignment: y)
                                } action: { page.visible[entry.id] = $0 }
                                .onDisappear { page.visible[entry.id] = nil }
                        }
                    }
                    .id(entry.id)
                }
                if let heldBurst {
                    HeldBurstView(burst: heldBurst, sendNow: sendHeldNow, cancel: cancelHeld)
                        .equatable()
                        .id("held-\(heldBurst.id.uuidString)")
                }
            }
            .scrollTargetLayout()
            .padding(.horizontal, 14).padding(.vertical, 10)
        }
        .coordinateSpace(name: "chatTranscript")
        .scrollPosition($position)
        .defaultScrollAnchor(.bottom, for: .initialOffset)
        .defaultScrollAnchor(viewport.following ? .bottom : nil, for: .sizeChanges)
        .scrollDismissesKeyboard(.interactively)
        .onScrollPhaseChange { _, phase, context in
            if phase == .idle, chat.loadingOlder != nil { page.capture() }
            viewport.phaseChanged(phase, nearBottom: ChatViewport.nearBottom(context.geometry))
        }
        .onChange(of: chat.lastOlderPage) {
            if let targetID = pendingJumpJournalID {
                if let entryID = chat.entryID(forJournalID: targetID) {
                    pendingJumpJournalID = nil
                    pendingJumpPagesRemaining = 0
                    page.saved = nil
                    scrollToAndHighlight(entryID)
                    return
                }
                if let anchor = page.saved, !viewport.following {
                    position.scrollTo(id: anchor.id, anchor: UnitPoint(x: 0.5, y: anchor.alignment))
                }
                page.saved = nil
                if chat.before != nil, pendingJumpPagesRemaining > 0 {
                    pendingJumpPagesRemaining -= 1
                    viewport.readEarlier()
                    page.capture()
                    loadOlder()
                } else {
                    pendingJumpJournalID = nil
                    pendingJumpPagesRemaining = 0
                }
                return
            }
            if let anchor = page.saved, !viewport.following {
                position.scrollTo(id: anchor.id, anchor: UnitPoint(x: 0.5, y: anchor.alignment))
            }
            page.saved = nil
        }
        .onChange(of: chat.loadingOlder) { oldValue, newValue in
            if let finished = oldValue, newValue == nil, chat.lastOlderPage != finished, pendingJumpJournalID != nil {
                pendingJumpJournalID = nil
                pendingJumpPagesRemaining = 0
            }
        }
        .onDisappear {
            highlightTask?.cancel()
            highlightTask = nil
            pendingJumpJournalID = nil
            pendingJumpPagesRemaining = 0
        }
        .onChange(of: chat.lines.last) {
            guard viewport.following, !viewport.interacting else { return }
            position.scrollTo(edge: .bottom)
        }
        .onChange(of: heldBurst) { _, next in
            guard next != nil, viewport.following, !viewport.interacting else { return }
            position.scrollTo(edge: .bottom)
        }
        .overlay(alignment: .bottomTrailing) {
            if viewport.showsJump && !chat.lines.isEmpty {
                Button {
                    viewport.jump()
                    withAnimation(reduceMotion ? nil : .easeOut(duration: 0.18)) {
                        position.scrollTo(edge: .bottom)
                    }
                    focusedLine = chat.lines.last?.displayID
                } label: {
                    Image(systemName: "arrow.down").font(.headline)
                        .frame(width: 46, height: 46)
                        .background(.regularMaterial, in: Circle()).shadow(radius: 2)
                }
                .accessibilityLabel("Jump to newest message")
                .accessibilityIdentifier("chat.jumpToNewest")
                .padding(12)
            }
        }
    }
}
