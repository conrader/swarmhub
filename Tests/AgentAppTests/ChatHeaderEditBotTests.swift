import AppKit
import SwiftUI
import Testing
@testable import AgentApp

/// A bot's name and avatar are edited from the bar above its chat too, not only from the sidebar's context menu (#todo-6737).
@Suite(.serialized) @MainActor struct ChatHeaderEditBotTests {
    private func chat(_ bot: Bot) -> ServerFixture {
        let fixture = ServerFixture { _ in (404, [:]) }
        fixture.store.launchWorkEnabled = false
        fixture.store.bots = [bot]
        fixture.store.selectedBot = bot
        return fixture
    }

    @Test func theNameInTheHeaderOpensTheBotsSettings() async throws {
        let bot = Bot(name: "Fixture", title: "Reviewer", backend: .herdr)
        let fixture = chat(bot), store = fixture.store
        try await withAccessibleBlock(ChatView(bot: bot).frame(height: 460), fixture: fixture) { host in
            try await waitUntil(timeout: .seconds(5)) { host.layoutSubtreeIfNeeded(); return element("chat.bot.edit", in: host) != nil }
            let button = try #require(element("chat.bot.edit", in: host))
            #expect(button.accessibilityRole?() == .button)
            #expect(button.accessibilityLabel?() == SimpleCopy.changeNameOrAvatar)
            let value: String? = button.accessibilityValue?()
            #expect(value == "Fixture, Reviewer")
            #expect(store.editingBot == nil)
            #expect(button.accessibilityPerformPress?() == true)
            try await waitUntil(timeout: .seconds(5)) { store.editingBot === bot }
        }
    }

    /// The header is the window's drag strip: a click on the name must reach the button under the pointer.
    @Test func aMouseClickOnTheNameIsNotTakenByTheDragStrip() async throws {
        let bot = Bot(name: "Fixture", title: "Reviewer", backend: .herdr)
        let fixture = chat(bot), store = fixture.store
        try await withAccessibleBlock(ChatView(bot: bot).frame(height: 460), fixture: fixture) { host in
            let window = try #require(host.window)
            try await waitUntil(timeout: .seconds(5)) {
                host.layoutSubtreeIfNeeded()
                return ChromeProbes.frames(in: window)["chat_edit_bot"] != nil
            }
            let frames = ChromeProbes.frames(in: window)
            let name = try #require(frames["chat_edit_bot"])
            let header = try #require(frames["chat_header"])
            let actions = try #require(frames["chat_actions"])
            #expect(abs(header.height - 54) <= 0.5 && header.contains(name), "\(name) in \(header)")
            #expect(name.maxX < actions.minX, "The rest of the header still drags the window")

            let point = NSPoint(x: name.midX, y: window.frame.height - name.midY)
            let root = try #require(window.contentView?.superview)
            #expect(!(root.hitTest(point) is WindowDragView))
            for type in [NSEvent.EventType.leftMouseDown, .leftMouseUp] {
                window.sendEvent(try #require(NSEvent.mouseEvent(
                    with: type, location: point, modifierFlags: [], timestamp: ProcessInfo.processInfo.systemUptime,
                    windowNumber: window.windowNumber, context: nil, eventNumber: 0, clickCount: 1,
                    pressure: type == .leftMouseDown ? 1 : 0)))
            }
            try await waitUntil(timeout: .seconds(5)) { store.editingBot === bot }
        }
    }

    @Test func theActionsMenuOpensTheSameSettings() async throws {
        let bot = Bot(name: "Fixture", backend: .herdr)
        let fixture = chat(bot), store = fixture.store
        try await withAccessibleBlock(ChatView(bot: bot).frame(height: 460), fixture: fixture) { host in
            try await waitUntil(timeout: .seconds(5)) { host.layoutSubtreeIfNeeded(); return element("chat.actions", in: host) != nil }
            let menu = try #require(element("chat.actions", in: host))
            let edit = try #require((menu.accessibilityCustomActions?() ?? []).first { $0.name == SimpleCopy.changeNameOrAvatar })
            #expect(edit.handler?() == true)
            #expect(store.editingBot === bot)
        }
    }

    @Test func theNameIsReadWithWhatStandsUnderIt() {
        func value(_ title: String, _ change: ChatHeaderTitle.ModelChange? = nil) -> String {
            ChatHeaderTitle(name: "Fixture", title: title, modelChange: change) {}.spokenValue
        }
        #expect(value("") == "Fixture")
        #expect(value("Reviewer") == "Fixture, Reviewer")
        #expect(value("Reviewer", .init(current: "Sonnet", next: "Sol")) == "Fixture, Sonnet → Sol")
    }

    @Test func theLabelIsTranslatedInEveryLanguage() {
        let key = "Change name or avatar"
        #expect(L10n.tr(key, locale: "en") == key)
        for locale in L10n.supportedLocales where locale != "en" {
            #expect(L10n.tr(key, locale: locale) != key, "\(locale) shows the English label")
        }
    }
}
