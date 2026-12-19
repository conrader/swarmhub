import AppKit
@preconcurrency import AVFoundation
import CoreMedia
import os
import QuartzCore

// MARK: - Coordinate Mapping

/// Pure, unit-testable coordinate mapper from AppKit view points to remote desktop pixels
/// inside an aspect-fit (`AVLayerVideoGravity.resizeAspect`) video rect.
enum VideoCoordinateMapper {
    /// Computes the aspect-fit rectangle of `videoSize` centered inside `viewSize`.
    static func aspectFitRect(viewSize: CGSize, videoSize: CGSize) -> CGRect {
        guard viewSize.width > 0, viewSize.height > 0,
              videoSize.width > 0, videoSize.height > 0 else {
            return .zero
        }
        let scale = min(viewSize.width / videoSize.width, viewSize.height / videoSize.height)
        let width = videoSize.width * scale
        let height = videoSize.height * scale
        let x = (viewSize.width - width) * 0.5
        let y = (viewSize.height - height) * 0.5
        return CGRect(x: x, y: y, width: width, height: height)
    }

    /// Maps a point in view coordinates (points, independent of Retina backing scale)
    /// into clamped top-left remote pixel coordinates `(0..<videoWidth, 0..<videoHeight)`.
    ///
    /// - Parameters:
    ///   - point: Point in the view's logical coordinate space (`bounds`).
    ///   - viewSize: View bounds size in points.
    ///   - videoSize: Remote video dimensions in pixels (e.g. `1280×800`).
    ///   - isFlipped: `false` for standard AppKit bottom-left origin; `true` for top-left origin.
    static func mapPoint(
        _ point: CGPoint,
        viewSize: CGSize,
        videoSize: CGSize,
        isFlipped: Bool = false
    ) -> (x: UInt16, y: UInt16)? {
        let fit = aspectFitRect(viewSize: viewSize, videoSize: videoSize)
        guard fit.width > 0, fit.height > 0 else { return nil }

        let nx = min(1.0, max(0.0, (point.x - fit.minX) / fit.width))
        let rawNY = isFlipped
            ? (point.y - fit.minY) / fit.height
            : (fit.maxY - point.y) / fit.height
        let ny = min(1.0, max(0.0, rawNY))

        let maxX = max(0, Int(videoSize.width) - 1)
        let maxY = max(0, Int(videoSize.height) - 1)
        let px = min(maxX, max(0, Int((nx * Double(videoSize.width)).rounded(.down))))
        let py = min(maxY, max(0, Int((ny * Double(videoSize.height)).rounded(.down))))

        return (UInt16(clamping: px), UInt16(clamping: py))
    }
}

// MARK: - Native VideoToolbox Display View

/// Minimal abstraction over `AVSampleBufferVideoRenderer` so `RendererBridge` and
/// `BrowserBoxNativeView` can be tested deterministically without real VideoToolbox side effects.
protocol BrowserBoxVideoRenderer: AnyObject {
    var status: AVQueuedSampleBufferRenderingStatus { get }
    var requiresFlushToResumeDecoding: Bool { get }
    var isReadyForMoreMediaData: Bool { get }
    func enqueue(_ sampleBuffer: CMSampleBuffer)
    func flush()
    func flushRemovingDisplayedImage()
}

extension AVSampleBufferVideoRenderer: BrowserBoxVideoRenderer {
    func flushRemovingDisplayedImage() {
        flush(removingDisplayedImage: true, completionHandler: nil)
    }
}

/// Native macOS hardware-decoded H.264 viewer hosting an `AVSampleBufferDisplayLayer` (VideoToolbox).
/// Preserves all `BrowserBoxWebView` interaction semantics (first-mouse clicks, no window drag,
/// Cmd+C/V/X/A bridge, clipboard sync on focus, double-click expand in watch mode, click ripples,
/// and seamless reparenting across Desktop tab, expanded overlay, and floating window).
final class BrowserBoxNativeView: NSView, NSUserInterfaceValidations {
    static let backgroundCGColor = CGColor(
        colorSpace: CGColorSpace(name: CGColorSpace.sRGB) ?? CGColorSpaceCreateDeviceRGB(),
        components: [20.0 / 255.0, 20.0 / 255.0, 22.0 / 255.0, 1.0]
    )!

    private static let leftRippleStroke = CGColor(srgbRed: 56.0 / 255.0, green: 189.0 / 255.0, blue: 248.0 / 255.0, alpha: 1.0)
    private static let leftRippleFill = CGColor(srgbRed: 56.0 / 255.0, green: 189.0 / 255.0, blue: 248.0 / 255.0, alpha: 0.22)
    private static let rightRippleStroke = CGColor(srgbRed: 245.0 / 255.0, green: 158.0 / 255.0, blue: 11.0 / 255.0, alpha: 1.0)
    private static let rightRippleFill = CGColor(srgbRed: 245.0 / 255.0, green: 158.0 / 255.0, blue: 11.0 / 255.0, alpha: 0.22)

    enum EnqueueResult: Equatable, Sendable {
        case enqueued(recovered: Bool)
        case needsKeyframe
        case droppedAwaitingKeyframe
        case decodeFailed
    }

    /// Thread-safe bridge allowing the H.264 receive loop to enqueue `CMSampleBuffer`s straight
    /// into `AVSampleBufferVideoRenderer` without hopping to the main thread per frame.
    final class RendererBridge: @unchecked Sendable {
        private struct State {
            var awaitingKeyframe = false
            var enqueuedCount: UInt64 = 0
            var lastReportedFailureEnqueuedCount: UInt64?
        }

        private let renderer: any BrowserBoxVideoRenderer
        private let stateLock = OSAllocatedUnfairLock(initialState: State())

        init(renderer: any BrowserBoxVideoRenderer) {
            self.renderer = renderer
        }

        var isAwaitingKeyframe: Bool {
            stateLock.withLock { $0.awaitingKeyframe }
        }

        func enqueue(_ sample: BrowserBoxH264Sample) -> EnqueueResult {
            stateLock.withLock { state in
                if renderer.status == .failed {
                    renderer.flush()
                    state.awaitingKeyframe = true
                    let isNewFailure = state.lastReportedFailureEnqueuedCount != state.enqueuedCount
                    state.lastReportedFailureEnqueuedCount = state.enqueuedCount
                    if isNewFailure {
                        return .decodeFailed
                    }
                    if !sample.isKeyframe {
                        return .droppedAwaitingKeyframe
                    }
                } else if renderer.requiresFlushToResumeDecoding {
                    renderer.flush()
                    state.awaitingKeyframe = true
                    if !sample.isKeyframe {
                        return .needsKeyframe
                    }
                }

                let wasAwaitingKeyframe = state.awaitingKeyframe
                if state.awaitingKeyframe {
                    if !sample.isKeyframe {
                        return .droppedAwaitingKeyframe
                    }
                    state.awaitingKeyframe = false
                }

                guard renderer.isReadyForMoreMediaData else {
                    state.awaitingKeyframe = true
                    return .needsKeyframe
                }

                state.enqueuedCount &+= 1
                renderer.enqueue(sample.sampleBuffer)
                if renderer.status == .failed {
                    renderer.flush()
                    state.awaitingKeyframe = true
                    state.lastReportedFailureEnqueuedCount = state.enqueuedCount
                    return .decodeFailed
                }
                return .enqueued(recovered: wasAwaitingKeyframe)
            }
        }

        /// Flushes the renderer after `didFailToDecodeNotification` and returns `true` only if a failure
        /// has not already been reported for the most recently enqueued frame.
        func recordFailureNotification() -> Bool {
            stateLock.withLock { state in
                renderer.flush()
                state.awaitingKeyframe = true
                guard state.lastReportedFailureEnqueuedCount != state.enqueuedCount else {
                    return false
                }
                state.lastReportedFailureEnqueuedCount = state.enqueuedCount
                return true
            }
        }

        func flush(removeImage: Bool, resetFailureTracking: Bool = false) {
            stateLock.withLock { state in
                if removeImage {
                    renderer.flushRemovingDisplayedImage()
                } else {
                    renderer.flush()
                }
                state.awaitingKeyframe = true
                if resetFailureTracking {
                    state.lastReportedFailureEnqueuedCount = nil
                }
            }
        }
    }

    weak var viewer: BrowserBoxViewer?
    var onKeyframeRequired: ((_ isFailure: Bool) -> Void)?

    let displayLayer = AVSampleBufferDisplayLayer()
    nonisolated let rendererBridge: RendererBridge

    private(set) var videoSize = CGSize(width: 1280, height: 800)
    private var activeButtonMask: UInt8 = 0
    private var lastPointerPos: (x: UInt16, y: UInt16) = (0, 0)
    private var pressedKeys: [UInt16: UInt32] = [:]
    private var pressedModifiers: Set<UInt32> = []
    private var lastModifierFlags: NSEvent.ModifierFlags = []
    private var preciseScrollAccumY: CGFloat = 0
    private var preciseScrollAccumX: CGFloat = 0
    private var trackingArea: NSTrackingArea?
    nonisolated(unsafe) private var decodeFailedObserver: NSObjectProtocol?
    nonisolated(unsafe) private var flushRequiredObserver: NSObjectProtocol?

    init(frame frameRect: NSRect, renderer: any BrowserBoxVideoRenderer) {
        rendererBridge = RendererBridge(renderer: renderer)
        super.init(frame: frameRect)
        setupLayer()
    }

    override init(frame frameRect: NSRect) {
        rendererBridge = RendererBridge(renderer: displayLayer.sampleBufferRenderer)
        super.init(frame: frameRect)
        setupLayer()
    }

    required init?(coder: NSCoder) {
        rendererBridge = RendererBridge(renderer: displayLayer.sampleBufferRenderer)
        super.init(coder: coder)
        setupLayer()
    }

    deinit {
        if let decodeFailedObserver { NotificationCenter.default.removeObserver(decodeFailedObserver) }
        if let flushRequiredObserver { NotificationCenter.default.removeObserver(flushRequiredObserver) }
    }

    private func setupLayer() {
        wantsLayer = true
        let rootLayer = CALayer()
        rootLayer.backgroundColor = Self.backgroundCGColor
        layer = rootLayer

        displayLayer.videoGravity = .resizeAspect
        displayLayer.backgroundColor = Self.backgroundCGColor
        displayLayer.preventsDisplaySleepDuringVideoPlayback = false
        displayLayer.frame = bounds
        displayLayer.contentsScale = NSScreen.main?.backingScaleFactor ?? 2.0
        rootLayer.addSublayer(displayLayer)

        let renderer = displayLayer.sampleBufferRenderer
        decodeFailedObserver = NotificationCenter.default.addObserver(
            forName: AVSampleBufferVideoRenderer.didFailToDecodeNotification,
            object: renderer,
            queue: .main
        ) { [weak self] _ in
            MainActor.assumeIsolated {
                self?.handleDecodeFailureNotification()
            }
        }
        flushRequiredObserver = NotificationCenter.default.addObserver(
            forName: AVSampleBufferVideoRenderer.requiresFlushToResumeDecodingDidChangeNotification,
            object: renderer,
            queue: .main
        ) { [weak self] _ in
            MainActor.assumeIsolated {
                guard let self, self.displayLayer.sampleBufferRenderer.requiresFlushToResumeDecoding else { return }
                self.handleFlushRequiredNotification()
            }
        }
    }

    func handleDecodeFailureNotification() {
        guard rendererBridge.recordFailureNotification() else { return }
        onKeyframeRequired?(true)
    }

    func handleFlushRequiredNotification() {
        rendererBridge.flush(removeImage: false)
        onKeyframeRequired?(false)
    }

    func updateVideoSize(width: Int, height: Int) {
        guard width > 0, height > 0 else { return }
        let next = CGSize(width: width, height: height)
        if videoSize != next {
            videoSize = next
        }
    }

    func clearDisplay() {
        rendererBridge.flush(removeImage: true, resetFailureTracking: true)
    }

    func flushForRecovery(resetFailureTracking: Bool = false) {
        rendererBridge.flush(removeImage: false, resetFailureTracking: resetFailureTracking)
    }

    // MARK: Layout & Window Lifecycle

    override func layout() {
        super.layout()
        CATransaction.begin()
        CATransaction.setDisableActions(true)
        layer?.backgroundColor = Self.backgroundCGColor
        displayLayer.frame = bounds
        CATransaction.commit()
    }

    override func viewDidMoveToWindow() {
        super.viewDidMoveToWindow()
        updateBackingScale()
        updateTrackingAreas()
        viewer?.windowDidChange(window)
    }

    override func viewDidChangeBackingProperties() {
        super.viewDidChangeBackingProperties()
        updateBackingScale()
    }

    private func updateBackingScale() {
        let scale = window?.backingScaleFactor ?? NSScreen.main?.backingScaleFactor ?? 2.0
        CATransaction.begin()
        CATransaction.setDisableActions(true)
        layer?.contentsScale = scale
        displayLayer.contentsScale = scale
        CATransaction.commit()
    }

    override func updateTrackingAreas() {
        super.updateTrackingAreas()
        if let trackingArea {
            removeTrackingArea(trackingArea)
        }
        let area = NSTrackingArea(
            rect: .zero,
            options: [.activeInKeyWindow, .mouseMoved, .inVisibleRect],
            owner: self,
            userInfo: nil
        )
        addTrackingArea(area)
        trackingArea = area
    }

    // MARK: Responder & First-Mouse Behavior

    override func acceptsFirstMouse(for event: NSEvent?) -> Bool { true }
    override var mouseDownCanMoveWindow: Bool { false }
    override var acceptsFirstResponder: Bool { true }

    override func becomeFirstResponder() -> Bool {
        let accepted = super.becomeFirstResponder()
        if accepted { viewer?.syncClipboardToRemote() }
        return accepted
    }

    override func resignFirstResponder() -> Bool {
        let resigned = super.resignFirstResponder()
        if resigned { releaseAllInputs() }
        return resigned
    }

    private var canSendControlInput: Bool {
        guard let viewer else { return false }
        return !viewer.paused && viewer.link == .controlling
    }

    // MARK: Mouse & Scroll Input

    override func mouseDown(with event: NSEvent) {
        if viewer?.handleCanvasMouseDown(event) == true { return }
        guard canSendControlInput else { return }
        window?.makeFirstResponder(self)
        let localPoint = convert(event.locationInWindow, from: nil)
        activeButtonMask |= BrowserBoxH264Wire.PointerButton.left
        sendPointer(atLocalPoint: localPoint)
        showClickRipple(at: localPoint, isRightClick: false)
    }

    override func mouseUp(with event: NSEvent) {
        let hadButton = (activeButtonMask & BrowserBoxH264Wire.PointerButton.left) != 0
        guard canSendControlInput || hadButton else { return }
        activeButtonMask &= ~BrowserBoxH264Wire.PointerButton.left
        sendPointer(atLocalPoint: convert(event.locationInWindow, from: nil))
    }

    override func mouseDragged(with event: NSEvent) {
        guard canSendControlInput else { return }
        sendPointer(atLocalPoint: convert(event.locationInWindow, from: nil))
    }

    override func rightMouseDown(with event: NSEvent) {
        guard canSendControlInput else { return }
        window?.makeFirstResponder(self)
        let localPoint = convert(event.locationInWindow, from: nil)
        activeButtonMask |= BrowserBoxH264Wire.PointerButton.right
        sendPointer(atLocalPoint: localPoint)
        showClickRipple(at: localPoint, isRightClick: true)
    }

    override func rightMouseUp(with event: NSEvent) {
        let hadButton = (activeButtonMask & BrowserBoxH264Wire.PointerButton.right) != 0
        guard canSendControlInput || hadButton else { return }
        activeButtonMask &= ~BrowserBoxH264Wire.PointerButton.right
        sendPointer(atLocalPoint: convert(event.locationInWindow, from: nil))
    }

    override func rightMouseDragged(with event: NSEvent) {
        guard canSendControlInput else { return }
        sendPointer(atLocalPoint: convert(event.locationInWindow, from: nil))
    }

    override func otherMouseDown(with event: NSEvent) {
        guard canSendControlInput, event.buttonNumber == 2 else { return }
        window?.makeFirstResponder(self)
        let localPoint = convert(event.locationInWindow, from: nil)
        activeButtonMask |= BrowserBoxH264Wire.PointerButton.middle
        sendPointer(atLocalPoint: localPoint)
        showClickRipple(at: localPoint, isRightClick: false)
    }

    override func otherMouseUp(with event: NSEvent) {
        guard event.buttonNumber == 2 else { return }
        let hadButton = (activeButtonMask & BrowserBoxH264Wire.PointerButton.middle) != 0
        guard canSendControlInput || hadButton else { return }
        activeButtonMask &= ~BrowserBoxH264Wire.PointerButton.middle
        sendPointer(atLocalPoint: convert(event.locationInWindow, from: nil))
    }

    override func otherMouseDragged(with event: NSEvent) {
        guard canSendControlInput, event.buttonNumber == 2 else { return }
        sendPointer(atLocalPoint: convert(event.locationInWindow, from: nil))
    }

    override func mouseMoved(with event: NSEvent) {
        guard canSendControlInput else { return }
        sendPointer(atLocalPoint: convert(event.locationInWindow, from: nil))
    }

    override func scrollWheel(with event: NSEvent) {
        guard canSendControlInput else { return }
        let localPoint = convert(event.locationInWindow, from: nil)
        guard let mapped = mappedPoint(for: localPoint) else { return }
        lastPointerPos = mapped

        let pulses = consumeScrollPulses(
            deltaX: event.scrollingDeltaX,
            deltaY: event.scrollingDeltaY,
            precise: event.hasPreciseScrollingDeltas
        )
        for wheelBit in pulses {
            viewer?.sendNativePointer(x: mapped.x, y: mapped.y, buttonMask: activeButtonMask | wheelBit)
            viewer?.sendNativePointer(x: mapped.x, y: mapped.y, buttonMask: activeButtonMask)
        }
    }

    func consumeScrollPulses(deltaX: CGFloat, deltaY: CGFloat, precise: Bool) -> [UInt8] {
        var pulses: [UInt8] = []
        let threshold: CGFloat = precise ? 14.0 : 0.1
        let maxNotches = 5

        if precise {
            preciseScrollAccumY += deltaY
            let stepsY = min(maxNotches, Int(abs(preciseScrollAccumY) / threshold))
            if stepsY > 0 {
                let bit = preciseScrollAccumY > 0
                    ? BrowserBoxH264Wire.PointerButton.wheelUp
                    : BrowserBoxH264Wire.PointerButton.wheelDown
                pulses.append(contentsOf: repeatElement(bit, count: stepsY))
                preciseScrollAccumY -= CGFloat(stepsY) * threshold * (preciseScrollAccumY > 0 ? 1 : -1)
            }
            preciseScrollAccumX += deltaX
            let stepsX = min(maxNotches, Int(abs(preciseScrollAccumX) / threshold))
            if stepsX > 0 {
                let bit = preciseScrollAccumX > 0
                    ? BrowserBoxH264Wire.PointerButton.wheelLeft
                    : BrowserBoxH264Wire.PointerButton.wheelRight
                pulses.append(contentsOf: repeatElement(bit, count: stepsX))
                preciseScrollAccumX -= CGFloat(stepsX) * threshold * (preciseScrollAccumX > 0 ? 1 : -1)
            }
        } else {
            if abs(deltaY) >= threshold {
                let bit = deltaY > 0
                    ? BrowserBoxH264Wire.PointerButton.wheelUp
                    : BrowserBoxH264Wire.PointerButton.wheelDown
                let count = min(maxNotches, max(1, Int(abs(deltaY).rounded())))
                pulses.append(contentsOf: repeatElement(bit, count: count))
            }
            if abs(deltaX) >= threshold {
                let bit = deltaX > 0
                    ? BrowserBoxH264Wire.PointerButton.wheelLeft
                    : BrowserBoxH264Wire.PointerButton.wheelRight
                let count = min(maxNotches, max(1, Int(abs(deltaX).rounded())))
                pulses.append(contentsOf: repeatElement(bit, count: count))
            }
        }
        return pulses
    }

    private func mappedPoint(for localPoint: NSPoint) -> (x: UInt16, y: UInt16)? {
        VideoCoordinateMapper.mapPoint(localPoint, viewSize: bounds.size, videoSize: videoSize, isFlipped: isFlipped)
    }

    private func sendPointer(atLocalPoint localPoint: NSPoint) {
        guard let mapped = mappedPoint(for: localPoint) else { return }
        lastPointerPos = mapped
        viewer?.sendNativePointer(x: mapped.x, y: mapped.y, buttonMask: activeButtonMask)
    }

    // MARK: Keyboard & Edit Shortcuts

    override func performKeyEquivalent(with event: NSEvent) -> Bool {
        guard let responder = window?.firstResponder as? NSView, responder.isDescendant(of: self) else {
            return super.performKeyEquivalent(with: event)
        }
        if viewer?.handleCommandShortcut(event) == true { return true }
        return super.performKeyEquivalent(with: event)
    }

    override func keyDown(with event: NSEvent) {
        guard canSendControlInput else { return }
        if viewer?.handleCommandShortcut(event) == true { return }
        guard let keysym = X11KeysymMapper.keysym(for: event) else { return }
        pressedKeys[event.keyCode] = keysym
        viewer?.sendNativeKey(down: true, keysym: keysym)
    }

    override func keyUp(with event: NSEvent) {
        let tracked = pressedKeys.removeValue(forKey: event.keyCode)
        guard canSendControlInput || tracked != nil else { return }
        guard let keysym = tracked ?? X11KeysymMapper.keysym(for: event) else { return }
        viewer?.sendNativeKey(down: false, keysym: keysym)
    }

    override func flagsChanged(with event: NSEvent) {
        let current = event.modifierFlags.intersection([.shift, .control, .option, .command])
        let transitions = X11KeysymMapper.modifierTransitions(
            previous: lastModifierFlags,
            current: current,
            keyCode: event.keyCode,
            pressedModifiers: pressedModifiers
        )
        lastModifierFlags = current
        guard canSendControlInput else {
            // Release any previously held modifiers even if control ended mid-hold.
            for transition in transitions where !transition.down {
                if pressedModifiers.remove(transition.keysym) != nil {
                    viewer?.sendNativeKey(down: false, keysym: transition.keysym)
                }
            }
            return
        }
        for transition in transitions {
            if transition.down {
                pressedModifiers.insert(transition.keysym)
            } else {
                pressedModifiers.remove(transition.keysym)
            }
            viewer?.sendNativeKey(down: transition.down, keysym: transition.keysym)
        }
    }

    func releaseAllModifiers() {
        let held = pressedModifiers
        pressedModifiers.removeAll()
        lastModifierFlags = []
        for sym in held {
            viewer?.sendNativeKey(down: false, keysym: sym)
        }
    }

    func releaseAllInputs() {
        if activeButtonMask != 0 {
            activeButtonMask = 0
            viewer?.sendNativePointer(x: lastPointerPos.x, y: lastPointerPos.y, buttonMask: 0)
        }
        let keys = pressedKeys.values
        pressedKeys.removeAll()
        for sym in keys {
            viewer?.sendNativeKey(down: false, keysym: sym)
        }
        releaseAllModifiers()
        preciseScrollAccumX = 0
        preciseScrollAccumY = 0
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

    func validateUserInterfaceItem(_ item: any NSValidatedUserInterfaceItem) -> Bool {
        if viewer?.link == .controlling,
           let action = item.action,
           action == #selector(copy(_:)) || action == #selector(paste(_:)) ||
           action == #selector(cut(_:)) || action == #selector(selectAll(_:)) {
            return true
        }
        return false
    }

    // MARK: Click Ripple Feedback

    func showClickRipple(at point: CGPoint, isRightClick: Bool) {
        guard let rootLayer = layer, !bounds.isEmpty else { return }

        let size: CGFloat = 14
        let ripple = CAShapeLayer()
        ripple.path = CGPath(ellipseIn: CGRect(x: 0, y: 0, width: size, height: size), transform: nil)
        ripple.bounds = CGRect(x: 0, y: 0, width: size, height: size)
        ripple.position = point
        ripple.lineWidth = 2.0
        ripple.strokeColor = isRightClick ? Self.rightRippleStroke : Self.leftRippleStroke
        ripple.fillColor = isRightClick ? Self.rightRippleFill : Self.leftRippleFill
        ripple.contentsScale = displayLayer.contentsScale
        ripple.zPosition = 100
        rootLayer.addSublayer(ripple)

        let scaleAnim = CABasicAnimation(keyPath: "transform.scale")
        scaleAnim.fromValue = 0.55
        scaleAnim.toValue = 3.1

        let opacityAnim = CABasicAnimation(keyPath: "opacity")
        opacityAnim.fromValue = 0.95
        opacityAnim.toValue = 0.0

        let group = CAAnimationGroup()
        group.animations = [scaleAnim, opacityAnim]
        group.duration = 0.42
        group.timingFunction = CAMediaTimingFunction(controlPoints: 0.16, 1.0, 0.3, 1.0)
        group.fillMode = .forwards
        group.isRemovedOnCompletion = false

        CATransaction.begin()
        CATransaction.setCompletionBlock {
            ripple.removeFromSuperlayer()
        }
        ripple.add(group, forKey: "clickRipple")
        CATransaction.commit()
    }
}
