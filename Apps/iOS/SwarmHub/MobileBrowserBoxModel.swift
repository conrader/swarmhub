import CoreGraphics
import Foundation
import Observation
import SwiftUI
import SwarmHubCore
import UIKit

/// iOS Browser Box Watch & Take Over session controller mirroring macOS `BrowserBoxModel`.
/// Supports native hardware-decoded H.264 (`AVSampleBufferDisplayLayer`) with automatic VNC (`WKWebView`) fallback,
/// explicit HTTP 409 Conflict handling (another device holds control), bot take-back notices, and clean
/// background/foreground lifecycle transitions (resuming as Watching, never silently re-taking control).
@Observable @MainActor final class MobileBrowserBoxModel {
    enum Link: Equatable, Sendable {
        case idle
        case opening(control: Bool)
        case watching
        case controlling
        case conflict(String)
        case ended(String?)
    }

    enum Transport: Equatable, Sendable {
        case h264
        case vnc
    }

    struct VNCConnection: Equatable, Sendable {
        let path: String
        let control: Bool
        let baseURL: URL
        let attemptID: String
    }

    static let maxClipboardCharacters = 512_000
    static let defaultConflictMessage = BrowserBoxH264Client.conflictMessage

    let botID: String
    let botName: String
    let api: WorkspaceAPI

    private(set) var state: BrowserBoxState?
    private(set) var link: Link = .idle
    private(set) var transport: Transport = .h264
    private(set) var busy: String?
    var problem: String?
    private(set) var note: String?
    private(set) var chromeMode = false
    private(set) var waitingForPerson: BrowserBoxWaitingForPerson?
    private(set) var videoSize = CGSize(width: 1280, height: 800)
    private(set) var screenReachable: Bool
    private(set) var serverSupportsH264 = false
    private(set) var h264Fallback = BrowserBoxH264Fallback()
    private(set) var consecutiveDecodeFailures = 0
    private(set) var pendingVNCConnection: VNCConnection?

    var rightClickMode = false
    var keyboardVisible = false
    var zoomFitTrigger = 0

    /// H.264 gave up a moment ago (or for good), so the next open uses VNC.
    var h264FallbackTriggered: Bool { h264Fallback.isActive() }
    var shouldUseH264: Bool { serverSupportsH264 && !h264FallbackTriggered }
    var isControlling: Bool { link == .controlling }
    var isWatching: Bool { link == .watching }

    @ObservationIgnored var pollInterval: Duration = .seconds(3)
    /// How long a VNC screen may take, the page's load and the handshake included. A socket that opened and then went
    /// quiet reports nothing, so without this the screen says "Connecting" until the person does something.
    @ObservationIgnored var vncOpenTimeout: Duration = .seconds(20)
    @ObservationIgnored private var vncOpenTimer: Task<Void, Never>?
    @ObservationIgnored var reachable: (URL) -> Bool = BrowserBoxURL.screenReachable
    @ObservationIgnored var makeH264Client: () -> BrowserBoxH264Client = { BrowserBoxH264Client() }
    @ObservationIgnored var readPasteboard: () -> String? = { UIPasteboard.general.string }
    @ObservationIgnored var writePasteboard: (String) -> Void = { UIPasteboard.general.string = $0 }

    /// Set by `MobileBrowserBoxNativeView` (or tests) to receive decoded H.264 `CMSampleBuffer`s directly.
    @ObservationIgnored var rendererBridge: BrowserBoxRendererBridge?
    /// Invoked by `MobileBrowserBoxWebView` (or tests) to execute VNC transport operations.
    @ObservationIgnored var onVNCConnect: ((VNCConnection) -> Void)?
    @ObservationIgnored var onVNCDisconnect: (() -> Void)?
    @ObservationIgnored var onVNCPasteAndTrigger: ((String) -> Void)?
    @ObservationIgnored var onVNCSendCtrlShortcut: ((String) -> Void)?

    @ObservationIgnored private(set) var h264Client: BrowserBoxH264Client?
    @ObservationIgnored private(set) var openRequest: UUID?
    @ObservationIgnored private var h264SessionID: UInt64 = 0
    @ObservationIgnored private var h264SessionActive = false
    @ObservationIgnored private var activeVNCAttemptID: String?
    @ObservationIgnored private var canResume = false
    @ObservationIgnored private var currentControl = false
    @ObservationIgnored private var watchedOnce = false
    @ObservationIgnored private var retired = false
    @ObservationIgnored private(set) var resumeWatchingOnForeground = false
    @ObservationIgnored private var isInBackground = false
    @ObservationIgnored private var scrollAccumX: CGFloat = 0
    @ObservationIgnored private var scrollAccumY: CGFloat = 0
    @ObservationIgnored private var lastSyncedClipboardText: String?

    init(
        botID: String,
        botName: String,
        api: WorkspaceAPI,
        initialWaitingForPerson: BrowserBoxWaitingForPerson? = nil
    ) {
        self.botID = botID
        self.botName = botName
        self.api = api
        self.waitingForPerson = initialWaitingForPerson
        self.screenReachable = BrowserBoxURL.screenReachable(api.base)
    }

    // MARK: - Polling & Lifecycle

    func follow() async {
        while !Task.isCancelled && !retired {
            if !isInBackground {
                await poll()
            }
            try? await Task.sleep(for: pollInterval)
        }
    }

    func poll() async {
        guard !retired, !isInBackground else { return }
        screenReachable = reachable(api.base)
        do {
            async let statusRead = api.browserBoxStatus(botID: botID)
            async let serverRead = try? api.browserBoxServerStatus()
            async let chromeRead = try? api.browserBoxChromeMode()

            let status = try await statusRead
            let serverStatus = await serverRead
            let isChromeMode = (await chromeRead) ?? false
            guard !retired, !Task.isCancelled, !isInBackground, busy == nil else { return }

            canResume = status.canResume
            serverSupportsH264 = status.supportsH264
            chromeMode = isChromeMode || serverStatus?.mode == "chrome"
            if let serverStatus {
                if serverStatus.bot == nil || serverStatus.bot?.lowercased() == botID.lowercased() {
                    waitingForPerson = serverStatus.waitingForPerson
                } else {
                    waitingForPerson = nil
                }
            }

            let next = status.state
            state = next
            problem = nil

            if let said = status.note, said != note {
                note = said
                if case .ended = link {
                    watchedOnce = false
                    disconnectTransport(resetLink: true)
                }
            }

            if chromeMode {
                if link != .idle {
                    disconnect()
                }
                return
            }

            if case .ended = link, next == .running, screenReachable {
                disconnectTransport(resetLink: true)
                watchedOnce = false
            }

            if next == .running, !watchedOnce, link == .idle, screenReachable {
                await open(control: false)
            } else if next != .running, next != .starting,
                      link == .watching || link == .controlling {
                disconnect()
            }
        } catch {
            guard !retired else { return }
            problem = error.localizedDescription
        }
    }

    /// Opens the stream in Watching (`control == false`) or Take Over (`control == true`) mode.
    func open(control: Bool) async {
        await open(control: control, forceVNC: false)
    }

    private func open(control: Bool, forceVNC: Bool) async {
        guard !retired, busy == nil, !isInBackground else { return }

        // If transitioning from control -> watch, close the control transport first so the server releases control.
        if !control, link == .controlling || link == .opening(control: true) {
            disconnectTransport(resetLink: false)
        }

        watchedOnce = true
        problem = nil
        if control {
            note = nil
        } else {
            rightClickMode = false
            keyboardVisible = false
        }

        let useH264 = !forceVNC && shouldUseH264
        let requestID = beginOpening(control: control, transport: useH264 ? .h264 : .vnc)

        do {
            guard reachable(api.base) else {
                link = .ended("The screen requires an HTTPS (Tailscale) or localhost connection.")
                return
            }

            let path = try await api.browserBoxTicket(
                botID: botID,
                control: control,
                existingOnly: canResume && state == .running,
                protocol: useH264 ? "h264" : nil
            )
            guard openRequest == requestID, !retired, !isInBackground else { return }

            if useH264 {
                connectH264(path: path, control: control, requestID: requestID)
            } else {
                connectVNC(path: path, control: control)
            }
        } catch WorkspaceAPI.Failure.http(409, let reason) {
            guard openRequest == requestID, !retired else { return }
            handleConflict(reason)
            return
        } catch WorkspaceAPI.Failure.http(let statusCode, _)
            where useH264 && [400, 415, 422, 501].contains(statusCode) {
            guard openRequest == requestID, !retired else { return }
            h264Fallback.turnOff()
            await open(control: control, forceVNC: true)
            return
        } catch {
            guard openRequest == requestID, !retired else { return }
            link = .ended(error.localizedDescription)
        }

        if let next = try? await api.browserBoxStatus(botID: botID), openRequest == requestID, !retired {
            state = next.state
            canResume = next.canResume
            serverSupportsH264 = next.supportsH264
            if let said = next.note, !said.isEmpty {
                note = said
            }
        }
    }

    /// Only the state: while a ticket is on its way the box goes from starting to running.
    func refreshWhileOpening() async {
        guard case .opening = link, let next = try? await api.browserBoxStatus(botID: botID) else { return }
        guard case .opening = link, !retired else { return }
        state = next.state
    }

    /// Hands back control by closing the control WebSocket immediately, then reopening a Watch stream.
    func handBack() async {
        rightClickMode = false
        keyboardVisible = false
        disconnectTransport(resetLink: false)
        await open(control: false)
    }

    /// Stops the running Browser Box container on the server.
    func stop() async {
        guard !retired, busy == nil else { return }
        watchedOnce = true
        rightClickMode = false
        keyboardVisible = false
        disconnect()
        busy = "Stopping…"
        defer { busy = nil }
        do {
            state = try await api.stopBrowserBox(botID: botID)
            problem = nil
        } catch {
            problem = error.localizedDescription
        }
    }

    /// Reconnects the current stream (preserving Watch mode; resets conflict/error state).
    func reconnect() async {
        disconnect()
        watchedOnce = false
        await open(control: false)
    }

    func disconnect() {
        openRequest = nil
        rightClickMode = false
        keyboardVisible = false
        disconnectTransport(resetLink: true)
    }

    func close() {
        retired = true
        resumeWatchingOnForeground = false
        disconnect()
    }

    /// Disconnects when entering `.background` (releasing any active Take Over) and resumes as Watching
    /// on `.active` without ever silently re-taking control.
    func handleScenePhase(_ phase: ScenePhase) {
        switch phase {
        case .background:
            isInBackground = true
            let wasLive: Bool
            switch link {
            case .watching, .controlling, .opening:
                wasLive = true
            case .idle, .conflict, .ended:
                wasLive = false
            }
            resumeWatchingOnForeground = wasLive || resumeWatchingOnForeground
            disconnect()
        case .active:
            let shouldResume = isInBackground && resumeWatchingOnForeground
            isInBackground = false
            if shouldResume && !retired {
                resumeWatchingOnForeground = false
                watchedOnce = false
                Task { @MainActor [weak self] in
                    guard let self, !self.retired, !self.isInBackground else { return }
                    await self.open(control: false)
                }
            }
        case .inactive:
            break
        @unknown default:
            break
        }
    }

    // MARK: - Transport Management

    private func beginOpening(control: Bool, transport nextTransport: Transport) -> UUID {
        let requestID = UUID()
        openRequest = requestID
        currentControl = control
        disconnectTransport(resetLink: false)
        transport = nextTransport
        link = .opening(control: control)
        return requestID
    }

    private func disconnectTransport(resetLink: Bool) {
        h264SessionID &+= 1
        h264SessionActive = false
        h264Client?.disconnect()
        rendererBridge?.flush(removeImage: false, resetFailureTracking: true)
        activeVNCAttemptID = nil
        pendingVNCConnection = nil
        vncOpenTimer?.cancel()
        vncOpenTimer = nil
        onVNCDisconnect?()
        scrollAccumX = 0
        scrollAccumY = 0
        if resetLink {
            link = .idle
        }
    }

    private func connectH264(path: String, control: Bool, requestID: UUID) {
        h264SessionID &+= 1
        let sessionID = h264SessionID
        h264SessionActive = true
        transport = .h264
        consecutiveDecodeFailures = 0

        let client: BrowserBoxH264Client
        if let existing = h264Client {
            client = existing
        } else {
            client = makeH264Client()
            h264Client = client
        }

        rendererBridge?.flush(removeImage: false, resetFailureTracking: true)
        let bridge = rendererBridge

        client.onSampleBuffer = { [weak self] sample in
            guard let bridge else { return true }
            let result = bridge.enqueue(sample)
            switch result {
            case .enqueued(let recovered):
                if recovered {
                    Task { @MainActor [weak self] in
                        self?.handleNativeRecovery(sessionID: sessionID)
                    }
                }
                return true
            case .droppedAwaitingKeyframe:
                return false
            case .needsKeyframe:
                Task { @MainActor [weak self] in
                    self?.handleNativeDecodeIssue(isFailure: false, sessionID: sessionID)
                }
                return false
            case .decodeFailed:
                Task { @MainActor [weak self] in
                    self?.handleNativeDecodeIssue(isFailure: true, sessionID: sessionID)
                }
                return false
            }
        }

        client.onMeta = { [weak self] meta in
            guard let self, self.h264SessionActive, self.h264SessionID == sessionID, self.transport == .h264 else { return }
            if meta.width > 0, meta.height > 0 {
                self.videoSize = CGSize(width: meta.width, height: meta.height)
            }
        }

        client.onFirstFrame = { [weak self] effectiveControl, width, height in
            guard let self, self.h264SessionActive, self.h264SessionID == sessionID, self.transport == .h264 else { return }
            self.consecutiveDecodeFailures = 0
            self.currentControl = effectiveControl
            if width > 0, height > 0 {
                self.videoSize = CGSize(width: width, height: height)
            }
            self.link = effectiveControl ? .controlling : .watching
            self.h264Fallback.pictureArrived()
            if effectiveControl {
                self.syncClipboardToRemote()
            }
        }

        client.onClipboard = { [weak self] text in
            guard let self, self.h264SessionActive, self.h264SessionID == sessionID, self.transport == .h264 else { return }
            self.handleRemoteClipboard(text)
        }

        client.onConflict = { [weak self] detail in
            guard let self, self.h264SessionActive, self.h264SessionID == sessionID, self.transport == .h264 else { return }
            self.h264SessionActive = false
            self.handleConflict(detail)
        }

        client.onFallbackRequired = { [weak self] reason in
            guard let self, self.h264SessionActive, self.h264SessionID == sessionID, self.transport == .h264 else { return }
            self.handleH264Fallback(control: control, reason: reason)
        }

        client.onDisconnect = { [weak self] detail in
            guard let self, self.h264SessionActive, self.h264SessionID == sessionID, self.transport == .h264 else { return }
            self.h264SessionActive = false
            self.rightClickMode = false
            self.keyboardVisible = false
            if self.link != .idle {
                self.link = .ended(detail)
            }
        }

        client.connect(path: path, control: control, connection: api.base, paused: false)
    }

    private func connectVNC(path: String, control: Bool) {
        let attemptID = UUID().uuidString
        activeVNCAttemptID = attemptID
        transport = .vnc
        let connection = VNCConnection(path: path, control: control, baseURL: api.base, attemptID: attemptID)
        pendingVNCConnection = connection
        onVNCConnect?(connection)
        vncOpenTimer?.cancel()
        let limit = vncOpenTimeout
        vncOpenTimer = Task { @MainActor [weak self] in
            try? await Task.sleep(for: limit)
            guard !Task.isCancelled, let self, self.activeVNCAttemptID == attemptID, case .opening = self.link else { return }
            // The next poll opens it again.
            self.disconnectTransport(resetLink: false)
            self.link = .ended("The screen did not answer in time.")
        }
    }

    private func handleConflict(_ detail: String?) {
        h264SessionID &+= 1
        h264SessionActive = false
        h264Client?.disconnect()
        rightClickMode = false
        keyboardVisible = false
        let message = (detail?.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty == false)
            ? detail!
            : Self.defaultConflictMessage
        link = .conflict(message)
    }

    private func handleH264Fallback(control: Bool, reason: String, decoderFailed: Bool = false) {
        guard !retired, transport == .h264 else { return }
        h264SessionID &+= 1
        h264SessionActive = false
        h264Client?.disconnect()
        rendererBridge?.flush(removeImage: true, resetFailureTracking: true)
        if decoderFailed { h264Fallback.turnOff() } else { h264Fallback.gaveUp() }
        transport = .vnc
        if busy != nil || isInBackground {
            link = .ended(reason)
            return
        }
        link = .opening(control: control)
        Task { @MainActor [weak self] in
            guard let self, !self.retired, !self.isInBackground else { return }
            await self.open(control: control, forceVNC: true)
        }
    }

    func handleNativeDecodeIssue(isFailure: Bool, sessionID: UInt64? = nil) {
        let targetSession = sessionID ?? h264SessionID
        guard h264SessionActive, h264SessionID == targetSession, transport == .h264, link != .idle else { return }
        if isFailure {
            consecutiveDecodeFailures += 1
            if case .opening = link {
                handleH264Fallback(control: currentControl, reason: "Hardware H.264 decoder failed.", decoderFailed: true)
                return
            }
            if consecutiveDecodeFailures >= 3 {
                handleH264Fallback(control: currentControl, reason: "Repeated H.264 decode failures.", decoderFailed: true)
                return
            }
        }
        rendererBridge?.flush(removeImage: false)
        h264Client?.requestRecoveryKeyframe()
    }

    private func handleNativeRecovery(sessionID: UInt64) {
        guard h264SessionActive, h264SessionID == sessionID, transport == .h264 else { return }
        consecutiveDecodeFailures = 0
    }

    func handleVNCEvent(_ message: [String: Any]) {
        guard transport == .vnc, let event = message["event"] as? String else { return }
        if let attempt = message["attempt"] as? String {
            guard attempt == activeVNCAttemptID else { return }
            if event == "disconnect" || event == "error" {
                activeVNCAttemptID = nil
            }
        }
        switch event {
        case "connect":
            let controlling = (message["control"] as? Bool) == true
            currentControl = controlling
            link = controlling ? .controlling : .watching
        case "clipboard":
            if let text = message["text"] as? String {
                handleRemoteClipboard(text)
            }
        case "disconnect":
            rightClickMode = false
            keyboardVisible = false
            if link != .idle {
                link = .ended(nil)
            }
        case "error":
            rightClickMode = false
            keyboardVisible = false
            if link != .idle {
                link = .ended(message["detail"] as? String)
            }
        default:
            break
        }
    }

    // MARK: - Pointer, Scroll, Keyboard & Clipboard Input

    func sendPointer(x: UInt16, y: UInt16, buttonMask: UInt8) {
        guard transport == .h264, link == .controlling else { return }
        h264Client?.sendPointer(x: x, y: y, buttonMask: buttonMask)
    }

    func sendClick(x: UInt16, y: UInt16, rightClick: Bool) {
        guard transport == .h264, link == .controlling else { return }
        let mask = rightClick ? BrowserBoxH264Wire.PointerButton.right : BrowserBoxH264Wire.PointerButton.left
        h264Client?.sendPointer(x: x, y: y, buttonMask: mask)
        h264Client?.sendPointer(x: x, y: y, buttonMask: 0)
    }

    func sendScroll(deltaX: CGFloat, deltaY: CGFloat, at point: (x: UInt16, y: UInt16)) {
        guard transport == .h264, link == .controlling else { return }
        let threshold: CGFloat = 18.0
        let maxNotches = 5
        var pulses: [UInt8] = []

        scrollAccumY += deltaY
        let stepsY = min(maxNotches, Int(abs(scrollAccumY) / threshold))
        if stepsY > 0 {
            let bit = scrollAccumY > 0
                ? BrowserBoxH264Wire.PointerButton.wheelUp
                : BrowserBoxH264Wire.PointerButton.wheelDown
            pulses.append(contentsOf: repeatElement(bit, count: stepsY))
            scrollAccumY -= CGFloat(stepsY) * threshold * (scrollAccumY > 0 ? 1 : -1)
        }

        scrollAccumX += deltaX
        let stepsX = min(maxNotches, Int(abs(scrollAccumX) / threshold))
        if stepsX > 0 {
            let bit = scrollAccumX > 0
                ? BrowserBoxH264Wire.PointerButton.wheelLeft
                : BrowserBoxH264Wire.PointerButton.wheelRight
            pulses.append(contentsOf: repeatElement(bit, count: stepsX))
            scrollAccumX -= CGFloat(stepsX) * threshold * (scrollAccumX > 0 ? 1 : -1)
        }

        for bit in pulses {
            h264Client?.sendPointer(x: point.x, y: point.y, buttonMask: bit)
            h264Client?.sendPointer(x: point.x, y: point.y, buttonMask: 0)
        }
    }

    func resetScrollAccumulator() {
        scrollAccumX = 0
        scrollAccumY = 0
    }

    func sendKey(down: Bool, keysym: UInt32) {
        guard transport == .h264, link == .controlling else { return }
        h264Client?.sendKey(down: down, keysym: keysym)
    }

    func sendKeyTap(keysym: UInt32) {
        guard transport == .h264, link == .controlling else { return }
        h264Client?.sendKey(down: true, keysym: keysym)
        h264Client?.sendKey(down: false, keysym: keysym)
    }

    func sendText(_ text: String) {
        guard link == .controlling else { return }
        if transport == .h264 {
            for scalar in text.unicodeScalars {
                if let sym = X11Keysym.keysym(forScalar: scalar) {
                    h264Client?.sendKey(down: true, keysym: sym)
                    h264Client?.sendKey(down: false, keysym: sym)
                }
            }
        }
    }

    func pasteFromClipboard() {
        guard link == .controlling else { return }
        let raw = readPasteboard()
        let capped = raw.flatMap { $0.isEmpty ? nil : Self.capClipboard($0) }
        if let capped {
            lastSyncedClipboardText = capped
        }
        switch transport {
        case .h264:
            if let capped {
                h264Client?.sendClipboard(capped)
            }
            sendCtrlShortcut("v")
        case .vnc:
            if let capped {
                onVNCPasteAndTrigger?(capped)
            } else {
                onVNCSendCtrlShortcut?("v")
            }
        }
    }

    func sendCtrlShortcut(_ letter: String) {
        guard link == .controlling else { return }
        switch transport {
        case .h264:
            guard let keysym = X11Keysym.ctrlShortcutKeysym(forLetter: letter) else { return }
            h264Client?.sendKey(down: true, keysym: X11Keysym.controlLeft)
            h264Client?.sendKey(down: true, keysym: keysym)
            h264Client?.sendKey(down: false, keysym: keysym)
            h264Client?.sendKey(down: false, keysym: X11Keysym.controlLeft)
        case .vnc:
            onVNCSendCtrlShortcut?(letter)
        }
    }

    func requestFitToScreen() {
        zoomFitTrigger &+= 1
    }

    private func syncClipboardToRemote() {
        guard transport == .h264, link == .controlling, let raw = readPasteboard(), !raw.isEmpty else { return }
        let capped = Self.capClipboard(raw)
        lastSyncedClipboardText = capped
        h264Client?.sendClipboard(capped)
    }

    private func handleRemoteClipboard(_ raw: String) {
        guard link == .controlling, !raw.isEmpty else { return }
        let capped = Self.capClipboard(raw)
        guard capped != lastSyncedClipboardText else { return }
        lastSyncedClipboardText = capped
        writePasteboard(capped)
    }

    private static func capClipboard(_ text: String) -> String {
        text.count > maxClipboardCharacters ? String(text.prefix(maxClipboardCharacters)) : text
    }
}
