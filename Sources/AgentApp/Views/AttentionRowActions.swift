import AppKit
import SwiftUI

/// One action on a Needs Attention row ("Dismiss", "Hide until it changes", "Mark as Read"): a small trailing
/// button that shows while the pointer is over the row or the button has keyboard focus, as in Mail; in the row's
/// context menu; and as a wider button that a two-finger swipe to the left reveals (a swipe to the right hides it).
struct AttentionRowAction: ViewModifier {
    let title: String
    let systemImage: String
    let perform: () -> Void
    @State private var revealed = false
    @State private var hovering = false
    @State private var monitor: Any?
    @State private var travel: CGFloat = 0
    @FocusState private var focused: Bool

    static func title(for mark: AttentionMark) -> String { mark.clearable ? "Dismiss" : "Hide until it changes" }

    func body(content: Content) -> some View {
        HStack(spacing: 6) {
            content.frame(maxWidth: .infinity, alignment: .leading)
            if revealed {
                Button(title, systemImage: systemImage) {
                    revealed = false
                    perform()
                }.labelStyle(.titleAndIcon).controlSize(.small).buttonStyle(.borderedProminent).tint(.secondary)
                    .transition(.move(edge: .trailing).combined(with: .opacity))
            } else {
                Button(title, systemImage: systemImage, action: perform)
                    .labelStyle(.iconOnly).buttonStyle(.borderless).foregroundStyle(.secondary)
                    .focused($focused).help(title)
                    .opacity(hovering || focused ? 1 : 0)
                    .accessibilityHidden(true) // VoiceOver offers the same action on the row (below).
            }
        }
        .contextMenu { Button(title, systemImage: systemImage, action: perform) }
        .accessibilityAction(named: Text(title), perform)
        .onHover { inside in
            hovering = inside
            if inside { startWatchingSwipes() } else { stopWatchingSwipes() }
        }
        .onDisappear { stopWatchingSwipes() }
    }

    /// Trackpad swipes arrive as horizontal scroll events. They pass through unchanged, so the list still scrolls.
    private func startWatchingSwipes() {
        guard monitor == nil else { return }
        monitor = NSEvent.addLocalMonitorForEvents(matching: .scrollWheel) { event in
            guard hovering, event.hasPreciseScrollingDeltas, abs(event.scrollingDeltaX) > abs(event.scrollingDeltaY) else { return event }
            if event.phase == .began { travel = 0 }
            // Negative: the fingers moved left, whichever way the person set scrolling to go.
            travel += event.isDirectionInvertedFromDevice ? event.scrollingDeltaX : -event.scrollingDeltaX
            if travel < -40, !revealed { withAnimation(.snappy) { revealed = true } }
            if travel > 40, revealed { withAnimation(.snappy) { revealed = false } }
            return event
        }
    }

    private func stopWatchingSwipes() {
        if let monitor { NSEvent.removeMonitor(monitor) }
        monitor = nil
        travel = 0
    }
}

extension View {
    func attentionAction(_ title: String, systemImage: String = "xmark.circle", perform: @escaping () -> Void) -> some View {
        modifier(AttentionRowAction(title: title, systemImage: systemImage, perform: perform))
    }

    /// Dismiss (or hide until it changes) the item `mark` names.
    func attentionAction(_ mark: AttentionMark?, store: AppStore) -> some View {
        Group {
            if let mark {
                attentionAction(AttentionRowAction.title(for: mark), systemImage: mark.clearable ? "xmark.circle" : "eye.slash") {
                    store.dismiss(mark)
                }
            } else { self }
        }
    }
}

/// A chat's row in Needs Attention or Activity: dismiss or hide what it reports; an unread row is marked read.
struct ActivityRowAction: ViewModifier {
    @EnvironmentObject private var store: AppStore
    let row: WorkspaceActivityItem

    func body(content: Content) -> some View {
        if row.section == .attention, let mark = row.chatAction {
            content.attentionAction(mark, store: store)
        } else if row.chat.isUnread {
            content.attentionAction("Mark as Read", systemImage: "envelope.open") { store.markRead(row.chat) }
        } else {
            content
        }
    }
}
