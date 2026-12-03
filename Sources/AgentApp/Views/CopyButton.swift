import Accessibility
import AppKit
import SwiftUI

extension EnvironmentValues {
    @Entry var writeChatClipboard: @MainActor (NSPasteboardItem) -> Bool = { item in
        ChatClipboard.write(item, to: .general)
    }
}

enum ChatClipboard {
    static func item(_ text: String) -> NSPasteboardItem? {
        let item = NSPasteboardItem()
        return item.setString(text, forType: .string) ? item : nil
    }

    static func write(_ item: NSPasteboardItem, to board: NSPasteboard) -> Bool {
        board.clearContents()
        return board.writeObjects([item])
    }
}

func copyToPasteboard(_ value: String) {
    if let item = ChatClipboard.item(value) { _ = ChatClipboard.write(item, to: .general) }
}

@MainActor struct CopyFeedback: DynamicProperty {
    @Environment(\.writeChatClipboard) private var write
    @State private var resetTask: Task<Void, Never>?

    var copied: Bool { resetTask != nil }

    func copy(_ text: String, announcement: String) {
        clear()
        guard let item = ChatClipboard.item(text), write(item) else { return }
        AccessibilityNotification.Announcement(announcement).post()
        resetTask = Task { @MainActor in
            do { try await Task.sleep(for: .seconds(1.5)) } catch { return }
            guard !Task.isCancelled else { return }
            resetTask = nil
        }
    }

    func clear() {
        resetTask?.cancel()
        resetTask = nil
    }
}

/// Keeps reply projection and draft formatting off the rendering path until clicked.
struct CopyButton: View {
    private let text: @MainActor () -> String
    private let subject: String?
    private let iconOnly: Bool
    private var feedback = CopyFeedback()

    init(text: @autoclosure @escaping @MainActor () -> String, subject: String? = nil, iconOnly: Bool = true) {
        self.text = text
        self.subject = subject
        self.iconOnly = iconOnly
    }

    var body: some View {
        let action = subject.map { "Copy " + $0 } ?? "Copy"
        let confirmation = subject.map { "Copied " + $0 } ?? "Copied"
        Button {
            feedback.copy(text(), announcement: confirmation)
        } label: {
            if feedback.copied {
                Label("Copied", systemImage: "checkmark").labelStyle(.titleAndIcon)
                    .padding(.horizontal, iconOnly ? 4 : 0).fixedSize()
            } else if iconOnly {
                Image(systemName: "doc.on.doc")
            } else {
                Text("Copy")
            }
        }
        .accessibilityLabel(feedback.copied ? confirmation : action)
        .help(feedback.copied ? confirmation : action)
        .onDisappear { feedback.clear() }
    }
}
