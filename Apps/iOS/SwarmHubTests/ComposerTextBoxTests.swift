import SwiftUI
import Testing
import UIKit
@testable import SwarmHub

@MainActor private final class BoxModel: ObservableObject {
    @Published var draft = ""
    let box = ComposerBox()
}

private struct BoxHost: View {
    @ObservedObject var model: BoxModel
    var body: some View {
        VStack(spacing: 0) {
            Spacer(minLength: 0)
            ComposerTextBox(placeholder: "Message Alpha", text: $model.draft, identifier: "box", box: model.box)
        }
    }
}

/// The box in a real window, as the chat shows it.
@MainActor private final class BoxFixture {
    let model: BoxModel
    let window: UIWindow
    let view: ComposerTextView

    init() async throws {
        let scene = try #require(UIApplication.shared.connectedScenes.compactMap { $0 as? UIWindowScene }.first)
        let model = BoxModel()
        let window = UIWindow(windowScene: scene)
        window.rootViewController = UIHostingController(rootView: BoxHost(model: model))
        window.makeKeyAndVisible()
        window.layoutIfNeeded()
        let view = try #require(model.box.view)
        try #require(view.becomeFirstResponder())
        (self.model, self.window, self.view) = (model, window, view)
    }

    func close() {
        view.resignFirstResponder()
        window.isHidden = true
        window.rootViewController = nil
    }

    /// Lets SwiftUI pass its state to the view, as it does between two taps.
    func settleLayout() async throws {
        for _ in 0..<6 {
            window.layoutIfNeeded()
            try await Task.sleep(for: .milliseconds(16))
        }
    }

    func compose(_ words: String) {
        view.setMarkedText(words, selectedRange: NSRange(location: (words as NSString).length, length: 0))
        view.delegate?.textViewDidChange?(view)
    }

    /// What the chat's send button does with the box.
    func send() -> String {
        let text = model.box.settle() ?? model.draft
        model.box.clear(sent: text)
        model.draft = ""
        return text
    }
}

@MainActor @Suite(.serialized) struct ComposerTextBoxTests {
    @Test func aSendEmptiesTheBoxAtOnceWhileACompositionIsOpen() async throws {
        let f = try await BoxFixture()
        defer { f.close() }
        f.compose("please check the staging server today")
        try #require(f.view.markedTextRange != nil)
        #expect(f.model.draft == "please check the staging server today")

        #expect(f.send() == "please check the staging server today")
        #expect(f.view.text == "")
        #expect(f.view.markedTextRange == nil)
        #expect(f.view.isFirstResponder, "The keyboard stays open")
        #expect(f.send() == "", "A second tap finds nothing to send")
        try await f.settleLayout()
        #expect(f.view.text == "" && f.model.draft == "")
    }

    @Test func theNextWordsAreKept() async throws {
        let f = try await BoxFixture()
        defer { f.close() }
        f.view.insertText("first message here")
        _ = f.send()
        f.view.insertText("a")
        f.view.insertText("nd one more")
        #expect(f.view.text == "and one more")
        try await f.settleLayout()
        #expect(f.view.text == "and one more" && f.model.draft == "and one more")
    }

    @Test func aLateDictationResultDoesNotBringTheSentWordsBack() async throws {
        let f = try await BoxFixture()
        defer { f.close() }
        f.compose("please check the staging server today")
        _ = f.send()
        f.view.insertText("Please check the staging server, today.")
        #expect(f.view.text == "" && f.model.draft == "")
        f.view.insertText("N")
        f.view.insertText("the staging server today")
        #expect(f.view.text == "N" && f.model.draft == "N")
    }

    @Test func aRestoredMessageShowsEvenRightAfterItsSend() async throws {
        let f = try await BoxFixture()
        defer { f.close() }
        f.view.insertText("could not be sent")
        _ = f.send()
        try await f.settleLayout()
        f.model.draft = "could not be sent"
        try await f.settleLayout()
        #expect(f.view.text == "could not be sent")
    }

    @Test func theBoxGrowsToSixLinesAndShrinksBack() async throws {
        let f = try await BoxFixture()
        defer { f.close() }
        try await f.settleLayout()
        /// The height the text itself takes, as the text view lays it out.
        func textHeight() -> CGFloat {
            f.view.sizeThatFits(CGSize(width: f.view.bounds.width, height: .greatestFiniteMagnitude)).height
        }
        let one = f.view.bounds.height
        #expect(abs(one - textHeight()) < 1.5)
        f.view.insertText(Array(repeating: "line", count: 3).joined(separator: "\n"))
        try await f.settleLayout()
        let three = f.view.bounds.height
        #expect(three > one * 1.5 && abs(three - textHeight()) < 1.5)
        f.view.insertText(String(repeating: "\nline", count: 3))
        try await f.settleLayout()
        let six = f.view.bounds.height
        #expect(six > three * 1.5 && abs(six - textHeight()) < 1.5, "All six lines show in full")
        f.view.insertText(String(repeating: "\nline", count: 6))
        try await f.settleLayout()
        #expect(abs(f.view.bounds.height - six) < 1.5, "From the seventh line on the box scrolls")
        #expect(textHeight() > six * 1.5)
        _ = f.send()
        try await f.settleLayout()
        #expect(abs(f.view.bounds.height - one) < 1)
        #expect(f.view.contentOffset.y == 0)
    }

    @Test func voiceOverReadsTheBoxAsAField() async throws {
        let f = try await BoxFixture()
        defer { f.close() }
        #expect(f.view.accessibilityLabel == "Message Alpha")
        #expect(f.view.accessibilityIdentifier == "box")
        #expect(f.view.adjustsFontForContentSizeCategory)
    }
}

@Test func onlySeveralSentWordsAtOnceAreAnEcho() {
    let start = ContinuousClock.now
    let echo = SentTextEcho(sent: "Please check the server, then write to me.", now: start)
    func isEcho(_ previous: String, _ next: String, after: Duration = .zero) -> Bool {
        echo.isEcho(from: previous, to: next, now: start + after)
    }
    #expect(isEcho("", "please check the server then write to me"))
    #expect(isEcho("", "Then write to me"))
    #expect(isEcho("Ok ", "Ok check the server"))
    #expect(!isEcho("", "server"), "One word can be a suggestion or a swipe")
    #expect(!isEcho("", "please check the calendar"))
    #expect(!isEcho("", "Please check the server, then write to me. And call."), "New words are never dropped")
    #expect(!isEcho("", "please check the server", after: SentTextEcho.lifetime))
    #expect(SentTextEcho.insertion(from: "abc", to: "abXYc") == "XY")
    #expect(SentTextEcho.insertion(from: "aa", to: "aaa") == "a")
    #expect(SentTextEcho.insertion(from: "abc", to: "") == "")
}
