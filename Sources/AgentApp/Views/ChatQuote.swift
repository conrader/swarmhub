import AppKit

enum ChatQuote {
    static func appending(_ selection: String, to draft: String) -> String {
        let excerpt = selection.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !excerpt.isEmpty else { return draft }
        let quote = excerpt.replacingOccurrences(of: "\r\n", with: "\n")
            .replacingOccurrences(of: "\r", with: "\n")
            .components(separatedBy: "\n")
            .map { $0.isEmpty ? ">" : "> " + $0 }
            .joined(separator: "\n")
        let separator = draft.isEmpty || draft.hasSuffix("\n\n") ? "" : draft.hasSuffix("\n") ? "\n" : "\n\n"
        return draft + separator + quote + "\n\n"
    }
}

@MainActor final class ChatQuotePopover {
    private var pending: Task<Void, Never>?
    private var popover: NSPopover?

    func dismiss() {
        pending?.cancel()
        pending = nil
        popover?.close()
        popover = nil
        action = nil
    }

    func schedule(at point: NSPoint, in anchor: NSView, delay: Duration, action: @escaping () -> Void) {
        dismiss()
        pending = Task { @MainActor [weak self, weak anchor] in
            do { try await Task.sleep(for: delay) } catch { return }
            guard let self, let anchor, anchor.window?.isKeyWindow == true,
                  !anchor.isHiddenOrHasHiddenAncestor else { return }
            let location = anchor.convert(point, from: nil)
            guard anchor.visibleRect.contains(location) else { return }
            let controller = NSViewController()
            let button = NSButton(title: "Quote in reply", target: self, action: #selector(quote))
            button.sizeToFit()
            let size = NSSize(width: button.frame.width + 12, height: button.frame.height + 8)
            controller.view = NSView(frame: NSRect(origin: .zero, size: size))
            button.setFrameOrigin(NSPoint(x: 6, y: 4))
            controller.view.addSubview(button)
            let popover = NSPopover()
            popover.behavior = .transient
            popover.contentViewController = controller
            popover.contentSize = size
            self.action = action
            self.popover = popover
            popover.show(relativeTo: NSRect(origin: location, size: NSSize(width: 1, height: 1)), of: anchor, preferredEdge: .maxY)
        }
    }

    private var action: (() -> Void)?

    @objc private func quote() {
        let run = action
        dismiss()
        run?()
    }
}
