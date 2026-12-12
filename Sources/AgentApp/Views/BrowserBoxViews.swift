import AppKit
import SwiftUI
import UniformTypeIdentifiers
import WebKit

// MARK: Screen

/// `WKWebView` configured for live VNC control: accepts first-mouse clicks in the floating window without
/// swallowing them on window activation, never drags the window by its background, and bridges macOS
/// Cmd+C/V/X/A + Edit menu actions to the remote Linux browser while controlling.
final class BrowserBoxWebView: WKWebView {
    weak var viewer: BrowserBoxViewer?

    override func acceptsFirstMouse(for event: NSEvent?) -> Bool { true }
    override var mouseDownCanMoveWindow: Bool { false }

    override func mouseDown(with event: NSEvent) {
        if viewer?.handleCanvasMouseDown(event) == true { return }
        super.mouseDown(with: event)
    }

    override func viewDidMoveToWindow() {
        super.viewDidMoveToWindow()
        viewer?.windowDidChange(window)
    }

    override func becomeFirstResponder() -> Bool {
        let accepted = super.becomeFirstResponder()
        if accepted { viewer?.syncClipboardToRemote() }
        return accepted
    }

    override func performKeyEquivalent(with event: NSEvent) -> Bool {
        guard let responder = window?.firstResponder as? NSView, responder.isDescendant(of: self) else {
            return super.performKeyEquivalent(with: event)
        }
        if viewer?.handleCommandShortcut(event) == true { return true }
        return super.performKeyEquivalent(with: event)
    }

    @objc func copy(_ sender: Any?) {
        if viewer?.handleEditAction(.copy) == true { return }
        nextResponder?.tryToPerform(#selector(copy(_:)), with: sender)
    }

    @objc func paste(_ sender: Any?) {
        if viewer?.handleEditAction(.paste) == true { return }
        nextResponder?.tryToPerform(#selector(paste(_:)), with: sender)
    }

    @objc func cut(_ sender: Any?) {
        if viewer?.handleEditAction(.cut) == true { return }
        nextResponder?.tryToPerform(#selector(cut(_:)), with: sender)
    }

    @objc override func selectAll(_ sender: Any?) {
        if viewer?.handleEditAction(.selectAll) == true { return }
        super.selectAll(sender)
    }

    override func validateUserInterfaceItem(_ item: any NSValidatedUserInterfaceItem) -> Bool {
        if viewer?.link == .controlling,
           let action = item.action,
           action == #selector(copy(_:)) || action == #selector(paste(_:)) ||
           action == #selector(cut(_:)) || action == #selector(selectAll(_:)) {
            return true
        }
        return super.validateUserInterfaceItem(item)
    }
}

/// The box's screen in a web view inside the app: a bundled page (`Resources/BrowserBox/viewer.html`) with the bundled
/// noVNC, loaded at the origin of the app's connection to the server so that the screen's WebSocket carries a matching
/// Host and Origin. The page opens the socket with a single-use ticket path and fetches nothing else from the server.
@MainActor final class BrowserBoxViewer: NSObject, ObservableObject, WKNavigationDelegate {
    enum Link: Equatable {
        case idle, opening(control: Bool), watching, controlling
        case ended(String?)
    }

    enum EditAction: String {
        case copy = "c"
        case paste = "v"
        case cut = "x"
        case selectAll = "a"
    }

    static let maxClipboardCharacters = 512_000

    @Published private(set) var link = Link.idle
    let webView: BrowserBoxWebView
    private var base: URL?
    private var ready = false
    private var expectingLoad = false
    private var pending: (path: String, control: Bool)?
    private var installedScript = false
    private var navigation: WKNavigation?
    private var pageLoad: UUID?
    private var streamID: String?
    private(set) var openRequest: UUID?
    private var lastMacChangeCount: Int?
    private var lastSyncedClipboardText: String?
    nonisolated(unsafe) private var keyWindowObserver: NSObjectProtocol?

    var evaluateJS: ((String) -> Void)?
    /// Called when the user double-clicks the canvas while watching (not in Take Control).
    var onCanvasDoubleClick: (() -> Void)?
    var readPasteboard: () -> (text: String?, changeCount: Int) = {
        let pb = NSPasteboard.general
        return (pb.string(forType: .string), pb.changeCount)
    }
    var writePasteboard: (String) -> Int = { text in
        let pb = NSPasteboard.general
        pb.clearContents()
        pb.setString(text, forType: .string)
        return pb.changeCount
    }

    override init() {
        let configuration = WKWebViewConfiguration()
        configuration.websiteDataStore = .nonPersistent()
        webView = BrowserBoxWebView(frame: .zero, configuration: configuration)
        super.init()
        webView.viewer = self
        configuration.userContentController.add(Messages(self), name: "box")
        webView.navigationDelegate = self
        webView.underPageBackgroundColor = NSColor(red: 0.08, green: 0.08, blue: 0.09, alpha: 1)
    }

    deinit {
        if let keyWindowObserver { NotificationCenter.default.removeObserver(keyWindowObserver) }
    }

    /// Opens the screen through `path` on the connection at `connection` (the page is reloaded when that changed).
    func show(path: String, control: Bool, connection: URL) {
        link = .opening(control: control)
        pending = (path, control)
        if base == connection {
            flush()
            return
        }
        base = connection
        ready = false
        streamID = nil
        let load = UUID()
        pageLoad = load
        Task { [weak self] in
            let assets = await BrowserBox.viewerAssets.value
            guard let self, self.pageLoad == load else { return }
            guard let assets else {
                self.resetPage()
                if self.link != .idle { self.failed("The screen viewer is missing from this app.") }
                return
            }
            if !self.installedScript {
                self.webView.configuration.userContentController.addUserScript(
                    WKUserScript(source: assets.script, injectionTime: .atDocumentStart, forMainFrameOnly: true)
                )
                self.installedScript = true
            }
            self.expectingLoad = true
            self.navigation = self.webView.loadHTMLString(assets.page, baseURL: connection)
        }
    }

    @discardableResult
    func opening(control: Bool) -> UUID {
        let request = UUID()
        openRequest = request
        streamID = nil // Ignore late events from the superseded socket even during the ticket fetch.
        pending = nil
        link = .opening(control: control)
        return request
    }

    /// While no view shows the screen: the page stops painting it (the connection stays; noVNC asks the box for a
    /// new picture only after it handled the last, so a still page costs next to nothing).
    func setPaused(_ paused: Bool) {
        guard self.paused != paused else { return }
        self.paused = paused
        applyPause()
    }

    /// Whether painting is paused; applied once the page is ready if asked before.
    private(set) var paused = false

    private func runJS(_ js: String) {
        if let evaluateJS { evaluateJS(js) } else { webView.evaluateJavaScript(js) }
    }

    private func applyPause() {
        guard ready else { return }
        runJS("window.swarmBox && window.swarmBox.pause && window.swarmBox.pause(\(paused))")
    }

    /// Recalculate scale and pointer mapping after the host moves the viewer.
    func refitScreen(reparented: Bool) {
        guard ready else { return }
        runJS("window.swarmBox && window.swarmBox.refit(\(reparented))")
    }

    /// Handles a left mouse-down on the Browser Box canvas. In watching mode (not Take Control),
    /// an unmodified double-click toggles the full-window overlay without taking control.
    /// In Take Control mode, double-clicks always pass through to the remote webpage (e.g. word selection).
    func handleCanvasMouseDown(_ event: NSEvent) -> Bool {
        guard event.type == .leftMouseDown,
              event.clickCount == 2,
              link != .controlling,
              let onCanvasDoubleClick else { return false }
        let modifiers = event.modifierFlags.intersection([.command, .control, .option, .shift])
        guard modifiers.isEmpty else { return false }
        onCanvasDoubleClick()
        return true
    }

    func failed(_ message: String) { link = .ended(message) }

    func disconnect() {
        openRequest = nil
        streamID = nil
        pending = nil
        if ready { runJS("window.swarmBox && window.swarmBox.disconnect()") }
        link = .idle
    }

    private func flush() {
        let attempt = UUID().uuidString
        guard ready, let (path, control) = pending,
              let arguments = try? JSONSerialization.data(withJSONObject: [path, control, attempt]),
              let list = String(data: arguments, encoding: .utf8) else { return }
        pending = nil
        streamID = attempt
        runJS("window.swarmBox.connect.apply(null, \(list))")
    }

    func windowDidChange(_ window: NSWindow?) {
        if let keyWindowObserver {
            NotificationCenter.default.removeObserver(keyWindowObserver)
            self.keyWindowObserver = nil
        }
        guard let window else { return }
        keyWindowObserver = NotificationCenter.default.addObserver(
            forName: NSWindow.didBecomeKeyNotification,
            object: window,
            queue: .main
        ) { [weak self] _ in
            MainActor.assumeIsolated {
                guard let self else { return }
                if self.ready, !self.paused {
                    self.runJS("window.swarmBox.refresh()")
                }
                self.syncClipboardToRemote()
            }
        }
    }

    func handleCommandShortcut(_ event: NSEvent) -> Bool {
        guard !paused, link == .controlling, event.type == .keyDown else { return false }
        let flags = event.modifierFlags.intersection(.deviceIndependentFlagsMask).subtracting(.capsLock)
        guard flags == .command,
              let key = event.charactersIgnoringModifiers?.lowercased(),
              let action = EditAction(rawValue: key) else { return false }
        return handleEditAction(action)
    }

    @discardableResult
    func handleEditAction(_ action: EditAction) -> Bool {
        guard !paused, link == .controlling else { return false }
        switch action {
        case .paste: pasteFromMacClipboard()
        case .copy, .cut, .selectAll: sendRemoteShortcut(action.rawValue)
        }
        return true
    }

    func syncClipboardToRemote(force: Bool = false) {
        guard ready, !paused, link == .controlling else { return }
        let (raw, changeCount) = readPasteboard()
        if !force, changeCount == lastMacChangeCount { return }
        lastMacChangeCount = changeCount
        guard let raw, !raw.isEmpty else {
            lastSyncedClipboardText = nil
            return
        }
        let capped = Self.capClipboard(raw)
        if !force, capped == lastSyncedClipboardText { return }
        lastSyncedClipboardText = capped
        guard let literal = Self.jsonStringLiteral(capped) else { return }
        runJS("window.swarmBox && window.swarmBox.pasteText && window.swarmBox.pasteText(\(literal))")
    }

    func pasteFromMacClipboard() {
        guard ready, !paused, link == .controlling else { return }
        let (raw, changeCount) = readPasteboard()
        if let raw, !raw.isEmpty {
            let capped = Self.capClipboard(raw)
            let changed = capped != lastSyncedClipboardText || changeCount != lastMacChangeCount
            lastMacChangeCount = changeCount
            lastSyncedClipboardText = capped
            let delayMs = changed ? 80 : 20
            if let literal = Self.jsonStringLiteral(capped) {
                runJS("window.swarmBox && window.swarmBox.pasteAndTrigger && window.swarmBox.pasteAndTrigger(\(literal), \(delayMs))")
                return
            }
        }
        sendRemoteShortcut(EditAction.paste.rawValue)
    }

    func sendRemoteShortcut(_ letter: String) {
        guard ready, !paused, link == .controlling, let literal = Self.jsonStringLiteral(letter) else { return }
        runJS("window.swarmBox && window.swarmBox.sendCtrlShortcut && window.swarmBox.sendCtrlShortcut(\(literal))")
    }

    private static func capClipboard(_ text: String) -> String {
        text.count > maxClipboardCharacters ? String(text.prefix(maxClipboardCharacters)) : text
    }

    private static func jsonStringLiteral(_ text: String) -> String? {
        guard let data = try? JSONSerialization.data(withJSONObject: [text]),
              let array = String(data: data, encoding: .utf8),
              array.count >= 2 else { return nil }
        return String(array.dropFirst().dropLast())
    }

    func received(_ body: Any) {
        guard let message = body as? [String: Any], let event = message["event"] as? String else { return }
        if let attempt = message["attempt"] as? String {
            guard attempt == streamID else { return }
            if event == "disconnect" || event == "error" { streamID = nil }
        }
        switch event {
        case "ready": ready = true; applyPause(); flush()
        case "connect":
            let controlling = (message["control"] as? Bool) == true
            link = controlling ? .controlling : .watching
            if controlling {
                syncClipboardToRemote(force: true)
                if webView.window?.isKeyWindow == true { webView.window?.makeFirstResponder(webView) }
            }
        case "clipboard":
            guard !paused, link == .controlling, let raw = message["text"] as? String, !raw.isEmpty else { return }
            let capped = Self.capClipboard(raw)
            guard capped != lastSyncedClipboardText else { return }
            lastSyncedClipboardText = capped
            lastMacChangeCount = writePasteboard(capped)
        case "disconnect": if link != .idle { link = .ended(nil) }
        case "error":
            if !ready { resetPage() }
            if link != .idle { link = .ended(message["detail"] as? String) }
        default: break
        }
    }

    // Only the bundled page itself loads here; links and redirects never navigate the viewer.
    func webView(_ webView: WKWebView, decidePolicyFor action: WKNavigationAction) async -> WKNavigationActionPolicy {
        guard expectingLoad, action.targetFrame?.isMainFrame == true, action.navigationType == .other else { return .cancel }
        expectingLoad = false
        return .allow
    }

    func webView(_ webView: WKWebView, didFailProvisionalNavigation navigation: WKNavigation!, withError error: any Error) {
        viewerNavigationFailed(navigation)
    }

    func webView(_ webView: WKWebView, didFail navigation: WKNavigation!, withError error: any Error) {
        viewerNavigationFailed(navigation)
    }

    private func viewerNavigationFailed(_ navigation: WKNavigation?) {
        guard let navigation, navigation === self.navigation else { return }
        resetPage()
        if link != .idle { failed("The screen viewer could not load.") }
    }

    func webViewWebContentProcessDidTerminate(_ webView: WKWebView) {
        resetPage()
        if link != .idle { failed("The screen viewer stopped.") }
    }

    private func resetPage() {
        ready = false
        base = nil
        navigation = nil
        pageLoad = nil
        streamID = nil
        expectingLoad = false
        pending = nil
    }

    /// The content controller keeps its handlers; this one holds the viewer weakly.
    private final class Messages: NSObject, WKScriptMessageHandler {
        weak var viewer: BrowserBoxViewer?
        init(_ viewer: BrowserBoxViewer) { self.viewer = viewer }
        func userContentController(_ controller: WKUserContentController, didReceive message: WKScriptMessage) {
            let body = message.body
            MainActor.assumeIsolated { viewer?.received(body) }
        }
    }
}

/// The session's one web view, drawn in the Desktop tab or the box's window. Each place gets its own host view and
/// the web view moves into it once the host is in a window with real bounds, so enlarging into the floating window
/// reparents the live WKWebView without a 0×0 resize or VNC reconnect.
struct BrowserBoxScreen: NSViewRepresentable {
    let viewer: BrowserBoxViewer
    func makeNSView(context: Context) -> BrowserBoxScreenHost {
        let host = BrowserBoxScreenHost()
        host.attach(viewer.webView)
        return host
    }
    func updateNSView(_ host: BrowserBoxScreenHost, context: Context) {
        host.attach(viewer.webView)
    }

    static func show(_ screen: NSView, in host: NSView) {
        let reparented = screen.superview !== host
        if reparented {
            screen.removeFromSuperview()
            screen.autoresizingMask = [.width, .height]
            host.addSubview(screen)
        }
        let resized = screen.frame != host.bounds
        if resized { screen.frame = host.bounds }
        if reparented || resized, let webView = screen as? BrowserBoxWebView {
            webView.viewer?.refitScreen(reparented: reparented)
        }
    }
}

final class BrowserBoxScreenHost: NSView {
    private weak var screen: NSView?

    func attach(_ view: NSView) {
        screen = view
        mountIfReady()
    }

    override func viewDidMoveToWindow() {
        super.viewDidMoveToWindow()
        mountIfReady()
    }

    override func setFrameSize(_ newSize: NSSize) {
        let wasEmpty = bounds.isEmpty
        super.setFrameSize(newSize)
        if wasEmpty { mountIfReady() }
    }

    override func layout() {
        super.layout()
        mountIfReady()
    }

    private func mountIfReady() {
        guard let screen, window != nil, !bounds.isEmpty else { return }
        BrowserBoxScreen.show(screen, in: self)
    }
}

/// Applies floating window level (`NSWindow.Level.floating`) to the Browser Box window so enlarging
/// keeps Chrome visible over the main SwarmHub window while you chat with the bot.
private struct BrowserBoxWindowStyle: NSViewRepresentable {
    let floating: Bool
    func makeNSView(context: Context) -> NSView {
        let view = NSView()
        DispatchQueue.main.async { Self.apply(floating: floating, to: view.window) }
        return view
    }
    func updateNSView(_ view: NSView, context: Context) {
        DispatchQueue.main.async { Self.apply(floating: floating, to: view.window) }
    }
    private static func apply(floating: Bool, to window: NSWindow?) {
        guard let window else { return }
        window.level = floating ? .floating : .normal
        window.collectionBehavior.insert(.moveToActiveSpace)
    }
}

/// Intercepts Escape while the full-window Browser Box overlay is active in `targetWindow`,
/// collapsing back to the right inspector pane (even when `WKWebView` is first responder in
/// Take Control mode) and returning focus cleanly to the previous responder.
@MainActor final class BrowserBoxExpandEscapeMonitor {
    static let escapeKeyCode: UInt16 = 53

    nonisolated(unsafe) private var monitor: Any?
    private weak var targetWindow: NSWindow?
    private weak var previousResponder: NSResponder?
    private var onEscape: (() -> Void)?

    deinit {
        if let monitor { NSEvent.removeMonitor(monitor) }
    }

    func attach(to window: NSWindow?, onEscape: @escaping () -> Void) {
        self.onEscape = onEscape
        guard targetWindow !== window else { return }
        detach(restoreFocus: false)
        guard let window else { return }
        targetWindow = window
        if let responder = window.firstResponder, responder !== window {
            previousResponder = responder
        }
        monitor = NSEvent.addLocalMonitorForEvents(matching: .keyDown) { [weak self] event in
            guard let self else { return event }
            return self.handleKeyDown(event)
        }
    }

    /// Evaluates a `keyDown` event. Returns `nil` when consumed as Escape to collapse the overlay.
    func handleKeyDown(_ event: NSEvent) -> NSEvent? {
        guard Self.shouldConsumeEscape(event, targetWindow: targetWindow) else { return event }
        let collapse = onEscape
        detach(restoreFocus: true)
        collapse?()
        return nil
    }

    static func shouldConsumeEscape(_ event: NSEvent, targetWindow: NSWindow?) -> Bool {
        guard event.type == .keyDown, event.keyCode == escapeKeyCode else { return false }
        let modifiers = event.modifierFlags.intersection([.command, .control, .option])
        guard modifiers.isEmpty else { return false }
        if let targetWindow {
            if let eventWindow = event.window, eventWindow !== targetWindow { return false }
            if targetWindow.attachedSheet != nil { return false }
        }
        return true
    }

    func detach(restoreFocus: Bool) {
        if let monitor {
            NSEvent.removeMonitor(monitor)
            self.monitor = nil
        }
        let window = targetWindow
        let previous = previousResponder
        targetWindow = nil
        previousResponder = nil
        if restoreFocus, let window {
            Self.restoreFocus(previous, in: window)
        }
    }

    private static func restoreFocus(_ previous: NSResponder?, in window: NSWindow) {
        if let webView = previous as? BrowserBoxWebView {
            // Wait one runloop tick so SwiftUI finishes reparenting the live web view back into the inspector.
            DispatchQueue.main.async {
                if webView.window === window, !webView.isHiddenOrHasHiddenAncestor, webView.acceptsFirstResponder {
                    window.makeFirstResponder(webView)
                } else {
                    window.makeFirstResponder(nil)
                }
            }
            return
        }
        if let view = previous as? NSView,
           view.window === window,
           !view.isHiddenOrHasHiddenAncestor,
           view.acceptsFirstResponder {
            window.makeFirstResponder(view)
        } else if let previous, !(previous is NSView), previous.acceptsFirstResponder {
            window.makeFirstResponder(previous)
        } else {
            window.makeFirstResponder(nil)
        }
    }
}

private struct BrowserBoxExpandEscapeHost: NSViewRepresentable {
    let onEscape: () -> Void

    func makeNSView(context: Context) -> EscapeHostView {
        let view = EscapeHostView()
        view.onEscape = onEscape
        return view
    }

    func updateNSView(_ view: EscapeHostView, context: Context) {
        view.onEscape = onEscape
        view.syncMonitor()
    }

    static func dismantleNSView(_ view: EscapeHostView, coordinator: ()) {
        view.teardown()
    }

    final class EscapeHostView: NSView {
        let monitor = BrowserBoxExpandEscapeMonitor()
        var onEscape: () -> Void = {}

        override func viewDidMoveToWindow() {
            super.viewDidMoveToWindow()
            syncMonitor()
        }

        func syncMonitor() {
            if let window {
                monitor.attach(to: window, onEscape: onEscape)
            } else {
                monitor.detach(restoreFocus: true)
            }
        }

        func teardown() {
            monitor.detach(restoreFocus: true)
        }
    }
}

// MARK: Model

/// One bot's box and its screen connection, owned by the store (`AppStore.browserBoxSession`), not by a view: the
/// Desktop tab and the box's window attach to it while shown and detach when the person switches to another chat. The
/// connection stays open while hidden (painting paused), so coming back shows the last picture at once without a new
/// ticket. It closes when the box stops, another bot becomes the holder, the app quits, or after 10 minutes hidden.
@MainActor final class BrowserBoxModel: ObservableObject {
    /// How long a hidden connection is kept.
    static let hiddenLimit: TimeInterval = 10 * 60
    @Published private(set) var state: BrowserBoxState?
    @Published private(set) var busy: String?
    @Published var problem: String?
    /// Whether the screen can open on this connection (`BrowserBox.screenReachable`); read with each state.
    @Published private(set) var screenReachable = true
    let viewer = BrowserBoxViewer()
    let bot: UUID
    let endpoint: HerdrServer?
    var serverID: String { endpoint?.id ?? "" }
    private var canResume = false
    private var retired = false
    /// The store's client for the box's server.
    var client: @MainActor () throws -> HerdrClient = { throw HerdrClient.Failure.invalidURL }
    /// Whether the screen can open on a connection (`BrowserBox.screenReachable`); a test sets its own.
    var reachable: (URL) -> Bool = BrowserBox.screenReachable
    /// Views showing the box now (the Desktop tab, the window, the expanded overlay).
    private(set) var attached = 0
    /// Since when no view shows the box (nil while one does).
    private(set) var hiddenSince: Date?
    private var idleClose: Task<Void, Never>?
    var hidden: Bool { attached == 0 }
    /// Told when the idle close ended the connection, so the store lets this session (and its web view) go.
    var onClosed: (() -> Void)?
    /// Toggles the full-window Browser Box overlay on canvas double-click when not shown in a separate window.
    var onToggleExpand: (() -> Void)? {
        didSet { syncCanvasDoubleClick() }
    }
    /// How often a shown box's state is read.
    var pollInterval: Duration = .seconds(3)
    /// The views polling now (the Desktop tab, the window): only the first reads.
    private var followers: [UUID] = []
    private var watchedOnce = false
    /// The Desktop tab while the bot's own window shows the screen: the tab does not connect (the screen takes one
    /// connection; the window has it).
    @Published private(set) var inWindow = false
    /// "Jarvis took the browser back.": the bot ended the person's take-over (`desktop::take_back` on the server).
    @Published private(set) var note: String?
    /// Persistent files stored in the box's `/files` volume (uploads and Chrome downloads).
    @Published private(set) var files: [HerdrClient.BrowserBoxFile] = []
    @Published private(set) var filesTotalBytes: Int64 = 0
    @Published private(set) var filesMaxFileBytes: Int64 = 50 * 1024 * 1024
    @Published private(set) var filesMaxTotalBytes: Int64 = 512 * 1024 * 1024
    @Published private(set) var filesSupported = true
    @Published private(set) var filesLoading = false
    @Published private(set) var filesBusy: String?
    @Published var filesProblem: String?
    @Published var filesNotice: String?
    private var filesLoadedOnce = false
    private var filesRefreshQueued = false
    /// The holder bot's browser mode and Konrad's Chrome (`BrowserChromeSection`), read with the box's state.
    let chrome = BrowserChromeModel()
    /// Chrome mode: this bot holds the browser and works in Konrad's Chrome, so the box's screen is not opened.
    /// Another bot's Desktop keeps its box screen.
    var chromeMode: Bool { holdsBrowser && chrome.status?.mode == .chrome }
    /// This bot holds the browser (the Chrome status names it): only its Desktop tab shows `BrowserChromeSection`.
    var holdsBrowser: Bool { chrome.status?.bot.flatMap { UUID(uuidString: $0) } == bot }

    init(bot: UUID, endpoint: HerdrServer? = nil) {
        self.bot = bot; self.endpoint = endpoint
        hiddenSince = .now
        // The box's client, read at each call: the store sets it after init.
        chrome.client = { [weak self] in
            guard let self else { throw HerdrClient.Failure.invalidURL }
            return try self.client()
        }
    }

    /// A view shows the box: painting resumes on the open connection, if any.
    func attach() {
        attached += 1
        hiddenSince = nil
        // Ended while hidden (the box restarted, the Mac slept, the tunnel reopened): connect again by itself.
        switch viewer.link {
        case .ended: watchedOnce = false; viewer.disconnect()
        case .idle: watchedOnce = false
        default: break
        }
        idleClose?.cancel(); idleClose = nil
        viewer.setPaused(false)
    }

    /// A view stops showing the box: the connection stays, painting pauses, and it closes after `hiddenLimit`.
    func detach() {
        attached = max(0, attached - 1)
        guard attached == 0 else { return }
        let since = Date.now
        hiddenSince = since
        // Never complete a pending takeover for a view that has gone away.
        if viewer.link == .opening(control: true) { viewer.disconnect() }
        viewer.setPaused(true)
        idleClose?.cancel()
        idleClose = Task { [weak self] in
            try? await Task.sleep(for: .seconds(Self.hiddenLimit))
            guard !Task.isCancelled, let self else { return }
            _ = self.closeIfIdle(now: since.addingTimeInterval(Self.hiddenLimit))
        }
    }

    /// Closes the connection when it has been hidden for `hiddenLimit`; whether it did.
    @discardableResult func closeIfIdle(now: Date) -> Bool {
        guard attached == 0, let hiddenSince, now.timeIntervalSince(hiddenSince) >= Self.hiddenLimit else { return false }
        close()
        onClosed?()
        return true
    }

    /// Retire this model so a late poll cannot reopen a discarded workspace.
    func close() {
        retired = true
        idleClose?.cancel(); idleClose = nil
        viewer.disconnect()
        watchedOnce = false
    }

    func setInWindow(_ shown: Bool) {
        guard shown != inWindow else { return }
        inWindow = shown
        syncCanvasDoubleClick()
        // The window and the tab share this connection: only where it is drawn changes.
        if !shown { Task { await refresh() } }
    }

    private func syncCanvasDoubleClick() {
        viewer.onCanvasDoubleClick = inWindow ? nil : onToggleExpand
    }

    func refresh() async { await refresh(readingChrome: false) }

    /// The box's state and, at the same time, the holder's Chrome status (`follow`).
    func poll() async { await refresh(readingChrome: true) }

    private func readChrome(_ yes: Bool) async {
        if yes { await chrome.refresh() }
    }

    private func refresh(readingChrome: Bool) async {
        do {
            let client = try client()
            screenReachable = reachable(client.baseURL)
            async let chromeRead: Void = readChrome(readingChrome)
            let (next, said, supportsResume) = try await client.browserBoxStatus(bot: bot)
            // The mode decides whether the screen opens: both reads are in.
            await chromeRead
            guard !retired, !Task.isCancelled, busy == nil else { return }
            canResume = supportsResume
            state = next
            problem = nil
            if let said, said != note {
                note = said
                // The bot took the browser back: the person goes on watching.
                if case .ended = viewer.link { watchedOnce = false; viewer.disconnect() }
            }
            if chromeMode {
                if viewer.link != .idle { viewer.disconnect() }
            } else {
                // A dropped visible stream recovers on the next successful poll, always as a spectator.
                if case .ended = viewer.link, !hidden, next == .running, screenReachable {
                    viewer.disconnect()
                    watchedOnce = false
                }
                if next == .running, !watchedOnce, viewer.link == .idle, screenReachable { await open(control: false) }
                if next != .running, next != .starting, [.watching, .controlling].contains(viewer.link) { viewer.disconnect() }
            }
        } catch {
            problem = error.localizedDescription
        }
    }

    /// Polls while the caller's task lives (a shown view's). The tab and the window may both follow: one reads.
    func follow() async {
        let me = UUID()
        followers.append(me)
        defer { followers.removeAll { $0 == me } }
        while !Task.isCancelled {
            if followers.first == me { await poll() }
            try? await Task.sleep(for: pollInterval)
        }
    }

    /// Watching (`control` false) or taking over: a fresh single-use ticket, then the page reconnects with it. Asking for
    /// a ticket starts a stopped box.
    func open(control: Bool) async {
        guard !retired, busy == nil, !control || !hidden else { return }
        // Hand back even when fetching a replacement watch ticket fails.
        if !control, viewer.link == .controlling || viewer.link == .opening(control: true) { viewer.disconnect() }
        watchedOnce = true
        problem = nil
        if control { note = nil }
        let request = viewer.opening(control: control)
        do {
            let client = try client()
            let path = try await client.browserBoxTicket(bot: bot, control: control, existingOnly: canResume && state == .running)
            guard viewer.openRequest == request else { return }
            guard reachable(client.baseURL) else {
                viewer.failed("The screen is shown only when this server is on this Mac or reached over SSH.")
                return
            }
            let connection = try await client.connectedBaseURL()
            guard viewer.openRequest == request else { return }
            viewer.show(path: path, control: control, connection: connection)
        } catch {
            guard viewer.openRequest == request else { return }
            viewer.failed(error.localizedDescription)
        }
        if let next = try? await client().browserBoxStatus(bot: bot), viewer.openRequest == request {
            state = next.state
            canResume = next.canResume
        }
    }

    func stop() async {
        watchedOnce = true
        viewer.disconnect()
        busy = "Stopping…"
        defer { busy = nil }
        do { state = try await client().stopBrowserBox(bot: bot) } catch { problem = error.localizedDescription }
    }

    private func refreshQuietly() async {
        if let next = try? await client().browserBoxState(bot: bot) { state = next }
    }

    func importPasswords(_ rows: [ChromePasswordExport.Row]) async throws -> Int {
        viewer.disconnect()
        defer { Task { await refreshQuietly() } }
        return try await client().importBrowserPasswords(bot: bot, logins: rows)
    }

    func refreshFilesIfNeeded() async {
        guard !filesLoadedOnce else { return }
        await refreshFiles()
    }

    func refreshFiles() async {
        if filesLoading {
            filesRefreshQueued = true
            return
        }
        filesLoading = true
        defer { filesLoading = false }
        repeat {
            filesRefreshQueued = false
            do {
                let list = try await client().browserBoxFiles(bot: bot)
                files = list.files
                filesTotalBytes = list.totalBytes
                filesMaxFileBytes = list.maxFileBytes
                filesMaxTotalBytes = list.maxTotalBytes
                filesSupported = true
                filesProblem = nil
                filesLoadedOnce = true
            } catch BrowserBox.Failure.filesUnsupported {
                filesSupported = false
                filesProblem = nil
                filesLoadedOnce = true
                filesRefreshQueued = false
            } catch {
                filesProblem = error.localizedDescription
            }
        } while filesRefreshQueued
    }

    func uploadFiles(_ urls: [URL]) async {
        guard !urls.isEmpty else { return }
        filesProblem = nil
        filesNotice = nil
        var uploaded = 0
        defer { filesBusy = nil }
        do {
            let c = try client()
            for url in urls {
                let accessed = url.startAccessingSecurityScopedResource()
                defer { if accessed { url.stopAccessingSecurityScopedResource() } }
                let values = try url.resourceValues(forKeys: [.isRegularFileKey, .fileSizeKey])
                guard values.isRegularFile != false else {
                    filesProblem = "Folders cannot be uploaded directly; choose individual files."
                    continue
                }
                if let size = values.fileSize, Int64(size) > filesMaxFileBytes {
                    let mb = max(1, filesMaxFileBytes / (1024 * 1024))
                    filesProblem = "\(url.lastPathComponent) is over the \(mb) MB per-file limit."
                    continue
                }
                let name = url.lastPathComponent
                filesBusy = "Uploading \(name)…"
                let data = try Data(contentsOf: url)
                _ = try await c.uploadBrowserBoxFile(bot: bot, name: name, data: data)
                uploaded += 1
            }
            if uploaded > 0 {
                filesNotice = uploaded == 1 ? "Uploaded 1 file to /files." : "Uploaded \(uploaded) files to /files."
            }
        } catch {
            filesProblem = error.localizedDescription
        }
        await refreshFiles()
    }

    func downloadFile(_ file: HerdrClient.BrowserBoxFile, to destination: URL) async {
        filesProblem = nil
        filesNotice = nil
        filesBusy = "Downloading \(file.name)…"
        defer { filesBusy = nil }
        do {
            let data = try await client().downloadBrowserBoxFile(bot: bot, name: file.name)
            try data.write(to: destination, options: .atomic)
            filesNotice = "Saved \(file.name)."
        } catch {
            filesProblem = error.localizedDescription
        }
    }

    func deleteFile(_ file: HerdrClient.BrowserBoxFile) async {
        filesProblem = nil
        filesNotice = nil
        filesBusy = "Deleting \(file.name)…"
        defer { filesBusy = nil }
        do {
            try await client().deleteBrowserBoxFile(bot: bot, name: file.name)
            files.removeAll { $0.name == file.name }
            filesNotice = "Deleted \(file.name)."
        } catch {
            filesProblem = error.localizedDescription
        }
        await refreshFiles()
    }
}

// MARK: Desktop tab and window

/// One window per bot: SwiftUI brings an open window with an equal value to the front instead of opening another, so
/// equality is the bot on its server only (a second window would take the screen's one connection from the first).
struct BrowserBoxWindowRequest: Identifiable, Hashable, Codable {
    let server: HerdrServer
    let bot: UUID
    let botName: String
    var id: String { "\(server.id)/\(bot.uuidString)" }

    static func == (a: Self, b: Self) -> Bool { a.id == b.id }
    func hash(into hasher: inout Hasher) { hasher.combine(id) }
}

/// What a bot's Desktop tab shows (`AppStore.browserBoxSection`).
enum BrowserBoxSection: Equatable {
    /// The holder: the box's controls and screen.
    case controls
    /// Another bot holds the browser: one line and a way there.
    case elsewhere(UUID)
    /// No bot holds it (the server has no main bot).
    case nobody

    static func line(holder: String) -> String { "Browser: \(holder) has the Browser Box" }
    static func goTo(holder: String) -> String { "Go to \(holder)" }
}

/// Details → Desktop. All the box's controls live on the holder; every other bot points to it.
struct BrowserBoxPanel: View {
    let bot: Bot
    var body: some View {
        BotStoreAware(bot: bot) { relay in
            BrowserBoxPanelBody(store: relay.store, bot: bot)
        }
    }
}

private struct BrowserBoxPanelBody: View {
    let bot: Bot
    let store: AppStore
    @Environment(\.openWindow) private var openWindow

    init(store: AppStore, bot: Bot) {
        self.store = store
        self.bot = bot
    }

    var body: some View {
        switch store.browserBoxSection(for: bot) {
        case .controls:
            let server = store.herdrServer(for: bot)
            let session = store.browserBoxSession(bot: bot.id, server: server)
            let request = BrowserBoxWindowRequest(server: server, bot: bot.id, botName: bot.name)
            BrowserBoxContent(
                model: session,
                botName: bot.name,
                server: server,
                compact: true,
                toggleExpand: { store.toggleExpandedBrowserBox(request) }
            ) {
                store.collapseBrowserBox(ifShowing: request)
                store.browserBoxWindows.insert(bot.id)
                session.setInWindow(true)
                openWindow(value: request)
            }
            .id("\(bot.id)-\(server.id)-\(server.place)-\(server.address)")
        case .elsewhere(let id):
            if let holder = store.bots.first(where: { $0.id == id }) {
                VStack(alignment: .leading, spacing: 6) {
                    Label(BrowserBoxSection.line(holder: holder.name), systemImage: BrowserBotBadge.symbol).font(.callout)
                        .accessibilityIdentifier("browserBox.elsewhere")
                    Button(BrowserBoxSection.goTo(holder: holder.name)) { store.goToBrowserBot(from: bot) }
                        .buttonStyle(.link)
                }
            }
        case .nobody:
            Text("No bot holds the Browser Box on this server.").font(.callout).foregroundStyle(.secondary)
        }
    }
}

/// The box in its own floating window.
struct BrowserBoxWindow: View {
    let request: BrowserBoxWindowRequest
    @EnvironmentObject private var store: AppStore
    @State private var floating = true

    /// A window restored for a bot that no longer holds the browser shows only where it is now.
    static func showsControls(for bot: UUID, in store: AppStore) -> Bool {
        guard let bot = store.bots.first(where: { $0.id == bot }) else { return false }
        return store.browserBoxSection(for: bot) == .controls
    }

    var body: some View {
        Group {
            if Self.showsControls(for: request.bot, in: store),
               let server = store.bots.first(where: { $0.id == request.bot }).map({ store.herdrServer(for: $0) }),
               server == request.server {
                BrowserBoxContent(model: store.browserBoxSession(bot: request.bot, server: server), botName: request.botName,
                                  server: server, compact: false, floating: $floating, openWindow: nil)
                    .onAppear { store.browserBoxWindows.insert(request.bot) }
                    .onDisappear { store.browserBoxWindows.remove(request.bot) }
            } else if let bot = store.bots.first(where: { $0.id == request.bot }), let holder = store.browserBot(for: bot) {
                VStack(alignment: .leading, spacing: 6) {
                    Label(BrowserBoxSection.line(holder: holder.name), systemImage: BrowserBotBadge.symbol)
                    Button(BrowserBoxSection.goTo(holder: holder.name)) { store.goToBrowserBot(from: bot) }.buttonStyle(.link)
                }.frame(maxWidth: .infinity, maxHeight: .infinity)
            } else {
                Text("No bot holds the Browser Box on this server.").foregroundStyle(.secondary)
                    .frame(maxWidth: .infinity, maxHeight: .infinity)
            }
        }
            .padding(12)
            .navigationTitle("\(request.botName) · Browser Box")
            .frame(minWidth: 640, minHeight: 480)
            .background(BrowserBoxWindowStyle(floating: floating))
    }
}

/// Full-window Browser Box overlay inside the main SwarmHub window: reparents the exact live
/// `WKWebView` without reconnecting or flashing blank, and collapses immediately on Escape or click.
struct BrowserBoxExpandedOverlay: View {
    let request: BrowserBoxWindowRequest
    @EnvironmentObject private var store: AppStore

    var body: some View {
        if let bot = store.bots.first(where: { $0.id == request.bot }) {
            BotStoreAware(bot: bot) { _ in
                if store.canExpandBrowserBox(request) {
                    let session = store.browserBoxSession(bot: request.bot, server: request.server)
                    BrowserBoxExpandedOverlayBody(store: store, request: request, server: request.server, model: session)
                        .id(ObjectIdentifier(session))
                } else {
                    invalidOverlay
                }
            }
        } else {
            invalidOverlay
        }
    }

    private var invalidOverlay: some View {
        Color.clear.allowsHitTesting(false)
            .task { store.dismissInvalidBrowserBoxOverlay() }
    }
}

private struct BrowserBoxExpandedOverlayBody: View {
    let store: AppStore
    let request: BrowserBoxWindowRequest
    let server: HerdrServer
    @ObservedObject private var model: BrowserBoxModel
    @ObservedObject private var viewer: BrowserBoxViewer
    @Environment(\.openWindow) private var openWindow

    init(store: AppStore, request: BrowserBoxWindowRequest, server: HerdrServer, model: BrowserBoxModel) {
        self.store = store
        self.request = request
        self.server = server
        _model = ObservedObject(wrappedValue: model)
        _viewer = ObservedObject(wrappedValue: model.viewer)
    }

    private var statusDotColor: Color {
        BrowserBoxContent.statusDotColor(state: model.state, problem: model.problem, link: viewer.link)
    }

    private var statusText: String {
        if viewer.link == .controlling { return "Controlling" }
        return BrowserBoxContent.statusLabel(state: model.state, problem: model.problem)
    }

    var body: some View {
        let link = viewer.link
        let opening = if case .opening = link { true } else { false }
        ZStack {
            Rectangle()
                .fill(.ultraThinMaterial)
                .overlay(Color(red: 0.05, green: 0.05, blue: 0.06).opacity(0.88))
                .ignoresSafeArea()

            VStack(spacing: 0) {
                topBar(link: link, opening: opening)
                Divider().overlay(Color.white.opacity(0.08))

                stage(link: link)
                    .padding(.horizontal, 14)
                    .padding(.top, 12)
                    .padding(.bottom, 8)
                    .frame(maxWidth: .infinity, maxHeight: .infinity)

                bottomBar(link: link)
                    .padding(.horizontal, 16)
                    .padding(.bottom, 10)
            }
        }
        .background(BrowserBoxExpandEscapeHost(onEscape: { store.collapseBrowserBox(ifShowing: request) }))
        .onAppear {
            model.attach()
        }
        .onDisappear {
            model.detach()
        }
        .task { await model.follow() }
        .onChange(of: store.browserBoxWindows.contains(request.bot), initial: true) { _, inWindow in
            if inWindow { store.collapseBrowserBox(ifShowing: request) }
        }
        .onChange(of: model.chromeMode) { _, chromeMode in
            if chromeMode { store.collapseBrowserBox(ifShowing: request) }
        }
        .onChange(of: model.state) { _, state in
            if state == .off || state == .unavailable || state == .unknownBot {
                store.collapseBrowserBox(ifShowing: request)
            }
        }
        .onChange(of: store.showingCommandPalette) { _, shown in
            if shown { store.collapseBrowserBox(ifShowing: request) }
        }
        .onChange(of: store.workspaceSelection.selectedBot?.id) { _, botID in
            if botID != request.bot { store.collapseBrowserBox(ifShowing: request) }
        }
        .onChange(of: store.workspaceSelection.selectedGroup?.id) { _, groupID in
            if groupID != nil { store.collapseBrowserBox(ifShowing: request) }
        }
        .accessibilityElement(children: .contain)
        .accessibilityLabel("Expanded Browser Box")
    }

    private func topBar(link: BrowserBoxViewer.Link, opening: Bool) -> some View {
        HStack(spacing: 10) {
            SymbolTile(symbol: "globe", colour: AppColor.sky, size: 24)
            Text("\(request.botName) · Browser Box")
                .font(.headline)
                .foregroundStyle(.white)
                .lineLimit(1)

            HStack(spacing: 5) {
                Circle().fill(statusDotColor).frame(width: 7, height: 7)
                Text(statusText)
                    .font(.caption.weight(.medium))
                    .foregroundStyle(.white.opacity(0.92))
            }
            .padding(.horizontal, 9).padding(.vertical, 4)
            .background(Color.white.opacity(0.09), in: Capsule())
            .overlay { Capsule().strokeBorder(Color.white.opacity(0.14), lineWidth: 0.75) }

            Spacer(minLength: 8)

            if model.state == .stopped || model.state == .stopping {
                Button {
                    Task { await model.open(control: false) }
                } label: {
                    Label("Start", systemImage: "play.fill")
                }
                .buttonStyle(.appleProminent)
                .controlSize(.small)
                .disabled(opening || model.state == .stopping)
            } else if model.screenReachable {
                switch link {
                case .controlling:
                    Button {
                        Task { await model.open(control: false) }
                    } label: {
                        Label("Return to watching", systemImage: "eye")
                    }
                    .buttonStyle(.appleSecondary)
                    .controlSize(.small)

                    Button {
                        model.viewer.pasteFromMacClipboard()
                    } label: {
                        Label("Paste", systemImage: "doc.on.clipboard")
                    }
                    .buttonStyle(.appleSecondary)
                    .controlSize(.small)
                    .help("Paste Mac clipboard into Browser Box (⌘V)")
                case .watching:
                    Button {
                        Task { await model.open(control: true) }
                    } label: {
                        Label("Take over", systemImage: "cursorarrow.click.2")
                    }
                    .buttonStyle(.appleProminent)
                    .controlSize(.small)
                    .help("Use the box’s keyboard and mouse, for example to solve a captcha.")
                case .idle, .ended:
                    Button {
                        Task { await model.open(control: false) }
                    } label: {
                        Label("Watch", systemImage: "eye")
                    }
                    .buttonStyle(.appleProminent)
                    .controlSize(.small)
                case .opening:
                    EmptyView()
                }
            }

            Button {
                store.collapseBrowserBox(ifShowing: request)
                store.browserBoxWindows.insert(request.bot)
                model.setInWindow(true)
                openWindow(value: request)
            } label: {
                Image(systemName: "arrow.up.forward.app")
            }
            .buttonStyle(.appleGhost)
            .controlSize(.small)
            .foregroundStyle(.white.opacity(0.85))
            .help("Pop out into floating window")
            .accessibilityLabel("Open Browser Box in floating window")

            Button {
                store.collapseBrowserBox(ifShowing: request)
            } label: {
                HStack(spacing: 6) {
                    Image(systemName: "arrow.down.right.and.arrow.up.left")
                        .font(.caption.weight(.semibold))
                    Text("Esc to exit")
                        .font(.caption.weight(.medium))
                }
                .padding(.horizontal, 10)
                .padding(.vertical, 5)
                .background(Color.white.opacity(0.11), in: Capsule())
                .overlay { Capsule().strokeBorder(Color.white.opacity(0.18), lineWidth: 0.75) }
                .foregroundStyle(.white.opacity(0.92))
            }
            .buttonStyle(.plain)
            .help("Collapse back to Details panel (Esc)")
            .accessibilityLabel("Collapse Browser Box")
            .accessibilityIdentifier("browserBox.expanded.collapse")
        }
        .padding(.leading, ChromeMetrics.lightsClearance)
        .padding(.trailing, 14)
        .frame(height: 46)
        .contentShape(Rectangle())
        .onTapGesture(count: 2) { store.collapseBrowserBox(ifShowing: request) }
    }

    private func stage(link: BrowserBoxViewer.Link) -> some View {
        let shape = RoundedRectangle(cornerRadius: 10, style: .continuous)
        return ZStack {
            Color(red: 0.08, green: 0.08, blue: 0.09)
            BrowserBoxScreen(viewer: model.viewer)
            if case .opening(let control) = link {
                HStack(spacing: 8) {
                    ProgressView().controlSize(.small)
                    Text(control ? "Taking over…" : (model.state == .running ? "Opening the screen…" : "Starting the box…"))
                        .font(.callout.weight(.medium))
                }
                .padding(.horizontal, 14).padding(.vertical, 9)
                .background(.ultraThinMaterial, in: Capsule())
            }
        }
        .aspectRatio(1280.0 / 800.0, contentMode: .fit)
        .frame(maxWidth: .infinity, maxHeight: .infinity)
        .clipShape(shape)
        .overlay {
            shape.strokeBorder(
                link == .controlling ? Color.accentColor : Color.white.opacity(0.15),
                lineWidth: link == .controlling ? 2 : 1
            )
        }
        .shadow(color: .black.opacity(0.45), radius: 24, y: 10)
        .accessibilityLabel("Expanded Browser Box screen")
    }

    @ViewBuilder private func bottomBar(link: BrowserBoxViewer.Link) -> some View {
        HStack(spacing: 8) {
            switch link {
            case .watching:
                Label("Watching live · Double-click screen or press Esc to collapse.", systemImage: "eye")
                    .font(.caption)
                    .foregroundStyle(.white.opacity(0.65))
            case .controlling:
                Label("You have control · Press Esc to collapse (double-clicking the page selects text normally).", systemImage: "cursorarrow.click.2")
                    .font(.caption.weight(.medium))
                    .foregroundStyle(Color.accentColor)
            case .ended(let why):
                Label(why ?? "The screen connection ended.", systemImage: "wifi.slash")
                    .font(.caption)
                    .foregroundStyle(.white.opacity(0.65))
            case .opening, .idle:
                EmptyView()
            }
            Spacer(minLength: 4)
        }
    }
}

struct BrowserBoxContent: View {
    let model: BrowserBoxModel
    let botName: String
    let server: HerdrServer
    let compact: Bool
    let floating: Binding<Bool>?
    let toggleExpand: (() -> Void)?
    let openWindow: (() -> Void)?

    init(
        model: BrowserBoxModel,
        botName: String,
        server: HerdrServer,
        compact: Bool,
        floating: Binding<Bool>? = nil,
        toggleExpand: (() -> Void)? = nil,
        openWindow: (() -> Void)?
    ) {
        self.model = model
        self.botName = botName
        self.server = server
        self.compact = compact
        self.floating = floating
        self.toggleExpand = toggleExpand
        self.openWindow = openWindow
    }

    var body: some View {
        StoreAware { relay in
            BrowserBoxContentBody(
                store: relay.store,
                model: model,
                botName: botName,
                server: server,
                compact: compact,
                floating: floating,
                toggleExpand: toggleExpand,
                openWindow: openWindow
            )
            .id(ObjectIdentifier(model))
        }
    }

    static func statusLabel(state: BrowserBoxState?, problem: String?) -> String {
        if let state { return state.label }
        return problem == nil ? "Checking…" : "Disconnected"
    }

    static func showsDisconnectedCard(state: BrowserBoxState?, problem: String?, shownInWindow: Bool, chromeMode: Bool) -> Bool {
        !chromeMode && !shownInWindow && state == nil && problem != nil
    }

    static func statusDotColor(state: BrowserBoxState?, problem: String?, link: BrowserBoxViewer.Link) -> Color {
        if link == .controlling { return .orange }
        switch state {
        case .running: return AppColor.good
        case .starting, .stopping: return AppColor.sky
        case .none: return problem == nil ? .secondary : AppColor.caution
        case .stopped, .off, .unknown: return .secondary
        case .unavailable, .unknownBot: return AppColor.caution
        }
    }
}

private struct BrowserBoxContentBody: View {
    let store: AppStore
    let botName: String
    let server: HerdrServer
    let compact: Bool
    let floating: Binding<Bool>?
    let toggleExpand: (() -> Void)?
    let openWindow: (() -> Void)?
    @ObservedObject private var model: BrowserBoxModel
    @ObservedObject private var viewer: BrowserBoxViewer
    @ObservedObject private var chrome: BrowserChromeModel
    private var bot: UUID { model.bot }
    private var shownInWindow: Bool { compact && model.inWindow }
    private var shownExpanded: Bool { compact && store.expandedBrowserBox?.bot == bot && store.expandedBrowserBox?.server == server }
    private var canExpandInline: Bool {
        compact && !chromeMode && !shownInWindow && model.screenReachable && toggleExpand != nil
            && (model.state == .running || model.state == .starting)
    }
    private var chromeMode: Bool { model.chromeMode }
    @StateObject private var serverSwitch = BrowserBoxSwitch()
    @State private var importing: PasswordImport?
    @State private var showKeysSheet = false
    @State private var importProblem: String?
    @State private var retrying = false

    init(
        store: AppStore,
        model: BrowserBoxModel,
        botName: String,
        server: HerdrServer,
        compact: Bool,
        floating: Binding<Bool>? = nil,
        toggleExpand: (() -> Void)? = nil,
        openWindow: (() -> Void)?
    ) {
        self.store = store
        self.botName = botName
        self.server = server
        self.compact = compact
        self.floating = floating
        self.toggleExpand = toggleExpand
        self.openWindow = openWindow
        _model = ObservedObject(wrappedValue: model)
        _viewer = ObservedObject(wrappedValue: model.viewer)
        _chrome = ObservedObject(wrappedValue: model.chrome)
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 12) {
            header
            if model.state == .off {
                BrowserBoxTurnOn(model: serverSwitch)
            } else if let state = model.state, state == .unavailable || state == .unknownBot {
                HStack(spacing: 10) {
                    Image(systemName: "exclamationmark.triangle.fill").foregroundStyle(AppColor.caution)
                    Text(state.label).font(.callout).foregroundStyle(.secondary)
                        .fixedSize(horizontal: false, vertical: true)
                }.appleCard(padding: 12)
            } else {
                if model.holdsBrowser { BrowserChromeSection(model: chrome) }
                if !chromeMode { screen }
                controls
                if !chromeMode, model.filesSupported {
                    BrowserBoxFilesCard(model: model, compact: compact)
                }
                if let importProblem {
                    Label(importProblem, systemImage: "exclamationmark.circle.fill")
                        .font(.caption).foregroundStyle(.red)
                }
            }
            BrowserBoxSwitchNotes(model: serverSwitch)
            if let problem = model.problem, !showsDisconnectedCard {
                Label(problem, systemImage: "exclamationmark.circle.fill")
                    .font(.caption).foregroundStyle(.red)
            }
        }
        .browserBoxRootfulQuestion(serverSwitch)
        // Read the bot's box at once when the server's box was just turned on, instead of at the next poll.
        .onChange(of: serverSwitch.status?.enabled) { _, on in if on == true { Task { await model.refresh() } } }
        .task {
            serverSwitch.client = model.client
            await model.follow()
        }
        .onChange(of: store.browserBoxWindows.contains(bot), initial: true) { _, shown in
            model.setInWindow(shown)
        }
        // Shown here: attached; leaving the chat keeps the connection (`BrowserBoxModel.detach`).
        .onAppear {
            model.attach()
        }
        .onDisappear { model.detach() }
        .sheet(item: $importing) { job in
            PasswordImportSheet(job: job, botName: botName, model: model) { importing = nil }
        }
        .sheet(isPresented: $showKeysSheet) {
            BrowserBoxKeysSheet(botName: botName, model: model) { showKeysSheet = false }
        }
    }

    private var showsDisconnectedCard: Bool {
        BrowserBoxContent.showsDisconnectedCard(state: model.state, problem: model.problem, shownInWindow: shownInWindow, chromeMode: chromeMode)
    }

    private var statusDotColor: Color {
        BrowserBoxContent.statusDotColor(state: model.state, problem: model.problem, link: viewer.link)
    }

    private var header: some View {
        HStack(spacing: 10) {
            SymbolTile(symbol: "globe", colour: AppColor.sky, size: 28)
            VStack(alignment: .leading, spacing: 1) {
                Text("Browser Box").font(.headline)
                if !compact {
                    Text(botName).font(.caption).foregroundStyle(.secondary)
                }
            }
            Spacer(minLength: 4)
            HStack(spacing: 5) {
                Circle().fill(statusDotColor).frame(width: 7, height: 7)
                Text(BrowserBoxContent.statusLabel(state: model.state, problem: model.problem))
                    .font(.caption.weight(.medium))
                    .foregroundStyle(.primary)
                    .accessibilityIdentifier("browserBox.state")
            }
            .padding(.horizontal, 9).padding(.vertical, 4)
            .background(AppColor.raised, in: Capsule())
            .overlay { Capsule().strokeBorder(AppColor.outline.opacity(0.45), lineWidth: 0.75) }

            if canExpandInline, let toggleExpand {
                Button {
                    toggleExpand()
                } label: {
                    Image(systemName: shownExpanded ? "arrow.down.right.and.arrow.up.left" : "arrow.up.left.and.arrow.down.right")
                }
                .buttonStyle(.appleGhost)
                .controlSize(.small)
                .help(shownExpanded ? "Collapse Browser Box (Esc)" : "Expand Browser Box to fill window (or double-click while watching)")
                .accessibilityLabel(shownExpanded ? "Collapse Browser Box" : "Expand Browser Box")
                .accessibilityIdentifier("browserBox.expand")
            }

            if let floating {
                Button {
                    floating.wrappedValue.toggle()
                } label: {
                    Label(floating.wrappedValue ? "Pinned" : "Pin", systemImage: floating.wrappedValue ? "pin.fill" : "pin")
                }
                .buttonStyle(.appleGhost)
                .controlSize(.small)
                .help(floating.wrappedValue ? "Floating above other windows (click to unpin)" : "Keep floating above other windows")
                .accessibilityLabel(floating.wrappedValue ? "Unpin floating window" : "Pin floating window")
            }
        }
        .contentShape(Rectangle())
        .onTapGesture(count: 2) {
            if canExpandInline { toggleExpand?() }
        }
    }

    @ViewBuilder private var controls: some View {
        let state = model.state
        let link = viewer.link
        let opening = if case .opening = link { true } else { false }
        VStack(alignment: .leading, spacing: 8) {
            if compact {
                HStack(spacing: 8) {
                    primaryActionButton(state: state, link: link, opening: opening)
                    if !chromeMode, let openWindow {
                        Button {
                            openWindow()
                        } label: {
                            Label("Open Browser Box", systemImage: "arrow.up.forward.app")
                                .frame(maxWidth: .infinity)
                        }
                        .buttonStyle(.appleSecondary)
                        .controlSize(.small)
                        .disabled(state == nil)
                    }
                }
                HStack(spacing: 8) {
                    Button {
                        choosePasswordsFile()
                    } label: {
                        Label("Import passwords…", systemImage: "key")
                            .frame(maxWidth: .infinity)
                    }
                    .buttonStyle(.appleSecondary)
                    .controlSize(.small)
                    .disabled(state == nil || model.busy != nil)
                    .help("Import passwords from Chrome export…")
                    .accessibilityLabel("Import passwords from Chrome export…")

                    Button {
                        showKeysSheet = true
                    } label: {
                        Label("Passkeys & 2FA…", systemImage: "person.badge.key")
                            .frame(maxWidth: .infinity)
                    }
                    .buttonStyle(.appleSecondary)
                    .controlSize(.small)
                    .disabled(state == nil)
                    .help("Manage persistent passkeys and 2FA (TOTP) keys")
                    .accessibilityLabel("Passkeys & 2FA…")

                    if state == .running || state == .starting {
                        Button {
                            Task { await model.stop() }
                        } label: {
                            Label("Stop", systemImage: "stop.fill")
                        }
                        .buttonStyle(.appleDestructive)
                        .controlSize(.small)
                        .disabled(model.busy != nil)
                    }
                }
            } else {
                HStack(spacing: 8) {
                    primaryActionButton(state: state, link: link, opening: opening)
                    if state == .running || state == .starting {
                        Button {
                            Task { await model.stop() }
                        } label: {
                            Label("Stop", systemImage: "stop.fill")
                        }
                        .buttonStyle(.appleDestructive)
                        .controlSize(.small)
                        .disabled(model.busy != nil)
                    }
                    Spacer(minLength: 4)
                    Button {
                        choosePasswordsFile()
                    } label: {
                        Label("Import passwords from Chrome export…", systemImage: "key")
                    }
                    .buttonStyle(.appleSecondary)
                    .controlSize(.small)
                    .disabled(state == nil || model.busy != nil)

                    Button {
                        showKeysSheet = true
                    } label: {
                        Label("Passkeys & 2FA…", systemImage: "person.badge.key")
                    }
                    .buttonStyle(.appleSecondary)
                    .controlSize(.small)
                    .disabled(state == nil)
                }
            }
        }
        if !model.screenReachable, !chromeMode {
            Text("The screen is shown only when this server is on this Mac or reached over SSH. Start, Stop, files and passwords still work.")
                .font(.caption).foregroundStyle(.secondary)
        }
    }

    @ViewBuilder private func primaryActionButton(state: BrowserBoxState?, link: BrowserBoxViewer.Link, opening: Bool) -> some View {
        if !chromeMode, state == .stopped || state == .stopping {
            Button {
                Task { await model.open(control: false) }
            } label: {
                Label("Start", systemImage: "play.fill").frame(maxWidth: compact ? .infinity : nil)
            }
            .buttonStyle(.appleProminent)
            .controlSize(.small)
            .disabled(opening || state == .stopping)
        } else if !chromeMode, model.screenReachable, !shownInWindow, state == .running || state == .starting {
            switch link {
            case .controlling:
                HStack(spacing: 6) {
                    Button {
                        Task { await model.open(control: false) }
                    } label: {
                        Label("Return to watching", systemImage: "eye").frame(maxWidth: compact ? .infinity : nil)
                    }
                    .buttonStyle(.appleSecondary)
                    .controlSize(.small)

                    Button {
                        model.viewer.pasteFromMacClipboard()
                    } label: {
                        Label("Paste", systemImage: "doc.on.clipboard")
                    }
                    .buttonStyle(.appleSecondary)
                    .controlSize(.small)
                    .help("Paste Mac clipboard into Browser Box (⌘V)")
                    .accessibilityLabel("Paste Mac clipboard into Browser Box")
                }
            case .watching:
                Button {
                    Task { await model.open(control: true) }
                } label: {
                    Label("Take over", systemImage: "cursorarrow.click.2").frame(maxWidth: compact ? .infinity : nil)
                }
                .buttonStyle(.appleProminent)
                .controlSize(.small)
                .help("Use the box’s keyboard and mouse, for example to solve a captcha. The bot’s browser waits until you return.")
            case .idle, .ended:
                Button {
                    Task { await model.open(control: false) }
                } label: {
                    Label("Watch", systemImage: "eye").frame(maxWidth: compact ? .infinity : nil)
                }
                .buttonStyle(.appleProminent)
                .controlSize(.small)
            case .opening:
                EmptyView()
            }
        }
    }

    @ViewBuilder private var screen: some View {
        let link = viewer.link
        if let note = model.note {
            Label(note, systemImage: "info.circle")
                .font(.caption).foregroundStyle(.secondary)
        }
        if shownInWindow {
            VStack(spacing: 10) {
                Image(systemName: "macwindow.on.rectangle")
                    .font(.system(size: 24)).foregroundStyle(.secondary)
                Text("Shown in its floating window.")
                    .font(.callout.weight(.medium))
                if let openWindow {
                    Button("Focus Window") { openWindow() }
                        .buttonStyle(.appleSecondary)
                        .controlSize(.small)
                }
            }
            .frame(maxWidth: .infinity)
            .padding(.vertical, 24)
            .appleCard(padding: 12)
        } else if shownExpanded {
            VStack(spacing: 10) {
                Image(systemName: "arrow.up.left.and.arrow.down.right")
                    .font(.system(size: 22)).foregroundStyle(.secondary)
                Text("Expanded in full window.")
                    .font(.callout.weight(.medium))
                if let toggleExpand {
                    Button("Collapse") { toggleExpand() }
                        .buttonStyle(.appleSecondary)
                        .controlSize(.small)
                }
            }
            .frame(maxWidth: .infinity)
            .padding(.vertical, 24)
            .appleCard(padding: 12)
        } else if model.state == .stopped {
            VStack(spacing: 8) {
                Image(systemName: "globe")
                    .font(.system(size: 26)).foregroundStyle(.secondary)
                Text("Browser Box is stopped")
                    .font(.callout.weight(.medium))
                Text("Start the box or let \(botName) open a page to see Chrome live here.")
                    .font(.caption).foregroundStyle(.secondary).multilineTextAlignment(.center)
            }
            .frame(maxWidth: .infinity)
            .padding(.vertical, 22)
            .appleCard(padding: 12)
        } else if model.state == nil, let problem = model.problem {
            VStack(spacing: 8) {
                Image(systemName: "wifi.slash")
                    .font(.system(size: 26)).foregroundStyle(AppColor.caution)
                Text("Can’t reach Browser Box")
                    .font(.callout.weight(.medium))
                Text(problem)
                    .font(.caption).foregroundStyle(.secondary).multilineTextAlignment(.center)
                    .fixedSize(horizontal: false, vertical: true)
                Button {
                    guard !retrying else { return }
                    retrying = true
                    Task {
                        defer { retrying = false }
                        await model.poll()
                    }
                } label: {
                    Label(retrying ? "Retrying…" : "Retry", systemImage: "arrow.clockwise")
                }
                .buttonStyle(.appleSecondary)
                .controlSize(.small)
                .disabled(retrying)
                .padding(.top, 2)
            }
            .frame(maxWidth: .infinity)
            .padding(.vertical, 22)
            .appleCard(padding: 12)
        } else {
            VStack(alignment: .leading, spacing: 8) {
                if model.screenReachable {
                    let shape = RoundedRectangle(cornerRadius: 11, style: .continuous)
                    ZStack {
                        Color(red: 0.08, green: 0.08, blue: 0.09)
                        BrowserBoxScreen(viewer: model.viewer)
                        if case .opening(let control) = link {
                            HStack(spacing: 8) {
                                ProgressView().controlSize(.small)
                                Text(control ? "Taking over…" : (model.state == .running ? "Opening the screen…" : "Starting the box…"))
                                    .font(.callout.weight(.medium))
                            }
                            .padding(.horizontal, 14).padding(.vertical, 9)
                            .background(.ultraThinMaterial, in: Capsule())
                        }
                    }
                    .aspectRatio(1280.0 / 800.0, contentMode: .fit)
                    .frame(maxWidth: .infinity, minHeight: compact ? 168 : 340)
                    .clipShape(shape)
                    .overlay {
                        shape.strokeBorder(
                            link == .controlling ? Color.accentColor : AppColor.outline.opacity(0.6),
                            lineWidth: link == .controlling ? 2 : 1
                        )
                    }
                    .accessibilityLabel("Browser Box screen")
                }
                switch link {
                case .watching:
                    Label(
                        compact ? "Watching live · Double-click screen to expand, or Take over."
                                : "Watching live · Take over when the bot needs you (e.g. a captcha).",
                        systemImage: "eye"
                    )
                        .font(.caption).foregroundStyle(.secondary)
                case .controlling:
                    Label("You have control · Bot waits until you return to watching.", systemImage: "cursorarrow.click.2")
                        .font(.caption.weight(.medium)).foregroundStyle(Color.accentColor)
                case .ended(let why):
                    Label(why ?? "The screen connection ended.", systemImage: "wifi.slash")
                        .font(.caption).foregroundStyle(.secondary)
                case .opening, .idle:
                    EmptyView()
                }
            }
        }
    }

    /// Reads the export into memory only; the file itself stays where the person saved it.
    private func choosePasswordsFile() {
        importProblem = nil
        let panel = NSOpenPanel()
        panel.allowedContentTypes = [.commaSeparatedText, .plainText]
        panel.allowsMultipleSelection = false
        panel.message = "Choose the passwords file you exported from Chrome (Passwords → Settings → Export passwords)."
        panel.prompt = "Choose"
        guard panel.runModal() == .OK, let url = panel.url else { return }
        do {
            let size = (try url.resourceValues(forKeys: [.fileSizeKey]).fileSize) ?? 0
            guard size <= 20 * 1024 * 1024 else { throw ChromePasswordExport.Failure.notChromeExport }
            let rows = try ChromePasswordExport.parse(try Data(contentsOf: url))
            guard !rows.isEmpty else { throw ChromePasswordExport.Failure.noPasswords }
            importing = PasswordImport(file: url, rows: rows)
        } catch {
            importProblem = error.localizedDescription
        }
    }
}

// MARK: Browser Box files

struct BrowserBoxFilesCard: View {
    @ObservedObject var model: BrowserBoxModel
    let compact: Bool
    @State private var expanded: Bool
    @State private var dropTargeted = false

    init(model: BrowserBoxModel, compact: Bool) {
        self.model = model
        self.compact = compact
        _expanded = State(initialValue: !compact)
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            HStack(spacing: 8) {
                Button {
                    withAnimation(.easeInOut(duration: 0.15)) { expanded.toggle() }
                    if expanded { Task { await model.refreshFiles() } }
                } label: {
                    HStack(spacing: 6) {
                        Image(systemName: expanded ? "chevron.down" : "chevron.right")
                            .font(.caption2.weight(.semibold))
                            .foregroundStyle(.secondary)
                        Label("Files", systemImage: "folder")
                            .font(.callout.weight(.medium))
                        if !model.files.isEmpty {
                            Text("\(model.files.count)")
                                .font(.caption2.weight(.semibold))
                                .padding(.horizontal, 6).padding(.vertical, 1)
                                .background(AppColor.raised, in: Capsule())
                        }
                    }
                }
                .buttonStyle(.plain)

                Spacer(minLength: 4)

                Button {
                    chooseFilesToUpload()
                } label: {
                    Label("Upload…", systemImage: "square.and.arrow.up")
                }
                .buttonStyle(.appleSecondary)
                .controlSize(.small)
                .disabled(model.state == nil || model.filesBusy != nil)

                Button {
                    Task { await model.refreshFiles() }
                } label: {
                    Image(systemName: "arrow.clockwise")
                }
                .buttonStyle(.appleGhost)
                .controlSize(.small)
                .disabled(model.filesLoading || model.filesBusy != nil)
                .help("Refresh Browser Box files")
                .accessibilityLabel("Refresh Browser Box files")
            }

            if expanded {
                if let busy = model.filesBusy {
                    HStack(spacing: 6) {
                        ProgressView().controlSize(.small)
                        Text(busy).font(.caption).foregroundStyle(.secondary)
                    }
                } else if model.filesLoading && model.files.isEmpty {
                    HStack(spacing: 6) {
                        ProgressView().controlSize(.small)
                        Text("Loading files…").font(.caption).foregroundStyle(.secondary)
                    }
                } else if model.files.isEmpty {
                    Text("No files yet. Upload files here (or drop them on this box) to use them in Chrome, and Chrome downloads will appear here automatically.")
                        .font(.caption)
                        .foregroundStyle(.secondary)
                        .fixedSize(horizontal: false, vertical: true)
                } else {
                    ScrollView {
                        VStack(spacing: 6) {
                            ForEach(model.files) { file in
                                HStack(spacing: 8) {
                                    Image(systemName: Self.icon(for: file.name))
                                        .foregroundStyle(.secondary)
                                        .frame(width: 16)
                                    VStack(alignment: .leading, spacing: 1) {
                                        Text(file.name)
                                            .font(.callout)
                                            .lineLimit(1)
                                            .truncationMode(.middle)
                                        Text("\(Self.formatBytes(file.size)) · \(file.modifiedAt.formatted(date: .abbreviated, time: .shortened))")
                                            .font(.caption2)
                                            .foregroundStyle(.secondary)
                                    }
                                    Spacer(minLength: 4)
                                    Button {
                                        saveFile(file)
                                    } label: {
                                        Image(systemName: "arrow.down.circle")
                                    }
                                    .buttonStyle(.appleGhost)
                                    .controlSize(.small)
                                    .disabled(model.filesBusy != nil)
                                    .help("Download \(file.name)")
                                    .accessibilityLabel("Download \(file.name)")

                                    Button {
                                        Task { await model.deleteFile(file) }
                                    } label: {
                                        Image(systemName: "trash")
                                    }
                                    .buttonStyle(.appleGhost)
                                    .controlSize(.small)
                                    .disabled(model.filesBusy != nil)
                                    .help("Delete \(file.name)")
                                    .accessibilityLabel("Delete \(file.name)")
                                }
                                .padding(.vertical, 2)
                            }
                        }
                    }
                    .frame(maxHeight: compact ? 180 : 150)
                    Text("Stored in /files (\(Self.formatBytes(model.filesTotalBytes)) of \(Self.formatBytes(model.filesMaxTotalBytes))).")
                        .font(.caption2)
                        .foregroundStyle(.secondary)
                }

                if let notice = model.filesNotice {
                    Text(notice).font(.caption).foregroundStyle(.secondary)
                }
                if let problem = model.filesProblem {
                    Label(problem, systemImage: "exclamationmark.circle.fill")
                        .font(.caption).foregroundStyle(.red)
                }
            }
        }
        .appleCard(padding: 10)
        .overlay {
            if dropTargeted {
                RoundedRectangle(cornerRadius: 11, style: .continuous)
                    .strokeBorder(Color.accentColor, style: StrokeStyle(lineWidth: 2, dash: [6, 4]))
            }
        }
        .onDrop(of: [.fileURL], isTargeted: $dropTargeted) { providers in
            handleDrop(providers)
        }
        .task(id: model.state) {
            guard let state = model.state, state != .off, state != .unavailable, state != .unknownBot else { return }
            await model.refreshFilesIfNeeded()
        }
    }

    private func chooseFilesToUpload() {
        let panel = NSOpenPanel()
        panel.canChooseFiles = true
        panel.canChooseDirectories = false
        panel.allowsMultipleSelection = true
        panel.message = "Choose files to store in this Browser Box (/files)."
        panel.prompt = "Upload"
        guard panel.runModal() == .OK else { return }
        let urls = panel.urls
        expanded = true
        Task { await model.uploadFiles(urls) }
    }

    private func saveFile(_ file: HerdrClient.BrowserBoxFile) {
        let panel = NSSavePanel()
        panel.nameFieldStringValue = file.name
        panel.prompt = "Save"
        guard panel.runModal() == .OK, let destination = panel.url else { return }
        Task { await model.downloadFile(file, to: destination) }
    }

    private func handleDrop(_ providers: [NSItemProvider]) -> Bool {
        let matching = providers.filter { $0.hasItemConformingToTypeIdentifier(UTType.fileURL.identifier) }
        guard !matching.isEmpty else { return false }
        expanded = true
        Task {
            var urls: [URL] = []
            for provider in matching {
                if let url = await Self.loadFileURL(from: provider) {
                    urls.append(url)
                }
            }
            if !urls.isEmpty {
                await model.uploadFiles(urls)
            }
        }
        return true
    }

    private static func loadFileURL(from provider: NSItemProvider) async -> URL? {
        await withCheckedContinuation { continuation in
            provider.loadItem(forTypeIdentifier: UTType.fileURL.identifier, options: nil) { item, _ in
                if let data = item as? Data, let url = URL(dataRepresentation: data, relativeTo: nil) {
                    continuation.resume(returning: url)
                } else if let url = item as? URL {
                    continuation.resume(returning: url)
                } else {
                    continuation.resume(returning: nil)
                }
            }
        }
    }

    private static func formatBytes(_ bytes: Int64) -> String {
        ByteCountFormatter.string(fromByteCount: bytes, countStyle: .file)
    }

    private static func icon(for name: String) -> String {
        switch URL(fileURLWithPath: name).pathExtension.lowercased() {
        case "pdf": return "doc.richtext"
        case "png", "jpg", "jpeg", "gif", "webp", "heic", "svg": return "photo"
        case "csv", "xls", "xlsx": return "tablecells"
        case "zip", "gz", "tar", "tgz": return "doc.zipper"
        case "txt", "md", "json", "xml", "log": return "doc.text"
        default: return "doc"
        }
    }
}

// MARK: Passwords from a Chrome export

/// The parsed export while the sheet is open; dropped with the sheet.
final class PasswordImport: Identifiable {
    let id = UUID()
    let file: URL
    let rows: [ChromePasswordExport.Row]
    let sites: [ChromePasswordExport.Site]
    init(file: URL, rows: [ChromePasswordExport.Row]) {
        self.file = file; self.rows = rows; sites = ChromePasswordExport.sites(rows)
    }
}

struct PasswordImportSheet: View {
    let job: PasswordImport
    let botName: String
    @ObservedObject var model: BrowserBoxModel
    let close: () -> Void
    @State private var ticked: Set<String> = []
    @State private var search = ""
    @State private var confirming = false
    @State private var running = false
    @State private var imported: Int?
    @State private var failure: String?
    @State private var trashed = false

    private var shown: [ChromePasswordExport.Site] {
        let query = search.trimmingCharacters(in: .whitespaces).lowercased()
        return query.isEmpty ? job.sites : job.sites.filter { $0.searchText.contains(query) }
    }
    private var chosenRows: [ChromePasswordExport.Row] { ChromePasswordExport.sendable(ChromePasswordExport.rows(job.rows, inSites: ticked)) }

    var body: some View {
        VStack(alignment: .leading, spacing: 12) {
            Text("Import passwords into \(botName)’s browser").font(.headline)
            if let imported { done(imported) } else { picker }
        }
        .padding(18)
        .frame(width: 520, height: 520)
    }

    @ViewBuilder private var picker: some View {
        Label("The bot will be signed in to these sites and can read what its browser shows. The box stops while the passwords are written.",
              systemImage: "exclamationmark.triangle")
            .font(.callout).fixedSize(horizontal: false, vertical: true)
        HStack {
            TextField("Search sites", text: $search).textFieldStyle(.roundedBorder)
            Button("Select shown") { ticked.formUnion(shown.map(\.host)) }.buttonStyle(.appleSecondary).disabled(running)
            Button("None") { ticked = [] }.buttonStyle(.appleSecondary).disabled(running)
        }.controlSize(.small)
        List(shown) { site in
            Toggle(isOn: Binding(get: { ticked.contains(site.host) }, set: { on in if on { ticked.insert(site.host) } else { ticked.remove(site.host) } })) {
                VStack(alignment: .leading, spacing: 1) {
                    Text(site.host)
                    Text(site.usernames.joined(separator: ", ")).font(.caption).foregroundStyle(.secondary).lineLimit(1)
                }
            }.disabled(running)
        }
        .listStyle(.bordered)
        if let failure { Text(failure).font(.caption).foregroundStyle(.red) }
        HStack {
            if running {
                ProgressView().controlSize(.small)
                Text("Writing passwords into the box… This can take a few minutes.").font(.caption).foregroundStyle(.secondary)
            }
            Spacer()
            Button("Cancel", role: .cancel) { close() }.buttonStyle(.appleSecondary).keyboardShortcut(.cancelAction).disabled(running)
            Button("Import \(ticked.count) \(ticked.count == 1 ? "site" : "sites")…") { confirming = true }
                .buttonStyle(.appleProminent)
                .keyboardShortcut(.defaultAction).disabled(ticked.isEmpty || running || chosenRows.isEmpty)
        }
        .confirmationDialog("Import passwords for \(ticked.count) \(ticked.count == 1 ? "site" : "sites")?", isPresented: $confirming) {
            Button("Import") { send() }
            Button("Cancel", role: .cancel) {}
        } message: {
            Text("The bot will be signed in to these sites and can read what its browser shows. The box stops while the passwords are written.")
        }
    }

    private func done(_ count: Int) -> some View {
        VStack(alignment: .leading, spacing: 12) {
            Text("Imported \(count) \(count == 1 ? "password" : "passwords").").font(.title3)
            Text("Delete the exported CSV file now — it holds your passwords in plain text.").fixedSize(horizontal: false, vertical: true)
            if trashed { Text("Moved to the Trash. Empty the Trash to delete it for good.").font(.caption).foregroundStyle(.secondary) }
            if let failure { Text(failure).font(.caption).foregroundStyle(.red) }
            Spacer()
            HStack {
                Spacer()
                Button("Move CSV to Trash") {
                    do { try FileManager.default.trashItem(at: job.file, resultingItemURL: nil); trashed = true; failure = nil }
                    catch { failure = "Could not move the file to the Trash. Delete it in Finder." }
                }.buttonStyle(.appleSecondary).disabled(trashed)
                Button("Done") { close() }.buttonStyle(.appleProminent).keyboardShortcut(.defaultAction)
            }
        }
    }

    private func send() {
        let rows = chosenRows
        running = true; failure = nil
        Task {
            defer { running = false }
            do { imported = try await model.importPasswords(rows) }
            catch { failure = error.localizedDescription }
        }
    }
}
