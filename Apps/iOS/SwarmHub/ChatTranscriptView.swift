import SwiftUI

struct ChatTranscriptView: View {
    let chat: MobileStore.Chat
    let loadOlder: () -> Void
    let answer: (String, ChatLine.Choices) -> Void
    var restore: ((String) -> Void)? = nil
    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    @AccessibilityFocusState private var focusedLine: String?
    @State private var viewport = ChatViewport()
    @State private var topID: String?

    var body: some View {
        ScrollViewReader { proxy in
            ScrollView {
                LazyVStack(alignment: .leading, spacing: 10) {
                    if chat.before != nil {
                        Button("Earlier messages", action: loadOlder)
                            .disabled(chat.loadingOlder != nil)
                            .font(.footnote).frame(maxWidth: .infinity)
                    }
                    ForEach(chat.entries) { entry in
                        if let day = entry.dayTitle {
                            DayLine(title: day)
                        } else if let line = entry.line {
                            LineView(line: line, time: entry.time, restore: chat.draft.isEmpty ? restore : nil, choose: answer)
                                .accessibilityFocused($focusedLine, equals: line.displayID)
                        }
                    }
                    Color.clear.frame(height: 1).id("end").accessibilityHidden(true)
                }
                .scrollTargetLayout()
                .padding(.horizontal, 14).padding(.vertical, 10)
            }
            .scrollPosition(id: $topID, anchor: .top)
            .defaultScrollAnchor(.bottom, for: .initialOffset)
            .defaultScrollAnchor(viewport.following ? .bottom : nil, for: .sizeChanges)
            .scrollDismissesKeyboard(.interactively)
            .onScrollPhaseChange { _, phase, context in
                viewport.phaseChanged(phase, nearBottom: ChatViewport.nearBottom(context.geometry))
            }
            .onScrollGeometryChange(for: ChatViewport.Layout.self, of: ChatViewport.Layout.init) { old, new in
                viewport.layoutChanged(from: old, to: new)
            }
            .onChange(of: chat.lines.last) {
                guard viewport.following, !viewport.interacting else { return }
                proxy.scrollTo("end", anchor: .bottom)
            }
            .overlay(alignment: .bottomTrailing) {
                if viewport.showsJump && !chat.lines.isEmpty {
                    Button {
                        viewport.jump()
                        withAnimation(reduceMotion ? nil : .easeOut(duration: 0.18)) {
                            proxy.scrollTo("end", anchor: .bottom)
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
}
