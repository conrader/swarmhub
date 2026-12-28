import SwiftUI
#if canImport(UIKit)
import UIKit
#else
import AppKit
#endif

/// Puts a helper's state on its bot's small avatar: a dotted ring while it works, else a badge on the corner. The view
/// keeps the avatar's own size; ring and badge stand outside it, so names stay in line whatever the state is.
struct HelperMarkFrame: ViewModifier {
    /// Room between the avatar's edge and the outside of the ring.
    static let ringRoom: CGFloat = 3.5
    let mark: HelperMark
    let size: CGFloat
    let colour: Color
    /// Seconds for one turn of the ring; nil: it stands still.
    let turn: TimeInterval?

    static func badgeSize(_ size: CGFloat) -> CGFloat { (size * 0.54).rounded() }

    func body(content: Content) -> some View {
        let badge = Self.badgeSize(size), out = badge * 0.3
        content
            .clipShape(BadgeCut(badge: mark.badge == nil ? 0 : badge, out: out), style: FillStyle(eoFill: true))
            .overlay(alignment: .bottomTrailing) {
                if let symbol = mark.badge {
                    Image(systemName: symbol).resizable().scaledToFit().fontWeight(.bold).foregroundStyle(colour)
                        .frame(width: badge, height: badge).offset(x: out, y: out)
                }
            }
            .overlay {
                if mark == .working {
                    HelperWorkRing(diameter: size + 2 * Self.ringRoom, colour: colour, turn: turn)
                }
            }
            .allowsHitTesting(false)
            .accessibilityHidden(true)
    }
}

/// All of a face but a disc a point wider than its badge, so the badge has a clean edge on a plain, hovered or selected
/// row without knowing the row's colour. It leaves room round the face: a mark or its shadow may reach past its frame.
private struct BadgeCut: Shape {
    let badge: CGFloat
    let out: CGFloat

    func path(in rect: CGRect) -> Path {
        var path = Path(rect.insetBy(dx: -rect.width, dy: -rect.height))
        if badge > 0 {
            path.addEllipse(in: CGRect(x: rect.maxX + out - badge, y: rect.maxY + out - badge, width: badge, height: badge).insetBy(dx: -1, dy: -1))
        }
        return path
    }
}

/// The dots of "working" (as round the sidebar's count of folded sessions), slowly turning.
struct HelperWorkRing: View {
    static let line: CGFloat = 1.75, dots = 14
    let diameter: CGFloat
    let colour: Color
    let turn: TimeInterval?

    /// Round caps on almost no length draw dots; a whole number of them leaves no seam.
    static func dash(_ diameter: CGFloat) -> [CGFloat] {
        [0.01, .pi * (diameter - line) / CGFloat(dots) - 0.01]
    }

    var body: some View {
        Group {
            if let turn {
                TurningRing(colour: colour, turn: turn)
            } else {
                Circle().inset(by: Self.line / 2)
                    .stroke(colour, style: StrokeStyle(lineWidth: Self.line, lineCap: .round, dash: Self.dash(diameter)))
            }
        }
        .frame(width: diameter, height: diameter)
    }
}

#if canImport(UIKit)
private typealias RingBase = UIView

private struct TurningRing: UIViewRepresentable {
    let colour: Color
    let turn: TimeInterval
    func makeUIView(context: Context) -> TurningRingView { TurningRingView(frame: .zero) }
    func updateUIView(_ view: TurningRingView, context: Context) {
        view.show(colour.resolve(in: context.environment).cgColor, turn: turn)
    }
}
#else
private typealias RingBase = NSView

private struct TurningRing: NSViewRepresentable {
    let colour: Color
    let turn: TimeInterval
    func makeNSView(context: Context) -> TurningRingView { TurningRingView(frame: .zero) }
    func updateNSView(_ view: TurningRingView, context: Context) {
        view.show(colour.resolve(in: context.environment).cgColor, turn: turn)
    }
}
#endif

/// Core Animation turns the ring, so a working helper costs the app no frames of its own.
private final class TurningRingView: RingBase {
    private static let key = "turn"
    private let ring = CAShapeLayer()
    private var turn: TimeInterval = 0

    override init(frame: CGRect) {
        super.init(frame: frame)
        ring.fillColor = nil
        ring.lineWidth = HelperWorkRing.line
        ring.lineCap = .round
        #if canImport(UIKit)
        isUserInteractionEnabled = false
        layer.addSublayer(ring)
        #else
        let host = CALayer()
        host.addSublayer(ring)
        layer = host
        wantsLayer = true
        #endif
    }

    @available(*, unavailable) required init?(coder: NSCoder) { nil }

    func show(_ colour: CGColor, turn: TimeInterval) {
        still { ring.strokeColor = colour }
        guard turn != self.turn else { return }
        self.turn = turn
        ring.removeAnimation(forKey: Self.key)
        start()
    }

    private func start() {
        guard window != nil, turn > 0, ring.animation(forKey: Self.key) == nil else { return }
        let spin = CABasicAnimation(keyPath: "transform.rotation.z")
        spin.fromValue = 0
        #if canImport(UIKit)
        spin.toValue = 2 * Double.pi
        #else
        spin.toValue = -2 * Double.pi
        #endif
        spin.duration = turn
        spin.repeatCount = .infinity
        spin.isRemovedOnCompletion = false
        ring.add(spin, forKey: Self.key)
    }

    private func place(scale: CGFloat) {
        still {
            ring.contentsScale = scale
            ring.bounds = CGRect(origin: .zero, size: bounds.size)
            ring.position = CGPoint(x: bounds.midX, y: bounds.midY)
            ring.path = CGPath(ellipseIn: ring.bounds.insetBy(dx: HelperWorkRing.line / 2, dy: HelperWorkRing.line / 2), transform: nil)
            ring.lineDashPattern = HelperWorkRing.dash(bounds.width).map { NSNumber(value: Double($0)) }
        }
    }

    private func still(_ change: () -> Void) {
        CATransaction.begin()
        CATransaction.setDisableActions(true)
        change()
        CATransaction.commit()
    }

    #if canImport(UIKit)
    override func layoutSubviews() {
        super.layoutSubviews()
        place(scale: max(1, traitCollection.displayScale))
    }

    override func didMoveToWindow() {
        super.didMoveToWindow()
        setNeedsLayout()
        start()
    }
    #else
    override func layout() {
        super.layout()
        place(scale: window?.backingScaleFactor ?? 2)
    }

    override func viewDidMoveToWindow() {
        super.viewDidMoveToWindow()
        needsLayout = true
        start()
    }

    override func viewDidChangeBackingProperties() {
        super.viewDidChangeBackingProperties()
        needsLayout = true
    }

    /// A click on the ring is a click on its row.
    override func hitTest(_ point: NSPoint) -> NSView? { nil }
    #endif
}
