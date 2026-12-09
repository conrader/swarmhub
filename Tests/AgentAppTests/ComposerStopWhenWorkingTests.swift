import AppKit
import Foundation
import SwiftUI
import Testing
@testable import AgentApp

private final class WorkingBridge: @unchecked Sendable {
    private let lock = NSLock()
    let agentName: String
    var state = "working"
    var outcome = "stopped"
    var address = "t7"
    var createdMs: Int64 = 9
    private var _interruptCalls = 0
    private var _workspaceReads = 0

    var interruptCalls: Int { lock.withLock { _interruptCalls } }
    var workspaceReads: Int { lock.withLock { _workspaceReads } }

    init(agentName: String) {
        self.agentName = agentName
    }

    func session() -> (address: String, session: URLSession) {
        let (host, session) = MockHTTPProtocol.serve { [self] in answer($0) }
        return ("http://\(host)", session)
    }

    private func answer(_ request: URLRequest) -> (Int, Any) {
        lock.withLock {
            switch "\(request.httpMethod ?? "GET") \(request.url?.path ?? "")" {
            case "GET /api/workspace":
                _workspaceReads += 1
                let agent: [String: Any] = [
                    "address": address,
                    "created_ms": createdMs,
                    "name": agentName,
                    "state": "live",
                    "template": "tpl-one",
                    "status": ["state": state],
                    "ready": true
                ]
                return (200, ["core": "c", "version": "1", "agents": [agent], "templates": []])
            case "POST /api/agents/\(address)/\(createdMs)/interrupt":
                _interruptCalls += 1
                if outcome == "stopped" { state = "idle" }
                return (200, ["outcome": outcome])
            default:
                return (404, ["error": "Unhandled test route"])
            }
        }
    }
}

@MainActor
private func withEnhancedAccessibility(_ body: () async throws -> Void) async rethrows {
    let app = NSApplication.shared
    let enhanced = NSAccessibility.Attribute(rawValue: "AXEnhancedUserInterface")
    let previous = app.accessibilityAttributeValue(enhanced)
    app.accessibilitySetValue(true, forAttribute: enhanced)
    defer { app.accessibilitySetValue(previous ?? false, forAttribute: enhanced) }
    try await body()
}

@MainActor
struct ComposerStopWhenWorkingTests {
    @Test func canStopAndStopCommandFollowServerActivePresenceWithoutLocalTurn() {
        let store = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
        let bot = Bot(name: "Infra", backend: .herdr)
        store.bots = [bot]
        store.selectedBot = bot
        let server = store.herdrServer(for: bot)

        let working = HerdrClient.Agent(address: "t7", name: bot.herdrAgentName, state: "live", createdMs: 9, template: nil, status: .init(state: "working"))
        store.herdrAgentPresence[bot.id] = HerdrAgentPresence(server: server, agent: working)

        #expect(store.isStreaming(in: bot) == false)
        #expect(store.canStop(in: bot) == true)
        #expect(AppCommand.stopResponse.isEnabled(in: store) == true)

        store.herdrStoppingBots.insert(bot.id)
        #expect(store.canStop(in: bot) == false)
        #expect(AppCommand.stopResponse.isEnabled(in: store) == false)
        store.herdrStoppingBots.remove(bot.id)

        let idle = HerdrClient.Agent(address: "t7", name: bot.herdrAgentName, state: "live", createdMs: 9, template: nil, status: .init(state: "idle"))
        store.herdrAgentPresence[bot.id] = HerdrAgentPresence(server: server, agent: idle)
        #expect(store.canStop(in: bot) == false)
        #expect(AppCommand.stopResponse.isEnabled(in: store) == false)
    }

    @Test func stopWithoutLocalTurnInterruptsHerdrAgentAndClearsStoppingGuard() async throws {
        let store = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
        let bot = Bot(name: "Infra", backend: .herdr)
        let bridge = WorkingBridge(agentName: bot.herdrAgentName)
        let served = bridge.session()
        store.saveHerdrServer(HerdrServer(id: HerdrServer.defaultID, name: "Studio", kind: .address, address: served.address), token: "t")
        store.herdrClientSetup = { $0.session = served.session }
        store.bots = [bot]
        store.selectedBot = bot

        let server = store.herdrServer(for: bot)
        let working = HerdrClient.Agent(address: "t7", name: bot.herdrAgentName, state: "live", createdMs: 9, template: nil, status: .init(state: "working"))
        store.herdrAgentPresence[bot.id] = HerdrAgentPresence(server: server, agent: working)

        store.stop(bot)
        #expect(store.isStopping(bot) == true)
        #expect(store.canStop(in: bot) == false)

        try await waitUntil {
            bridge.interruptCalls == 1 && !store.isStopping(bot)
        }
        #expect(bridge.workspaceReads >= 2)
        #expect(store.herdrPresence(for: bot)?.isActive == false)
        #expect(bot.messages.contains { $0.role == .system && $0.content == IntentLine.stopRequested.render(bot.backend.shortName) })
    }

    @Test func stopDoesNotInterruptReplacementSessionWithSameBotName() async throws {
        let store = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
        let bot = Bot(name: "Infra", backend: .herdr)
        let bridge = WorkingBridge(agentName: bot.herdrAgentName)
        let served = bridge.session()
        store.saveHerdrServer(HerdrServer(id: HerdrServer.defaultID, name: "Studio", kind: .address, address: served.address), token: "t")
        store.herdrClientSetup = { $0.session = served.session }
        store.bots = [bot]
        store.selectedBot = bot

        let server = store.herdrServer(for: bot)
        let working = HerdrClient.Agent(address: "t7", name: bot.herdrAgentName, state: "live", createdMs: 9, template: nil, status: .init(state: "working"))
        store.herdrAgentPresence[bot.id] = HerdrAgentPresence(server: server, agent: working)

        // Simulate the session being replaced on the server before Stop's lookup runs.
        bridge.address = "t8"
        bridge.createdMs = 10

        store.stop(bot)
        try await waitUntil { !store.isStopping(bot) }

        #expect(bridge.interruptCalls == 0)
        #expect(bridge.workspaceReads >= 2)
    }

    @Test func composerViewShowsStopButtonWhenCanStopIsTrueAndNotStreaming() async throws {
        let store = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
        try await withEnhancedAccessibility {
            let root = ComposerView(
                text: .constant(""),
                attachments: .constant([]),
                isStreaming: false,
                canStop: true,
                send: {},
                stop: {}
            )
            .frame(width: 600, height: 140)
            .environmentObject(store)
            .defaultAppStorage(store.defaults)

            let host = NSHostingView(rootView: root)
            let window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 600, height: 140), styleMask: [.borderless], backing: .buffered, defer: true)
            window.isReleasedWhenClosed = false
            window.contentView = host
            host.frame = NSRect(x: 0, y: 0, width: 600, height: 140)
            defer { window.contentView = nil; window.close() }

            try await waitUntil {
                host.layoutSubtreeIfNeeded()
                return element("Stop response", in: host) != nil
            }
            #expect(element("Stop response", in: host) != nil)
            #expect(element("Send message", in: host) == nil)
        }
    }

    @Test func helperChatComposerSwapsSendForStopWhenWorkingAndDraftEmpty() async throws {
        let store = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
        let bot = Bot(name: "Infra", backend: .herdr)
        let target = HelperSteeringTarget(
            selection: HerdrHelperSelection(botID: bot.id, helperID: "h1"),
            server: store.herdrServer(for: bot),
            core: "c",
            owner: .init(address: "t7", createdMs: 9),
            name: "Lint",
            task: "Check lint"
        )

        try await withEnhancedAccessibility {
            let emptyRoot = HelperChatComposer(target: target, bot: bot, draft: "", canStop: true, stop: {})
                .frame(width: 500, height: 90)
                .environmentObject(store)
                .defaultAppStorage(store.defaults)
            let emptyHost = NSHostingView(rootView: emptyRoot)
            let window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 500, height: 90), styleMask: [.borderless], backing: .buffered, defer: true)
            window.isReleasedWhenClosed = false
            window.contentView = emptyHost
            emptyHost.frame = NSRect(x: 0, y: 0, width: 500, height: 90)
            defer { window.contentView = nil; window.close() }

            try await waitUntil {
                emptyHost.layoutSubtreeIfNeeded()
                return element("Stop Lint", in: emptyHost) != nil
            }

            let draftedRoot = HelperChatComposer(target: target, bot: bot, draft: "Please check warnings", canStop: true, stop: {})
                .frame(width: 500, height: 90)
                .environmentObject(store)
                .defaultAppStorage(store.defaults)
            let draftedHost = NSHostingView(rootView: draftedRoot)
            window.contentView = draftedHost
            draftedHost.frame = NSRect(x: 0, y: 0, width: 500, height: 90)
            try await waitUntil {
                draftedHost.layoutSubtreeIfNeeded()
                return element("Send to Lint", in: draftedHost) != nil
            }
        }
    }
}
