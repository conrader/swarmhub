import AppKit
import QuartzCore
import SwiftUI
import Testing
@testable import AgentApp

private final class KeyableComposerTestWindow: NSWindow {
    override var canBecomeKey: Bool { true }
    override var canBecomeMain: Bool { true }
    override var isKeyWindow: Bool { true }
}

@MainActor
@Suite(.serialized)
struct ComposerSwitchFocusTests {
    private static func makeTestStore(bots: [Bot]) -> AppStore {
        let store = AppStore(
            storeURL: temporaryStore(),
            autoStart: false,
            readOnly: true,
            keyStore: InMemoryKeyStore(),
            defaults: isolatedDefaults()
        )
        store.grokBotPresent = false
        store.bots = bots
        return store
    }

    private static func mountWindow(for store: AppStore, size: CGSize = CGSize(width: 1200, height: 740)) -> (NSHostingView<AnyView>, KeyableComposerTestWindow) {
        let app = NSApplication.shared
        app.setActivationPolicy(.regular)

        let root = AnyView(
            ContentView()
                .environmentObject(store)
                .defaultAppStorage(store.defaults)
        )
        let host = NSHostingView(rootView: root)
        host.sizingOptions = []
        host.frame = CGRect(origin: .zero, size: size)

        let window = KeyableComposerTestWindow(
            contentRect: CGRect(origin: NSPoint(x: 100, y: 100), size: size),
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

    private static func pump(_ window: NSWindow, host: NSView, ms: Int = 60) async throws {
        let steps = max(1, ms / 10)
        for _ in 0..<steps {
            window.displayIfNeeded()
            host.layoutSubtreeIfNeeded()
            CATransaction.flush()
            try await Task.sleep(for: .milliseconds(10))
        }
    }

    private static func waitUntilFocused(
        in window: NSWindow,
        host: NSView,
        matching predicate: (NSTextView) -> Bool = { _ in true },
        timeoutSeconds: Double = 3.0
    ) async throws -> NSTextView {
        let deadline = ContinuousClock.now.advanced(by: .seconds(timeoutSeconds))
        while ContinuousClock.now < deadline {
            window.displayIfNeeded()
            host.layoutSubtreeIfNeeded()
            CATransaction.flush()
            if let tv = window.firstResponder as? NSTextView,
               tv.isEditable,
               !tv.isFieldEditor,
               !tv.isHiddenOrHasHiddenAncestor,
               predicate(tv) {
                return tv
            }
            try await Task.sleep(for: .milliseconds(10))
        }
        let visibleTVs = allEditableTextViews(in: host).filter { !$0.isHiddenOrHasHiddenAncestor }
        Issue.record("Timed out waiting for editable NSTextView firstResponder; current firstResponder=\(String(describing: window.firstResponder)) visibleTVs=\(visibleTVs.count)")
        throw WaitTimeout()
    }

    private static func allEditableTextViews(in root: NSView) -> [NSTextView] {
        var result: [NSTextView] = []
        if let tv = root as? NSTextView, tv.isEditable, !tv.isFieldEditor {
            result.append(tv)
        }
        for child in root.subviews {
            result.append(contentsOf: allEditableTextViews(in: child))
        }
        return result
    }

    private static func visibleEditableTextView(in root: NSView) -> NSTextView? {
        allEditableTextViews(in: root).first { !$0.isHiddenOrHasHiddenAncestor }
    }

    private static func typeText(_ text: String, in window: NSWindow) {
        for scalar in text {
            let s = String(scalar)
            if let event = NSEvent.keyEvent(
                with: .keyDown,
                location: .zero,
                modifierFlags: [],
                timestamp: ProcessInfo.processInfo.systemUptime,
                windowNumber: window.windowNumber,
                context: nil,
                characters: s,
                charactersIgnoringModifiers: s,
                isARepeat: false,
                keyCode: 0
            ) {
                window.sendEvent(event)
            }
        }
    }

    private static func pressCommandReturn(in window: NSWindow) {
        if let event = NSEvent.keyEvent(
            with: .keyDown,
            location: .zero,
            modifierFlags: [.command],
            timestamp: ProcessInfo.processInfo.systemUptime,
            windowNumber: window.windowNumber,
            context: nil,
            characters: "\r",
            charactersIgnoringModifiers: "\r",
            isARepeat: false,
            keyCode: 36
        ) {
            window.sendEvent(event)
        }
    }

    private static func clickView(_ view: NSView, in window: NSWindow) {
        let pt = view.convert(NSPoint(x: view.bounds.midX, y: view.bounds.midY), to: nil)
        guard let hit = window.contentView?.hitTest(pt),
              let down = NSEvent.mouseEvent(
                  with: .leftMouseDown,
                  location: pt,
                  modifierFlags: [],
                  timestamp: ProcessInfo.processInfo.systemUptime,
                  windowNumber: window.windowNumber,
                  context: nil,
                  eventNumber: 1,
                  clickCount: 1,
                  pressure: 1
              ),
              let up = NSEvent.mouseEvent(
                  with: .leftMouseUp,
                  location: pt,
                  modifierFlags: [],
                  timestamp: ProcessInfo.processInfo.systemUptime + 0.01,
                  windowNumber: window.windowNumber,
                  context: nil,
                  eventNumber: 2,
                  clickCount: 1,
                  pressure: 0
              ) else { return }

        if NSApp.isActive, NSApp.window(withWindowNumber: window.windowNumber) != nil {
            // `postEvent` stops the innermost run of the main run loop. In a test process that is the one Swift runs its
            // main actor on, and the process then ends with exit code 0 in the middle of the tests. So it is posted
            // from a run of its own.
            CFRunLoopPerformBlock(CFRunLoopGetMain(), CFRunLoopMode.defaultMode.rawValue) {
                MainActor.assumeIsolated {
                    NSApp.postEvent(down, atStart: false)
                    NSApp.postEvent(up, atStart: false)
                }
            }
            CFRunLoopRunInMode(.defaultMode, 0.05, false)
            while let ev = NSApp.nextEvent(matching: [.leftMouseDown, .leftMouseUp], until: Date(timeIntervalSinceNow: 0.05), inMode: .default, dequeue: true) {
                NSApp.sendEvent(ev)
            }
        } else {
            // Headless test runners without a WindowServer connection have windowNumber == 0, so NSApp.sendEvent drops
            // events, and a run over SSH is never the active app, so its first click would only activate it: verify
            // hitTest + acceptsFirstResponder and focus directly.
            if hit.acceptsFirstResponder {
                window.makeFirstResponder(hit)
            }
        }
    }

    // (a) Bot A -> type -> Bot B -> type -> Bot A -> focus & type & send (multiple round-trips A->B->A->C->A)
    @Test func botSwitchRoundTripsRestoreComposerFocusAndAllowTypingAndSend() async throws {
        let botA = Bot(name: "SwarmHub", backend: .mock, messages: [
            ChatMessage(role: .assistant, content: "Hello from A", turnState: .finished)
        ])
        let botB = Bot(name: "Builder", backend: .mock, messages: [
            ChatMessage(role: .assistant, content: "Hello from B", turnState: .finished)
        ])
        let botC = Bot(name: "Reviewer", backend: .mock, messages: [
            ChatMessage(role: .assistant, content: "Hello from C", turnState: .finished)
        ])
        let store = Self.makeTestStore(bots: [botA, botB, botC])
        store.openAndFocusComposer(.bot(botA))

        let (host, window) = Self.mountWindow(for: store)
        defer { window.contentView = nil; window.close() }

        let tvA = try await Self.waitUntilFocused(in: window, host: host)
        Self.typeText("alpha1", in: window)
        try await Self.pump(window, host: host, ms: 60)
        #expect(store.drafts.text(for: botA.id) == "alpha1")
        #expect(store.composerFocusSignal.target == nil)

        // Switch to B and type
        store.openAndFocusComposer(.bot(botB))
        let tvB = try await Self.waitUntilFocused(in: window, host: host) { $0 !== tvA }
        Self.typeText("beta1", in: window)
        try await Self.pump(window, host: host, ms: 60)
        #expect(store.drafts.text(for: botB.id) == "beta1")
        #expect(store.drafts.text(for: botA.id) == "alpha1")

        // Switch BACK to A -> must auto-focus tvA and allow immediate typing + Cmd+Return send without clicking
        store.openAndFocusComposer(.bot(botA))
        let tvAReturn = try await Self.waitUntilFocused(in: window, host: host) { $0 === tvA }
        #expect(tvAReturn === tvA)
        Self.typeText("_back", in: window)
        try await Self.pump(window, host: host, ms: 60)
        #expect(store.drafts.text(for: botA.id) == "alpha1_back")
        #expect(store.composerFocusSignal.target == nil)

        let countBeforeSend = botA.messages.count
        Self.pressCommandReturn(in: window)
        try await Self.pump(window, host: host, ms: 80)
        #expect(store.drafts.text(for: botA.id) == "")
        #expect(botA.messages.count > countBeforeSend)
        #expect(botA.messages.contains { $0.role == .user && $0.content == "alpha1_back" })

        // Switch to C and type
        store.openAndFocusComposer(.bot(botC))
        let tvC = try await Self.waitUntilFocused(in: window, host: host) { $0 !== tvA && $0 !== tvB }
        Self.typeText("gamma1", in: window)
        try await Self.pump(window, host: host, ms: 60)
        #expect(store.drafts.text(for: botC.id) == "gamma1")

        // Switch back to A again
        store.openAndFocusComposer(.bot(botA))
        _ = try await Self.waitUntilFocused(in: window, host: host) { $0 === tvA }
        Self.typeText("alpha2", in: window)
        try await Self.pump(window, host: host, ms: 60)
        #expect(store.drafts.text(for: botA.id) == "alpha2")

        // Rapid B -> A switch without settling between calls
        store.openAndFocusComposer(.bot(botB))
        try await Task.sleep(for: .milliseconds(1))
        store.openAndFocusComposer(.bot(botA))
        _ = try await Self.waitUntilFocused(in: window, host: host) { $0 === tvA }
        Self.typeText("_rapid", in: window)
        try await Self.pump(window, host: host, ms: 60)
        #expect(store.drafts.text(for: botA.id) == "alpha2_rapid")

        // Re-selecting already-open bot A after losing responder must re-focus A
        window.makeFirstResponder(nil)
        try await Self.pump(window, host: host, ms: 40)
        #expect(window.firstResponder !== tvA)
        store.openAndFocusComposer(.bot(botA))
        _ = try await Self.waitUntilFocused(in: window, host: host) { $0 === tvA }
        #expect(tvC !== tvA)
    }

    // (b) Bridge isolation: Bot B's bridge NEVER resolves or resigns Bot A's NSTextView
    @Test func focusBridgeLookupNeverCrossesHostingBoundaryOrHiddenViews() throws {
        let container = WarmPoolContainerNSView(kind: .chat)
        container.frame = CGRect(x: 0, y: 0, width: 600, height: 400)

        let window = KeyableComposerTestWindow(
            contentRect: CGRect(origin: CGRect(x: 0, y: 0, width: 600, height: 400).origin, size: CGSize(width: 600, height: 400)),
            styleMask: [.borderless],
            backing: .buffered,
            defer: false
        )
        window.isReleasedWhenClosed = false
        window.contentView = container
        window.makeKeyAndOrderFront(nil)
        defer { window.contentView = nil; window.close() }

        let hostA = PoolableHostingView(rootView: AnyView(EmptyView()))
        hostA.frame = container.bounds
        hostA.isHidden = true
        let tvA = NSTextView(frame: CGRect(x: 20, y: 20, width: 400, height: 40))
        tvA.isEditable = true
        hostA.addSubview(tvA)

        let hostB = PoolableHostingView(rootView: AnyView(EmptyView()))
        hostB.frame = container.bounds
        let bridgeB = NSView(frame: CGRect(x: 20, y: 20, width: 400, height: 40))
        hostB.addSubview(bridgeB)

        container.addSubview(hostA)
        container.addSubview(hostB)

        // Before hostB mounts its own NSTextView, bridgeB MUST NOT cross WarmPoolContainerNSView into hidden hostA.
        #expect(ComposerFocusBridgeLookup.findTextView(for: bridgeB) == nil)
        #expect(!ComposerFocusBridgeLookup.isValidCachedTextView(tvA, for: bridgeB))
        #expect(!ComposerFocusBridgeLookup.isView(tvA, insideSameHostingBoundaryAs: bridgeB))

        // Even if hostA is temporarily visible, bridgeB still cannot cross into hostA.
        hostA.isHidden = false
        #expect(ComposerFocusBridgeLookup.findTextView(for: bridgeB) == nil)
        #expect(!ComposerFocusBridgeLookup.isValidCachedTextView(tvA, for: bridgeB))

        // When hostB contains an unrelated inline editing NSTextView (e.g. an open DraftCard editor)
        // AND the composer's own NSTextView overlapping bridgeB, lookup selects the composer's NSTextView.
        let inlineDraftTV = NSTextView(frame: CGRect(x: 20, y: 220, width: 400, height: 80))
        inlineDraftTV.isEditable = true
        let composerTVB = NSTextView(frame: CGRect(x: 20, y: 20, width: 400, height: 40))
        composerTVB.isEditable = true
        hostB.addSubview(inlineDraftTV)
        hostB.addSubview(composerTVB)

        #expect(ComposerFocusBridgeLookup.findTextView(for: bridgeB) === composerTVB)
        #expect(ComposerFocusBridgeLookup.isValidCachedTextView(composerTVB, for: bridgeB))
        #expect(!ComposerFocusBridgeLookup.isValidCachedTextView(tvA, for: bridgeB))
    }

    // (c) Click hit-testing on the returned bot's composer NSTextView + responder health after hide/reveal + window resize while hidden
    @Test func clickHitTestingAndResponderHealthAfterHideRevealAndWindowResize() async throws {
        let botA = Bot(name: "SwarmHub", backend: .mock)
        let botB = Bot(name: "Builder", backend: .mock)
        let store = Self.makeTestStore(bots: [botA, botB])
        store.openAndFocusComposer(.bot(botA))

        let (host, window) = Self.mountWindow(for: store, size: CGSize(width: 1200, height: 740))
        defer { window.contentView = nil; window.close() }

        let tvA = try await Self.waitUntilFocused(in: window, host: host)
        let initialWidth = tvA.frame.width

        // Switch to B so A is hidden and frozen in the warm pool
        store.openAndFocusComposer(.bot(botB))
        _ = try await Self.waitUntilFocused(in: window, host: host) { $0 !== tvA }

        // Resize the window while A is hidden
        let resized = CGSize(width: 920, height: 560)
        window.setFrame(CGRect(origin: window.frame.origin, size: resized), display: true)
        host.frame = CGRect(origin: .zero, size: resized)
        try await Self.pump(window, host: host, ms: 80)

        // Return to A
        store.openAndFocusComposer(.bot(botA))
        let tvAReturned = try await Self.waitUntilFocused(in: window, host: host) { $0 === tvA }
        try await Self.pump(window, host: host, ms: 60)

        #expect(!tvAReturned.isHiddenOrHasHiddenAncestor)
        #expect(tvAReturned.isEditable)
        #expect(tvAReturned.isSelectable)
        #expect(tvAReturned.acceptsFirstResponder)
        #expect(tvAReturned.inputContext != nil)
        #expect(!tvAReturned.visibleRect.isEmpty)
        #expect(tvAReturned.frame.width != initialWidth, "Expected revealed composer text view to resize to new window width")

        let centerInWindow = tvAReturned.convert(NSPoint(x: tvAReturned.bounds.midX, y: tvAReturned.bounds.midY), to: nil)
        let hit = window.contentView?.hitTest(centerInWindow)
        #expect(hit === tvAReturned)

        // Explicitly resign and click directly on the returned composer NSTextView
        window.makeFirstResponder(nil)
        try await Self.pump(window, host: host, ms: 40)
        Self.clickView(tvAReturned, in: window)
        _ = try await Self.waitUntilFocused(in: window, host: host) { $0 === tvAReturned }

        Self.typeText("afterResizeClick", in: window)
        try await Self.pump(window, host: host, ms: 60)
        #expect(store.drafts.text(for: botA.id) == "afterResizeClick")
    }

    // (d) Switching while firstResponder is actively in Bot A's NSTextView resigns BEFORE hiding/freezing A
    @Test func resignFirstResponderOccursBeforeHidingDepartingWarmSlot() async throws {
        let botA = Bot(name: "SwarmHub", backend: .mock)
        let botB = Bot(name: "Builder", backend: .mock)
        let store = Self.makeTestStore(bots: [botA, botB])
        store.openAndFocusComposer(.bot(botA))

        let (host, window) = Self.mountWindow(for: store)
        defer { window.contentView = nil; window.close() }

        let tvA = try await Self.waitUntilFocused(in: window, host: host)
        let poolHostA = try #require(
            sequence(first: tvA as NSView, next: \.superview).first { $0 is PoolableHostingView } as? PoolableHostingView
        )
        #expect(!poolHostA.isHidden)
        #expect(!poolHostA.isSlotFrozen)

        let readHostState: @MainActor @Sendable () -> (hidden: Bool, frozen: Bool) = {
            (poolHostA.isHidden, poolHostA.isSlotFrozen)
        }
        var hostHiddenAtResign: Bool?
        var hostFrozenAtResign: Bool?
        let observation = window.observe(\.firstResponder, options: [.old, .new]) { window, _ in
            MainActor.assumeIsolated {
                if hostHiddenAtResign == nil, window.firstResponder !== tvA {
                    let state = readHostState()
                    hostHiddenAtResign = state.hidden
                    hostFrozenAtResign = state.frozen
                }
            }
        }
        defer { observation.invalidate() }

        // Test direct store.open(botB) path (bypassing openAndFocusComposer) to verify WarmBotPool itself resigns before hiding.
        store.open(botB, remember: false)
        try await Self.pump(window, host: host, ms: 80)

        #expect(hostHiddenAtResign == false, "Departing NSTextView must resign firstResponder BEFORE PoolableHostingView becomes hidden")
        #expect(hostFrozenAtResign == false, "Departing NSTextView must resign firstResponder BEFORE PoolableHostingView is frozen")
        #expect(poolHostA.isHidden)
        #expect(poolHostA.isSlotFrozen)

        // Switching back via openAndFocusComposer must still restore focus to A cleanly
        store.openAndFocusComposer(.bot(botA))
        _ = try await Self.waitUntilFocused(in: window, host: host) { $0 === tvA }
        Self.typeText("cleanResign", in: window)
        try await Self.pump(window, host: host, ms: 60)
        #expect(store.drafts.text(for: botA.id) == "cleanResign")
    }

    // (e) ComposerKeyboardHandoff ignores hidden/read-only NSTextViews, recovers focus to active pooled editor, and replays keys
    @Test func keyboardHandoffIgnoresHiddenOrReadOnlyTextViewsAndRecoversActivePooledEditor() async throws {
        _ = NSApplication.shared
        let container = WarmPoolContainerNSView(kind: .chat)
        container.frame = CGRect(x: 0, y: 0, width: 600, height: 400)

        let window = KeyableComposerTestWindow(
            contentRect: CGRect(x: 100, y: 100, width: 600, height: 400),
            styleMask: [.borderless],
            backing: .buffered,
            defer: false
        )
        window.isReleasedWhenClosed = false
        window.contentView = container
        window.makeKeyAndOrderFront(nil)
        defer { window.contentView = nil; window.close() }

        // Hidden departing slot with an editable NSTextView.
        let hiddenHost = PoolableHostingView(rootView: AnyView(EmptyView()))
        hiddenHost.frame = container.bounds
        hiddenHost.isHidden = true
        let hiddenEditor = NSTextView(frame: CGRect(x: 20, y: 20, width: 400, height: 40))
        hiddenEditor.isEditable = true
        hiddenHost.addSubview(hiddenEditor)

        // Active visible slot with a read-only TranscriptTextView AND an editable composer NSTextView.
        let activeHost = PoolableHostingView(rootView: AnyView(EmptyView()))
        activeHost.frame = container.bounds
        let transcriptView = TranscriptTextView(frame: CGRect(x: 20, y: 100, width: 400, height: 200))
        transcriptView.isEditable = false
        let activeEditor = NSTextView(frame: CGRect(x: 20, y: 20, width: 400, height: 40))
        activeEditor.isEditable = true
        activeHost.addSubview(transcriptView)
        activeHost.addSubview(activeEditor)

        container.addSubview(hiddenHost)
        container.addSubview(activeHost)

        #expect(!ComposerKeyboardHandoff.isActiveEditableEditor(hiddenEditor))
        #expect(!ComposerKeyboardHandoff.isActiveEditableEditor(transcriptView))
        #expect(ComposerKeyboardHandoff.isActiveEditableEditor(activeEditor))
        #expect(ComposerKeyboardHandoff.findVisibleEditableEditor(in: window) === activeEditor)

        // Start handoff while firstResponder is stuck on hiddenEditor (or nil -> window).
        // Handoff must resign hiddenEditor, buffer keys while responder is window, then recover focus
        // onto activeEditor and replay all buffered keys in order without dropping input.
        window.makeFirstResponder(nil)
        let handoff = ComposerKeyboardHandoff()
        defer { handoff.cancel() }
        handoff.begin(in: window, leavingEditor: hiddenEditor, isCurrent: { true })

        for scalar in "hello" {
            let s = String(scalar)
            let ev = try #require(NSEvent.keyEvent(
                with: .keyDown,
                location: .zero,
                modifierFlags: [],
                timestamp: ProcessInfo.processInfo.systemUptime,
                windowNumber: window.windowNumber,
                context: nil,
                characters: s,
                charactersIgnoringModifiers: s,
                isARepeat: false,
                keyCode: 0
            ))
            let passthrough = handoff.handleMonitorEvent(ev, in: window)
            #expect(passthrough == nil, "Expected printable key '\(s)' to be buffered while waiting for active editor")
        }

        // Wait for ComposerKeyboardHandoff's ~120ms recovery to focus activeEditor and replay buffered keys.
        let deadline = ContinuousClock.now.advanced(by: .seconds(2))
        while activeEditor.string != "hello", ContinuousClock.now < deadline {
            try await Task.sleep(for: .milliseconds(15))
        }
        #expect(window.firstResponder === activeEditor, "Handoff must recover focus to active visible pooled editor")
        #expect(activeEditor.string == "hello", "All buffered keystrokes must replay into active editor in order")
        #expect(hiddenEditor.string.isEmpty, "Hidden departing editor must never receive buffered keystrokes")
    }

    // (f) Rapid synchronous back-to-back switches (without yielding) still focus and accept typing
    @Test func rapidSynchronousWarmPoolSwitchesNeverDropFocusOrFreezeComposer() async throws {
        let botA = Bot(name: "RunStage", backend: .mock, messages: [
            ChatMessage(role: .assistant, content: "Output A", turnState: .finished)
        ])
        let botB = Bot(name: "Builder", backend: .mock, messages: [
            ChatMessage(role: .assistant, content: "Output B", turnState: .finished)
        ])
        let store = Self.makeTestStore(bots: [botA, botB])
        store.openAndFocusComposer(.bot(botA))

        let (host, window) = Self.mountWindow(for: store)
        defer { window.contentView = nil; window.close() }

        let tvA = try await Self.waitUntilFocused(in: window, host: host)
        // Warm up botB in pool as well.
        store.openAndFocusComposer(.bot(botB))
        let tvB = try await Self.waitUntilFocused(in: window, host: host) { $0 !== tvA }

        // Rapid synchronous flip-flop A -> B -> A without awaiting between calls
        // (stresses monotonic focusRequestID and PoolableHostingView unfreeze ordering).
        store.openAndFocusComposer(.bot(botA))
        store.openAndFocusComposer(.bot(botB))
        store.openAndFocusComposer(.bot(botA))

        let focusedA = try await Self.waitUntilFocused(in: window, host: host) { $0 === tvA }
        #expect(focusedA === tvA)
        #expect(tvB.isHiddenOrHasHiddenAncestor)

        Self.typeText("stillAlive", in: window)
        try await Self.pump(window, host: host, ms: 60)
        #expect(store.drafts.text(for: botA.id) == "stillAlive")
    }
}
