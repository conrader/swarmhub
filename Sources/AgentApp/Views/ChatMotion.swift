import AppKit
@preconcurrency import BotAvatarsKit
import SwiftUI

// Where something went, and who looks at whom. Every movement here only changes how a finished layout is drawn:
// nothing waits for it, and typing and sending never pass through it.

// MARK: A sent message travels into the chat

/// Remembers which message was just sent, so that its bubble starts at the message box. Only a send that a person
/// makes in a window launches one; a message that is drawn later, or drawn again, stands still.
struct MessageFlightLog {
    /// A bubble that appears later than this did not come from the message box a moment ago (a queued message, a scroll).
    static let window: TimeInterval = 0.6
    private var id: UUID?
    private var since = Date.distantPast

    /// `before` and `newest`: the person's newest message before and after the send. The same one means that nothing new
    /// stands in the chat (the message waits in the queue, or was refused).
    mutating func launch(newest: UUID?, before: UUID?, windowShown: Bool, now: Date) {
        guard let newest, newest != before, windowShown else { return }
        (id, since) = (newest, now)
    }

    func flies(_ ids: [UUID], now: Date) -> Bool {
        guard let id, now.timeIntervalSince(since) <= Self.window else { return false }
        return ids.contains(id)
    }

    /// The bot looks up after it for as long.
    func travels(now: Date) -> Bool { (0...Self.window).contains(now.timeIntervalSince(since)) }

    /// One flight for each message.
    mutating func landed(_ ids: [UUID]) { if let id, ids.contains(id) { self.id = nil } }
}

@MainActor enum MessageFlights {
    static var log = MessageFlightLog()

    /// Wraps the send itself, unchanged: `newest` is read before and after it.
    static func following<Result>(newest: () -> UUID?, _ send: () -> Result) -> Result {
        let before = newest(), result = send()
        log.launch(newest: newest(), before: before, windowShown: AppVisibility.shared.anyWindowShown, now: .now)
        return result
    }
}

enum MessageFlightPath {
    static let longest: CGFloat = 420

    /// How far from its place a bubble starts: at the text of the message box, below the part of the chat that shows.
    /// `viewport` is that part in the bubble's own coordinates.
    static func start(in viewport: CGRect?) -> CGSize {
        guard let viewport, viewport.width > 0 else { return CGSize(width: 0, height: 40) }
        let column = min(viewport.width, ReadingMetrics.width)
        let text = viewport.midX - column / 2 + ReadingMetrics.gutter(for: column) + 16
        return CGSize(width: min(0, text), height: min(longest, max(0, viewport.maxY)))
    }
}

/// Put on the bubble of the person's own words. A bubble that did not just come from the message box is left alone.
struct MessageFlight: ViewModifier {
    private let ids: [UUID]
    @State private var flew: Bool
    @State private var away: Bool
    @Environment(\.accessibilityReduceMotion) private var reduceMotion

    @MainActor init(ids: [UUID]) {
        self.ids = ids
        let flies = MessageFlights.log.flies(ids, now: .now)
        _flew = State(initialValue: flies); _away = State(initialValue: flies)
    }

    func body(content: Content) -> some View {
        if flew {
            let away = away, still = reduceMotion
            content.visualEffect { bubble, space in
                bubble.offset(away && !still ? MessageFlightPath.start(in: space.bounds(of: .scrollView)) : .zero)
                    .opacity(away ? (still ? 0 : 0.3) : 1)
            }.onAppear {
                MessageFlights.log.landed(ids)
                withMotion(.move) { self.away = false }
            }
        } else { content }
    }
}

// MARK: The selection slides

/// Where the chosen row stands. The list draws one highlight behind all rows, so it slides from row to row.
struct SelectedRow {
    let id: UUID, tint: BotTint, bounds: Anchor<CGRect>
}

struct SelectedRowKey: PreferenceKey {
    static var defaultValue: SelectedRow? { nil }
    static func reduce(value: inout SelectedRow?, nextValue: () -> SelectedRow?) { value = value ?? nextValue() }
}

extension EnvironmentValues {
    /// The list around a row draws the highlight. Elsewhere a row draws its own.
    @Entry var listDrawsSelection = false
}

struct SlidingSelection: View {
    let row: SelectedRow?
    @Environment(\.accessibilityReduceMotion) private var reduceMotion

    var body: some View {
        GeometryReader { space in
            if let row {
                let frame = space[row.bounds]
                RoundedRectangle(cornerRadius: SidebarMetrics.selectionRadius, style: .continuous).fill(row.tint.selectedRow)
                    .frame(width: frame.width, height: frame.height).offset(x: frame.minX, y: frame.minY)
                    // With Reduce Motion the old highlight fades out where it stands and the new one fades in.
                    .id(reduceMotion ? row.id.uuidString : "selection")
                    .transition(AnyTransition.opacity.animation(Motion.fade.animation))
            }
        }
        .animation(reduceMotion ? nil : Motion.move.animation, value: row?.id)
        .accessibilityHidden(true).allowsHitTesting(false)
    }
}

// MARK: Rows and cards change their place

/// One calm motion for a chat that changes its place: its row travels to where its card opens, and back. With Reduce
/// Motion the two have nothing to do with each other: one fades out, the other fades in.
struct RowTravel: ViewModifier {
    let id: UUID; let place: ListPlace?; let namespace: Namespace.ID
    @Environment(\.accessibilityReduceMotion) private var reduceMotion

    static func key(_ id: UUID, place: ListPlace?, reduceMotion: Bool) -> String {
        reduceMotion ? "\(id).\(place?.rawValue ?? -1)" : id.uuidString
    }

    func body(content: Content) -> some View {
        // Hidden chats stand in no place and stay where they are.
        if place == nil { content } else {
            // A bot with helpers is two views, its row and the helpers under it. Without a stack each of them would get
            // the effect, and with one id both would stand at the same top: the helpers over the bot's own row.
            VStack(alignment: .leading, spacing: 0) { content }
                .matchedGeometryEffect(id: Self.key(id, place: place, reduceMotion: reduceMotion), in: namespace, properties: .position, anchor: .top)
                .transition(reduceMotion ? AnyTransition(RowFade()).animation(Motion.fade.animation) : AnyTransition(RowFade()))
        }
    }
}

/// A row that comes or goes fades. Its moving face is an AppKit view, which SwiftUI may hold until the fade has ended, at
/// the place the row had; so the face goes when the row begins to leave, and comes back if the row does (#todo-7178).
struct RowFade: Transition {
    func body(content: Content, phase: TransitionPhase) -> some View {
        content.opacity(phase.isIdentity ? 1 : 0)
            // Only ever switched on: a row that stays inside a group that leaves must not switch it off again.
            .transformEnvironment(\.botAvatarLeaves) { if phase == .didDisappear { $0 = true } }
    }
}

// MARK: The standing bot looks at the pointer

/// The eyes go to the pointer while it moves, and back to what the state asks for when it rests or leaves the window.
struct PointerFollow {
    static let rest: TimeInterval = 3
    /// So many points away the eyes are turned as far as they go.
    static let reach = CGSize(width: 260, height: 220)
    private var last: CGPoint?
    private var moved = -TimeInterval.infinity

    /// A bot that works or watches the person write keeps its eyes down: there the pose is the message.
    static func follows(_ pose: AvatarPose, typing: Bool) -> Bool { !typing && (pose == .resting || pose == .needsYou) }

    /// `pointer` and `eyes` as on the screen, upwards. -1.2...1.2 to the right and down; nil: look where the state says.
    mutating func aim(pointer: CGPoint, eyes: CGPoint, inWindow: Bool, now: TimeInterval) -> CGPoint? {
        if let last, last != pointer { moved = now }
        last = pointer
        guard inWindow, now - moved <= Self.rest else { return nil }
        func share(_ distance: CGFloat, _ reach: CGFloat) -> CGFloat { max(-1.2, min(1.2, distance / reach)) }
        return CGPoint(x: share(pointer.x - eyes.x, Self.reach.width), y: share(eyes.y - pointer.y, Self.reach.height))
    }
}

/// The avatar asks on its own frames where the pointer is. There is no event monitor and no view update, and nothing is
/// asked while the avatar stands still: Reduce Motion, a hidden window, another app in front.
@MainActor final class StandGaze {
    fileprivate weak var view: NSView?
    var follows = false
    private var rule = PointerFollow()
    private(set) lazy var target = BotAvatarGazeTarget { [weak self] in
        // The kit's clock is a display link on the main run loop.
        MainActor.assumeIsolated { self?.look() }.map { (x: Double($0.x), y: Double($0.y)) }
    }

    private func look() -> CGPoint? {
        if MessageFlights.log.travels(now: .now) { return CGPoint(x: 0.8, y: -1.2) }
        guard follows, let view, let window = view.window else { return nil }
        let eyes = window.convertToScreen(view.convert(view.bounds, to: nil)), pointer = NSEvent.mouseLocation
        return rule.aim(pointer: pointer, eyes: CGPoint(x: eyes.midX, y: eyes.midY), inWindow: window.frame.contains(pointer),
                        now: ProcessInfo.processInfo.systemUptime)
    }
}

/// Says where on the screen the bot stands.
struct StandGazeAnchor: NSViewRepresentable {
    private final class Anchor: NSView {
        override func hitTest(_ point: NSPoint) -> NSView? { nil }
    }
    let gaze: StandGaze

    func makeNSView(context: Context) -> NSView {
        let view = Anchor()
        gaze.view = view
        return view
    }
    func updateNSView(_ view: NSView, context: Context) { gaze.view = view }
}
