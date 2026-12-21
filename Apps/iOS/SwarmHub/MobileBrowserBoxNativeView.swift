@preconcurrency import AVFoundation
import CoreMedia
import QuartzCore
import SwiftUI
import SwarmHubCore
import UIKit

/// Native hardware-decoded H.264 viewer on iOS with pinch-to-zoom (1x–4x), touch-to-pointer mapping,
/// click ripples, haptic right-click on long-press, two-finger scroll wheel, and soft keyboard bridge.
struct MobileBrowserBoxNativeView: UIViewRepresentable {
    let model: MobileBrowserBoxModel

    func makeUIView(context: Context) -> MobileBrowserBoxCanvasHostView {
        let host = MobileBrowserBoxCanvasHostView(model: model)
        return host
    }

    func updateUIView(_ host: MobileBrowserBoxCanvasHostView, context: Context) {
        host.sync(with: model)
    }

    static func dismantleUIView(_ host: MobileBrowserBoxCanvasHostView, coordinator: ()) {
        host.teardown()
    }
}

/// Hosts `AVSampleBufferDisplayLayer` inside a `UIView` and renders click ripples.
final class MobileBrowserBoxVideoSurfaceView: UIView {
    static let backgroundUIColor = UIColor(red: 20.0 / 255.0, green: 20.0 / 255.0, blue: 22.0 / 255.0, alpha: 1.0)
    private static let leftRippleStroke = UIColor(red: 56.0 / 255.0, green: 189.0 / 255.0, blue: 248.0 / 255.0, alpha: 1.0).cgColor
    private static let leftRippleFill = UIColor(red: 56.0 / 255.0, green: 189.0 / 255.0, blue: 248.0 / 255.0, alpha: 0.22).cgColor
    private static let rightRippleStroke = UIColor(red: 245.0 / 255.0, green: 158.0 / 255.0, blue: 11.0 / 255.0, alpha: 1.0).cgColor
    private static let rightRippleFill = UIColor(red: 245.0 / 255.0, green: 158.0 / 255.0, blue: 11.0 / 255.0, alpha: 0.22).cgColor

    let displayLayer = AVSampleBufferDisplayLayer()
    nonisolated let rendererBridge: BrowserBoxRendererBridge

    override init(frame: CGRect) {
        rendererBridge = BrowserBoxRendererBridge(renderer: displayLayer.sampleBufferRenderer)
        super.init(frame: frame)
        backgroundColor = Self.backgroundUIColor
        displayLayer.videoGravity = .resizeAspect
        displayLayer.backgroundColor = Self.backgroundUIColor.cgColor
        displayLayer.preventsDisplaySleepDuringVideoPlayback = false
        layer.addSublayer(displayLayer)
    }

    required init?(coder: NSCoder) {
        fatalError("init(coder:) has not been implemented")
    }

    override func layoutSubviews() {
        super.layoutSubviews()
        CATransaction.begin()
        CATransaction.setDisableActions(true)
        displayLayer.frame = bounds
        displayLayer.contentsScale = window?.screen.scale ?? traitCollection.displayScale
        CATransaction.commit()
    }

    func showClickRipple(at point: CGPoint, isRightClick: Bool) {
        guard !bounds.isEmpty else { return }
        let size: CGFloat = 16
        let ripple = CAShapeLayer()
        ripple.path = CGPath(ellipseIn: CGRect(x: 0, y: 0, width: size, height: size), transform: nil)
        ripple.bounds = CGRect(x: 0, y: 0, width: size, height: size)
        ripple.position = point
        ripple.lineWidth = 2.0
        ripple.strokeColor = isRightClick ? Self.rightRippleStroke : Self.leftRippleStroke
        ripple.fillColor = isRightClick ? Self.rightRippleFill : Self.leftRippleFill
        ripple.contentsScale = displayLayer.contentsScale
        ripple.zPosition = 100
        layer.addSublayer(ripple)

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

/// Invisible `UIKeyInput` responder with an accessory toolbar of desktop keys (`Esc`, `Tab`, arrows, `Enter`, `Paste`, `Done`).
final class MobileBrowserBoxKeyInputView: UIView, UIKeyInput {
    var onInsertText: ((String) -> Void)?
    var onDeleteBackward: (() -> Void)?
    var onKeyTap: ((UInt32) -> Void)?
    var onPaste: (() -> Void)?
    var onDone: (() -> Void)?

    var autocorrectionType: UITextAutocorrectionType = .no
    var autocapitalizationType: UITextAutocapitalizationType = .none
    var spellCheckingType: UITextSpellCheckingType = .no
    var smartQuotesType: UITextSmartQuotesType = .no
    var smartDashesType: UITextSmartDashesType = .no
    var keyboardAppearance: UIKeyboardAppearance = .dark

    private lazy var accessoryBar: UIView = makeAccessoryBar()

    override var canBecomeFirstResponder: Bool { true }
    override var inputAccessoryView: UIView? { accessoryBar }
    var hasText: Bool { true }

    func insertText(_ text: String) {
        onInsertText?(text)
    }

    func deleteBackward() {
        onDeleteBackward?()
    }

    private func makeAccessoryBar() -> UIView {
        let container = UIInputView(frame: CGRect(x: 0, y: 0, width: 320, height: 44), inputViewStyle: .keyboard)
        container.allowsSelfSizing = true

        let scroll = UIScrollView()
        scroll.showsHorizontalScrollIndicator = false
        scroll.translatesAutoresizingMaskIntoConstraints = false

        let stack = UIStackView()
        stack.axis = .horizontal
        stack.spacing = 6
        stack.alignment = .center
        stack.translatesAutoresizingMaskIntoConstraints = false

        let keySpecs: [(String, () -> Void)] = [
            ("Esc", { [weak self] in self?.onKeyTap?(X11Keysym.escape) }),
            ("Tab", { [weak self] in self?.onKeyTap?(X11Keysym.tab) }),
            ("←", { [weak self] in self?.onKeyTap?(X11Keysym.left) }),
            ("↑", { [weak self] in self?.onKeyTap?(X11Keysym.up) }),
            ("↓", { [weak self] in self?.onKeyTap?(X11Keysym.down) }),
            ("→", { [weak self] in self?.onKeyTap?(X11Keysym.right) }),
            ("Enter", { [weak self] in self?.onKeyTap?(X11Keysym.return) }),
            ("Paste", { [weak self] in self?.onPaste?() }),
        ]

        for (title, action) in keySpecs {
            let btn = UIButton(type: .system, primaryAction: UIAction(title: title) { _ in action() })
            var config = UIButton.Configuration.filled()
            config.baseBackgroundColor = UIColor.secondarySystemFill
            config.baseForegroundColor = UIColor.label
            config.cornerStyle = .medium
            config.contentInsets = NSDirectionalEdgeInsets(top: 5, leading: 10, bottom: 5, trailing: 10)
            config.titleTextAttributesTransformer = UIConfigurationTextAttributesTransformer { incoming in
                var out = incoming
                out.font = UIFont.systemFont(ofSize: 13, weight: .medium)
                return out
            }
            btn.configuration = config
            stack.addArrangedSubview(btn)
        }

        let doneBtn = UIButton(type: .system, primaryAction: UIAction(title: "Done") { [weak self] _ in
            self?.resignFirstResponder()
            self?.onDone?()
        })
        var doneConfig = UIButton.Configuration.filled()
        doneConfig.cornerStyle = .medium
        doneConfig.contentInsets = NSDirectionalEdgeInsets(top: 5, leading: 12, bottom: 5, trailing: 12)
        doneConfig.titleTextAttributesTransformer = UIConfigurationTextAttributesTransformer { incoming in
            var out = incoming
            out.font = UIFont.systemFont(ofSize: 13, weight: .semibold)
            return out
        }
        doneBtn.configuration = doneConfig
        stack.addArrangedSubview(doneBtn)

        scroll.addSubview(stack)
        container.addSubview(scroll)

        NSLayoutConstraint.activate([
            scroll.leadingAnchor.constraint(equalTo: container.leadingAnchor),
            scroll.trailingAnchor.constraint(equalTo: container.trailingAnchor),
            scroll.topAnchor.constraint(equalTo: container.topAnchor),
            scroll.bottomAnchor.constraint(equalTo: container.bottomAnchor),
            scroll.heightAnchor.constraint(equalToConstant: 44),

            stack.leadingAnchor.constraint(equalTo: scroll.contentLayoutGuide.leadingAnchor, constant: 8),
            stack.trailingAnchor.constraint(equalTo: scroll.contentLayoutGuide.trailingAnchor, constant: -8),
            stack.topAnchor.constraint(equalTo: scroll.contentLayoutGuide.topAnchor, constant: 4),
            stack.bottomAnchor.constraint(equalTo: scroll.contentLayoutGuide.bottomAnchor, constant: -4),
            stack.heightAnchor.constraint(equalTo: scroll.frameLayoutGuide.heightAnchor, constant: -8),
        ])

        return container
    }
}

/// Zoomable `UIScrollView` host wiring touch gestures, haptics, VideoToolbox notifications, and keyboard responder.
final class MobileBrowserBoxCanvasHostView: UIView, UIScrollViewDelegate, UIGestureRecognizerDelegate {
    private weak var model: MobileBrowserBoxModel?
    private let scrollView = UIScrollView()
    let surfaceView = MobileBrowserBoxVideoSurfaceView()
    private let keyInputView = MobileBrowserBoxKeyInputView()

    private lazy var tapGesture = UITapGestureRecognizer(target: self, action: #selector(handleTap(_:)))
    private lazy var longPressGesture = UILongPressGestureRecognizer(target: self, action: #selector(handleLongPress(_:)))
    private lazy var dragGesture = UIPanGestureRecognizer(target: self, action: #selector(handleSingleFingerDrag(_:)))
    private lazy var twoFingerScrollGesture = UIPanGestureRecognizer(target: self, action: #selector(handleTwoFingerScroll(_:)))

    private var lastZoomFitTrigger = 0
    private var lastTwoFingerTranslation: CGPoint = .zero
    private var lastDragPoint: (x: UInt16, y: UInt16) = (0, 0)
    private var isDraggingPointer = false
    private let hapticGenerator = UIImpactFeedbackGenerator(style: .medium)
    nonisolated(unsafe) private var decodeFailedObserver: NSObjectProtocol?
    nonisolated(unsafe) private var flushRequiredObserver: NSObjectProtocol?

    init(model: MobileBrowserBoxModel) {
        self.model = model
        self.lastZoomFitTrigger = model.zoomFitTrigger
        super.init(frame: .zero)
        backgroundColor = MobileBrowserBoxVideoSurfaceView.backgroundUIColor
        setupHierarchy()
        setupGestures()
        setupKeyboardBridge()
        setupRendererObservers()
        model.rendererBridge = surfaceView.rendererBridge
    }

    required init?(coder: NSCoder) {
        fatalError("init(coder:) has not been implemented")
    }

    deinit {
        if let decodeFailedObserver { NotificationCenter.default.removeObserver(decodeFailedObserver) }
        if let flushRequiredObserver { NotificationCenter.default.removeObserver(flushRequiredObserver) }
    }

    func teardown() {
        if let decodeFailedObserver {
            NotificationCenter.default.removeObserver(decodeFailedObserver)
            self.decodeFailedObserver = nil
        }
        if let flushRequiredObserver {
            NotificationCenter.default.removeObserver(flushRequiredObserver)
            self.flushRequiredObserver = nil
        }
        if keyInputView.isFirstResponder {
            keyInputView.resignFirstResponder()
        }
        if model?.rendererBridge === surfaceView.rendererBridge {
            model?.rendererBridge = nil
        }
    }

    private func setupHierarchy() {
        scrollView.delegate = self
        scrollView.minimumZoomScale = 1.0
        scrollView.maximumZoomScale = 4.0
        scrollView.bouncesZoom = true
        scrollView.showsHorizontalScrollIndicator = false
        scrollView.showsVerticalScrollIndicator = false
        scrollView.contentInsetAdjustmentBehavior = .never
        scrollView.backgroundColor = MobileBrowserBoxVideoSurfaceView.backgroundUIColor
        addSubview(scrollView)
        scrollView.addSubview(surfaceView)

        keyInputView.frame = CGRect(x: 0, y: 0, width: 1, height: 1)
        keyInputView.isHidden = true
        addSubview(keyInputView)
    }

    private func setupGestures() {
        tapGesture.delegate = self
        longPressGesture.minimumPressDuration = 0.45
        longPressGesture.delegate = self

        dragGesture.minimumNumberOfTouches = 1
        dragGesture.maximumNumberOfTouches = 1
        dragGesture.delegate = self

        twoFingerScrollGesture.minimumNumberOfTouches = 2
        twoFingerScrollGesture.maximumNumberOfTouches = 2
        twoFingerScrollGesture.delegate = self

        surfaceView.addGestureRecognizer(tapGesture)
        surfaceView.addGestureRecognizer(longPressGesture)
        surfaceView.addGestureRecognizer(dragGesture)
        surfaceView.addGestureRecognizer(twoFingerScrollGesture)
    }

    private func setupKeyboardBridge() {
        keyInputView.onInsertText = { [weak self] text in
            self?.model?.sendText(text)
        }
        keyInputView.onDeleteBackward = { [weak self] in
            self?.model?.sendKeyTap(keysym: X11Keysym.backSpace)
        }
        keyInputView.onKeyTap = { [weak self] sym in
            self?.model?.sendKeyTap(keysym: sym)
        }
        keyInputView.onPaste = { [weak self] in
            self?.model?.pasteFromClipboard()
        }
        keyInputView.onDone = { [weak self] in
            self?.model?.keyboardVisible = false
        }
    }

    private func setupRendererObservers() {
        let renderer = surfaceView.displayLayer.sampleBufferRenderer
        decodeFailedObserver = NotificationCenter.default.addObserver(
            forName: AVSampleBufferVideoRenderer.didFailToDecodeNotification,
            object: renderer,
            queue: .main
        ) { [weak self] _ in
            MainActor.assumeIsolated {
                guard let self, self.surfaceView.rendererBridge.recordFailureNotification() else { return }
                self.model?.handleNativeDecodeIssue(isFailure: true)
            }
        }
        flushRequiredObserver = NotificationCenter.default.addObserver(
            forName: AVSampleBufferVideoRenderer.requiresFlushToResumeDecodingDidChangeNotification,
            object: renderer,
            queue: .main
        ) { [weak self] _ in
            MainActor.assumeIsolated {
                guard let self, self.surfaceView.displayLayer.sampleBufferRenderer.requiresFlushToResumeDecoding else { return }
                self.model?.handleNativeDecodeIssue(isFailure: false)
            }
        }
    }

    override func layoutSubviews() {
        super.layoutSubviews()
        scrollView.frame = bounds
        if scrollView.zoomScale <= 1.001 {
            surfaceView.frame = bounds
            scrollView.contentSize = bounds.size
        }
    }

    func sync(with model: MobileBrowserBoxModel) {
        self.model = model
        if model.rendererBridge !== surfaceView.rendererBridge {
            model.rendererBridge = surfaceView.rendererBridge
        }
        if model.zoomFitTrigger != lastZoomFitTrigger {
            lastZoomFitTrigger = model.zoomFitTrigger
            scrollView.setZoomScale(1.0, animated: true)
            surfaceView.frame = bounds
            scrollView.contentSize = bounds.size
        }
        if model.isControlling && model.keyboardVisible {
            if !keyInputView.isFirstResponder {
                keyInputView.isHidden = false
                keyInputView.becomeFirstResponder()
            }
        } else if keyInputView.isFirstResponder {
            keyInputView.resignFirstResponder()
            keyInputView.isHidden = true
        }
    }

    // MARK: - UIScrollViewDelegate

    func viewForZooming(in scrollView: UIScrollView) -> UIView? {
        surfaceView
    }

    func scrollViewDidZoom(_ scrollView: UIScrollView) {
        let offsetX = max((scrollView.bounds.width - scrollView.contentSize.width) * 0.5, 0)
        let offsetY = max((scrollView.bounds.height - scrollView.contentSize.height) * 0.5, 0)
        surfaceView.center = CGPoint(
            x: scrollView.contentSize.width * 0.5 + offsetX,
            y: scrollView.contentSize.height * 0.5 + offsetY
        )
    }

    // MARK: - UIGestureRecognizerDelegate

    override func gestureRecognizerShouldBegin(_ gestureRecognizer: UIGestureRecognizer) -> Bool {
        guard let model else { return false }
        if gestureRecognizer === tapGesture || gestureRecognizer === longPressGesture || gestureRecognizer === twoFingerScrollGesture {
            return model.isControlling
        }
        if gestureRecognizer === dragGesture {
            // At 1x zoom in control mode, 1-finger drag performs remote left-button drag; when zoomed in, let UIScrollView pan.
            return model.isControlling && scrollView.zoomScale <= 1.01
        }
        return true
    }

    func gestureRecognizer(
        _ gestureRecognizer: UIGestureRecognizer,
        shouldRecognizeSimultaneouslyWith otherGestureRecognizer: UIGestureRecognizer
    ) -> Bool {
        if gestureRecognizer === twoFingerScrollGesture || otherGestureRecognizer === twoFingerScrollGesture {
            return otherGestureRecognizer === scrollView.pinchGestureRecognizer
                || gestureRecognizer === scrollView.pinchGestureRecognizer
        }
        return false
    }

    // MARK: - Pointer & Scroll Handlers

    private func mappedRemotePoint(from recognizer: UIGestureRecognizer) -> (local: CGPoint, remote: (x: UInt16, y: UInt16))? {
        guard let model else { return nil }
        let local = recognizer.location(in: surfaceView)
        guard let remote = VideoCoordinateMapper.mapPoint(
            local,
            viewSize: surfaceView.bounds.size,
            videoSize: model.videoSize,
            isFlipped: true
        ) else { return nil }
        return (local, remote)
    }

    @objc private func handleTap(_ recognizer: UITapGestureRecognizer) {
        guard recognizer.state == .ended, let model, model.isControlling,
              let hit = mappedRemotePoint(from: recognizer) else { return }
        let isRight = model.rightClickMode
        model.sendClick(x: hit.remote.x, y: hit.remote.y, rightClick: isRight)
        surfaceView.showClickRipple(at: hit.local, isRightClick: isRight)
    }

    @objc private func handleLongPress(_ recognizer: UILongPressGestureRecognizer) {
        guard recognizer.state == .began, let model, model.isControlling,
              let hit = mappedRemotePoint(from: recognizer) else { return }
        hapticGenerator.impactOccurred()
        model.sendClick(x: hit.remote.x, y: hit.remote.y, rightClick: true)
        surfaceView.showClickRipple(at: hit.local, isRightClick: true)
    }

    @objc private func handleSingleFingerDrag(_ recognizer: UIPanGestureRecognizer) {
        guard let model, model.isControlling else {
            if isDraggingPointer {
                isDraggingPointer = false
                model?.sendPointer(x: lastDragPoint.x, y: lastDragPoint.y, buttonMask: 0)
            }
            return
        }
        switch recognizer.state {
        case .began:
            guard let hit = mappedRemotePoint(from: recognizer) else { return }
            isDraggingPointer = true
            lastDragPoint = hit.remote
            model.sendPointer(x: hit.remote.x, y: hit.remote.y, buttonMask: BrowserBoxH264Wire.PointerButton.left)
        case .changed:
            guard isDraggingPointer, let hit = mappedRemotePoint(from: recognizer) else { return }
            lastDragPoint = hit.remote
            model.sendPointer(x: hit.remote.x, y: hit.remote.y, buttonMask: BrowserBoxH264Wire.PointerButton.left)
        case .ended, .cancelled, .failed:
            guard isDraggingPointer else { return }
            isDraggingPointer = false
            let endPoint = mappedRemotePoint(from: recognizer)?.remote ?? lastDragPoint
            model.sendPointer(x: endPoint.x, y: endPoint.y, buttonMask: 0)
        default:
            break
        }
    }

    @objc private func handleTwoFingerScroll(_ recognizer: UIPanGestureRecognizer) {
        guard let model, model.isControlling else { return }
        switch recognizer.state {
        case .began:
            lastTwoFingerTranslation = .zero
            model.resetScrollAccumulator()
        case .changed:
            guard let hit = mappedRemotePoint(from: recognizer) else { return }
            let translation = recognizer.translation(in: surfaceView)
            let dx = translation.x - lastTwoFingerTranslation.x
            let dy = translation.y - lastTwoFingerTranslation.y
            lastTwoFingerTranslation = translation
            model.sendScroll(deltaX: dx, deltaY: dy, at: hit.remote)
        case .ended, .cancelled, .failed:
            lastTwoFingerTranslation = .zero
            model.resetScrollAccumulator()
        default:
            break
        }
    }
}
