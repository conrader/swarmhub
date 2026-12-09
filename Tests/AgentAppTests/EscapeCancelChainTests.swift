import AppKit
import QuartzCore
import SwiftUI
import Testing
@testable import AgentApp

private final class KeyableEscapeTestWindow: NSWindow {
    override var canBecomeKey: Bool { true }
    override var canBecomeMain: Bool { true }
    override var isKeyWindow: Bool { true }
}

@MainActor
@Suite(.serialized)
struct EscapeCancelChainTests {
    private static func makeEscapeEvent(in window: NSWindow) throws -> NSEvent {
        try #require(NSEvent.keyEvent(
            with: .keyDown,
            location: .zero,
            modifierFlags: [],
            timestamp: ProcessInfo.processInfo.systemUptime,
            windowNumber: window.windowNumber,
            context: nil,
            characters: "\u{1B}",
            charactersIgnoringModifiers: "\u{1B}",
            isARepeat: false,
            keyCode: 53
        ))
    }

    private static func mount<V: View>(_ view: V, size: CGSize = CGSize(width: 720, height: 220)) -> (NSHostingView<V>, KeyableEscapeTestWindow) {
        let app = NSApplication.shared
        app.setActivationPolicy(.regular)

        let host = NSHostingView(rootView: view)
        host.sizingOptions = []
        host.frame = CGRect(origin: .zero, size: size)

        let window = KeyableEscapeTestWindow(
            contentRect: CGRect(origin: NSPoint(x: 120, y: 120), size: size),
            styleMask: [.borderless],
            backing: .buffered,
            defer: false
        )
        window.isReleasedWhenClosed = false
        window.contentView = host
        window.orderFrontRegardless()
        window.makeKey()
        return (host, window)
    }

    private static func pump(_ window: NSWindow, host: NSView, ms: Int = 50) async throws {
        let steps = max(1, ms / 10)
        for _ in 0..<steps {
            window.displayIfNeeded()
            host.layoutSubtreeIfNeeded()
            CATransaction.flush()
            try await Task.sleep(for: .milliseconds(10))
        }
    }

    // MARK: - Priority Policy Unit Tests

    @Test func priorityOrderRespectsPopupsMenusSelectionBeforeCancelChain() {
        // Inactive warm-pooled slot always ignores.
        #expect(ComposerEscapePolicy.decide(
            isHostActive: false, isKeyWindow: true, matchesHostWindow: true,
            hasModalOrSheet: false, hasVisiblePopover: false, hasBlockingOverlay: false,
            hasMarkedText: false, isFieldEditor: false,
            hasSlashMenu: false, hasMentionMenu: false, hasTodoMenu: false,
            hasActiveSelection: false, canCancelChain: true
        ) == .ignore)

        // Priority 1a: Sheet / modal / popover / blocking overlay.
        #expect(ComposerEscapePolicy.decide(
            isHostActive: true, isKeyWindow: true, matchesHostWindow: true,
            hasModalOrSheet: true, hasVisiblePopover: false, hasBlockingOverlay: false,
            hasMarkedText: false, isFieldEditor: false,
            hasSlashMenu: false, hasMentionMenu: false, hasTodoMenu: false,
            hasActiveSelection: false, canCancelChain: true
        ) == .deferToSelectionOrPopup)
        #expect(ComposerEscapePolicy.decide(
            isHostActive: true, isKeyWindow: true, matchesHostWindow: true,
            hasModalOrSheet: false, hasVisiblePopover: true, hasBlockingOverlay: false,
            hasMarkedText: false, isFieldEditor: false,
            hasSlashMenu: false, hasMentionMenu: false, hasTodoMenu: false,
            hasActiveSelection: false, canCancelChain: true
        ) == .deferToSelectionOrPopup)
        #expect(ComposerEscapePolicy.decide(
            isHostActive: true, isKeyWindow: true, matchesHostWindow: true,
            hasModalOrSheet: false, hasVisiblePopover: false, hasBlockingOverlay: true,
            hasMarkedText: false, isFieldEditor: false,
            hasSlashMenu: false, hasMentionMenu: false, hasTodoMenu: false,
            hasActiveSelection: false, canCancelChain: true
        ) == .deferToSelectionOrPopup)

        // Priority 1b: Slash / @mention / #todo menus.
        #expect(ComposerEscapePolicy.decide(
            isHostActive: true, isKeyWindow: true, matchesHostWindow: true,
            hasModalOrSheet: false, hasVisiblePopover: false, hasBlockingOverlay: false,
            hasMarkedText: false, isFieldEditor: false,
            hasSlashMenu: true, hasMentionMenu: false, hasTodoMenu: false,
            hasActiveSelection: false, canCancelChain: true
        ) == .dismissSlashMenu)
        #expect(ComposerEscapePolicy.decide(
            isHostActive: true, isKeyWindow: true, matchesHostWindow: true,
            hasModalOrSheet: false, hasVisiblePopover: false, hasBlockingOverlay: false,
            hasMarkedText: false, isFieldEditor: false,
            hasSlashMenu: false, hasMentionMenu: true, hasTodoMenu: false,
            hasActiveSelection: false, canCancelChain: true
        ) == .dismissMentionMenu)
        #expect(ComposerEscapePolicy.decide(
            isHostActive: true, isKeyWindow: true, matchesHostWindow: true,
            hasModalOrSheet: false, hasVisiblePopover: false, hasBlockingOverlay: false,
            hasMarkedText: false, isFieldEditor: false,
            hasSlashMenu: false, hasMentionMenu: false, hasTodoMenu: true,
            hasActiveSelection: false, canCancelChain: true
        ) == .dismissTodoMenu)

        // Priority 1c: Active transcript/message selection.
        #expect(ComposerEscapePolicy.decide(
            isHostActive: true, isKeyWindow: true, matchesHostWindow: true,
            hasModalOrSheet: false, hasVisiblePopover: false, hasBlockingOverlay: false,
            hasMarkedText: false, isFieldEditor: false,
            hasSlashMenu: false, hasMentionMenu: false, hasTodoMenu: false,
            hasActiveSelection: true, canCancelChain: true
        ) == .deferToSelectionOrPopup)

        // Priority 2: No popup/menu/selection -> cancel chain.
        #expect(ComposerEscapePolicy.decide(
            isHostActive: true, isKeyWindow: true, matchesHostWindow: true,
            hasModalOrSheet: false, hasVisiblePopover: false, hasBlockingOverlay: false,
            hasMarkedText: false, isFieldEditor: false,
            hasSlashMenu: false, hasMentionMenu: false, hasTodoMenu: false,
            hasActiveSelection: false, canCancelChain: true
        ) == .cancelChain)
    }

    // MARK: - Store + Composer Integration Tests

    @Test func escapeCancelsActiveTurnAndClearsAllQueuedMessages() async throws {
        let backend = ScriptedTurnBackend()
        let store = AppStore(storeURL: temporaryStore(), autoStart: false, backendFactory: { _ in backend }, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
        let bot = Bot(name: "Worker", backend: .herdr)
        store.bots = [bot]
        store.selectedBot = bot

        // Start an active turn.
        #expect(store.send(text: "first"))
        try await backend.calls.wait { $0.contains("send:first") }

        // Queue two follow-up messages while the turn is running.
        let q1 = ChatMessage(role: .user, content: "queued one")
        let q2 = ChatMessage(role: .user, content: "queued two")
        bot.messages.append(q1)
        #expect(store.waitForTurn(q1, in: bot, reason: TurnWaitCopy.afterAnswer, predecessor: .independent))
        bot.messages.append(q2)
        #expect(store.waitForTurn(q2, in: bot, reason: TurnWaitCopy.behind, predecessor: .message(q1.id)))
        #expect(store.turns.nextMessages.count == 2)
        #expect(store.hasCancelableChain(in: bot))

        let draft = Binding.constant("")
        let attachments = Binding.constant([ChatAttachment]())
        let composer = ComposerView(
            text: draft,
            attachments: attachments,
            isStreaming: store.isStreaming(in: bot),
            canStop: store.canStop(in: bot),
            send: {},
            stop: { store.stop(bot) },
            hasQueuedChain: store.hasWaitingTurn(in: bot) || store.hasHeldBurst(in: bot),
            cancelChain: { store.cancelMessageChain(in: bot) }
        )
        let (host, window) = Self.mount(composer)
        defer { window.contentView = nil; window.close() }
        try await Self.pump(window, host: host)

        let event = try Self.makeEscapeEvent(in: window)
        _ = EditorMonitorBox.dispatchForTesting(event, in: window)
        try await Self.pump(window, host: host)

        // Active turn is stopped (either stopping or already ended) and all queued follow-ups are cleared.
        #expect(!store.isStreaming(in: bot))
        let hasStoppedRow = bot.messages.contains(where: { $0.role == .assistant && $0.turnState == .stopped })
        #expect(hasStoppedRow)
        #expect(store.turns.nextMessages.isEmpty)
        #expect(!store.hasWaitingTurn(in: bot))
        #expect(q1.metadata[TurnWaitCopy.key] == nil)
        #expect(q2.metadata[TurnWaitCopy.key] == nil)

        // Ending the stopped turn must NOT dispatch any of the cancelled follow-up messages.
        await backend.end()
        try await waitUntil { !store.anyTurnRunning }
        #expect(await backend.calls.all.filter { $0.hasPrefix("send:") } == ["send:first"])
    }

    @Test func escapeWithOpenAutocompleteMenuOnlyDismissesMenuAndKeepsTurnAndQueue() async throws {
        let backend = ScriptedTurnBackend()
        let store = AppStore(storeURL: temporaryStore(), autoStart: false, backendFactory: { _ in backend }, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
        let bot = Bot(name: "Worker", backend: .herdr)
        store.bots = [bot]
        store.selectedBot = bot

        #expect(store.send(text: "running"))
        try await backend.calls.wait { $0.contains("send:running") }

        let queued = ChatMessage(role: .user, content: "follow up")
        bot.messages.append(queued)
        #expect(store.waitForTurn(queued, in: bot, reason: TurnWaitCopy.afterAnswer, predecessor: .independent))
        #expect(store.turns.nextMessages.count == 1)

        // Draft starts with "/" so slashMenu is open.
        var draftText = "/go"
        let composer = ComposerView(
            text: Binding(get: { draftText }, set: { draftText = $0 }),
            attachments: .constant([]),
            isStreaming: true,
            canStop: true,
            send: {},
            stop: { store.stop(bot) },
            hasQueuedChain: true,
            cancelChain: { store.cancelMessageChain(in: bot) },
            wantsFocus: true
        )
        let (host, window) = Self.mount(composer)
        defer { store.stop(bot); window.contentView = nil; window.close() }
        try await Self.pump(window, host: host, ms: 120)

        let event = try Self.makeEscapeEvent(in: window)
        _ = EditorMonitorBox.dispatchForTesting(event, in: window)
        try await Self.pump(window, host: host)

        // Turn and queue must remain intact!
        #expect(store.isStreaming(in: bot))
        #expect(store.turn(in: bot)?.stopping == false)
        #expect(store.turns.nextMessages.count == 1)
    }

    @Test func escapeFromInactiveWarmPooledSlotDoesNotCancelActiveSlot() async throws {
        let backend = ScriptedTurnBackend()
        let store = AppStore(storeURL: temporaryStore(), autoStart: false, backendFactory: { _ in backend }, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
        let activeBot = Bot(name: "Active", backend: .herdr)
        let hiddenBot = Bot(name: "Hidden", backend: .herdr)
        store.bots = [activeBot, hiddenBot]
        store.selectedBot = activeBot

        #expect(store.send(text: "keep running"))
        try await backend.calls.wait { $0.contains("send:keep running") }

        let queued = ChatMessage(role: .user, content: "keep queued")
        activeBot.messages.append(queued)
        #expect(store.waitForTurn(queued, in: activeBot, reason: TurnWaitCopy.afterAnswer, predecessor: .independent))

        // Mount an inactive warm-pooled slot (isActive = false).
        let inactiveBox = PooledHostActiveBox(isActive: false)
        let hiddenComposer = ComposerView(
            text: .constant(""),
            attachments: .constant([]),
            isStreaming: true,
            canStop: true,
            send: {},
            stop: { store.stop(activeBot) },
            hasQueuedChain: true,
            cancelChain: { store.cancelMessageChain(in: activeBot) }
        )
        .environment(\.pooledHostActive, false)
        .environment(\.pooledHostActiveBox, inactiveBox)

        let (host, window) = Self.mount(hiddenComposer)
        defer { store.stop(activeBot); window.contentView = nil; window.close() }
        try await Self.pump(window, host: host)

        let event = try Self.makeEscapeEvent(in: window)
        _ = EditorMonitorBox.dispatchForTesting(event, in: window)
        try await Self.pump(window, host: host)

        // Active bot's turn and queue must NOT be affected.
        #expect(store.isStreaming(in: activeBot))
        #expect(store.turn(in: activeBot)?.stopping == false)
        #expect(store.turns.nextMessages.count == 1)
    }

    @Test func escapeWhenIdleWithOnlyQueuedMessagesClearsQueuedChain() async throws {
        let backend = ScriptedTurnBackend()
        let store = AppStore(storeURL: temporaryStore(), autoStart: false, backendFactory: { _ in backend }, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
        let bot = Bot(name: "Worker", backend: .herdr)
        store.bots = [bot]
        store.selectedBot = bot

        // Idle bot with queued follow-up messages waiting (e.g. held behind a prompt/server queue).
        let q1 = ChatMessage(role: .user, content: "waiting one")
        let q2 = ChatMessage(role: .user, content: "waiting two")
        bot.messages.append(q1)
        #expect(store.waitForTurn(q1, in: bot, reason: TurnWaitCopy.atPrompt, predecessor: .independent))
        bot.messages.append(q2)
        #expect(store.waitForTurn(q2, in: bot, reason: TurnWaitCopy.behind, predecessor: .message(q1.id)))
        #expect(!store.isStreaming(in: bot))
        #expect(store.hasWaitingTurn(in: bot))
        #expect(store.turns.nextMessages.count == 2)

        let composer = ComposerView(
            text: .constant(""),
            attachments: .constant([]),
            isStreaming: false,
            canStop: false,
            send: {},
            stop: { store.stop(bot) },
            hasQueuedChain: store.hasWaitingTurn(in: bot),
            cancelChain: { store.cancelMessageChain(in: bot) }
        )
        let (host, window) = Self.mount(composer)
        defer { window.contentView = nil; window.close() }
        try await Self.pump(window, host: host)

        let event = try Self.makeEscapeEvent(in: window)
        _ = EditorMonitorBox.dispatchForTesting(event, in: window)
        try await Self.pump(window, host: host)

        #expect(store.turns.nextMessages.isEmpty)
        #expect(!store.hasWaitingTurn(in: bot))
        #expect(q1.metadata[TurnWaitCopy.key] == nil)
        #expect(q2.metadata[TurnWaitCopy.key] == nil)
    }
}
