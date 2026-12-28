import SwiftUI
import UIKit

/// A multi-line message box that is empty in the moment a message leaves it.
///
/// `TextField(axis: .vertical)` keeps its own text while the keyboard still composes: with dictation or marked text
/// open, setting the bound string to "" emptied the draft but left the sent words on screen. This box owns its
/// `UITextView`, so `ComposerBox.clear(sent:)` can end the composition and empty the view itself.
struct ComposerTextBox: UIViewRepresentable {
    let placeholder: String
    @Binding var text: String
    var lines: ClosedRange<Int> = 1...6
    let identifier: String
    let box: ComposerBox

    func makeCoordinator() -> Coordinator { Coordinator() }

    func makeUIView(context: Context) -> ComposerTextView {
        let view = ComposerTextView()
        view.delegate = context.coordinator
        view.accessibilityIdentifier = identifier
        context.coordinator.text = $text
        context.coordinator.box = box
        view.show(text)
        box.view = view
        return view
    }

    func updateUIView(_ view: ComposerTextView, context: Context) {
        context.coordinator.text = $text
        context.coordinator.box = box
        box.view = view
        view.prompt = placeholder
        if view.isEditable != context.environment.isEnabled {
            let disabling = !context.environment.isEnabled
            context.coordinator.inViewUpdate = true
            view.isEditable = context.environment.isEnabled
            context.coordinator.inViewUpdate = false
            if disabling {
                let target = box
                Task { @MainActor in target.endMention() }
            }
        }
        // Only a change made outside the box is written to it. Writing on every pass would break a composition.
        if text != view.shown { view.show(text) }
    }

    func sizeThatFits(_ proposal: ProposedViewSize, uiView view: ComposerTextView, context: Context) -> CGSize? {
        guard let width = proposal.width else { return nil }
        return CGSize(width: width, height: view.height(for: width, lines: lines))
    }

    @MainActor final class Coordinator: NSObject, UITextViewDelegate {
        var text: Binding<String>?
        var box: ComposerBox?
        var inViewUpdate = false

        func textViewDidChange(_ textView: UITextView) {
            guard let view = textView as? ComposerTextView else { return }
            if view.acceptChange(), text?.wrappedValue != view.shown { text?.wrappedValue = view.shown }
            if !inViewUpdate { box?.readMention() }
        }

        func textViewDidChangeSelection(_ textView: UITextView) {
            if !inViewUpdate { box?.readMention() }
        }

        func textViewDidBeginEditing(_ textView: UITextView) {
            #if DEBUG
            (textView as? ComposerTextView)?.openCompositionForUITest()
            #endif
            if !inViewUpdate { box?.readMention() }
        }

        func textViewDidEndEditing(_ textView: UITextView) {
            if inViewUpdate {
                let target = box
                Task { @MainActor in target?.endMention() }
            } else {
                box?.endMention()
            }
        }
    }
}

/// The chat's hold on its message box: SwiftUI state alone cannot end a dictation, and does not know the caret.
@MainActor @Observable final class ComposerBox {
    @ObservationIgnored fileprivate(set) weak var view: ComposerTextView?
    /// The `@name` being typed at the caret, while the box has the keyboard.
    private(set) var mention: BotMention.Typed?

    /// The words on screen, with an open composition accepted as it stands.
    func settle() -> String? { view?.settle() }

    /// Empties the box now, and keeps a late result of the ended dictation from putting `sent` back.
    func clear(sent: String) {
        view?.clear(sent: sent)
        endMention()
    }

    /// Ends a dictation, so that a voice recording gets the microphone. The keyboard stays as it is.
    func endComposition() { view?.endComposition() }

    /// Writes `@name ` in place of the mention being typed. The keyboard stays open.
    func completeMention(with name: String) {
        guard let view, view.isEditable, let typed = view.typedMention else { return }
        view.complete(typed, with: name)
        // A longer name can begin with the chosen one. The choice is made, so nothing more is offered for it.
        endMention()
    }

    fileprivate func readMention() {
        guard let view, !view.writing else { return }
        guard view.isFirstResponder, view.isEditable else {
            endMention()
            return
        }
        let typed = view.typedMention
        if mention != typed { mention = typed }
    }

    fileprivate func endMention() {
        if mention != nil { mention = nil }
    }
}

final class ComposerTextView: UITextView {
    /// The text last exchanged with the draft, by typing or by `show`.
    private(set) var shown = ""
    private var echo: SentTextEcho?
    /// True while the app itself changes the text: ending a composition reports the old words as typing.
    fileprivate private(set) var writing = false
    private let placeholderLabel = UILabel()
    /// Takes the keyboard for a moment, so it stays open while the dictation or correction of this box ends.
    private let parking = UITextView(frame: .zero)

    var prompt = "" {
        didSet {
            guard prompt != oldValue else { return }
            placeholderLabel.text = prompt
            accessibilityLabel = prompt
        }
    }

    init() {
        super.init(frame: .zero, textContainer: nil)
        parking.isScrollEnabled = false
        backgroundColor = .clear
        font = .preferredFont(forTextStyle: .body)
        adjustsFontForContentSizeCategory = true
        textContainerInset = UIEdgeInsets(top: 8, left: 12, bottom: 8, right: 12)
        textContainer.lineFragmentPadding = 0
        alwaysBounceVertical = false
        setContentCompressionResistancePriority(.defaultLow, for: .horizontal)

        placeholderLabel.font = font
        placeholderLabel.adjustsFontForContentSizeCategory = true
        placeholderLabel.textColor = .placeholderText
        placeholderLabel.isAccessibilityElement = false
        addSubview(placeholderLabel)

        parking.isAccessibilityElement = false
        parking.accessibilityElementsHidden = true
        parking.alpha = 0
        addSubview(parking)
    }

    @available(*, unavailable) required init?(coder: NSCoder) { fatalError("init(coder:) is not used") }

    // MARK: Text

    /// Writes text that did not come from the keyboard: a restored draft, or nothing after a send.
    func show(_ next: String) {
        echo = nil
        write(next)
    }

    func settle() -> String {
        if markedTextRange != nil { unmarkText() }
        shown = text ?? ""
        return shown
    }

    func clear(sent: String) {
        writing = true
        defer { writing = false }
        endComposition()
        write("")
        echo = SentTextEcho(sent: sent)
    }

    /// A dictation belongs to the first responder and ends with it. Both steps run in one pass of the main thread, so no
    /// key is lost and the keyboard does not move.
    func endComposition() {
        guard isFirstResponder else { return }
        UIView.performWithoutAnimation {
            if parking.becomeFirstResponder() { becomeFirstResponder() }
        }
        parking.text = ""
    }

    /// Called for each change of the text view. Returns whether the draft should take it.
    func acceptChange() -> Bool {
        guard !writing else { return false }
        let next = text ?? ""
        if let echo, echo.isEcho(from: shown, to: next) {
            write(shown)
            return false
        }
        shown = next
        textChanged()
        return true
    }

    /// The `@name` that ends at the caret. Nothing is typed while words are selected.
    var typedMention: BotMention.Typed? {
        let selected = selectedRange
        guard selected.length == 0 else { return nil }
        let compositionEnd = markedTextRange.map { offset(from: beginningOfDocument, to: $0.end) }
        return BotMention.typed(in: text ?? "", caret: selected.location, compositionEnd: compositionEnd)
    }

    func complete(_ typed: BotMention.Typed, with name: String) {
        let done = BotMention.complete(typed, with: name)
        write(done.text)
        selectedRange = NSRange(location: done.caret, length: 0)
        scrollRangeToVisible(selectedRange)
        // The text view reports only the person's own changes. The draft has to take this one too.
        delegate?.textViewDidChange?(self)
    }

    /// Pasting the sent words again is the person's choice.
    override func paste(_ sender: Any?) {
        echo = nil
        super.paste(sender)
    }

    private func write(_ next: String) {
        let outer = writing
        writing = true
        if markedTextRange != nil { unmarkText() }
        if text != next { text = next }
        writing = outer
        shown = next
        textChanged()
    }

    private func textChanged() {
        placeholderLabel.isHidden = !(text ?? "").isEmpty
        invalidateIntrinsicContentSize()
        setNeedsLayout()
    }

    // MARK: Layout

    func height(for width: CGFloat, lines: ClosedRange<Int>) -> CGFloat {
        // The text view sets its lines apart by the font's leading as well. Without it the sixth line was cut off.
        let line = font.map { $0.lineHeight + max(0, $0.leading) } ?? 0
        let insets = textContainerInset.top + textContainerInset.bottom
        let least = line * CGFloat(lines.lowerBound) + insets
        // SwiftUI also asks with no width and with an endless one, to see how far the box can stretch.
        guard width.isFinite, width > textContainerInset.left + textContainerInset.right else { return least.rounded(.up) }
        let needed = sizeThatFits(CGSize(width: width, height: .greatestFiniteMagnitude)).height
        let most = line * CGFloat(lines.upperBound) + insets
        return min(max(needed, least), most).rounded(.up)
    }

    override func layoutSubviews() {
        super.layoutSubviews()
        let inset = textContainerInset
        let size = placeholderLabel.intrinsicContentSize
        placeholderLabel.frame = CGRect(x: inset.left, y: inset.top,
                                        width: max(0, bounds.width - inset.left - inset.right), height: size.height)
        // The caret scrolls a new line into view before the box has grown for it.
        if contentSize.height <= bounds.height + 1, contentOffset.y != 0, !isDragging { contentOffset.y = 0 }
    }

    #if DEBUG
    /// `-ComposerMarkedText WORDS` opens a composition as dictation and input methods do. A UI test cannot do it itself.
    func openCompositionForUITest() {
        guard shown.isEmpty, echo == nil,
              let words = UserDefaults.standard.string(forKey: "ComposerMarkedText"), !words.isEmpty else { return }
        setMarkedText(words, selectedRange: NSRange(location: (words as NSString).length, length: 0))
        delegate?.textViewDidChange?(self)
    }
    #endif
}

/// Recognises a dictation result that arrives after its words were sent. Two or more of the sent words arriving in one
/// change are the dictation's: typing, swiping and suggestions add one word at a time, and a paste is let through.
struct SentTextEcho {
    static let lifetime: Duration = .seconds(5)
    private let words: [String]
    private let expires: ContinuousClock.Instant

    init(sent: String, now: ContinuousClock.Instant = .now) {
        words = Self.words(in: sent)
        expires = now + Self.lifetime
    }

    func isEcho(from previous: String, to next: String, now: ContinuousClock.Instant = .now) -> Bool {
        guard now < expires else { return false }
        let added = Self.words(in: Self.insertion(from: previous, to: next))
        guard added.count >= 2, added.count <= words.count else { return false }
        return (0...(words.count - added.count)).contains { Array(words[$0..<($0 + added.count)]) == added }
    }

    /// What `next` has between the beginning and the end it shares with `previous`.
    static func insertion(from previous: String, to next: String) -> String {
        let start = zip(previous, next).prefix { $0 == $1 }.count
        let rest = previous.dropFirst(start)
        let end = zip(rest.reversed(), next.dropFirst(start).reversed()).prefix { $0 == $1 }.count
        return String(next.dropFirst(start).dropLast(end))
    }

    /// Words without case and punctuation: the final result of a dictation often corrects both.
    private static func words(in text: String) -> [String] {
        var words: [String] = []
        text.enumerateSubstrings(in: text.startIndex..., options: .byWords) { word, _, _, _ in
            if let word { words.append(word.lowercased()) }
        }
        return words
    }
}
