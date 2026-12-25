import SwarmHubCore
import SwiftUI

/// Colours, type and sizes of a bot's plan. Each app gives its own; the drawing is the same.
public struct TurnPlanStyle {
    /// The sentence and the current step.
    public var text: AnyShapeStyle
    /// Every other step and the marks.
    public var quiet: AnyShapeStyle
    public var card: AnyShapeStyle
    public var line: AnyShapeStyle
    public var failure: AnyShapeStyle
    public var font: Font
    public var noteFont: Font
    /// The least height of something to press.
    public var target: CGFloat
    /// The live card never takes more of the chat than this; a longer list scrolls inside it.
    public var limit: CGFloat

    public init(
        text: AnyShapeStyle = AnyShapeStyle(Color.primary),
        quiet: AnyShapeStyle = AnyShapeStyle(SwarmHubPalette.secondaryText),
        card: AnyShapeStyle = AnyShapeStyle(SwarmHubPalette.raised),
        line: AnyShapeStyle = AnyShapeStyle(SwarmHubPalette.separator),
        failure: AnyShapeStyle = AnyShapeStyle(SwarmHubPalette.failure),
        font: Font = .body,
        noteFont: Font = .footnote,
        target: CGFloat = 44,
        limit: CGFloat = 260
    ) {
        self.text = text
        self.quiet = quiet
        self.card = card
        self.line = line
        self.failure = failure
        self.font = font
        self.noteFont = noteFont
        self.target = target
        self.limit = limit
    }
}

/// The plan of the work going on: the sentence, below it every step. It can be folded to its current step.
public struct TurnPlanCard: View {
    private let plan: TurnPlan
    private let style: TurnPlanStyle
    @State private var folded = false

    public init(plan: TurnPlan, style: TurnPlanStyle) {
        self.plan = plan
        self.style = style
    }

    public var body: some View {
        let shape = RoundedRectangle(cornerRadius: 16, style: .continuous)
        HStack(alignment: .top, spacing: 8) {
            if folded, let current = plan.currentIndex {
                TurnPlanRow(plan: plan, index: current, style: style, oneLine: true)
            } else {
                CappedHeight(limit: style.limit) {
                    ViewThatFits(in: .vertical) {
                        TurnPlanList(plan: plan, style: style)
                        ScrollViewReader { scroll in
                            ScrollView { TurnPlanList(plan: plan, style: style) }
                                .onAppear { show(plan.currentIndex, in: scroll) }
                                .onChange(of: plan.currentIndex) { _, current in show(current, in: scroll) }
                        }
                    }
                }
            }
            fold
        }
        .padding(16)
        .background(style.card, in: shape)
        .overlay { shape.strokeBorder(style.line, lineWidth: 1) }
        .accessibilityElement(children: .contain)
        .accessibilityIdentifier("chat.liveChecklist")
    }

    private func show(_ index: Int?, in scroll: ScrollViewProxy) {
        if let index { scroll.scrollTo(index, anchor: .center) }
    }

    @ViewBuilder private var fold: some View {
        if plan.currentIndex != nil {
            let words = SwarmHubL10n.tr(folded ? "Show the steps" : "Hide the steps")
            Button { folded.toggle() } label: {
                Image(systemName: folded ? "chevron.up" : "chevron.down")
                    .font(.caption.weight(.semibold))
                    .foregroundStyle(style.quiet)
                    .frame(width: 20, height: 20)
                    // The whole corner reacts, and the mark stays small.
                    .contentShape(Rectangle().inset(by: -max(0, (style.target - 20) / 2)))
            }
            .buttonStyle(.plain)
            .help(words)
            .accessibilityLabel(Text(verbatim: words))
            .accessibilityIdentifier("chat.liveChecklist.toggle")
        }
    }
}

/// The finished list under its answer: one quiet line that opens.
public struct TurnPlanSummary: View {
    private let plan: TurnPlan
    private let style: TurnPlanStyle
    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    @State private var open = false

    public init(plan: TurnPlan, style: TurnPlanStyle) {
        self.plan = plan
        self.style = style
    }

    private var mark: String {
        if plan.hasFailed { return "xmark.circle.fill" }
        return plan.isComplete ? "checkmark.circle.fill" : "circle"
    }

    public var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            Button {
                withAnimation(reduceMotion ? nil : .spring(response: 0.38, dampingFraction: 0.86)) { open.toggle() }
            } label: {
                HStack(spacing: 6) {
                    Image(systemName: mark).foregroundStyle(plan.hasFailed ? style.failure : style.quiet)
                    Text(verbatim: plan.summary())
                    Image(systemName: "chevron.right")
                        .font(.caption2.weight(.semibold))
                        .rotationEffect(.degrees(open ? 90 : 0))
                }
                .font(style.noteFont)
                .foregroundStyle(style.quiet)
                .frame(minHeight: style.target)
                .contentShape(Rectangle())
            }
            .buttonStyle(.plain)
            .accessibilityLabel(Text(verbatim: plan.summary()))
            .accessibilityHint(Text(verbatim: SwarmHubL10n.tr(open ? "Hide the steps" : "Show the steps")))
            .accessibilityIdentifier("chat.plan.toggle")
            if open {
                TurnPlanList(plan: plan, style: style)
                    .padding(.bottom, 4)
                    .transition(.opacity)
            }
        }
        .frame(maxWidth: .infinity, alignment: .leading)
    }
}

private struct TurnPlanList: View {
    let plan: TurnPlan
    let style: TurnPlanStyle

    var body: some View {
        VStack(alignment: .leading, spacing: 12) {
            if let intro = plan.intro {
                Text(verbatim: intro)
                    .font(style.font)
                    .foregroundStyle(style.text)
                    .fixedSize(horizontal: false, vertical: true)
                    .accessibilityAddTraits(.isHeader)
            }
            ForEach(Array(plan.steps.indices), id: \.self) { index in
                TurnPlanRow(plan: plan, index: index, style: style)
            }
        }
        .frame(maxWidth: .infinity, alignment: .leading)
    }
}

private struct TurnPlanRow: View {
    let plan: TurnPlan
    let index: Int
    let style: TurnPlanStyle
    var oneLine = false
    @Environment(\.accessibilityReduceMotion) private var reduceMotion

    private var status: TodoStepStatus { plan.status(at: index) }

    /// Everything but done, current and not started says so in words, not only by its mark.
    private var note: String? {
        switch status {
        case .inProgress: plan.isWaiting ? plan.waitingLabel() : nil
        case .failed, .skipped, .unfinished: status.label
        case .pending, .done: nil
        }
    }

    var body: some View {
        HStack(alignment: .firstTextBaseline, spacing: 10) {
            TurnPlanMark(status: status, style: style)
            VStack(alignment: .leading, spacing: 2) {
                // One weight for every status: a step that becomes current must not wrap differently and move the rest.
                Text(verbatim: plan.steps[index].title)
                    .font(style.font)
                    .foregroundStyle(status == .inProgress ? style.text : style.quiet)
                    .strikethrough(status == .skipped)
                    .lineLimit(oneLine ? 1 : nil)
                if let note {
                    Text(verbatim: note)
                        .font(style.noteFont)
                        .foregroundStyle(status == .failed ? style.failure : style.quiet)
                }
            }
            .fixedSize(horizontal: false, vertical: true)
            .frame(maxWidth: .infinity, alignment: .leading)
        }
        .animation(reduceMotion ? .easeOut(duration: 0.14) : .spring(response: 0.24, dampingFraction: 0.86), value: status)
        .accessibilityElement(children: .ignore)
        .accessibilityLabel(Text(verbatim: plan.steps[index].title))
        .accessibilityValue(Text(verbatim: plan.position(of: index)))
    }
}

/// Done: a filled circle with a tick. Current: a turning ring. Not started: a dashed circle.
private struct TurnPlanMark: View {
    let status: TodoStepStatus
    let style: TurnPlanStyle
    @ScaledMetric(relativeTo: .body) private var size: CGFloat = 17
    @Environment(\.accessibilityReduceMotion) private var reduceMotion

    /// The one small movement of a step that changes; with Reduce Motion it only fades.
    private var change: AnyTransition {
        reduceMotion ? .opacity : .scale(scale: 0.7).combined(with: .opacity)
    }

    var body: some View {
        ZStack { mark.id(status).transition(change) }
            .frame(width: size, height: size)
            // The middle of the mark sits at the middle of the first line's capitals.
            .alignmentGuide(.firstTextBaseline) { $0[VerticalAlignment.center] + size * 0.31 }
            .accessibilityHidden(true)
    }

    @ViewBuilder private var mark: some View {
        switch status {
        case .done: symbol("checkmark.circle.fill").foregroundStyle(style.quiet)
        case .inProgress: TurningRing(still: reduceMotion).foregroundStyle(style.text)
        case .pending: Circle().strokeBorder(style: StrokeStyle(lineWidth: 1.5, dash: [2.5, 2.5])).foregroundStyle(style.quiet)
        case .unfinished: Circle().strokeBorder(lineWidth: 1.5).foregroundStyle(style.quiet)
        case .skipped: symbol("minus.circle").foregroundStyle(style.quiet)
        case .failed: symbol("xmark.circle.fill").foregroundStyle(style.failure)
        }
    }

    private func symbol(_ name: String) -> some View {
        Image(systemName: name).resizable().scaledToFit()
    }
}

/// Drawn from the clock, so its movement never leaks into the layout around it. It stops off screen.
private struct TurningRing: View {
    let still: Bool

    var body: some View {
        TimelineView(.animation(minimumInterval: 1.0 / 30, paused: still)) { moment in
            let turn = moment.date.timeIntervalSinceReferenceDate.truncatingRemainder(dividingBy: 1.2) / 1.2
            Circle()
                .inset(by: 1)
                .trim(from: 0, to: 0.72)
                .stroke(style: StrokeStyle(lineWidth: 2, lineCap: .round))
                .rotationEffect(.degrees(still ? -90 : turn * 360))
        }
    }
}

/// As high as its content, up to `limit`.
private struct CappedHeight: Layout {
    let limit: CGFloat

    func sizeThatFits(proposal: ProposedViewSize, subviews: Subviews, cache: inout ()) -> CGSize {
        guard let content = subviews.first else { return .zero }
        let ideal = content.sizeThatFits(ProposedViewSize(width: proposal.width, height: nil))
        return CGSize(width: proposal.width ?? ideal.width, height: min(ideal.height, limit))
    }

    func placeSubviews(in bounds: CGRect, proposal: ProposedViewSize, subviews: Subviews, cache: inout ()) {
        subviews.first?.place(at: bounds.origin, proposal: ProposedViewSize(bounds.size))
    }
}
