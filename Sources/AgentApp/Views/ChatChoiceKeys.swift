import AppKit
import SwiftUI

enum ChatChoiceKey: Equatable {
    case option(Int), move(Int), toggleHighlighted, submit, clear

    static func route(character: String?, keyCode: UInt16, optionCount: Int, typing: Bool) -> Self? {
        guard !typing, optionCount > 0 else { return nil }
        switch keyCode {
        case 125: return .move(1)
        case 126: return .move(-1)
        case 49: return .toggleHighlighted
        case 36, 76: return .submit
        case 53: return .clear
        default:
            guard let character, character.count == 1, let digit = Int(character),
                  (1...9).contains(digit), digit <= optionCount else { return nil }
            return .option(digit - 1)
        }
    }
}

@MainActor final class ChatChoiceKeys {
    private let cards = NSHashTable<ChatChoiceKeyAnchor>.weakObjects()

    func attach(_ card: ChatChoiceKeyAnchor) { cards.add(card) }

    func handle(_ event: NSEvent, in window: NSWindow) -> Bool {
        let responder = window.firstResponder
        let typing = !(responder is TranscriptTextView)
            && (responder is NSText || responder is NSTextField || responder is NSTextInputClient
                || (responder as? NSControl)?.currentEditor() != nil)
        guard !typing else { return false }
        guard let card = openCard(in: window), let key = ChatChoiceKey.route(character: event.charactersIgnoringModifiers, keyCode: event.keyCode,
                                                      optionCount: card.optionCount, typing: typing) else { return false }
        return card.handle(key)
    }

    /// The question nearest to the message box that can be seen.
    private func openCard(in window: NSWindow) -> ChatChoiceKeyAnchor? {
        cards.allObjects.filter {
            $0.window === window && $0.optionCount > 0 && !$0.isHiddenOrHasHiddenAncestor && !$0.visibleRect.isEmpty
        }.min { $0.convert($0.bounds, to: nil).midY < $1.convert($1.bounds, to: nil).midY }
    }

    /// Command-Return in an empty message box. It sends only a choice that is already marked on the card. With none
    /// marked it marks the first one, so nothing is answered that the person has not seen; a card with one button presses it.
    func answerFromMessageBox(in window: NSWindow) -> Bool {
        guard let card = openCard(in: window) else { return false }
        return Self.answer(optionCount: card.optionCount, handle: card.handle)
    }

    static func answer(optionCount: Int, handle: (ChatChoiceKey) -> Bool) -> Bool {
        guard optionCount > 0 else { return false }
        if handle(.submit) { return true }
        return handle(optionCount == 1 ? .option(0) : .move(1))
    }
}

extension EnvironmentValues {
    @Entry var chatChoiceKeys: ChatChoiceKeys? = nil
}

final class ChatChoiceKeyAnchor: NSView {
    var optionCount = 0
    var handle: (ChatChoiceKey) -> Bool = { _ in false }
    override func hitTest(_ point: NSPoint) -> NSView? { nil }
}

private struct ChatChoiceKeyRegistration: NSViewRepresentable {
    let keys: ChatChoiceKeys
    let optionCount: Int
    let handle: (ChatChoiceKey) -> Bool

    func makeNSView(context: Context) -> ChatChoiceKeyAnchor {
        let view = ChatChoiceKeyAnchor()
        keys.attach(view)
        return view
    }

    func updateNSView(_ view: ChatChoiceKeyAnchor, context: Context) {
        view.optionCount = optionCount
        view.handle = handle
    }

    static func dismantleNSView(_ view: ChatChoiceKeyAnchor, coordinator: ()) {
        view.optionCount = 0
        view.handle = { _ in false }
    }
}

extension View {
    func chatChoiceKeys(_ keys: ChatChoiceKeys?, count: Int, handle: @escaping (ChatChoiceKey) -> Bool) -> some View {
        background {
            if let keys, count > 0 {
                ChatChoiceKeyRegistration(keys: keys, optionCount: count, handle: handle)
            }
        }
    }
}

struct ChatChoiceKeycap: View {
    let index: Int
    var highlighted = false
    var navigationLabel = "↵"

    var body: some View {
        Text(index < 9 ? String(index + 1) : navigationLabel)
            .font(.caption.monospacedDigit())
            .frame(minWidth: 18, minHeight: 18)
            .foregroundStyle(highlighted ? Color.white : Color.secondary)
            .background(highlighted ? Color.accentColor : Color.primary.opacity(0.07), in: RoundedRectangle(cornerRadius: 4))
            .accessibilityHidden(true)
    }
}

struct ChatChoiceCursor {
    var index: Int?

    mutating func move(_ step: Int, count: Int) {
        guard count > 0 else { return }
        index = ((index ?? (step > 0 ? -1 : 0)) + step + count) % count
    }

    mutating func clear() -> Bool {
        guard index != nil else { return false }
        index = nil
        return true
    }
}

struct ChatMultipleChoiceSelection {
    var cursor = ChatChoiceCursor()
    private(set) var selected: Set<String> = []

    mutating func toggle(_ option: String) {
        if selected.remove(option) == nil { selected.insert(option) }
    }

    mutating func handle(_ key: ChatChoiceKey, options: [String], other: String,
                         submit: (Set<String>) -> Void) -> Bool {
        switch key {
        case .option(let index):
            guard options.indices.contains(index) else { return false }
            toggle(options[index])
        case .toggleHighlighted:
            guard let index = cursor.index, options.indices.contains(index) else { return false }
            toggle(options[index])
        case .move(let step):
            cursor.move(step, count: options.count)
        case .submit:
            if selected.isEmpty && other.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
                guard let index = cursor.index, options.indices.contains(index) else { return false }
                selected.insert(options[index])
            }
            cursor.index = nil
            submit(selected)
        case .clear:
            return cursor.clear()
        }
        return true
    }
}
