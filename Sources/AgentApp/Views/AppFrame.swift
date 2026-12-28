import SwiftUI

// One frame for everything that opens around the chat: the places inside the main window, the sheets over it and the
// first run. A screen says its title, one sentence and its actions; the frame decides where they sit, how it closes,
// where the search field is, and how "nothing here", "loading" and "failed" look. A Settings pane has its name in the
// window's title row instead (`SettingsPageContainer`).
//
// Nothing here reads `AppStore`, except the button that brings a hidden sidebar back, which only a place shows.

enum FrameMetrics {
    /// The same as the chat and Details headers, so the lines meet when they stand side by side.
    static let headerHeight: CGFloat = 54
    static let padX: CGFloat = ChromeMetrics.headerPadding
    static let contentPadding: CGFloat = 20
    static let controlSpacing: CGFloat = 8
    /// Between two groups, and between the rows of one.
    static let sectionSpacing: CGFloat = 20
    static let rowSpacing: CGFloat = 8
    static let cardCorner: CGFloat = 10
    /// The smallest a sheet with this frame gets; a German title and two actions still fit.
    static let sheetMinimum = CGSize(width: 560, height: 460)
    static let readingWidth: CGFloat = ReadingMetrics.width
    /// The widest a list or grid gets in a place.
    static let placeWidth: CGFloat = 980
}

enum FramePresentation: Equatable {
    /// In the main window, where the chat is. Starts with "Show sidebar" when it is hidden, and moves the window.
    case place
    /// Over a window. Closes with Done.
    case sheet
    /// A page of a window that has its own way to close (the first run, a Settings pane).
    case page
}

extension EnvironmentValues {
    /// Set by whoever presents the view, so that the view itself is the same in a sheet and in the window.
    @Entry var framePresentation = FramePresentation.sheet
    /// How a place closes. In the main window `dismiss` would close the window itself.
    @Entry var frameClose: (@MainActor () -> Void)?
}

/// The frame: header, an optional row under it (a search field, a view switch), a hairline, and the content.
struct AppFrame<Actions: View, Bar: View, Content: View>: View {
    let title: String
    var subtitle: String?
    var symbol: String?
    /// Set while the screen shows one item of its list.
    var back: (@MainActor () -> Void)?
    @ViewBuilder let actions: () -> Actions
    @ViewBuilder let bar: () -> Bar
    @ViewBuilder let content: () -> Content
    @Environment(\.framePresentation) private var presentation

    init(title: String, subtitle: String? = nil, symbol: String? = nil, back: (@MainActor () -> Void)? = nil,
         @ViewBuilder actions: @escaping () -> Actions, @ViewBuilder bar: @escaping () -> Bar,
         @ViewBuilder content: @escaping () -> Content) {
        self.title = title; self.subtitle = subtitle; self.symbol = symbol; self.back = back
        self.actions = actions; self.bar = bar; self.content = content
    }

    var body: some View {
        VStack(spacing: 0) {
            FrameHeader(title: title, subtitle: subtitle, symbol: symbol, back: back, actions: actions)
            if Bar.self != EmptyView.self {
                bar().padding(.horizontal, FrameMetrics.padX).padding(.bottom, 10)
                    .frame(maxWidth: .infinity, alignment: .leading)
            }
            Rectangle().fill(AppColor.separator).frame(height: 0.5).accessibilityHidden(true)
            content().frame(maxWidth: .infinity, maxHeight: .infinity)
        }
        .frame(minWidth: presentation == .sheet ? FrameMetrics.sheetMinimum.width : nil,
               idealWidth: presentation == .sheet ? 680 : nil,
               minHeight: presentation == .sheet ? FrameMetrics.sheetMinimum.height : nil,
               idealHeight: presentation == .sheet ? 560 : nil)
        .background(presentation == .page ? AppColor.panel : AppColor.chat)
    }
}

extension AppFrame where Bar == EmptyView {
    init(title: String, subtitle: String? = nil, symbol: String? = nil, back: (@MainActor () -> Void)? = nil,
         @ViewBuilder actions: @escaping () -> Actions, @ViewBuilder content: @escaping () -> Content) {
        self.init(title: title, subtitle: subtitle, symbol: symbol, back: back, actions: actions, bar: { EmptyView() }, content: content)
    }
}

/// Title and one sentence at the left, actions and the way out at the right, always in this order.
struct FrameHeader<Actions: View>: View {
    let title: String
    var subtitle: String?
    var symbol: String?
    var back: (@MainActor () -> Void)?
    @ViewBuilder let actions: () -> Actions
    @Environment(\.framePresentation) private var presentation

    var body: some View {
        HStack(spacing: FrameMetrics.controlSpacing) {
            if presentation == .place { ShowSidebarItem() }
            if let back {
                Button(L10n.tr("Back"), systemImage: "chevron.left", action: back)
                    .labelStyle(.iconOnly).buttonStyle(.appleIcon)
                    .help(L10n.tr("Back")).keyboardShortcut("[", modifiers: .command)
                    .accessibilityIdentifier("frame.back")
            } else if let symbol {
                Image(systemName: symbol).font(.system(size: 15, weight: .medium)).foregroundStyle(.secondary)
                    .frame(width: 22).accessibilityHidden(true)
            }
            VStack(alignment: .leading, spacing: 1) {
                Text(title).font(.headline).lineLimit(1).accessibilityAddTraits(.isHeader)
                if let subtitle, !subtitle.isEmpty {
                    Text(subtitle).font(.caption).foregroundStyle(AppColor.secondaryText).lineLimit(1).help(subtitle)
                }
            }
            Spacer(minLength: FrameMetrics.controlSpacing)
            HStack(spacing: FrameMetrics.controlSpacing) { actions() }.fixedSize()
            FrameCloseButton()
        }
        .padding(.horizontal, FrameMetrics.padX)
        .frame(height: FrameMetrics.headerHeight)
        .modifier(FrameDragStrip(active: presentation == .place))
    }
}

private struct FrameDragStrip: ViewModifier {
    let active: Bool
    func body(content: Content) -> some View {
        if active { content.windowDragStrip(probe: "place_header") } else { content }
    }
}

/// The one way out: Done on a sheet, a cross in the window, Esc for both.
struct FrameCloseButton: View {
    @Environment(\.framePresentation) private var presentation
    @Environment(\.frameClose) private var close
    @Environment(\.dismiss) private var dismiss

    var body: some View {
        switch presentation {
        case .sheet:
            Button(L10n.tr("Done")) { if let close { close() } else { dismiss() } }
                .buttonStyle(.appleSecondary).keyboardShortcut(.cancelAction)
                .accessibilityIdentifier("frame.close")
        case .place:
            Button(L10n.tr("Close"), systemImage: "xmark") { close?() }
                .labelStyle(.iconOnly).buttonStyle(.appleIcon).keyboardShortcut(.cancelAction)
                .help(L10n.tr("Close")).accessibilityIdentifier("frame.close")
        case .page: EmptyView()
        }
    }
}

/// Refresh keeps its place while it works: the arrow turns into the spinner and nothing beside it moves.
struct FrameRefreshButton: View {
    let busy: Bool
    var disabled = false
    let action: () -> Void

    var body: some View {
        Button(L10n.tr("Refresh"), systemImage: "arrow.clockwise", action: action)
            .labelStyle(.iconOnly).buttonStyle(.appleIcon)
            .opacity(busy ? 0 : 1)
            .overlay { if busy { ProgressView().controlSize(.small).accessibilityHidden(true) } }
            .disabled(busy || disabled)
            .help(L10n.tr("Refresh")).accessibilityValue(busy ? L10n.tr("Loading…") : "")
            .accessibilityIdentifier("frame.refresh")
    }
}

/// The search field of a frame and of the Settings sidebar. ⌘F moves into it, Esc empties it before it closes anything.
struct FrameSearchField: View {
    let prompt: String
    @Binding var text: String
    @FocusState private var focused: Bool

    var body: some View {
        HStack(spacing: 6) {
            Image(systemName: "magnifyingglass").foregroundStyle(AppColor.secondaryText).accessibilityHidden(true)
            TextField(prompt, text: $text).textFieldStyle(.plain).focused($focused).accessibilityLabel(prompt)
                .onExitCommand { if text.isEmpty { focused = false } else { text = "" } }
            if !text.isEmpty {
                Button(L10n.tr("Clear search"), systemImage: "xmark.circle.fill") { text = "" }
                    .labelStyle(.iconOnly).buttonStyle(.plain).foregroundStyle(.secondary).help(L10n.tr("Clear search"))
            }
        }
        .font(.callout).padding(.horizontal, 8).frame(height: 28)
        .background(AppColor.raised, in: RoundedRectangle(cornerRadius: 7, style: .continuous))
        .editorOutline(focused: focused, corner: 7)
        .logsSearchTyping(text)
        .background {
            Button("") { focused = true }.keyboardShortcut("f", modifiers: .command).opacity(0).accessibilityHidden(true)
        }
    }
}

/// A screen that has nothing to list: still loading, nothing yet, or something failed. One look for all three.
struct FrameStateView: View {
    enum Kind: Equatable { case loading, empty, failed }
    let kind: Kind
    var symbol = "tray"
    let title: String
    var detail: String?
    var actionTitle: String?
    var action: (() -> Void)?

    var body: some View {
        VStack(spacing: 10) {
            switch kind {
            case .loading: ProgressView().controlSize(.regular)
            case .empty, .failed:
                Image(systemName: kind == .failed ? "exclamationmark.triangle" : symbol)
                    .font(.system(size: 28, weight: .regular))
                    .foregroundStyle(kind == .failed ? AnyShapeStyle(AppColor.caution) : AnyShapeStyle(.secondary))
                    .accessibilityHidden(true)
            }
            VStack(spacing: 4) {
                Text(title).font(kind == .loading ? .callout : .headline)
                    .foregroundStyle(kind == .loading ? AnyShapeStyle(.secondary) : AnyShapeStyle(.primary))
                if let detail, !detail.isEmpty {
                    Text(detail).font(.callout).foregroundStyle(AppColor.secondaryText)
                }
            }
            .multilineTextAlignment(.center).fixedSize(horizontal: false, vertical: true)
            .accessibilityElement(children: .combine)
            if let actionTitle, let action {
                Button(actionTitle, action: action).buttonStyle(.appleSecondary).padding(.top, 4)
            }
        }
        .frame(maxWidth: 380).padding(FrameMetrics.contentPadding)
        .frame(maxWidth: .infinity, maxHeight: .infinity)
    }
}

/// One line above a list that is still useful: part of it could not be loaded, or an action failed.
struct FrameNotice: View {
    enum Tone { case info, caution, failure }
    let tone: Tone
    let text: String

    var body: some View {
        HStack(alignment: .firstTextBaseline, spacing: 8) {
            Image(systemName: tone == .info ? "info.circle" : "exclamationmark.triangle.fill")
                .foregroundStyle(tone == .info ? AnyShapeStyle(.secondary) : AnyShapeStyle(tone == .caution ? AppColor.caution : AppColor.failure))
                .accessibilityHidden(true)
            Text(text).font(.callout).foregroundStyle(AppColor.secondaryText)
                .fixedSize(horizontal: false, vertical: true)
                .frame(maxWidth: .infinity, alignment: .leading)
        }
        .padding(10)
        .background(AppColor.raised, in: RoundedRectangle(cornerRadius: FrameMetrics.cardCorner, style: .continuous))
        .accessibilityElement(children: .combine)
    }
}
