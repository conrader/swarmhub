import AppKit
import Foundation
import SwiftUI
import Testing
@testable import AgentApp

/// A server with one agent that waits at a question, as the app reads it: the list of agents and the terminal's screen.
private final class PromptBridge: @unchecked Sendable {
    private let lock = NSLock()
    let workspaceReads = AwaitableLog<String>()
    private var screen = "", state = "blocked"
    private var kind = "permission"
    private var childAnswered: Bool?
    private var currentSteer = false
    /// The server's Core stages files (`attachments`), so a message with files may join the current turn too.
    private var stagesFiles = false
    private var relaunchPreservesHandoffs = true
    /// The names of files steered into the current turn, in order.
    let steeredFiles = AwaitableLog<String>()
    /// The app ended the agent (after a sign-in), and what the server says about the program's account.
    private var ended = false
    private var account: [String: Any] = ["state": "signed_out", "sign_in": true]
    let ends = AwaitableLog<String>()
    /// Texts the app steered into the agent's turn in progress (`reference: "current"`).
    let steered = AwaitableLog<String>()
    let agentName: String
    private let steerResponse: @Sendable (Int) -> (Int, Any)
    init(agentName: String, steerResponse: @escaping @Sendable (Int) -> (Int, Any) = { _ in (200, ["delivered": true]) }) {
        self.agentName = agentName
        self.steerResponse = steerResponse
    }

    func show(_ text: String) { lock.withLock { screen = text } }
    func statusKind(_ value: String) { lock.withLock { kind = value } }
    func ready() { lock.withLock { state = "idle" } }
    func helper(answered: Bool) { lock.withLock { state = "idle"; childAnswered = answered } }
    func move() { lock.withLock { state = "working" } }
    func takesCurrentSteer() { lock.withLock { currentSteer = true } }
    func takesFiles() { lock.withLock { stagesFiles = true } }
    func signedIn() { lock.withLock { account = ["state": "signed_in", "sign_in": true] } }
    func withoutRelaunchPreservesHandoffs() { lock.withLock { relaunchPreservesHandoffs = false } }

    func session() -> (address: String, session: URLSession) {
        let (host, session) = MockHTTPProtocol.serve { [self] in answer($0) }
        return ("http://\(host)", session)
    }

    private func answer(_ request: URLRequest) -> (Int, Any) {
        lock.withLock { () -> (Int, Any) in
            switch "\(request.httpMethod ?? "GET") \(request.url?.path ?? "")" {
            case "GET /api/workspace":
                workspaceReads.append(state)
                let agent: [String: Any] = ["address": "t7", "created_ms": 9, "name": agentName, "state": "live", "template": "tpl-one", "status": ["state": state, "kind": kind], "first_message": NSNull(), "ready": true]
                let template: [String: Any] = ["name": "tpl-one", "description": "", "error": NSNull(), "runtime": ["harness": "Agent One", "provider": NSNull(), "model": NSNull()]]
                var agents = ended ? [] : [agent]
                if childAnswered != nil {
                    agents.append(["address": "t8", "created_ms": 10, "name": "Helper", "state": "live",
                                   "status": ["state": "done"], "parent": ["address": "t7", "created_ms": 9]])
                }
                var payload: [String: Any] = ["core": "c", "version": "1", "agents": agents, "end_if_idle": true, "templates": [template],
                                              "current_turn_steer": currentSteer, "attachments": stagesFiles]
                if relaunchPreservesHandoffs { payload["relaunch_preserves_handoffs"] = true }
                return (200, payload)
            case "POST /api/agents/t7/9/steer":
                let body = promptRequestBody(request)
                guard currentSteer, state == "working", body["reference"] as? String == "current", body["expected_core"] as? String == "c" else {
                    return (409, ["error": "The intended turn is no longer available."])
                }
                steered.append(body["text"] as? String ?? "")
                return steerResponse(steered.all.count)
            case "POST /api/agents/t7/9/steer/with-files":
                let body = String(decoding: promptRawBody(request), as: UTF8.self)
                guard stagesFiles, currentSteer, state == "working", body.contains("\"reference\":\"current\"") else {
                    return (409, ["error": "The selected workspace cannot receive this follow-up."])
                }
                for name in body.components(separatedBy: "filename=\"").dropFirst() { steeredFiles.append(String(name.prefix { $0 != "\"" })) }
                steered.append(body.contains("look") ? "look" : "")
                return steerResponse(steered.all.count)
            case "GET /api/agents/t7/9/helpers":
                workspaceReads.append(childAnswered == true ? "helper answered" : "waiting for helper")
                return (200, ["core": "c", "parent": ["address": "t7", "created_ms": 9],
                              "helpers": [["address": "t8", "created_ms": 10, "name": "Helper", "state": "live",
                                           "answered": childAnswered == true]]])
            case "GET /api/approvals": return (200, ["pending": []])
            case "GET /api/agents/t7/9/output": return (200, ["text": screen])
            case "POST /api/agents/t7/9/end":
                // An end only to start again signed in says so, so the server keeps the bot's hand-offs.
                ended = true; ends.append(promptRequestBody(request)["relaunch"] as? Bool == true ? "t7 relaunch" : "t7")
                return (200, [String: Any]())
            case let line where line.hasPrefix("GET /api/runtime-account"): return (200, account)
            default: return (404, ["error": "no route"])
            }
        }
    }
}

private func promptRawBody(_ request: URLRequest) -> Data {
    var data = request.httpBody ?? Data()
    if data.isEmpty, let stream = request.httpBodyStream {
        stream.open(); defer { stream.close() }
        var buffer = [UInt8](repeating: 0, count: 4096)
        while stream.hasBytesAvailable { let read = stream.read(&buffer, maxLength: buffer.count); if read <= 0 { break }; data.append(buffer, count: read) }
    }
    return data
}

private func promptRequestBody(_ request: URLRequest) -> [String: Any] {
    var data = request.httpBody ?? Data()
    if data.isEmpty, let stream = request.httpBodyStream {
        stream.open(); defer { stream.close() }
        var buffer = [UInt8](repeating: 0, count: 4096)
        while stream.hasBytesAvailable { let read = stream.read(&buffer, maxLength: buffer.count); if read <= 0 { break }; data.append(buffer, count: read) }
    }
    return (try? JSONSerialization.jsonObject(with: data)) as? [String: Any] ?? [:]
}

/// An agent that waits in its terminal is something the person can act on from the chat.
@MainActor struct HerdrPromptTests {
    private final class Notices: @unchecked Sendable { var sent: [(bot: String, group: String?, text: String)] = [] }

    private func makeStore(_ kind: HerdrServer.Kind = .address, address: String = "http://127.0.0.1:1") -> (store: AppStore, bot: Bot, other: Bot, notices: Notices) {
        let store = AppStore(storeURL: temporaryStore(), autoStart: false, backendFactory: { _ in TestBackend() }, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
        store.saveHerdrServer(HerdrServer(id: HerdrServer.defaultID, name: "Studio", kind: kind, address: address, sshHost: kind == .ssh ? "studio.example.com" : "", sshUser: kind == .ssh ? "deploy" : ""), token: "t")
        let bot = Bot(name: "Infra", backend: .herdr), other = Bot(name: "Jarvis", backend: .herdr)
        store.bots = [other, bot]; store.selectedBot = other
        let bridge = PromptBridge(agentName: HerdrBackend.agentName(botName: bot.name, botID: bot.id))
        let served = bridge.session()
        store.saveHerdrServer(HerdrServer(id: HerdrServer.defaultID, name: "Studio", kind: kind, address: served.address), token: "t")
        store.herdrClientSetup = { $0.session = served.session }
        let notices = Notices()
        store.herdrPromptBook.notifier = { bot, group, text in notices.sent.append((bot.name, group?.name, text)) }
        return (store, bot, other, notices)
    }

    private let blocked = HerdrTurnStatus.blocked(program: "Agent One")

    @Test func blockedSendOffersTheOriginalBotsTerminalWithoutAnApprovalCard() async throws {
        let (store, bot, other, _) = makeStore()
        store.selectedBot = bot
        store.herdrPromptBook.turnWaits[bot.id] = (bot.id, "Agent One")
        #expect(store.herdrPrompts[bot.id] == nil)
        #expect(!store.send(text: "Follow up"))
        store.selectedBot = other
        let target = try #require(store.blockedDecisionBot)
        #expect(target === bot && bot.messages.isEmpty)
        #expect(store.modalErrorMessage?.contains("live terminal") == true)
        store.dismissError()
        let ref = try await store.liveTerminalRef(for: target)
        #expect(ref == HerdrClient.AgentRef(address: "t7", createdMs: 9))
        #expect(store.blockedDecisionBot == nil && store.recentErrors.first?.reason == .decision)
    }

    enum QueueCause: CaseIterable { case prompt, busy, helper }

    @Test(arguments: [false, true], QueueCause.allCases)
    func promptRetainsBothMessagesInOrderThroughReopen(retryFirst: Bool, cause: QueueCause) async throws {
        let source = temporaryStore(), first = ScriptedTurnBackend(steerless: true)
        let (original, bot) = steerStore(first, url: source)
        let bridge = PromptBridge(agentName: HerdrBackend.agentName(botName: bot.name, botID: bot.id))
        let served = bridge.session()
        original.saveHerdrServer(HerdrServer(id: HerdrServer.defaultID, name: "Studio", kind: .address, address: served.address), token: "t")
        original.herdrClientSetup = { $0.session = served.session }
        let older = ChatMessage(role: .assistant, content: "Older partial answer", turnState: .incomplete)
        bot.messages.append(older)
        #expect(original.send(text: "First"))
        try await first.calls.wait { $0.contains("send:First") }
        #expect(original.send(text: "Second"))
        if cause == .helper {
            bridge.move()
            await first.fail(HerdrClient.BusySession(core: "c", ref: .init(address: "t7", createdMs: 9), waitingForModelSwitch: true))
        } else if cause == .busy {
            bridge.move()
            await first.fail(HerdrClient.BusySession(core: "c", ref: .init(address: "t7", createdMs: 9)))
        } else { await first.fail(HerdrClient.Failure.waitingAtPrompt) }
        try await waitUntil { !original.anyTurnRunning }
        #expect(original.errorMessage == nil)
        #expect(original.turns.nextMessages.map(\.bubble.content) == ["First", "Second"])
        #expect(bot.messages.filter { $0.role == .assistant }.map(\.id) == [older.id])
        original.turns.nextMessages = []
        let next = ScriptedTurnBackend(), keys = InMemoryKeyStore()
        func reopen() -> AppStore {
            let store = AppStore(storeURL: source, autoStart: false, backendFactory: { _ in next }, keyStore: keys, defaults: isolatedDefaults())
            store.saveHerdrServer(HerdrServer(id: HerdrServer.defaultID, name: "Studio", kind: .address, address: served.address), token: "t")
            store.herdrClientSetup = { $0.session = served.session }
            return store
        }
        var restored = reopen()
        restored.resumeRestoredNextMessages()
        let waitingFor = cause == .prompt ? "blocked" : "working"
        try await bridge.workspaceReads.wait { $0.contains(waitingFor) }
        #expect(next.calls.all.isEmpty && restored.turns.nextMessages.count == 2)
        // A helper that still works holds nothing up: the messages go as soon as the bot itself is idle.
        if cause == .helper { bridge.helper(answered: false) } else { bridge.ready() }
        try await next.calls.wait { $0.contains("send:First") }
        restored.resumeRestoredNextMessages()
        restored.sendQueuedNextMessage()
        if retryFirst {
            // A ready terminal says nothing about the outcome of the send it just accepted.
            await next.fail(HerdrClient.Failure.unconfirmedDelivery)
            try await waitUntil { !restored.anyTurnRunning }
            restored = reopen()
            restored.resumeRestoredNextMessages()
            #expect(!restored.anyTurnRunning && next.calls.all == ["send:First"])
            let row = try #require(restored.bots[0].messages.first { $0.turnState == .notSent })
            restored.retry(row, sendAnyway: true)
            try await next.calls.wait { $0 == ["send:First", "send:First"] }
        }
        await next.emit(.token("One"), .completed); await next.end()
        try await next.calls.wait { $0.contains("send:Second") }
        await next.emit(.token("Two"), .completed); await next.end()
        try await waitUntil { !restored.anyTurnRunning }
        let expected = retryFirst ? ["send:First", "send:First", "send:Second"] : ["send:First", "send:Second"]
        #expect(next.calls.all == expected)
        #expect(restored.bots[0].messages.filter { $0.role == .user }.map(\.content) == ["First", "Second"])
        let again = reopen()
        again.resumeRestoredNextMessages()
        #expect(!again.anyTurnRunning && !again.hasWaitingTurn(in: again.bots[0]))
        #expect(next.calls.all == expected)
    }

    /// The bot is busy with work the app did not start (a check-in, a mission cycle). The person's messages join that
    /// work in order instead of waiting for it to end.
    @Test func messagesToABotBusyWithServerWorkJoinThatWorkInOrder() async throws {
        let first = ScriptedTurnBackend(steerless: true)
        let (store, bot) = steerStore(first, url: temporaryStore())
        let bridge = PromptBridge(agentName: HerdrBackend.agentName(botName: bot.name, botID: bot.id))
        bridge.takesCurrentSteer()
        let served = bridge.session()
        store.saveHerdrServer(HerdrServer(id: HerdrServer.defaultID, name: "Studio", kind: .address, address: served.address), token: "t")
        store.herdrClientSetup = { $0.session = served.session }
        #expect(store.send(text: "First"))
        try await first.calls.wait { $0.contains("send:First") }
        #expect(store.send(text: "Second"))
        bridge.move()
        await first.fail(HerdrClient.BusySession(core: "c", ref: .init(address: "t7", createdMs: 9)))
        try await bridge.steered.wait { $0 == ["First"] }
        // The second message no longer waits for a reply to the first: it tries the bot, finds it busy, and joins too.
        try await first.calls.wait { $0.contains("send:Second") }
        await first.fail(HerdrClient.BusySession(core: "c", ref: .init(address: "t7", createdMs: 9)))
        try await bridge.steered.wait { $0 == ["First", "Second"] }
        try await waitUntil { store.turns.nextMessages.isEmpty && !store.anyTurnRunning }
        let users = bot.messages.filter { $0.role == .user }
        #expect(users.map(\.content) == ["First", "Second"])
        #expect(users.allSatisfy { $0.metadata[SteerKey.steer] == "server" && $0.metadata[TurnWaitCopy.key] == nil })
        #expect(users.allSatisfy { SteerCopy.caption($0) == "Sent into the bot's current task" })
        #expect(!bot.messages.contains { $0.role == .system && $0.content == TurnWaitCopy.busy })
        #expect(first.calls.all == ["send:First", "send:Second"])
    }

    /// An image message finds its bot busy with work the app did not start. It cannot join that work (files do not go
    /// into a turn in progress), so it waits, and its reply row is made again when the bot is free. That row said the
    /// time it was made again (23:06 above messages from 22:51), not when the message started its turn (22:50).
    @Test func aReplyRowMadeAgainAfterABusyWaitKeepsTheTimeItsTurnStarted() async throws {
        let backend = ScriptedTurnBackend(steerless: true)
        let (store, bot) = steerStore(backend)
        let bridge = PromptBridge(agentName: HerdrBackend.agentName(botName: bot.name, botID: bot.id))
        bridge.takesCurrentSteer()
        let served = bridge.session()
        store.saveHerdrServer(.init(id: HerdrServer.defaultID, name: "Studio", kind: .address, address: served.address), token: "t")
        store.herdrClientSetup = { $0.session = served.session }
        bridge.move()
        let started = Date(timeIntervalSince1970: 1_000_000)
        store.now = { started }
        let png = Data(base64Encoded: "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==")!
        let image = try #require(store.prepareAttachment(imageData: png, name: "Pasted image.png"))
        #expect(store.send(text: "look", attachments: [image]))
        try await backend.calls.wait { $0 == ["send:look"] }
        await backend.fail(HerdrClient.BusySession(core: "c", ref: .init(address: "t7", createdMs: 9)))
        try await waitUntil { store.hasWaitingTurn(in: bot) && !store.anyTurnRunning }
        #expect(!bot.messages.contains { $0.role == .assistant }, "the empty row goes while the message waits")
        #expect(bridge.steered.all.isEmpty, "a message with files does not join the bot's current task")

        // The waiting message's own row says what it waits for, and for how long.
        let waiting = try #require(bot.messages.first { $0.content == "look" })
        #expect(store.busyWaitLine(for: waiting, now: started.addingTimeInterval(5)) == "Waiting for \(bot.name) to finish what it's doing · 5 s")
        #expect(store.busyWaitLine(for: waiting, now: started.addingTimeInterval(16 * 60)) == "Waiting for \(bot.name) to finish what it's doing · 16 m 0 s")

        let host = NSHostingView(rootView: MessageView(message: waiting).environmentObject(store).defaultAppStorage(store.defaults)
            .environment(\.colorScheme, .dark).frame(width: 640, height: 160))
        let window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 640, height: 160), styleMask: [.borderless], backing: .buffered, defer: true)
        window.isReleasedWhenClosed = false; window.contentView = host; host.frame = window.contentLayoutRect
        let rendered = try await mountedText(host)
        window.contentView = nil; window.close()
        #expect(rendered.contains("Waiting for \(bot.name) to finish"), "Rendered: \(rendered)")

        store.now = { started.addingTimeInterval(16 * 60) }
        #expect(store.send(text: "and moment later"))
        bridge.ready()
        store.sendQueuedNextMessage()
        try await backend.calls.wait { $0 == ["send:look", "send:look"] }
        let user = try #require(bot.messages.first { $0.content == "look" })
        let index = try #require(bot.messages.firstIndex { $0 === user })
        let reply = bot.messages[index + 1]
        #expect(reply.role == .assistant && reply.metadata[TurnKey.forUser] == user.id.uuidString)
        #expect(reply.createdAt == started)
        #expect(store.busyWaitLine(for: user, now: started.addingTimeInterval(17 * 60)) == nil, "gone once the turn restarts")
        await backend.emit(.token("Seen"), .completed); await backend.end()
        try await backend.calls.wait { $0.contains("send:and moment later") }
        await backend.emit(.token("Ok"), .completed); await backend.end()
        try await waitUntil { !store.anyTurnRunning && !store.hasWaitingTurn(in: bot) }
    }

    /// On a server whose Core stages files, an image message to a bot busy with work the app did not start joins that
    /// work with its file, like text, instead of waiting for it to end; the text sent after it follows it in.
    @Test func anImageMessageJoinsTheBotsCurrentWorkWhenTheServerTakesFiles() async throws {
        let backend = ScriptedTurnBackend(steerless: true)
        let (store, bot) = steerStore(backend)
        let bridge = PromptBridge(agentName: HerdrBackend.agentName(botName: bot.name, botID: bot.id))
        bridge.takesCurrentSteer(); bridge.takesFiles()
        let served = bridge.session()
        store.saveHerdrServer(.init(id: HerdrServer.defaultID, name: "Studio", kind: .address, address: served.address), token: "t")
        store.herdrClientSetup = { $0.session = served.session }
        bridge.move()
        let png = Data(base64Encoded: "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==")!
        let image = try #require(store.prepareAttachment(imageData: png, name: "Pasted image.png"))
        #expect(store.send(text: "look", attachments: [image]))
        try await backend.calls.wait { $0 == ["send:look"] }
        #expect(store.send(text: "and moment later"))
        await backend.fail(HerdrClient.BusySession(core: "c", ref: .init(address: "t7", createdMs: 9)))
        try await bridge.steered.wait(ceiling: .seconds(20)) { $0 == ["look"] }
        #expect(bridge.steeredFiles.all.count == 1)
        try await backend.calls.wait(ceiling: .seconds(20)) { $0.contains("send:and moment later") }
        await backend.fail(HerdrClient.BusySession(core: "c", ref: .init(address: "t7", createdMs: 9)))
        try await bridge.steered.wait(ceiling: .seconds(20)) { $0 == ["look", "and moment later"] }
        try await waitUntil { store.turns.nextMessages.isEmpty && !store.anyTurnRunning }
        let users = bot.messages.filter { $0.role == .user }
        #expect(users.allSatisfy { $0.metadata[SteerKey.steer] == "server" && $0.metadata[TurnWaitCopy.key] == nil })
    }

    private func queueServerMessage(withFollower: Bool = false, response: @escaping @Sendable (Int) -> (Int, Any)) async throws
        -> (AppStore, Bot, ScriptedTurnBackend, PromptBridge) {
        let backend = ScriptedTurnBackend(steerless: true)
        let (store, bot) = steerStore(backend)
        let bridge = PromptBridge(agentName: HerdrBackend.agentName(botName: bot.name, botID: bot.id), steerResponse: response)
        let served = bridge.session()
        store.saveHerdrServer(.init(id: HerdrServer.defaultID, name: "Studio", kind: .address, address: served.address), token: "t")
        store.herdrClientSetup = { $0.session = served.session }
        bridge.takesCurrentSteer()
        bridge.move()
        try #require(store.send(text: "First"))
        try await backend.calls.wait { $0 == ["send:First"] }
        if withFollower { try #require(store.send(text: "Second")) }
        await backend.fail(HerdrClient.BusySession(core: "c", ref: .init(address: "t7", createdMs: 9)))
        try await waitUntil { store.isIdle(bot) && store.hasWaitingTurn(in: bot) }
        return (store, bot, backend, bridge)
    }

    enum LostAck: CaseIterable { case timeout, connectionLost, malformedReceipt }
    @Test(arguments: LostAck.allCases)
    func lostServerSteerAckIsUncertainAndNeverResent(_ loss: LostAck) async throws {
        let (store, bot, backend, bridge) = try await queueServerMessage { _ in
            switch loss {
            case .timeout: (0, URLError(.timedOut))
            case .connectionLost: (0, URLError(.networkConnectionLost))
            case .malformedReceipt: (200, ["delivered": "unknown"])
            }
        }
        let row = try #require(bot.messages.first { $0.role == .user })
        try await waitUntil(timeout: .seconds(15)) { row.metadata[SteerKey.steer] == "uncertain" }
        #expect(row.metadata[TurnWaitCopy.key] == nil && !store.hasWaitingTurn(in: bot))
        store.sendQueuedNextMessage()
        let reopened = AppStore(storeURL: store.fileURL, autoStart: false, backendFactory: { _ in backend },
                                keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
        reopened.resumeRestoredNextMessages()
        let savedBot = try #require(reopened.bots.first)
        #expect(savedBot.messages.first { $0.id == row.id }?.metadata[SteerKey.steer] == "uncertain")
        #expect(!reopened.hasWaitingTurn(in: savedBot) && !reopened.anyTurnRunning)
        #expect(bridge.steered.all == ["First"] && backend.calls.all == ["send:First"])
    }

    @Test func lostServerSteerAckReturnsFollowerAcrossReopen() async throws {
        let (store, bot, backend, bridge) = try await queueServerMessage(withFollower: true) { _ in
            (0, URLError(.networkConnectionLost))
        }
        let first = try #require(bot.messages.first { $0.content == "First" })
        let second = try #require(bot.messages.first { $0.content == "Second" })
        #expect(store.turns.nextMessages.first { $0.bubble === second }?.predecessor == .message(first.id))
        try await waitUntil(timeout: .seconds(15)) { first.metadata[SteerKey.steer] == "uncertain" }
        let reopened = AppStore(storeURL: store.fileURL, autoStart: false, backendFactory: { _ in backend },
                                keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
        reopened.resumeRestoredNextMessages()
        let saved = try #require(reopened.bots.first)
        #expect(saved.messages.first { $0.id == first.id }?.metadata[SteerKey.steer] == "uncertain")
        #expect(saved.messages.first { $0.id == second.id }?.metadata[SteerKey.steer] == "failed")
        #expect(saved.messages.filter { $0.content == TurnWaitCopy.predecessorNotConfirmed }.count == 1)
        #expect(!reopened.anyTurnRunning && !reopened.hasWaitingTurn(in: saved))
        #expect(bridge.steered.all == ["First"] && backend.calls.all == ["send:First"])
    }

    @Test func serverSteerConnectFailureRetries() async throws {
        let (store, bot, _, bridge) = try await queueServerMessage { attempt in
            if attempt == 1 { return (0, URLError(.cannotConnectToHost)) }
            return (200, ["delivered": true])
        }
        let row = try #require(bot.messages.first { $0.role == .user })
        try await waitUntil(timeout: .seconds(15)) { row.metadata[SteerKey.steer] == "server" }
        #expect(bridge.steered.all == ["First", "First"] && !store.hasWaitingTurn(in: bot))
    }

    @Test func refusedServerSteerWaitsForIdleThenDispatchesOnce() async throws {
        let (store, bot, backend, bridge) = try await queueServerMessage { _ in (409, ["error": "No steerable session"]) }
        try await bridge.steered.wait { $0 == ["First"] }
        let reads = bridge.workspaceReads.all.count
        try await bridge.workspaceReads.wait(ceiling: .seconds(15)) { $0.count >= reads + 2 }
        #expect(store.hasWaitingTurn(in: bot) && backend.calls.all == ["send:First"])
        bridge.ready()
        try await backend.calls.wait(ceiling: .seconds(15)) { $0 == ["send:First", "send:First"] }
        await backend.emit(.token("One"), .completed); await backend.end()
        try await waitUntil { !store.anyTurnRunning }
        #expect(bridge.steered.all == ["First"] && !store.hasWaitingTurn(in: bot))
        #expect(bot.messages.filter { $0.role == .assistant }.map(\.content) == ["One"])
    }

    @Test func serverSteerFailedChatSavePreservesSubmittingClaim() async throws {
        let (store, bot, _, bridge) = try await queueServerMessage { _ in (200, ["delivered": true]) }
        let claim = try #require(store.turns.nextMessages.first)
        // Simulate another writer changing the saved chat while the message waits.
        var data = try Data(contentsOf: store.fileURL)
        data.append(0x20)
        try data.write(to: store.fileURL, options: .atomic)
        try await waitUntil(timeout: .seconds(15)) { store.turns.saveFailing && !store.hasWaitingTurn(in: bot) }
        let records = try store.journal().records(NextMessageRecord.self, kind: AppStore.nextMessageKind)
        #expect(records.first { $0.id == claim.id }?.state == .submitting)
        #expect(bridge.steered.all == ["First"])
    }

    @Test func firstPromptQueueCheckRunsImmediatelyWithoutTwoSecondSleep() async throws {
        let backend = ScriptedTurnBackend(steerless: true)
        let (store, bot) = steerStore(backend)
        let bridge = PromptBridge(agentName: HerdrBackend.agentName(botName: bot.name, botID: bot.id)) { _ in
            (200, ["delivered": true])
        }
        let served = bridge.session()
        store.saveHerdrServer(.init(id: HerdrServer.defaultID, name: "Studio", kind: .address, address: served.address), token: "t")
        store.herdrClientSetup = { $0.session = served.session }
        bridge.takesCurrentSteer()
        bridge.move()
        #expect(store.send(text: "First"))
        try await backend.calls.wait { $0 == ["send:First"] }
        let started = ContinuousClock.now
        await backend.fail(HerdrClient.BusySession(core: "c", ref: .init(address: "t7", createdMs: 9)))
        try await bridge.steered.wait(ceiling: .seconds(5)) { $0 == ["First"] }
        #expect(ContinuousClock.now - started < .seconds(1), "first checkPromptQueue must not sleep 2s")
    }

    @Test func promptReadyAfterQueuedSendIsCancelledDoesNotDispatch() async throws {
        let backend = ScriptedTurnBackend(steerless: true), (store, bot) = steerStore(backend)
        let bridge = PromptBridge(agentName: HerdrBackend.agentName(botName: bot.name, botID: bot.id))
        let served = bridge.session()
        store.saveHerdrServer(.init(id: HerdrServer.defaultID, name: "Studio", kind: .address, address: served.address), token: "t")
        store.herdrClientSetup = { $0.session = served.session }
        #expect(store.send(text: "First"))
        try await backend.calls.wait { $0 == ["send:First"] }
        #expect(store.send(text: "Second"))
        await backend.fail(HerdrClient.Failure.waitingAtPrompt)
        try await waitUntil { store.isIdle(bot) && !store.turns.checkingPromptQueues.isEmpty }
        let first = try #require(bot.messages.first { $0.content == "First" })
        let claim = try #require(store.waitingDirectClaim(for: first))
        #expect(store.cancelQueuedSend(claim))
        bridge.ready()
        try await waitUntil { store.turns.checkingPromptQueues.isEmpty }
        #expect(!store.hasWaitingTurn(in: bot) && store.isIdle(bot))
        #expect(backend.calls.all == ["send:First"])
    }

    @Test func refusedSignInAppearsInItsChatWhileTheMessageCanBeRetried() {
        let (store, bot, peer, _) = makeStore()
        let group = GroupChat(name: "Review", memberIDs: [bot.id, peer.id])
        store.groups = [group]
        let ref = HerdrClient.AgentRef(address: "t9", createdMs: 20)
        let failure = HerdrClient.Failure.signInRequired(ref, "Gemini")
        let row = ChatMessage(role: .assistant, content: "")
        group.messages.append(row)
        store.finishTurn(.error(failure), assistant: row, bot: bot, in: group)
        #expect(row.turnState == .notSent && row.metadata[TurnKey.why] == "sign-in required" && store.errorMessage == nil)
        #expect(store.herdrPrompt(for: bot, in: group)?.agent == ref)
        #expect(store.herdrPrompt(for: peer, in: group) == nil && store.herdrPrompt(for: bot, in: nil) == nil)
        store.forgetHerdrAgentState(for: bot)
        #expect(store.herdrPrompt(for: bot, in: group) == nil)

        let direct = ChatMessage(role: .assistant, content: "")
        bot.messages.append(direct)
        store.finishTurn(.error(failure), assistant: direct, bot: bot, in: bot)
        #expect(store.herdrPrompt(for: bot, in: nil)?.actionTitle == "Sign in here")
        #expect(direct.turnState == .notSent && store.errorMessage == nil)
    }

    /// A bot's AI is signed out: its message waits, the server signs the AI in (`AISignInSheet`), and once that is done
    /// the agent that waited at its sign-in is ended and the message goes by itself, once. Not while still signed out.
    @Test func aMessageHeldForASignInIsSentOnceTheSignInEnds() async throws {
        let backend = ScriptedTurnBackend(steerless: true), (store, bot) = steerStore(backend)
        let bridge = PromptBridge(agentName: HerdrBackend.agentName(botName: bot.name, botID: bot.id))
        bridge.statusKind("auth")
        let served = bridge.session()
        store.saveHerdrServer(.init(id: HerdrServer.defaultID, name: "Studio", kind: .address, address: served.address), token: "t")
        store.herdrClientSetup = { $0.session = served.session }
        #expect(store.send(text: "First"))
        try await backend.calls.wait { $0 == ["send:First"] }
        let ref = HerdrClient.AgentRef(address: "t7", createdMs: 9)
        await backend.fail(HerdrClient.Failure.signInRequired(ref, "Agent One"))
        try await waitUntil { store.isIdle(bot) && store.hasWaitingTurn(in: bot) }
        #expect(store.herdrPrompt(for: bot, in: nil)?.needsSignIn == true && store.herdrPrompt(for: bot, in: nil)?.agent == ref)
        #expect(await store.serverSignIn(for: bot) == nil, "the bridge has no sign-in route: the chat falls back to the agent's terminal")
        // The sign-in ended, but the program still says it is signed out: nothing is ended or sent.
        #expect(await store.resumeAfterSignIn(for: bot, in: nil, agent: ref) == false)
        #expect(bridge.ends.all.isEmpty && store.hasWaitingTurn(in: bot) && backend.calls.all == ["send:First"])
        bridge.signedIn()
        #expect(await store.resumeAfterSignIn(for: bot, in: nil, agent: ref))
        #expect(bridge.ends.all == ["t7 relaunch"] && store.herdrPrompt(for: bot, in: nil) == nil)
        try await backend.calls.wait(ceiling: .seconds(15)) { $0 == ["send:First", "send:First"] }
        await backend.emit(.token("One"), .completed); await backend.end()
        try await waitUntil { !store.anyTurnRunning && !store.hasWaitingTurn(in: bot) }
        #expect(bot.messages.filter { $0.role == .assistant }.map(\.content) == ["One"] && backend.calls.all == ["send:First", "send:First"])
    }

    @Test func resumeAfterSignInDoesNotEndBlockedAgentOnOlderBridgeWithoutRelaunchCapability() async throws {
        let backend = ScriptedTurnBackend(steerless: true), (store, bot) = steerStore(backend)
        let bridge = PromptBridge(agentName: HerdrBackend.agentName(botName: bot.name, botID: bot.id))
        bridge.statusKind("auth")
        bridge.withoutRelaunchPreservesHandoffs()
        let served = bridge.session()
        store.saveHerdrServer(.init(id: HerdrServer.defaultID, name: "Studio", kind: .address, address: served.address), token: "t")
        store.herdrClientSetup = { $0.session = served.session }
        #expect(store.send(text: "First"))
        try await backend.calls.wait { $0 == ["send:First"] }
        let ref = HerdrClient.AgentRef(address: "t7", createdMs: 9)
        await backend.fail(HerdrClient.Failure.signInRequired(ref, "Agent One"))
        try await waitUntil { store.isIdle(bot) && store.hasWaitingTurn(in: bot) }
        bridge.signedIn()

        // An older bridge that does not advertise `relaunch_preserves_handoffs` must NOT receive `/end`.
        #expect(await store.resumeAfterSignIn(for: bot, in: nil, agent: ref) == false)
        #expect(bridge.ends.all.isEmpty)
        #expect(store.herdrPrompt(for: bot, in: nil)?.agent == ref)
        #expect(store.errorMessage?.contains("Update the workspace server") == true)
    }

    @Test func aWaitingAgentIsRaisedOnceAsUnreadAndANotification() async throws {
        let (store, bot, _, notices) = makeStore()
        #expect(store.herdrPrompts[bot.id] == nil && !bot.isUnread && !store.needsAttention(bot))
        store.herdrTurnStatus(blocked, for: bot)
        try await waitUntil { store.herdrPrompts[bot.id] != nil }
        let prompt = store.herdrPrompts[bot.id]
        #expect(prompt?.program == "Agent One" && prompt?.title == "Agent One is waiting for your answer")
        #expect(bot.isUnread, "the chat is marked unread")
        #expect(store.needsAttention(bot), "and its face wears the attention mark")
        #expect(notices.sent.count == 1 && notices.sent.first?.bot == "Infra" && notices.sent.first?.text == "Agent One is asking a question and waits for your answer.")
        // The server goes on saying that it waits, for hours: nothing is raised again.
        for _ in 0..<5 { store.herdrTurnStatus(blocked, for: bot) }
        #expect(notices.sent.count == 1 && store.herdrPrompts[bot.id]?.since == prompt?.since)
        // The person reads the chat (the mark goes) while the agent still waits: it is not marked again.
        store.open(bot)
        #expect(!bot.isUnread)
        store.herdrTurnStatus(blocked, for: bot)
        #expect(!bot.isUnread && notices.sent.count == 1)
    }

    @Test func thePromptGoesWhenTheAgentMovesAndANewOneIsRaisedAnew() async throws {
        let (store, bot, other, notices) = makeStore()
        store.herdrTurnStatus(blocked, for: bot)
        try await waitUntil { store.herdrPrompts[bot.id] != nil }
        store.herdrTurnStatus(.working(program: "Agent One"), for: bot)
        #expect(store.herdrPrompts[bot.id] == nil && !store.needsAttention(bot))
        store.herdrTurnStatus(blocked, for: bot)
        try await waitUntil { store.herdrPrompts[bot.id] != nil }
        #expect(store.herdrPrompts[bot.id] != nil && notices.sent.count == 2, "a second question is a new thing to tell")
        // The turn ends (the person stopped it, or it finished): no prompt is left behind.
        store.herdrTurnStatus(nil, for: bot)
        #expect(store.herdrPrompts[bot.id] == nil)
        #expect(store.herdrPrompts[other.id] == nil && notices.sent.allSatisfy { $0.bot == "Infra" }, "only the bot that waits")
    }

    @Test func aMutedBotIsMarkedButSendsNoNotification() async throws {
        let (store, bot, _, notices) = makeStore()
        bot.notificationsEnabled = false
        store.herdrTurnStatus(blocked, for: bot)
        try await waitUntil { store.herdrPrompts[bot.id] != nil }
        #expect(store.herdrPrompts[bot.id] != nil && bot.isUnread)
        #expect(notices.sent.isEmpty, "the bot's notification switch is respected")
    }

    @Test func anAgentThatWaitsBeforeAnyMessageIsRaisedToo() async throws {
        let (store, bot, _, notices) = makeStore()
        // The chat header's reading of the server's list: the agent shows a prompt, and no turn runs.
        store.herdrReadiness[bot.id] = .blocked(program: "Agent One")
        try await waitUntil { store.herdrPrompts[bot.id] != nil }
        #expect(store.herdrPrompts[bot.id]?.program == "Agent One" && notices.sent.count == 1)
        store.herdrReadiness[bot.id] = .ready
        #expect(store.herdrPrompts[bot.id] == nil)
        store.herdrReadiness[bot.id] = .starting(program: "Agent One")
        #expect(store.herdrPrompts[bot.id] == nil && notices.sent.count == 1)
    }

    @Test func aTurnThatReportsAWaitingAgentRaisesItAndItsEndClearsIt() async throws {
        let (store, bot, _, notices) = makeStore()
        let reply = ChatMessage(role: .assistant, content: "", isStreaming: true, turnState: .incomplete)
        bot.messages = [ChatMessage(role: .user, content: "hi"), reply]
        let (stream, feed) = AsyncThrowingStream<AgentEvent, Error>.makeStream()
        let consuming = Task { try await store.consumeTurn(stream, assistant: reply, bot: bot) }
        feed.yield(.status(HerdrTurnStatus.working(program: "Agent One").code)); feed.yield(.status(blocked.code))
        try await waitUntil { store.herdrPrompts[bot.id] != nil }
        #expect(reply.metadata[TurnKey.agent] == blocked.code && notices.sent.count == 1)
        feed.yield(.completed); feed.finish()
        let end = try await consuming.value
        store.finishTurn(end, assistant: reply, bot: bot, in: bot)
        #expect(store.herdrPrompts[bot.id] == nil && reply.metadata[TurnKey.agent] == nil)
    }

    @Test(arguments: ["permission", "trust"])
    func aGroupTurnRaisesItsOwnTerminalPromptAndClearsItOnEnd(kind: String) async throws {
        let (store, bot, _, notices) = makeStore()
        let group = GroupChat(name: "Review", memberIDs: [bot.id])
        store.groups = [group]
        let name = try #require(HerdrBackend.groupRuntimeName(sessionID: store.turnSessionID(in: group, bot: bot), botID: bot.id))
        let bridge = PromptBridge(agentName: name)
        bridge.statusKind(kind)
        bridge.show(kind == "trust" ? "Do you trust this folder?" : "Would you like to run the following command?")
        let served = bridge.session()
        store.herdrClientSetup = { $0.session = served.session }
        store.saveHerdrServer(.init(id: HerdrServer.defaultID, name: "Studio", kind: .address, address: served.address), token: "t")
        let reply = ChatMessage(role: .assistant, content: "", isStreaming: true, authorID: bot.id)
        let (stream, feed) = AsyncThrowingStream<AgentEvent, Error>.makeStream()
        defer { feed.finish() }
        let consuming = Task { try await store.consumeTurn(stream, assistant: reply, bot: bot, group: group) }
        feed.yield(.status(blocked.code))
        try await waitUntil { store.herdrPrompts[group.id] != nil }
        #expect(store.herdrPrompts[group.id]?.agent == .init(address: "t7", createdMs: 9))
        #expect(group.isUnread && store.herdrPrompts[bot.id] == nil && !bot.isUnread)
        #expect(notices.sent.count == 1 && notices.sent.first?.group == group.name)
        #expect(store.herdrPromptAnswer(for: bot, in: group) == .browser(URL(string: served.address)!))
        feed.yield(.status(blocked.code)); feed.yield(.completed); feed.finish()
        store.finishTurn(try await consuming.value, assistant: reply, bot: bot, in: group)
        #expect(store.herdrPrompts[group.id] == nil && notices.sent.count == 1)
    }

    @Test func concurrentGroupTurnsKeepTheirOwnPermissionPrompts() {
        let (store, primary, other, _) = makeStore()
        store.herdrClientSetup = nil
        let group = GroupChat(name: "Review", memberIDs: [primary.id, other.id])
        store.groups = [group]
        store.beginTurn(in: group, bot: primary, assistant: nil)
        let second = ConversationTurn(conversation: group, botID: other.id, assistant: nil, groupRun: nil)
        store.runningTurns[second.token] = second
        for (bot, address) in [(primary, "t1"), (other, "t2")] {
            store.herdrTurnStatus(blocked, for: bot, in: group)
            let id = store.herdrPromptID(for: bot, in: group)
            store.herdrPrompts[id] = HerdrPrompt(program: bot.name, question: "Allow fixture?",
                                                  agent: .init(address: address, createdMs: 1), since: Date())
        }
        #expect(store.herdrPrompt(for: primary, in: group)?.agent?.address == "t1")
        #expect(store.herdrPrompt(for: other, in: group)?.agent?.address == "t2")
        store.herdrTurnStatus(nil, for: primary, in: group)
        #expect(store.herdrPrompt(for: primary, in: group) == nil)
        #expect(store.herdrPrompt(for: other, in: group)?.agent?.address == "t2")
        group.memberIDs.removeAll { $0 == other.id }
        #expect(store.herdrPromptAnswer(for: other, in: group) == nil)
    }

    @Test func theChatShowsWhatTheTerminalAsks() async throws {
        let (store, bot, _, _) = makeStore()
        let bridge = PromptBridge(agentName: HerdrBackend.agentName(botName: bot.name, botID: bot.id))
        let served = bridge.session()
        store.saveHerdrServer(HerdrServer(id: HerdrServer.defaultID, name: "Studio", kind: .address, address: served.address), token: "t")
        store.herdrClientSetup = { made in made.session = served.session }
        bridge.show("""
            ╭──────────────────────────────────────────────╮
            │ Would you like to run the following command? │
            ╰──────────────────────────────────────────────╯

              $ make publish

            › 1. Yes, proceed (y)
              2. No, and tell the agent what to do differently (esc)
            """)
        store.herdrTurnStatus(.blocked(program: nil), for: bot)
        #expect(store.herdrPrompts[bot.id] == nil && store.herdrPromptAnswer(for: bot) == nil)
        try await waitUntil { store.herdrPrompts[bot.id] != nil }
        let prompt = try #require(store.herdrPrompts[bot.id])
        #expect(prompt.question == "Would you like to run the following command?\n$ make publish\n› 1. Yes, proceed (y)\n2. No, and tell the agent what to do differently (esc)")
        #expect(prompt.agent == HerdrClient.AgentRef(address: "t7", createdMs: 9))
        #expect(prompt.program == "Agent One", "the server's name for the agent program, when the turn gave none")
        #expect(store.herdrPromptAnswer(for: bot) == .browser(URL(string: served.address)!))
        // A second question on the same screen replaces the first.
        bridge.show("Allow reading /etc/hosts?\n› Yes\n  No")
        await store.refreshHerdrPrompt(for: bot)
        #expect(store.herdrPrompts[bot.id]?.question == "Allow reading /etc/hosts?\n› Yes\nNo")
        // A screen that cannot be read leaves what was read.
        bridge.show("")
        await store.refreshHerdrPrompt(for: bot)
        #expect(store.herdrPrompts[bot.id]?.question == "Allow reading /etc/hosts?\n› Yes\nNo")
    }

    @Test func theButtonOpensTheAgentsOwnTerminalWhereverItsServerIs() throws {
        func script(_ address: String) -> String { "attach \(address)" }
        let mac = HerdrServer(id: "a", name: "This Mac", kind: .local, address: HerdrServer.loopback(port: 8787))
        #expect(HerdrPromptAnswer.plan(server: mac, address: "t7", name: "Infra", localScript: script, sshOptions: nil) == .terminal(script: "attach t7"))
        let box = HerdrServer(id: "b", name: "Studio", kind: .ssh, address: HerdrServer.loopback(port: 8787), sshHost: "studio.example.com", sshUser: "deploy")
        let options = try #require(HerdrTunnel.options(for: box, home: "/Users/you"))
        guard case .terminal(let remote)? = HerdrPromptAnswer.plan(server: box, address: "t7", name: "Infra", localScript: script, sshOptions: options) else { Issue.record("no terminal for a server over SSH"); return }
        #expect(remote.hasPrefix("#!/bin/sh\n") && remote.contains("exec '/usr/bin/ssh' '-t' "))
        #expect(remote.contains("'-l' 'deploy'") && remote.contains("'--' 'studio.example.com' "))
        #expect(remote.contains("exec \"$c\" attach t7") && remote.contains("exec hc attach t7"), "Herdr Core's own viewer, on the server")
        let typed = HerdrServer(id: "c", name: "Other", kind: .address, address: "http://10.0.0.5:8787")
        #expect(HerdrPromptAnswer.plan(server: typed, address: "t7", name: "Infra", localScript: script, sshOptions: nil) == .browser(URL(string: "http://10.0.0.5:8787")!))
        #expect(HerdrPromptAnswer.terminal(script: "").button == "Answer in Terminal" && HerdrPromptAnswer.browser(URL(string: "http://x")!).button == "Open in Browser")
        // An address that is not a terminal's name never reaches a command line.
        for bad in ["", "t7; rm -rf ~", "-oProxyCommand=x", "t7 t8", "$(id)", "t7'"] {
            #expect(!HerdrPromptAnswer.isSafe(address: bad))
            #expect(HerdrPromptAnswer.plan(server: mac, address: bad, name: "Infra", localScript: script, sshOptions: nil) == nil)
            #expect(HerdrPromptAnswer.plan(server: box, address: bad, name: "Infra", localScript: script, sshOptions: options) == nil)
        }
        #expect(HerdrPromptAnswer.isSafe(address: "t7") && HerdrPromptAnswer.isSafe(address: "build-box/t12"))
    }

    @Test func aClaudeWelcomeScreenNeverMarksTheBotUnreadOrNotifies() async throws {
        let (store, bot, _, notices) = makeStore()
        let bridge = PromptBridge(agentName: HerdrBackend.agentName(botName: bot.name, botID: bot.id))
        bridge.statusKind("ready")
        bridge.show("Claude Code v2\nWelcome back!\n❯ Try fixing a bug\n? for shortcuts")
        let served = bridge.session()
        store.saveHerdrServer(.init(id: HerdrServer.defaultID, name: "Studio", kind: .address, address: served.address), token: "fixture")
        store.herdrClientSetup = { $0.session = served.session }
        store.herdrTurnStatus(.blocked(program: "Claude"), for: bot)
        await store.refreshHerdrPrompt(for: bot)
        #expect(store.herdrPrompts[bot.id] == nil && !bot.isUnread && notices.sent.isEmpty)
        bridge.show("Do you trust the files in this folder?\n1. Yes, I trust this folder\n2. No, exit")
        await store.refreshHerdrPrompt(for: bot)
        try await waitUntil { store.herdrPrompts[bot.id] != nil }
        #expect(bot.isUnread && notices.sent.count == 1)
    }

    @Test func aRemovedBotLeavesNoPrompt() async throws {
        let (store, bot, _, _) = makeStore()
        store.herdrReadiness[bot.id] = .blocked(program: nil)
        try await waitUntil { store.herdrPrompts[bot.id] != nil }
        #expect(store.herdrPrompts[bot.id] != nil)
        store.bots.removeAll { $0.id == bot.id }
        store.herdrReadiness[bot.id] = nil
        #expect(store.herdrPrompts[bot.id] == nil)
    }
}

@MainActor @Test func boppyShowsTheInterBotLaunchOnItsPromptWhileAstraIsPending() async throws {
    let store = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
    let bot = Bot(name: "Boppy", backend: .herdr)
    let id = bot.id.uuidString.lowercased(), name = HerdrBackend.agentName(botName: bot.name, botID: bot.id)
    let requests = AwaitableLog<String>()
    let http = MockHTTPProtocol.serve { req in
        let path = req.url?.path ?? ""
        requests.append("\(req.httpMethod ?? "") \(path)")
        switch path {
        case "/api/workspace":
            let agent: [String: Any] = ["name":name, "address":"fixture", "created_ms":9, "state":"live", "template":"runner",
                                        "status":["state":"blocked", "kind":"permission"]]
            let template: [String: Any] = ["name":"runner", "runtime":["harness":"Gemini"], "model_agent":"fixture",
                                           "models":[["id":"astra", "label":"Astra"]]]
            return (200, ["core":"fixture-core", "agents":[agent], "templates":[template]])
        case "/api/profiles":
            let launch: [String: Any] = ["core":"fixture-core", "address":"fixture", "created_ms":9,
                                         "runtime":["harness":"Gemini", "model":"Gemini Neon", "model_id":"neon"]]
            return (200, [["id":1, "runtime_name":name, "sessions":[launch]]])
        case "/api/agents/fixture/9/output":
            return (200, ["text":"Would you like to run the following command?\nSSH directory listing (fixture)\n1. Allow once\n2. Deny"])
        case "/api/bots": return (200, ["bots":[]])
        case "/api/bots/history":
            let item: [String: Any] = ["id":1,"bot":id,"kind":"message","text":"Doc sent Boppy the archive question.",
                                       "at_ms":1000,"unread":true,"notify":false]
            return (200, ["items":[item],"more":false])
        case "/api/approvals":
            return (200, ["pending":[["id":7,"agent":name,"provider":"Gemini","tool":"SSH fixture","cwd":"/fixture",
                                      "arguments":"archive","core":"fixture-core","address":"fixture","created_ms":9,"launch_model":"Gemini Neon"]]])
        default: return (404, [:])
        }
    }
    let server = HerdrServer(id: HerdrServer.defaultID, name: "Fixture", kind: .address, address: "http://\(http.host)")
    store.saveHerdrServer(server, token: "fixture")
    store.herdrClientSetup = { $0.session = http.session }
    store.bots = [bot]
    store.setHerdrModel("astra", for: bot)
    await store.syncTeam(server)
    #expect(bot.messages.contains { $0.content == "Doc sent Boppy the archive question." })
    let reading = try #require(await store.refreshHerdrAgentReading(for: bot, requireFresh: true))
    #expect(reading.short == "Gemini Neon" && reading.pendingLine?.contains("next new direct turn") == true)
    #expect(reading.model?.id == "astra")
    store.herdrTurnStatus(.blocked(program: "Gemini"), for: bot)
    try await waitUntil { store.herdrPrompts[bot.id]?.origin?.contains("Gemini Neon · fixture/9") == true }
    let reviews = try await store.herdrClient(for: server).approvals(for: name)
    #expect(reviews.map(\.launchModel) == ["Gemini Neon"])
    #expect(store.modelSwitchPending(bot))
    #expect(requests.all.allSatisfy { !$0.hasPrefix("POST /api/agents/") && !$0.hasPrefix("POST /api/approvals") })
}

@MainActor @Test func activityMatchesApprovalsToTheCurrentServerChatAndSession() async throws {
    let store = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
    let bot = Bot(name: "Build", backend: .herdr)
    let group = GroupChat(name: "Release", memberIDs: [bot.id])
    store.bots = [bot]; store.groups = [group]
    let direct = try #require(store.approvalAgentNames(for: bot, in: nil).first)
    let shared = try #require(store.approvalAgentNames(for: bot, in: group).first)
    let requests = AwaitableLog<String>()
    let http = MockHTTPProtocol.serve { request in
        let path = request.url?.path ?? ""
        requests.append(path)
        switch path {
        case "/api/approvals":
            let rows: [[String: Any]] = [(direct, 1, 8), (shared, 2, 9), (shared, 3, 7)].map { name, id, created in
                ["id": id, "agent": name, "provider": "Codex", "tool": "Shell", "arguments": "run",
                 "cwd": "/fixture", "core": "core", "address": name, "created_ms": created]
            }
            return (200, ["pending": rows])
        case "/api/workspace":
            let agents: [[String: Any]] = [(direct, 8), (shared, 9)].map { name, created in
                ["name": name, "address": name, "created_ms": created, "state": "live"]
            }
            return (200, ["agents": agents, "core": "core", "templates": []])
        default: return (404, [:])
        }
    }
    let server = HerdrServer(id: HerdrServer.defaultID, name: "Fixture", kind: .address, address: "http://\(http.host)")
    store.saveHerdrServer(server, token: "fixture")
    store.herdrClientSetup = { $0.session = http.session }
    let pending = try await store.herdrClient(for: server).approvals(for: [direct, shared])
    let inboxes = [server.id: WorkspaceApprovalInbox(server: server, requests: pending, unavailable: false)]
    #expect(requests.all == ["/api/approvals", "/api/workspace"])
    #expect(store.approvals(for: bot, in: nil, inboxes: inboxes).map(\.id) == [1])
    #expect(store.approvals(for: bot, in: group, inboxes: inboxes).map(\.id) == [2])
    #expect(store.workspaceActivity(inboxes: inboxes).filter { $0.section == .attention }.map(\.id) == [bot.id, group.id])
    let review = try #require(store.workspaceReviews(in: .group(group), inboxes: inboxes).first)
    let advice = HerdrClient.Approval.Reviewer(model: "opus", assessment: "This command prints a word.", botName: "Scout")
    store.recordCommandDecision(for: bot, server: server, subject: "printf audit", outcome: "Denied", reviewer: advice, group: review.group)
    #expect(bot.messages.isEmpty)
    let row = try #require(group.messages.last)
    #expect(row.commandReview == advice && AppOnlyLine.isAppOnly(row))
    #expect(row.content == "Build · Denied · printf audit")
    #expect(store.recentInboxDecisions.first?.reviewer == advice)

    store.recordCommandDecision(for: bot, server: server, subject: "printf other", outcome: "Allowed once",
                              reviewer: .init(model: "opus", assessment: nil), group: nil)
    #expect(bot.messages.count == 1 && group.messages.count == 1)
    #expect(bot.messages.last?.content == "Allowed once · printf other")
    #expect(bot.messages.last?.commandReview == nil)
    store.recordCommandDecision(for: bot, server: server, subject: "printf scoped", outcome: "Rule saved for /work", reviewer: nil, group: group)
    #expect(group.messages.last?.content == "Build · Rule saved for /work · printf scoped")
    #expect(bot.messages.count == 1)
    #expect(store.recentInboxDecisions.first?.reviewer == nil)
    var moved = server
    moved.address = "http://127.0.0.1:4567"
    store.saveHerdrServer(moved, token: "changed")
    #expect(store.approvals(for: bot, in: group, inboxes: inboxes).isEmpty)
}

/// A pasted code is typed into the AI's own program, so it must be one plain word: nothing in it may press a key.
@Test func aSignInCodeIsOnePlainWord() {
    #expect(AISignInSheet.code(from: "  abc#DEF-123_x\n") == "abc#DEF-123_x")
    for text in ["", "  \n", "two words", "a\nb", "a\u{1b}[A", "a\rb", "a\tb", "ko\u{0142}o", String(repeating: "a", count: 4097)] { #expect(AISignInSheet.code(from: text) == nil) }
    #expect(AISignInSheet.hint(code: true) != AISignInSheet.hint(code: false))
}

/// A code opens an account: the sheet and what types it write it to no log, setting or error text.
@Test func aSignInCodeIsNeitherLoggedNorStored() throws {
    let root = URL(fileURLWithPath: #filePath).deletingLastPathComponent().deletingLastPathComponent().deletingLastPathComponent()
    let source = try String(contentsOf: root.appending(path: "Sources/AgentApp/Views/HerdrTerminalSheet.swift"), encoding: .utf8)
    for word in ["print(", "NSLog", "Logger", "os_log", "UserDefaults", "AppStorage", "SceneStorage", "UIClickDiagnostics"] { #expect(!source.contains(word), "\(word)") }
    #expect(source.contains("SecureField(L10n.tr(\"Code from the page\"), text: $entered)") && source.contains("arguments: [\"line\": line]"))
}
