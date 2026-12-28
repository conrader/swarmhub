import SwiftUI
import Testing
import UIKit
@testable import SwarmHub

private func bot(_ name: String, id: String? = nil, main: Bool = false, unread: Int = 0) -> Bot {
    Bot(id: id ?? name.lowercased(), name: name, agentName: name.lowercased(), main: main, template: "codex", model: "",
        instructions: "", unread: unread)
}

/// The mention with the caret at `|`.
private func typed(_ marked: String) -> BotMention.Typed? {
    let parts = marked.components(separatedBy: "|")
    return BotMention.typed(in: parts.joined(), caret: parts[0].utf16.count)
}

/// `marked` after `name` was chosen, with the caret at `|`.
private func completed(_ marked: String, _ name: String) -> String? {
    typed(marked).map { typed in
        let done = BotMention.complete(typed, with: name)
        let text = done.text as NSString
        return text.substring(to: done.caret) + "|" + text.substring(from: done.caret)
    }
}

// MARK: Rules

@Test func anAtSignAtTheStartOfAWordOpensAMention() {
    #expect(typed("@|")?.partial == "")
    #expect(typed("ask @|")?.partial == "")
    #expect(typed("please ask @sw|")?.partial == "sw")
    #expect(typed("please ask @Swarm E|")?.partial == "Swarm E", "Names can have spaces")
    #expect(typed("first line\n@sw|")?.partial == "sw")
    #expect(typed("(@sw|")?.partial == "sw")
    #expect(typed("cc user@example.com and @sw|")?.partial == "sw")
    #expect(typed("👩‍👩‍👧 @sw|")?.range == NSRange(location: 9, length: 3), "Ranges count as the text view does")
}

@Test func otherAtSignsOpenNothing() {
    for text in ["|", "hello|", "user@example.com|", "mail user@sw|", "@ |", "a @ b|", "@@|", "@sw\nnext line|", "|@sw"] {
        #expect(typed(text) == nil, "\(text)")
    }
    #expect(BotMention.typed(in: "@sw", caret: 9) == nil)
}

@Test func aMentionIsReadAtTheCaretNotAtTheEnd() {
    #expect(typed("ask @sw| about the release")?.partial == "sw")
    #expect(typed("@sw| and @fin")?.partial == "sw")
    #expect(typed("hey @|please look")?.partial == "", "A mention can go in front of a word")
}

@Test func suggestionsMatchTheBeginningOfTheNameInAnyCase() {
    let all = BotMention.candidates(from: [bot("Jarvis", main: true), bot("Swarm Efficiency"), bot("Finance Controller")])
    func names(_ partial: String) -> [String] { BotMention.suggestions(for: partial, in: all).map(\.name) }
    #expect(names("") == ["Jarvis", "Finance Controller", "Swarm Efficiency"])
    #expect(names("sw") == ["Swarm Efficiency"])
    #expect(names("SWARM E") == ["Swarm Efficiency"])
    #expect(names("eff").isEmpty)
    #expect(names("jarvis").isEmpty, "The name is complete")
    #expect(names("Jarvis please").isEmpty)
}

@Test func candidatesKeepTheirPlacesAndTellSharedNamesApart() {
    let first = "1A2B3C4D-0000-0000-0000-000000000000", second = "5e6f7a8b-0000-0000-0000-000000000000"
    let bots = [bot("Zoe", unread: 3), bot("atlas", id: second), bot("Atlas", id: first), bot("Main", main: true)]
    let names = BotMention.candidates(from: bots).map(\.name)
    #expect(names == ["Main", "Atlas#1a2b3c4d", "atlas#5e6f7a8b", "Zoe"], "Unread messages do not move a row")
    #expect(BotMention.candidates(from: bots.reversed()).map(\.name) == names)
}

@Test func aChosenNameReplacesWhatWasTyped() {
    #expect(completed("@|", "Swarm Efficiency") == "@Swarm Efficiency |")
    #expect(completed("please ask @sw|", "Swarm Efficiency") == "please ask @Swarm Efficiency |")
    #expect(completed("cc user@example.com and @sw|", "Swarm Efficiency") == "cc user@example.com and @Swarm Efficiency |")
    #expect(completed("ask @sw| about it", "Swarm Efficiency") == "ask @Swarm Efficiency |about it", "One space, not two")
    #expect(completed("ask @sw|\nthen stop", "Swarm Efficiency") == "ask @Swarm Efficiency |\nthen stop")
    #expect(completed("hey @|please look", "Zoe") == "hey @Zoe |please look")
    #expect(completed("👩‍👩‍👧 @sw|, ok", "Swarm Efficiency") == "👩‍👩‍👧 @Swarm Efficiency |, ok")
    #expect(completed("ask @Swarm Eff|iciency now", "Swarm Efficiency") == "ask @Swarm Efficiency |now", "The name is not doubled")
    #expect(completed("@A|lso", "Al") == "@Al |lso", "A longer word is not part of the name")
}

@Test func wordsTheKeyboardPredictsBehindTheCaretAreReplacedToo() throws {
    let typed = try #require(BotMention.typed(in: "ask @swift", caret: 7, compositionEnd: 10))
    #expect(typed.partial == "sw")
    #expect(BotMention.complete(typed, with: "Swarm Efficiency").text == "ask @Swarm Efficiency ")
    #expect(typed.stands(in: "ask @sw") && typed.stands(in: "ask @swift"))
    #expect(!typed.stands(in: "") && !typed.stands(in: "ask someone else"))
}

// MARK: Rendering

@Test func aMentionReadsTheSameInTheTranscript() {
    let sent = "@Swarm Efficiency please check with @Atlas#1a2b3c4d"
    let line = Transcript.task(sent, id: "u1", at: 1, state: "sent")
    #expect(line?.role == .person && line?.text == sent)

    #expect(Transcript.blocks(sent) == [.text(sent)])
    let reply = TranscriptRenderCache.inlineMarkdown(sent)
    #expect(String(reply.characters) == sent)
    #expect(reply.runs.allSatisfy { $0.link == nil })
}

// MARK: The box and the list in a window

@MainActor private final class MentionModel: ObservableObject {
    @Published var draft = ""
    let box = ComposerBox()
    var listHeight: CGFloat = 0
}

private struct MentionHost: View {
    @ObservedObject var model: MentionModel
    var body: some View {
        VStack(spacing: 0) {
            Spacer(minLength: 0)
            VStack(spacing: 0) { BotMentionList(box: model.box, draft: model.draft) }
                .onGeometryChange(for: CGFloat.self) { $0.size.height } action: { model.listHeight = $0 }
                .layoutPriority(1)
            ComposerTextBox(placeholder: "Message Alpha", text: $model.draft, identifier: "box", box: model.box)
        }
        .dynamicTypeSize(.large)
    }
}

@MainActor private final class MentionFixture {
    let model: MentionModel
    let window: UIWindow
    let view: ComposerTextView

    init(bots: [Bot]) async throws {
        let scene = try #require(UIApplication.shared.connectedScenes.compactMap { $0 as? UIWindowScene }.first)
        let store = MobileStore(api: WorkspaceAPI(base: URL(string: "https://mentions.test")!, token: "fixture"),
                                journalDirectory: FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString))
        store.bots = bots
        let model = MentionModel()
        let window = UIWindow(windowScene: scene)
        window.rootViewController = UIHostingController(rootView: MentionHost(model: model).environment(store))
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

    func settleLayout() async throws {
        for _ in 0..<6 {
            window.layoutIfNeeded()
            try await Task.sleep(for: .milliseconds(16))
        }
    }
}

@MainActor @Suite(.serialized) struct BotMentionListTests {
    private static let bots = [bot("Jarvis", main: true), bot("Swarm Efficiency"), bot("Swarm")]

    @Test func typingAnAtSignShowsTheBotsAndAChoiceWritesTheName() async throws {
        let f = try await MentionFixture(bots: Self.bots)
        defer { f.close() }
        try await f.settleLayout()
        #expect(f.model.listHeight == 0)

        f.view.insertText("ask @")
        try await f.settleLayout()
        #expect(f.model.box.mention?.partial == "")
        #expect(abs(f.model.listHeight - 3 * 44) < 1, "A row for each bot")

        f.view.insertText("swarm e")
        try await f.settleLayout()
        #expect(f.model.box.mention?.partial == "swarm e")
        #expect(abs(f.model.listHeight - 44) < 1)

        f.model.box.completeMention(with: "Swarm Efficiency")
        #expect(f.view.text == "ask @Swarm Efficiency " && f.model.draft == "ask @Swarm Efficiency ")
        #expect(f.view.selectedRange == NSRange(location: 22, length: 0))
        #expect(f.view.isFirstResponder, "The keyboard stays open")
        try await f.settleLayout()
        #expect(f.model.listHeight == 0)

        f.view.insertText("to help")
        #expect(f.model.draft == "ask @Swarm Efficiency to help")
    }

    @Test func aMentionInTheMiddleKeepsTheRestAndTheCaret() async throws {
        let f = try await MentionFixture(bots: Self.bots)
        defer { f.close() }
        f.view.insertText("ask about the release")
        f.view.selectedRange = NSRange(location: 4, length: 0)
        f.view.insertText("@sw")
        #expect(f.model.box.mention?.partial == "sw")
        f.model.box.completeMention(with: "Swarm")
        #expect(f.model.box.mention == nil, "“Swarm Efficiency” is not offered after “Swarm” was chosen")
        try await f.settleLayout()
        #expect(f.view.text == "ask @Swarm about the release" && f.model.draft == f.view.text)
        #expect(f.view.selectedRange == NSRange(location: 11, length: 0))
    }

    @Test func aChoiceEndsAnOpenComposition() async throws {
        let f = try await MentionFixture(bots: Self.bots)
        defer { f.close() }
        f.view.setMarkedText("@sw", selectedRange: NSRange(location: 3, length: 0))
        f.view.delegate?.textViewDidChange?(f.view)
        #expect(f.model.box.mention?.partial == "sw")
        f.model.box.completeMention(with: "Swarm")
        #expect(f.view.markedTextRange == nil)
        #expect(f.view.text == "@Swarm " && f.model.draft == "@Swarm ")
    }

    @Test func theListClosesWithTheMessageAndWithTheKeyboard() async throws {
        let f = try await MentionFixture(bots: Self.bots)
        defer { f.close() }
        f.view.insertText("@sw")
        #expect(f.model.box.mention != nil)
        f.model.box.clear(sent: "@sw")
        f.model.draft = ""
        #expect(f.model.box.mention == nil)

        f.view.insertText("@")
        #expect(f.model.box.mention != nil)
        f.view.resignFirstResponder()
        #expect(f.model.box.mention == nil)
        try #require(f.view.becomeFirstResponder())
        #expect(f.model.box.mention?.partial == "", "It is back with the keyboard")
    }
}

@Test func theListIsNamedInEveryLanguage() {
    let names = L10n.supportedLocales.map { L10n.tr("Mention a bot", locale: $0) }
    #expect(names.count == 12 && names.first == "Mention a bot")
    #expect(!names.dropFirst().contains("Mention a bot"))
}
