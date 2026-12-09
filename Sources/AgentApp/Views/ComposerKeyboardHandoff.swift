import AppKit

/// AppKit can receive typing between a sidebar selection and the new text editor becoming first responder.
@MainActor final class ComposerKeyboardHandoff {
    private var monitor: Any?
    private var replay: Task<Void, Never>?
    private var expiry: Task<Void, Never>?
    private var keys: [NSEvent] = []
    private weak var targetWindow: NSWindow?
    private weak var leavingEditor: NSTextView?
    private var isCurrentCheck: (@MainActor () -> Bool)?

    /// True only when `responder` is a live, visible, editable non-field-editor `NSTextView`
    /// (never a hidden warm-pooled slot's editor, a departing editor, or a read-only `TranscriptTextView`).
    static func isActiveEditableEditor(_ responder: NSResponder?, excluding leavingEditor: NSTextView? = nil) -> Bool {
        guard let tv = responder as? NSTextView,
              tv !== leavingEditor,
              tv.window != nil,
              tv.isEditable,
              !tv.isFieldEditor,
              !tv.isHiddenOrHasHiddenAncestor else { return false }
        return true
    }

    /// Fallback lookup for the active visible composer editor when focus did not land via the
    /// SwiftUI focus bridge in time, preferring the visible chat warm-pool host so inspector
    /// text views are never targeted.
    static func findVisibleEditableEditor(in window: NSWindow, excluding leavingEditor: NSTextView? = nil) -> NSTextView? {
        guard let content = window.contentView else { return nil }
        if let chatContainer = findChatPoolContainer(in: content), !chatContainer.isHiddenOrHasHiddenAncestor {
            let candidates = collectVisibleEditableEditors(in: chatContainer, excluding: leavingEditor)
            if let target = candidates.last { return target }
        }
        let candidates = collectVisibleEditableEditors(in: content, excluding: leavingEditor)
        return candidates.count == 1 ? candidates[0] : nil
    }

    private static func findChatPoolContainer(in node: NSView) -> WarmPoolContainerNSView? {
        if let container = node as? WarmPoolContainerNSView, container.kind == .chat {
            return container
        }
        for subview in node.subviews {
            if let found = findChatPoolContainer(in: subview) { return found }
        }
        return nil
    }

    private static func collectVisibleEditableEditors(in node: NSView, excluding leavingEditor: NSTextView?) -> [NSTextView] {
        guard !node.isHidden, node.alphaValue > 0.01 else { return [] }
        if let tv = node as? NSTextView {
            if tv !== leavingEditor, tv.window != nil, tv.isEditable, !tv.isFieldEditor, !tv.isHiddenOrHasHiddenAncestor {
                return [tv]
            }
            return []
        }
        var result: [NSTextView] = []
        for subview in node.subviews {
            result.append(contentsOf: collectVisibleEditableEditors(in: subview, excluding: leavingEditor))
        }
        return result
    }

    /// Resigns a stale hidden or departing `NSTextView` first responder so buffered keys never route
    /// to an inactive pooled slot.
    private static func resignStaleTextResponderIfNeeded(in window: NSWindow, leavingEditor: NSTextView?) {
        guard let tv = window.firstResponder as? NSTextView,
              tv === leavingEditor || tv.isHiddenOrHasHiddenAncestor else { return }
        window.makeFirstResponder(nil)
    }

    func begin(in window: NSWindow?, leavingEditor: NSTextView? = nil, isCurrent: @escaping @MainActor () -> Bool) {
        cancel()
        guard let window, window.isKeyWindow else { return }
        self.targetWindow = window
        self.leavingEditor = leavingEditor
        self.isCurrentCheck = isCurrent
        // A departing or hidden editor may remain the responder until SwiftUI mounts the next chat.
        Self.resignStaleTextResponderIfNeeded(in: window, leavingEditor: leavingEditor)
        monitor = NSEvent.addLocalMonitorForEvents(matching: [.keyDown, .leftMouseDown, .rightMouseDown]) { [weak self] event in
            guard let self else { return event }
            return self.handleMonitorEvent(event, in: event.window)
        }
        expiry = Task { [weak self, weak window] in
            try? await Task.sleep(for: .seconds(1))
            guard !Task.isCancelled, let self else { return }
            if let window, window.isKeyWindow, self.isCurrentCheck?() == true, !self.keys.isEmpty {
                let leaving = self.leavingEditor
                Self.resignStaleTextResponderIfNeeded(in: window, leavingEditor: leaving)
                if !Self.isActiveEditableEditor(window.firstResponder, excluding: leaving),
                   window.firstResponder === window,
                   let target = Self.findVisibleEditableEditor(in: window, excluding: leaving),
                   target.acceptsFirstResponder {
                    _ = window.makeFirstResponder(target)
                }
                if Self.isActiveEditableEditor(window.firstResponder, excluding: leaving) {
                    self.deliver(in: window)
                    return
                }
            }
            self.cancel()
        }
    }

    func handleMonitorEvent(_ event: NSEvent, in eventWindow: NSWindow?) -> NSEvent? {
        guard let window = targetWindow, window.isKeyWindow, eventWindow === window, isCurrentCheck?() == true,
              event.type == .keyDown, event.modifierFlags.intersection([.command, .control]).isEmpty
        else {
            cancel()
            return event
        }
        if Self.isActiveEditableEditor(window.firstResponder, excluding: leavingEditor) {
            deliver(in: window)
            return event
        }
        Self.resignStaleTextResponderIfNeeded(in: window, leavingEditor: leavingEditor)
        guard window.firstResponder === window else {
            cancel()
            return event
        }
        // Once typing has started, keep immediately following editing keys in sequence too.
        if keys.isEmpty {
            guard let text = event.characters, !text.isEmpty, text.unicodeScalars.allSatisfy({
                !CharacterSet.controlCharacters.contains($0) && !(0xF700...0xF8FF).contains($0.value)
            }) else { cancel(); return event }
        }
        keys.append(event)
        if replay == nil {
            replay = Task { [weak self, weak window] in
                var ticks = 0
                while !Task.isCancelled {
                    guard let self, let window, window.isKeyWindow, self.isCurrentCheck?() == true else { self?.cancel(); return }
                    let leaving = self.leavingEditor
                    if Self.isActiveEditableEditor(window.firstResponder, excluding: leaving) {
                        self.deliver(in: window)
                        return
                    }
                    Self.resignStaleTextResponderIfNeeded(in: window, leavingEditor: leaving)
                    // If the SwiftUI focus bridge hasn't landed focus after ~120ms while the user
                    // is typing, recover focus directly onto the active visible composer editor.
                    if ticks >= 15, window.firstResponder === window,
                       let target = Self.findVisibleEditableEditor(in: window, excluding: leaving),
                       target.acceptsFirstResponder {
                        _ = window.makeFirstResponder(target)
                        if Self.isActiveEditableEditor(window.firstResponder, excluding: leaving) {
                            self.deliver(in: window)
                            return
                        }
                    }
                    ticks += 1
                    try? await Task.sleep(for: .milliseconds(8))
                }
            }
        }
        return nil
    }

    private func deliver(in window: NSWindow) {
        let pending = keys
        cancel()
        for key in pending { window.sendEvent(key) }
    }

    func cancel() {
        if let monitor { NSEvent.removeMonitor(monitor) }
        monitor = nil
        replay?.cancel()
        replay = nil
        expiry?.cancel()
        expiry = nil
        keys.removeAll()
        targetWindow = nil
        leavingEditor = nil
        isCurrentCheck = nil
    }
}
