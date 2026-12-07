import SwiftUI

struct ChatTranscriptView: View {
    let chat: MobileStore.Chat
    var draftIsEmpty: Bool? = nil
    let loadOlder: () -> Void
    let answer: (String, ChatLine.Choices) -> Void
    var restore: ((String) -> Void)? = nil
    var allowAnotherSend: ((String) -> Void)? = nil
    var dismissSendFailure: ((String) -> Void)? = nil
    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    @AccessibilityFocusState private var focusedLine: String?
    @State private var viewport = ChatViewport()
    @State private var position = ScrollPosition(idType: String.self)

    @State private var page = PageLocation()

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
                let isDraftEmpty = draftIsEmpty ?? chat.draft.isEmpty
                let outboxByID = chat.outbox.isEmpty ? [:] : Dictionary(chat.outbox.map { ($0.id, $0) }, uniquingKeysWith: { first, _ in first })
                ForEach(chat.entries) { entry in
                    VStack(alignment: .leading, spacing: 0) {
                        if let day = entry.dayTitle {
                            DayLine(title: day).equatable()
                        } else if let line = entry.line {
                            let item = outboxByID[line.displayID]
                            LineView(line: line, time: entry.time,
                                     restoreText: item?.text,
                                     restore: isDraftEmpty ? restore : nil,
                                     reviewed: item?.reviewed == true,
                                     review: item?.needsReview == true ? { allowAnotherSend?(line.displayID) } : nil,
                                     dismissFailure: chat.showsSendFailureBadge(for: line) ? dismissSendFailure : nil,
                                     choose: answer)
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
            if let anchor = page.saved, !viewport.following {
                position.scrollTo(id: anchor.id, anchor: UnitPoint(x: 0.5, y: anchor.alignment))
            }
            page.saved = nil
        }
        .onChange(of: chat.lines.last) {
            guard viewport.following, !viewport.interacting else { return }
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
