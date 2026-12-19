import AppKit
import SwiftUI

/// Multi-select in one transcript (`MessageSelectionState`): ⌘-click and ⇧-click pick rows, ⌘C or the context menu copies
/// them as plain text (`MessageCopy`), Escape or a plain click in the transcript clears. A local event monitor reads the
/// clicks, so a modified click on a row never starts a text selection and a plain click still selects text as before.
/// Rows report their frames in the transcript content's space and a transparent view there converts the click, so the
/// clicked row is right after a scroll too. Only the transcript's own window counts, so sheets, popovers and other
/// windows keep their clicks and keys. Not observed by the chat itself: only picked rows redraw.
@MainActor final class MessageSelection: ObservableObject {
    nonisolated static let space = "messageSelection"
    @Published private(set) var state = MessageSelectionState()
    /// The transcript content's view (`SelectionReader`): its window, and a click's point in `space`.
    let characters = TranscriptSelection()
    weak var reader: NSView? {
        didSet {
            characters.reader = reader
            syncScrollView()
            windowDidChange(reader?.window)
        }
    }
    private var rows: [ChatMessage] = []
    private var describe: (ChatMessage) -> CopiedMessage = { CopiedMessage(author: "", date: $0.transcriptDate, text: MessageCopy.body($0.content)) }
    private var frames: [UUID: CGRect] = [:], inTranscript = false
    let fallbackRowRegistry = ChatRowRegistry()
    private(set) var isPoolActive = true
    private weak var lastSyncedScrollView: NSScrollView?
    private var cachedWheelTranscriptHit: (scrollView: ObjectIdentifier, location: NSPoint, result: Bool)?
    private var monitor: Any?, holders = 0
    private var firstResponderObservation: NSKeyValueObservation?
    nonisolated(unsafe) private var resignKeyObserver: NSObjectProtocol?
    weak var viewport: ChatViewport? {
        didSet {
            cachedWheelTranscriptHit = nil
            syncScrollView()
        }
    }
    var onChatKey: ((NSEvent, NSWindow) -> Bool)?
    private var quoteInReply: ((String) -> Void)?
    private let quotePopover = ChatQuotePopover()
    private let copyText: (String) -> Void

    init(copyText: @escaping (String) -> Void = copyToPasteboard) { self.copyText = copyText }

    func syncScrollView() {
        let current = reader?.enclosingScrollView
        if current !== lastSyncedScrollView {
            lastSyncedScrollView = current
            cachedWheelTranscriptHit = nil
        }
        viewport?.attachScrollAdjuster(current)
    }

    func invalidateWheelHitCache() {
        cachedWheelTranscriptHit = nil
    }

    /// Every body pass: the rows that can be picked (top to bottom) and how each is copied. Never redraws.
    func show(rows: [ChatMessage], order: [UUID]? = nil, conversation: UUID? = nil, revision: Int? = nil, body: ((ChatMessage) -> String)? = nil, describe: @escaping (ChatMessage) -> CopiedMessage) {
        self.rows = rows; self.describe = describe
        if let conversation, let body {
            characters.show(conversation, rows: order ?? rows.map(\.id), revision: revision) { body(rows[$0]) }
        }
    }

    func isSelected(_ id: UUID) -> Bool { state.contains(id) }
    /// Picked rows still shown.
    var count: Int { rows.reduce(0) { $0 + (state.contains($1.id) ? 1 : 0) } }
    func toggle(_ id: UUID) { state.toggle(id) }
    func extend(to id: UUID) { state.extend(to: id, order: rows.map(\.id)) }
    func clear() {
        quotePopover.dismiss()
        characters.clear()
        if !state.isEmpty { state.clear() }
    }

    func selectAll() {
        if !state.isEmpty { state.clear() }
        characters.selectAll()
    }

    /// The picked rows as plain text, oldest first.
    var copiedText: String { MessageCopy.text(rows.filter { state.contains($0.id) }.map(describe)) }
    func copy() {
        let text = copiedText
        if !text.isEmpty { copyText(text) }
    }

    /// Keyboard/menu Copy belongs to a focused text view (including a field editor or custom text input), even
    /// when messages remain picked. Explicitly copying messages from their context menu still works.
    func canCopy(in window: NSWindow) -> Bool {
        guard isPoolActive, let reader, reader.window === window, !reader.isHiddenOrHasHiddenAncestor else { return false }
        let responder = window.firstResponder
        let inOtherText = (responder is NSText || responder is NSTextInputClient || responder is NSTextField)
            && !(responder is TranscriptTextView)
            || (responder as? NSControl)?.currentEditor() != nil
        if characters.hasText { return !inOtherText }
        guard !state.isEmpty, count > 0 else { return false }
        return !(responder is NSText || responder is NSTextInputClient || responder is NSTextField)
            && (responder as? NSControl)?.currentEditor() == nil
    }

    @discardableResult func copyIfAllowed(in window: NSWindow) -> Bool {
        guard canCopy(in: window) else { return false }
        if characters.hasText { copyText(characters.copiedText) } else { copy() }
        return true
    }

    /// A laid-out row's frame in `space` (nil: no longer laid out).
    func place(_ id: UUID, _ frame: CGRect?) { frames[id] = frame }
    func hoverTranscript(_ inside: Bool) { inTranscript = inside }

    func setPoolActive(_ active: Bool) {
        isPoolActive = active
        cachedWheelTranscriptHit = nil
        inTranscript = false
        if active {
            syncScrollView()
        } else {
            quotePopover.dismiss()
            characters.cancelTracking()
        }
    }

    var hasActiveSelection: Bool { !state.isEmpty || characters.hasText || characters.hasNativeSelection }

    /// Counted: a transcript recreated for another conversation may appear before the old one disappears.
    func install() {
        holders += 1
        if firstResponderObservation == nil, let window = reader?.window {
            windowDidChange(window)
        }
        guard monitor == nil else { return }
        monitor = NSEvent.addLocalMonitorForEvents(matching: [.leftMouseDown, .leftMouseDragged, .leftMouseUp, .rightMouseDown, .keyDown, .scrollWheel]) { [weak self] event in
            guard let self else { return event }
            return self.handle(event, in: event.window)
        }
    }
    func remove() {
        holders = max(holders - 1, 0)
        guard holders == 0 else { return }
        if let monitor { NSEvent.removeMonitor(monitor) }
        monitor = nil
        firstResponderObservation?.invalidate()
        firstResponderObservation = nil
        clearResignKeyObserver()
        cachedWheelTranscriptHit = nil
        inTranscript = false
        clear()
    }

    private func clearResignKeyObserver() {
        if let observer = resignKeyObserver {
            NotificationCenter.default.removeObserver(observer)
            resignKeyObserver = nil
        }
    }

    func windowDidChange(_ window: NSWindow?) {
        firstResponderObservation?.invalidate()
        clearResignKeyObserver()
        firstResponderObservation = window?.observe(\.firstResponder, options: [.new]) { [weak self] window, _ in
            MainActor.assumeIsolated {
                guard let self, self.isPoolActive, let reader = self.reader, reader.window === window, !reader.isHiddenOrHasHiddenAncestor else { return }
                let responder = window.firstResponder
                let inOtherText = (responder is NSText || responder is NSTextInputClient || responder is NSTextField)
                    && !(responder is TranscriptTextView)
                    || (responder as? NSControl)?.currentEditor() != nil
                if inOtherText {
                    self.quotePopover.dismiss()
                    self.characters.clear()
                }
            }
        }
        if let window {
            resignKeyObserver = NotificationCenter.default.addObserver(
                forName: NSWindow.didResignKeyNotification,
                object: window,
                queue: .main
            ) { [weak self] _ in
                MainActor.assumeIsolated {
                    guard let self else { return }
                    self.characters.cancelTracking()
                    self.inTranscript = false
                }
            }
        }
    }

    private func isInsideTranscript(_ event: NSEvent, in window: NSWindow) -> Bool {
        guard let reader, let content = window.contentView else { return false }
        let point = content.convert(event.locationInWindow, from: nil)
        if let scroll = reader.enclosingScrollView, !scroll.bounds.isEmpty {
            let inside = scroll.convert(scroll.bounds, to: content).contains(point)
            if !inside && inTranscript { inTranscript = false }
            return inside
        }
        if !reader.bounds.isEmpty {
            let inside = reader.convert(reader.bounds, to: content).contains(point)
            if !inside && inTranscript { inTranscript = false }
            return inside
        }
        return inTranscript
    }

    /// True unless an overlay or sibling view above the transcript's scroll view intercepted `hit`.
    private func isHitInsideTranscript(_ hit: NSView?) -> Bool {
        guard let scroll = reader?.enclosingScrollView, let hit else { return true }
        return hit === scroll || hit.isDescendant(of: scroll)
    }

    /// The shown row under a click.
    private func row(at event: NSEvent) -> UUID? {
        guard let reader else { return nil }
        let point = reader.convert(event.locationInWindow, from: nil)
        if let explicit = rows.first(where: { frames[$0.id]?.contains(point) ?? false })?.id {
            return explicit
        }
        if let hit = viewport?.rowID(atWindowPoint: event.locationInWindow) {
            return hit
        }
        return fallbackRowRegistry.rowID(atWindowPoint: event.locationInWindow, among: rows)
    }

    /// O(1) bounds check for `.scrollWheel` that avoids calling `NSHostingView.hitTest` at 120 Hz.
    private func isScrollWheelInTranscript(_ event: NSEvent, clip: NSScrollView, in window: NSWindow) -> Bool {
        guard window.attachedSheet == nil,
              clip.window === window,
              !clip.isHiddenOrHasHiddenAncestor,
              !clip.visibleRect.isEmpty else { return false }
        let isContinuation = (!event.phase.isEmpty && event.phase != .began && event.phase != .mayBegin)
            || !event.momentumPhase.isEmpty
        let loc = event.locationInWindow
        let clipID = ObjectIdentifier(clip)
        // Reuse only positive hits for the exact same scroll view during a continuous gesture;
        // never pin a stale `false` if a temporary overlay or nested scrollable view moved away.
        if isContinuation, let cached = cachedWheelTranscriptHit,
           cached.result,
           cached.scrollView == clipID,
           abs(loc.x - cached.location.x) <= 1, abs(loc.y - cached.location.y) <= 1 {
            return true
        }
        let pointInClip = clip.convert(loc, from: nil)
        guard clip.bounds.contains(pointInClip) else {
            cachedWheelTranscriptHit = nil
            return false
        }
        // Only check later siblings along `clip`'s ancestor chain whose frame actually overlaps the pointer.
        var child: NSView = clip
        while let parent = child.superview {
            if let index = parent.subviews.firstIndex(where: { $0 === child }) {
                let siblings = parent.subviews[(index + 1)...]
                if !siblings.isEmpty {
                    let ptInParent = parent.convert(loc, from: nil)
                    for sibling in siblings {
                        guard !sibling.isHidden, sibling.alphaValue > 0.01, sibling.frame.contains(ptInParent) else { continue }
                        if sibling.hitTest(ptInParent) != nil {
                            cachedWheelTranscriptHit = nil
                            return false
                        }
                    }
                }
            }
            if parent === window.contentView { break }
            child = parent
        }
        // Exclude only nested scroll views that can actually scroll vertically (horizontal-only Markdown tables and
        // code blocks forward vertical wheel events to the transcript) using frame-pruned traversal so we never call
        // `NSHostingView.hitTest` at 120 Hz.
        let hit = !hasNestedScrollView(in: clip.contentView, windowPoint: loc, excluding: clip)
        cachedWheelTranscriptHit = hit ? (clipID, loc, true) : nil
        return hit
    }

    static func canScrollVertically(_ scrollView: NSScrollView) -> Bool {
        guard let document = scrollView.documentView else { return false }
        let clipHeight = scrollView.contentView.bounds.height
        return clipHeight > 0 && document.frame.height > clipHeight + 1
    }

    func hasNestedScrollView(in parent: NSView, windowPoint: NSPoint, excluding transcriptScroll: NSScrollView) -> Bool {
        let ptInParent = parent.convert(windowPoint, from: nil)
        for subview in parent.subviews.reversed() {
            guard !subview.isHidden, subview.alphaValue > 0.01, subview.frame.contains(ptInParent) else { continue }
            if let nested = subview as? NSScrollView, nested !== transcriptScroll, Self.canScrollVertically(nested) {
                return true
            }
            if !subview.subviews.isEmpty,
               hasNestedScrollView(in: subview, windowPoint: windowPoint, excluding: transcriptScroll) {
                return true
            }
        }
        return false
    }

    /// `eventWindow` is the window the event belongs to (the monitor passes `event.window`); passed in rather than read
    /// from the event, so the routing doesn't depend on AppKit resolving a window number.
    func handle(_ event: NSEvent, in eventWindow: NSWindow?) -> NSEvent? {
        guard isPoolActive, let reader, let window = reader.window, eventWindow === window, !reader.isHiddenOrHasHiddenAncestor else { return event }
        let flags = event.modifierFlags.intersection(.deviceIndependentFlagsMask).subtracting(.capsLock)
        switch event.type {
        case .scrollWheel:
            quotePopover.dismiss()
            guard abs(event.scrollingDeltaY) > 0.001,
                  let clip = reader.enclosingScrollView,
                  isScrollWheelInTranscript(event, clip: clip, in: window) else { return event }
            viewport?.attachScrollAdjuster(clip)
            viewport?.personScrolled(delta: event.scrollingDeltaY)
            guard viewport?.handleScrollWheel(delta: event.scrollingDeltaY, isMomentum: !event.momentumPhase.isEmpty) == true else { return event }
            return nil
        case .leftMouseDragged where characters.tracking:
            // A selection dragged above the transcript scrolls it up towards older messages.
            if let clip = reader.enclosingScrollView?.contentView {
                let point = clip.convert(event.locationInWindow, from: nil)
                if clip.isFlipped ? point.y < clip.bounds.minY : point.y > clip.bounds.maxY { viewport?.personScrolled(delta: 1) }
            }
            characters.drag(to: event.locationInWindow)
            return nil
        case .leftMouseUp where characters.tracking:
            characters.end(at: event.locationInWindow)
            if let clip = reader.enclosingScrollView?.contentView, characters.hasText, quoteInReply != nil {
                quotePopover.schedule(at: event.locationInWindow, in: clip,
                                      delay: event.clickCount > 1 ? .milliseconds(500) : .milliseconds(120)) { [weak self] in
                    self?.quoteSelectedText()
                }
            }
            let hit = window.contentView.flatMap { $0.hitTest($0.convert(event.locationInWindow, from: nil)) }
            UIClickDiagnostics.shared.recordSwallowedClick(
                monitor: "MessageSelection",
                eventType: "leftMouseUp",
                location: event.locationInWindow,
                hitView: hit,
                modifiers: flags,
                reason: "characters_tracking_end"
            )
            return nil
        case .keyDown:
            if onChatKey?(event, window) == true { return nil }
            // Page Up, Home and the up arrow that reach the transcript scroll it towards older messages.
            if [116, 115, 126].contains(event.keyCode), let responder = window.firstResponder as? NSView,
               responder === reader || (responder.enclosingScrollView != nil && responder.enclosingScrollView === reader.enclosingScrollView) {
                viewport?.personScrolled(delta: 1)
            }
            if flags == .command, event.charactersIgnoringModifiers?.lowercased() == "a", window.firstResponder === reader {
                selectAll()
                return nil
            }
            if event.keyCode == 53, hasActiveSelection {
                clear()
                return nil
            } // Escape
            guard !state.isEmpty || characters.hasText else { return event }
            if flags == .command, event.charactersIgnoringModifiers?.lowercased() == "c", copyIfAllowed(in: window) { return nil }
            return event
        case .rightMouseDown: return menu(event, in: window)
        case .leftMouseDown:
            quotePopover.dismiss()
            // A fresh leftMouseDown can never belong to a previous drag; always reset stale tracking
            // BEFORE any NSButton exemption so a leaked earlier drag can never swallow the upcoming
            // leftMouseUp on a header button such as "Details".
            if characters.tracking {
                UIClickDiagnostics.shared.recordSwallowedClick(
                    monitor: "MessageSelection",
                    eventType: "leftMouseDown_reset_stale_tracking",
                    location: event.locationInWindow,
                    hitView: nil,
                    modifiers: flags,
                    reason: "canceled_stale_tracking"
                )
                characters.cancelTracking()
            }
            var hit = window.contentView.flatMap { $0.hitTest($0.convert(event.locationInWindow, from: nil)) }
            let hitInTranscript = isHitInsideTranscript(hit)
            let isInteractiveAX = hitInTranscript
                && !(hit is TranscriptTextView)
                && UIClickDiagnostics.isInteractiveAccessibilityTarget(in: window, at: event.locationInWindow)
            if hitInTranscript,
               !(hit is TranscriptTextView),
               !(hit is NSControl || hit is NSTextInputClient || hit is NSScroller),
               !isInteractiveAX,
               !flags.contains(.control), !flags.contains(.command),
               isInsideTranscript(event, in: window),
               let viewport,
               let clickedID = row(at: event),
               viewport.isRowDeferred(clickedID),
               viewport.upgradeRowForInteraction(clickedID) {
                window.contentView?.layoutSubtreeIfNeeded()
                hit = window.contentView.flatMap { $0.hitTest($0.convert(event.locationInWindow, from: nil)) }
            }
            if let clip = reader.enclosingScrollView?.contentView,
               let scroller = hit as? NSScroller,
               scroller.enclosingScrollView === reader.enclosingScrollView, let viewport {
                // The scroller tracks the drag in the event-tracking run loop mode; the default mode runs once it is
                // let go. Only a drag that moved the view up counts as scrolling up.
                let was = viewport.scrollerGrabbed(), start = clip.bounds.origin.y
                RunLoop.main.perform(inModes: [.default]) { [weak viewport, weak clip] in
                    MainActor.assumeIsolated {
                        guard let viewport, let clip else { return }
                        let y = clip.bounds.origin.y
                        viewport.scrollerReleased(movedUp: clip.isFlipped ? y < start - 0.5 : y > start + 0.5, wasScrolledUp: was)
                    }
                }
            }
            if flags.contains(.control) { return menu(event, in: window) }
            guard flags.contains(.command) || flags.contains(.shift) else {
                if !(hit is NSScroller) && (isInsideTranscript(event, in: window) || !(hit is NSButton)) {
                    clear()
                }
                // Whitespace in the transcript is a keyboard focus target too.
                // Text fields, NSControls, and pure-SwiftUI buttons (AXButton/etc.) retain their normal click handling.
                if let hit, let scroll = reader.enclosingScrollView,
                   hit.enclosingScrollView === scroll,
                   !(hit is NSControl || hit is NSTextInputClient || hit is NSScroller),
                   !isInteractiveAX {
                    window.makeFirstResponder(reader)
                }
                return event
            }
            if flags.contains(.shift), !flags.contains(.command), characters.hasText {
                if hit is TranscriptTextView {
                    return event
                }
                if hitInTranscript, isInsideTranscript(event, in: window) {
                    characters.extend(at: event.locationInWindow)
                    UIClickDiagnostics.shared.recordSwallowedClick(
                        monitor: "MessageSelection",
                        eventType: "leftMouseDown",
                        location: event.locationInWindow,
                        hitView: hit,
                        modifiers: flags,
                        reason: "shift_extend_text"
                    )
                    return nil
                }
            }
            guard hitInTranscript, isInsideTranscript(event, in: window), let id = row(at: event) else { return event }
            characters.clear()
            if flags.contains(.shift) { extend(to: id) } else { toggle(id) }
            // A message-selection gesture moves keyboard focus out of the composer. The reader supplies native
            // Edit > Copy while it owns focus; clicking back into a text input restores its normal Copy command.
            window.makeFirstResponder(reader)
            UIClickDiagnostics.shared.recordSwallowedClick(
                monitor: "MessageSelection",
                eventType: "leftMouseDown",
                location: event.locationInWindow,
                hitView: hit,
                modifiers: flags,
                reason: flags.contains(.shift) ? "shift_select_row" : "cmd_toggle_row"
            )
            return nil
        default: return event
        }
    }

    func configureQuote(in conversation: UUID, store: AppStore, enabled: Bool = true) {
        quoteInReply = enabled && store.helperSteeringDrafts[conversation] == nil ? { [weak store] text in
            guard let store else { return }
            let draft = store.drafts.text(for: conversation)
            store.drafts.set(ChatQuote.appending(text, to: draft), for: conversation)
            store.composerFocus = conversation
        } : nil
    }

    func canRouteChoiceKeys(in window: NSWindow) -> Bool {
        guard let responder = window.firstResponder else { return true }
        if responder === window || responder === window.contentView || responder === reader { return true }
        guard let view = responder as? NSView, let scroll = reader?.enclosingScrollView else { return false }
        return view === scroll || view.isDescendant(of: scroll)
    }

    private func quoteSelectedText() {
        guard let quoteInReply else { return }
        let text = characters.copiedText
        guard !text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else { return }
        clear()
        quoteInReply(text)
    }

    /// The transcript menu keeps Copy available for both character and row selection.
    private func menu(_ event: NSEvent, in window: NSWindow) -> NSEvent? {
        let hit = window.contentView.flatMap { $0.hitTest($0.convert(event.locationInWindow, from: nil)) }
        guard isHitInsideTranscript(hit), isInsideTranscript(event, in: window), let view = window.contentView else { return event }
        let menu = NSMenu()
        if characters.hasText, quoteInReply != nil {
            quotePopover.dismiss()
            menu.addItem(ActionMenuItem("Copy", key: "c") { [weak self] in
                guard let self else { return }
                self.copyText(self.characters.copiedText)
            })
            menu.addItem(ActionMenuItem("Quote in reply") { [weak self] in self?.quoteSelectedText() })
        } else if let id = row(at: event), state.contains(id) {
            menu.addItem(ActionMenuItem(MessageCopy.menuTitle(count: count), key: "c") { [weak self] in self?.copy() })
            menu.addItem(ActionMenuItem("Deselect Messages") { [weak self] in self?.clear() })
        } else {
            return event
        }
        NSMenu.popUpContextMenu(menu, with: event, for: view)
        UIClickDiagnostics.shared.recordSwallowedClick(
            monitor: "MessageSelection",
            eventType: event.type == .rightMouseDown ? "rightMouseDown" : "ctrl_leftMouseDown",
            location: event.locationInWindow,
            hitView: hit,
            modifiers: event.modifierFlags,
            reason: "row_context_menu"
        )
        return nil
    }
}

private final class ActionMenuItem: NSMenuItem {
    private let run: () -> Void
    init(_ title: String, key: String = "", run: @escaping () -> Void) {
        self.run = run
        super.init(title: title, action: nil, keyEquivalent: key)
        action = #selector(fire); target = self
    }
    required init(coder: NSCoder) { fatalError("init(coder:) is not used") }
    @objc private func fire() { run() }
}

/// Behind the transcript content, the size of `MessageSelection.space`: flipped like SwiftUI and never hit.
private struct SelectionReader: NSViewRepresentable {
    let selection: MessageSelection
    func makeNSView(context: Context) -> MessageSelectionReader {
        let view = MessageSelectionReader(); view.selection = selection; selection.reader = view; return view
    }
    func updateNSView(_ view: MessageSelectionReader, context: Context) { view.selection = selection; selection.reader = view }
}

/// A native Copy target after a message-selection gesture. AppKit routes text input Copy to its own first responder.
final class MessageSelectionReader: NSView, NSUserInterfaceValidations {
    weak var selection: MessageSelection?
    override var isFlipped: Bool { true }
    override var acceptsFirstResponder: Bool { true }
    override func hitTest(_ point: NSPoint) -> NSView? { nil }
    override func setFrameSize(_ newSize: NSSize) {
        let changed = frame.size != newSize
        super.setFrameSize(newSize)
        if changed {
            selection?.invalidateWheelHitCache()
        }
    }
    override func viewDidMoveToSuperview() {
        super.viewDidMoveToSuperview()
        selection?.invalidateWheelHitCache()
        selection?.syncScrollView()
    }
    override func viewDidMoveToWindow() {
        super.viewDidMoveToWindow()
        selection?.invalidateWheelHitCache()
        selection?.windowDidChange(window)
        selection?.syncScrollView()
    }

    @objc func copy(_ sender: Any?) {
        if let window { selection?.copyIfAllowed(in: window) }
    }
    override func selectAll(_ sender: Any?) {
        if window?.firstResponder === self { selection?.selectAll() }
    }
    func validateUserInterfaceItem(_ item: any NSValidatedUserInterfaceItem) -> Bool {
        if item.action == #selector(selectAll(_:)) { return window?.firstResponder === self }
        guard item.action == #selector(copy(_:)), let window else { return false }
        return selection?.canCopy(in: window) == true
    }
}

/// A picked row: tinted with the accent, outlined.
private struct SelectableMessageRow: ViewModifier {
    @Environment(\.chatRowRegistry) private var chatRowRegistry
    let id: UUID
    var coalescedIDs: [UUID] = []
    @ObservedObject var selection: MessageSelection
    func body(content: Content) -> some View {
        let _ = (ChatScrollProfiler.selectableRowBodyCount &+= 1)
        let picked = selection.isSelected(id) || coalescedIDs.contains { selection.isSelected($0) }
        content
            .background {
                if picked {
                    RoundedRectangle(cornerRadius: 10, style: .continuous).fill(TintShapeStyle().opacity(0.14))
                        .overlay(RoundedRectangle(cornerRadius: 10, style: .continuous).stroke(TintShapeStyle().opacity(0.45), lineWidth: 1))
                        .padding(.horizontal, 14)
                }
            }
            .background {
                // Only mount a standalone row anchor when outside ChatView/GroupChatView (where `.chatRow(id)` already provides one).
                if chatRowRegistry == nil {
                    ChatRowAnchorView(id: id, registry: selection.fallbackRowRegistry)
                }
            }
            .accessibilityAddTraits(picked ? .isSelected : [])
    }
}

extension View {
    /// A transcript row ⌘-click and ⇧-click can pick.
    func selectableMessage(_ id: UUID, coalescedIDs: [UUID] = [], in selection: MessageSelection) -> some View {
        environment(\.transcriptRow, .message(id)).modifier(SelectableMessageRow(id: id, coalescedIDs: coalescedIDs, selection: selection))
    }
    /// The transcript content whose rows `selection` picks (inside the scroll view, around the rows).
    func messageSelectionContent(_ selection: MessageSelection) -> some View {
        environment(\.transcriptSelection, selection.characters).coordinateSpace(.named(MessageSelection.space)).background(SelectionReader(selection: selection))
    }
    /// The scroll view: whether the pointer is over it, and the event monitor while it is shown.
    func messageSelection(_ selection: MessageSelection, viewport: ChatViewport? = nil) -> some View {
        onHover { selection.hoverTranscript($0) }
            .onAppear { selection.viewport = viewport; selection.install() }.onDisappear { selection.remove() }
    }
}
