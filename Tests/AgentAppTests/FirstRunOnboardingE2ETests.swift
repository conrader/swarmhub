import AppKit
import Foundation
import SwiftUI
import Testing
@testable import AgentApp

// End-to-end first-run onboarding integration tests:
// fresh launch -> workspace connection -> AI readiness/sign-in -> first bot creation & selection ->
// first prompt -> streaming draft -> final useful visible reply -> persisted completion & relaunch.

private final class OnboardingServerState: @unchecked Sendable {
    private let lock = NSLock()
    var workspaceReachable = true
    var workspaceFailure: (Int, Any) = (0, URLError(.cannotConnectToHost))
    var aiSignedIn = true
    var signInStarts = 0
    var agentCreated = false
    var agentName: String?
    var agentTemplate: String?
    var agentWorkspaceID: String?
    var draftText: String?
    var finalReplyText: String?
    var releaseFinalReply = false

    func snapshot<T>(_ read: (OnboardingServerState) -> T) -> T {
        lock.lock(); defer { lock.unlock() }; return read(self)
    }

    func update(_ mutate: (OnboardingServerState) -> Void) {
        lock.lock(); mutate(self); lock.unlock()
    }
}

private func serveOnboardingWorkspace(_ state: OnboardingServerState,
                                      core: String = "onboarding-core",
                                      token: String = "onboarding-secret",
                                      includeCodex: Bool = false) -> (host: String, session: URLSession) {
    return MockHTTPProtocol.serve { request in
        guard request.value(forHTTPHeaderField: "Authorization") == "Bearer \(token)" else {
            return (401, ["error": "unauthorized"])
        }
        let path = request.url?.path ?? ""
        let method = request.httpMethod ?? "GET"

        switch (method, path) {
        case ("GET", "/api/workspace"):
            let reachable = state.snapshot(\.workspaceReachable)
            if !reachable { return state.snapshot(\.workspaceFailure) }
            let agents: [[String: Any]] = state.snapshot { s in
                guard s.agentCreated, let name = s.agentName else { return [] }
                return [[
                    "address": "t1",
                    "name": name,
                    "created_ms": 100,
                    "state": "live",
                    "template": s.agentTemplate ?? "swarmhub-claude",
                    "status": ["state": s.releaseFinalReply ? "idle" : "working"],
                ]]
            }
            var templates: [[String: Any]] = [[
                "name": "swarmhub-claude",
                "takes_model": true,
                "runtime": ["harness": "Claude Code"],
                "models": [
                    ["id": "claude-sonnet-4-5", "label": "Sonnet 4.5"],
                    ["id": "claude-opus-4-1", "label": "Opus 4.1"],
                ],
            ]]
            if includeCodex {
                templates.append([
                    "name": "swarmhub-codex",
                    "takes_model": true,
                    "runtime": ["harness": "Codex"],
                    "models": [["id": "gpt-5.3-codex", "label": "GPT-5.3 Codex"]],
                ])
            }
            return (200, [
                "core": core,
                "version": "1",
                "workspace_root": "/Users/test/SwarmHub",
                "bot_workspaces": true,
                "agents": agents,
                "templates": templates,
            ] as [String: Any])

        case ("GET", "/api/machines"):
            return (404, ["error": "no machines route"])

        case ("GET", "/api/profiles"):
            return (200, [Any]())

        case ("GET", "/api/ais"):
            var programs: [[String: Any]] = [[
                "id": "claude",
                "name": "Claude Code",
                "installed": true,
                "template": "swarmhub-claude",
                "template_written": true,
                "how": "Install Claude Code.",
            ]]
            if includeCodex {
                programs.append([
                    "id": "codex",
                    "name": "Codex",
                    "installed": true,
                    "template": "swarmhub-codex",
                    "template_written": true,
                    "how": "Install Codex.",
                ])
            }
            return (200, [
                "verified_install": true,
                "can_add_ai": true,
                "programs": programs,
            ] as [String: Any])

        case ("GET", "/api/runtime-account/swarmhub-claude"):
            let signedIn = state.snapshot(\.aiSignedIn)
            return (200, [
                "state": signedIn ? "signed_in" : "signed_out",
                "sign_in": true,
            ] as [String: Any])

        case ("GET", "/api/runtime-account/swarmhub-codex"):
            return (200, ["state": "signed_in", "sign_in": true] as [String: Any])

        case ("POST", "/api/runtime-account/swarmhub-claude/sign-in"):
            state.update { $0.signInStarts += 1 }
            return (200, [
                "agent": ["address": "login-1", "created_ms": 42],
                "program": "Claude Code",
            ] as [String: Any])

        case ("GET", "/api/runtime-account/sign-in/login-1/42"):
            let signedIn = state.snapshot(\.aiSignedIn)
            return (200, ["live": !signedIn] as [String: Any])

        case ("POST", "/api/agents"):
            if let data = request.bodyData,
               let body = try? JSONSerialization.jsonObject(with: data) as? [String: Any] {
                state.update {
                    $0.agentCreated = true
                    $0.agentName = body["name"] as? String
                    $0.agentTemplate = body["template"] as? String
                    $0.agentWorkspaceID = body["workspace_id"] as? String
                }
            } else {
                state.update { $0.agentCreated = true }
            }
            let createdName = state.snapshot(\.agentName) ?? "ada"
            return (201, [
                "core": core,
                "address": "t1",
                "created_ms": 100,
                "name": createdName,
                "state": "live",
                "template": state.snapshot(\.agentTemplate) ?? "swarmhub-claude",
            ] as [String: Any])

        case ("GET", "/api/history/\(core)/t1/100/draft"):
            let draft: Any = state.snapshot(\.draftText).map { ["text": $0] } ?? NSNull()
            return (200, ["draft": draft, "tools": [Any]()] as [String: Any])

        case ("GET", "/api/history/\(core)/t1/100"):
            let items: [[String: Any]] = state.snapshot { s in
                guard s.releaseFinalReply, let reply = s.finalReplyText else { return [] }
                return [["id": 1, "kind": "reply", "text": reply]]
            }
            return (200, ["items": items] as [String: Any])

        default:
            return (404, ["error": "unhandled route \(method) \(path)"])
        }
    }
}

@MainActor private func makeFreshOnboardingStore(url: URL, defaults: UserDefaults, keys: InMemoryKeyStore, session: URLSession) -> AppStore {
    let store = AppStore(storeURL: url, autoStart: false, keyStore: keys, defaults: defaults)
    store.herdrClientSetup = { client in
        client.session = session
        client.following = .polling
        client.pollInterval = .milliseconds(5)
        client.agentCheckInterval = .milliseconds(25)
    }
    return store
}

@MainActor @Test func freshInstallOnboardingToFirstStreamingAndFinalReplyAndRelaunch() async throws {
    let defaults = isolatedDefaults()
    let keys = InMemoryKeyStore()
    let storeURL = temporaryStore()
    let state = OnboardingServerState()
    state.draftText = "Drafting your 20-minute kickoff agenda…"
    state.finalReplyText = """
    Here is your 20-minute project kickoff agenda:
    1. Align on scope and success criteria (5 min)
    2. Confirm owners and timeline milestones (10 min)
    3. Finalize open decisions checklist (5 min)
    """
    let token = "onboarding-secret"
    let served = serveOnboardingWorkspace(state, token: token)
    let store = makeFreshOnboardingStore(url: storeURL, defaults: defaults, keys: keys, session: served.session)

    // 1. Fresh launch: empty workspace, no bots, wizard required, nothing persisted yet.
    #expect(store.bots.isEmpty)
    #expect(store.selectedBot == nil)
    #expect(!store.herdrConfigured)
    #expect(FirstRun.settle(store))
    #expect(FirstRun.state(defaults) == nil)
    #expect(!FileManager.default.fileExists(atPath: storeURL.path))

    // 2. Onboarding Step 1 -> Step 2 (Connect workspace).
    var flow = FirstRun.resume(in: defaults)
    #expect(flow.step == .herdr && flow.place == .local)
    defaults.set(HerdrServer.Kind.address.rawValue, forKey: FirstRun.routeKey)
    flow.apply(.pickHerdr(.address))
    #expect(flow.step == .herdr)
    flow.herdr.address = "http://\(served.host)"
    flow.herdr.key = token

    let outcome = await store.testSetupHerdr(flow.herdr)
    guard case .connected(let server, let testedKey, let offer) = outcome else {
        Issue.record("Expected connected workspace outcome, got \(outcome)")
        return
    }
    flow.apply(.herdrTest(outcome, bots: store.setupHerdrBots(on: server)))
    #expect(flow.herdrReady && flow.herdrServer == server && flow.herdrKey == token)
    #expect(offer.programs.map(\.template) == ["swarmhub-claude"])

    // 3. Step 2 -> Step 3 (Your AIs: verify signed-in AI tool).
    flow.apply(.advance)
    #expect(flow.step == .ais && !flow.aisReady)
    let rows = await store.readServerAIs(on: server, key: testedKey, offer: offer)
    flow.apply(.aiRows(rows))
    #expect(flow.aisReady)
    #expect(flow.assignmentAIRows.map(\.id) == ["claude"])
    #expect(flow.assignmentAIRows.first?.state == .signedIn)

    // 4. Step 3 -> Step 4 (Main bot creation & auto-selection).
    flow.apply(.advance)
    #expect(flow.step == .mainBot)
    #expect(flow.mainBot.template == "swarmhub-claude")
    #expect(flow.isLastWizardStep)
    flow.mainBot.name = "Ada"
    #expect(flow.mainBotReady)

    let mainBot = try store.commitSetupWizard(
        server: flow.herdrServer,
        key: flow.herdrKey,
        main: flow.mainBot,
        more: flow.moreChosen,
        offer: flow.herdrOffer,
        aiRows: flow.assignmentAIRows
    )
    store.open(mainBot)
    store.composerFocus = mainBot.id

    // Onboarding completion assertions.
    #expect(store.bots.map(\.id) == [mainBot.id])
    #expect(store.selectedBot === mainBot)
    #expect(store.composerFocus == mainBot.id)
    #expect(store.herdrConfigured)
    #expect(keys.key(for: server.keyAccount) == token)
    #expect(FirstRun.state(defaults) == .done)
    #expect(defaults.object(forKey: FirstRun.routeKey) == nil)
    #expect(!FirstRun.settle(store))
    #expect(mainBot.showsReleaseNotesExample)
    #expect(store.herdrFirstReplyHint(for: mainBot) == WizardCopy.firstReply("Ada"))

    // 5. Draft & send the first prompt to the newly created/selected bot.
    store.draftFirstTask(.checklist, for: mainBot)
    let firstPrompt = store.drafts.text(for: mainBot.id)
    #expect(firstPrompt == FirstTask.checklist.prompt)
    #expect(store.send(text: firstPrompt))

    // 6. Observe live streaming draft in the active chat transcript before releasing the final reply.
    try await waitUntil(timeout: .seconds(15)) {
        mainBot.messages.last?.role == .assistant
            && mainBot.messages.last?.isStreaming == true
            && mainBot.messages.last?.content == "Drafting your 20-minute kickoff agenda…"
    }
    #expect(state.snapshot(\.agentCreated))
    #expect(state.snapshot(\.agentTemplate) == "swarmhub-claude")
    #expect(state.snapshot(\.agentWorkspaceID) == mainBot.id.uuidString.lowercased())

    // Release final reply and wait for the turn to settle.
    state.update { $0.releaseFinalReply = true }
    try await waitUntil(timeout: .seconds(15)) { store.runningTurns.isEmpty }

    #expect(mainBot.messages.count == 2)
    #expect(mainBot.messages[0].role == .user && mainBot.messages[0].content == firstPrompt)
    let finalAssistant = try #require(mainBot.messages.last)
    #expect(finalAssistant.role == .assistant)
    #expect(!finalAssistant.isStreaming)
    #expect(finalAssistant.content.contains("20-minute project kickoff agenda"))
    #expect(finalAssistant.content.contains("decisions checklist"))
    #expect(!mainBot.showsReleaseNotesExample)
    #expect(store.herdrFirstReplyHint(for: mainBot) == nil)

    // 7. Relaunch: onboarding wizard is skipped and app opens straight into the first bot's conversation.
    let reopened = makeFreshOnboardingStore(url: storeURL, defaults: defaults, keys: keys, session: served.session)
    #expect(!FirstRun.settle(reopened))
    #expect(FirstRun.state(defaults) == .done)
    let restoredBot = try #require(reopened.selectedBot)
    #expect(restoredBot.id == mainBot.id)
    #expect(restoredBot.name == "Ada")
    #expect(restoredBot.messages.count == 2)
    #expect(restoredBot.messages[0].content == firstPrompt)
    #expect(restoredBot.messages[1].content == finalAssistant.content)
}

@MainActor @Test func onboardingRecoversWhenWorkspaceIsInitiallyUnreachableThenConnects() async throws {
    let defaults = isolatedDefaults()
    let keys = InMemoryKeyStore()
    let storeURL = temporaryStore()
    let state = OnboardingServerState()
    state.workspaceReachable = false
    state.workspaceFailure = (0, URLError(.cannotConnectToHost))
    let token = "retry-secret"
    let served = serveOnboardingWorkspace(state, token: token)
    let store = makeFreshOnboardingStore(url: storeURL, defaults: defaults, keys: keys, session: served.session)

    var flow = SetupFlow()
    flow.apply(.pickHerdr(.address))
    flow.herdr.address = "http://\(served.host)"
    flow.herdr.key = token

    // Initial attempt fails cleanly: wizard stays on Connect with a clear error and writes nothing.
    let failedOutcome = await store.testSetupHerdr(flow.herdr)
    flow.apply(.herdrTest(failedOutcome))
    #expect(flow.step == .herdr)
    #expect(!flow.herdrReady)
    #expect(flow.herdrFailure?.contains("not reachable") == true)
    flow.apply(.advance)
    #expect(flow.step == .herdr, "cannot advance while workspace is unreachable")
    #expect(!store.herdrConfigured && store.bots.isEmpty)

    // Workspace becomes reachable; retry connects and completes onboarding cleanly.
    state.update { $0.workspaceReachable = true }
    let recoveredOutcome = await store.testSetupHerdr(flow.herdr)
    guard case .connected(let server, let key, let offer) = recoveredOutcome else {
        Issue.record("Expected recovery to connect, got \(recoveredOutcome)")
        return
    }
    flow.apply(.herdrTest(recoveredOutcome, bots: store.setupHerdrBots(on: server)))
    #expect(flow.herdrReady && flow.herdrFailure == nil)

    flow.apply(.advance)
    #expect(flow.step == .ais)
    flow.apply(.aiRows(await store.readServerAIs(on: server, key: key, offer: offer)))
    #expect(flow.aisReady)

    flow.apply(.advance)
    #expect(flow.step == .mainBot)
    flow.mainBot.name = "Recovered"
    let bot = try store.commitSetupWizard(
        server: flow.herdrServer,
        key: flow.herdrKey,
        main: flow.mainBot,
        more: [],
        offer: flow.herdrOffer,
        aiRows: flow.assignmentAIRows
    )
    #expect(store.selectedBot === bot && FirstRun.state(defaults) == .done && !FirstRun.settle(store))
}

@MainActor @Test func onboardingBlocksUntilAISignInCompletesThenAdvancesToFirstReply() async throws {
    let defaults = isolatedDefaults()
    let keys = InMemoryKeyStore()
    let storeURL = temporaryStore()
    let state = OnboardingServerState()
    state.aiSignedIn = false
    state.finalReplyText = "Signed-in reply confirmed."
    state.releaseFinalReply = true
    let token = "signin-secret"
    let served = serveOnboardingWorkspace(state, token: token)
    let store = makeFreshOnboardingStore(url: storeURL, defaults: defaults, keys: keys, session: served.session)

    var flow = SetupFlow()
    flow.apply(.pickHerdr(.address))
    flow.herdr.address = "http://\(served.host)"
    flow.herdr.key = token

    let outcome = await store.testSetupHerdr(flow.herdr)
    guard case .connected(let server, let key, let offer) = outcome else {
        Issue.record("Expected connected workspace, got \(outcome)")
        return
    }
    flow.apply(.herdrTest(outcome))
    flow.apply(.advance)
    #expect(flow.step == .ais)

    // Initially signed out: cannot advance or commit.
    let signedOutRows = await store.readServerAIs(on: server, key: key, offer: offer)
    flow.apply(.aiRows(signedOutRows))
    #expect(!flow.aisReady)
    #expect(flow.aiRows?.first?.state == .signedOut(canSignIn: true))
    #expect(flow.aiRows?.first?.canSignIn == true)
    flow.apply(.advance)
    #expect(flow.step == .ais, "signed-out AI blocks advancing to Main bot")

    // Start sign-in via the server's sign-in API and verify completion flips status to signed in.
    let client = try store.herdrClient(for: server, token: key)
    let start = try await client.startSignIn(template: "swarmhub-claude")
    #expect(start.program == "Claude Code")
    #expect(state.snapshot(\.signInStarts) == 1)
    #expect(try await client.signInStatus(start.agent).live == true)

    state.update { $0.aiSignedIn = true }
    #expect(try await client.signInStatus(start.agent).live == false)

    // Re-read server AIs as SetupView does on sheet dismissal -> unlocks Next cleanly.
    let signedInRows = await store.readServerAIs(on: server, key: key, offer: offer)
    flow.apply(.aiRows(signedInRows))
    #expect(flow.aisReady && flow.assignmentAIRows.first?.state == .signedIn)

    flow.apply(.advance)
    #expect(flow.step == .mainBot && flow.mainBot.template == "swarmhub-claude" && flow.mainBotReady)
    flow.mainBot.name = "Nova"

    let bot = try store.commitSetupWizard(
        server: flow.herdrServer,
        key: flow.herdrKey,
        main: flow.mainBot,
        more: [],
        offer: flow.herdrOffer,
        aiRows: flow.assignmentAIRows
    )
    store.open(bot)
    #expect(store.selectedBot === bot)

    #expect(store.send(text: "Hello Nova"))
    try await waitUntil(timeout: .seconds(15)) { store.runningTurns.isEmpty }
    #expect(bot.messages.last?.content == "Signed-in reply confirmed.")
}

@MainActor @Test func onboardingAfterSamplesReplacesDemoBotsAndMoreBotsRetriesAfterSaveFailure() async throws {
    let defaults = isolatedDefaults()
    let keys = InMemoryKeyStore()
    let blocker = FileManager.default.temporaryDirectory.appending(path: "AgentAppOnboardingBlocker-\(UUID().uuidString)")
    try Data("block".utf8).write(to: blocker)
    defer { try? FileManager.default.removeItem(at: blocker) }

    let state = OnboardingServerState()
    let token = "more-bots-secret"
    let served = serveOnboardingWorkspace(state, token: token, includeCodex: true)

    // Store whose path is blocked by a file simulates a disk save failure on first commit.
    let failingStore = makeFreshOnboardingStore(url: blocker.appending(path: "store.json"), defaults: defaults, keys: keys, session: served.session)
    failingStore.loadSamples()
    #expect(failingStore.bots.allSatisfy { $0.isDemo })
    #expect(FirstRun.settle(failingStore), "demo bots do not satisfy first-run onboarding")

    var flow = SetupFlow()
    flow.apply(.pickHerdr(.address))
    flow.herdr.address = "http://\(served.host)"
    flow.herdr.key = token
    let outcome = await failingStore.testSetupHerdr(flow.herdr)
    guard case .connected(let server, let key, let offer) = outcome else {
        Issue.record("Expected connected workspace, got \(outcome)")
        return
    }
    flow.apply(.herdrTest(outcome))
    flow.apply(.advance)
    flow.apply(.aiRows(await failingStore.readServerAIs(on: server, key: key, offer: offer)))
    flow.apply(.advance)
    flow.mainBot.name = "Ada"
    flow.apply(.advance)
    #expect(flow.step == .moreBots && flow.isLastWizardStep)
    flow.moreBots = ["swarmhub-codex"]

    // Mount SetupView on .moreBots and trigger save failure -> shows Retry saving bot without mutating store.
    try await withMountedOnboardingView(SetupView(preset: flow), store: failingStore) { host in
        try await waitUntil(timeout: .seconds(10)) { (try? await mountedText(host))?.contains("Create 2 bots") == true }
        try clickMountedButton("Create 2 bots", in: host)
        try await waitUntil(timeout: .seconds(10)) { (try? await mountedText(host))?.contains("Retry saving bot") == true }
        #expect(failingStore.bots.allSatisfy { $0.isDemo }, "failed save rolls back cleanly")
        #expect(FirstRun.state(defaults) == nil)
        #expect(!failingStore.herdrConfigured)

        // Unblock the path and retry saving -> succeeds, drops demo bots, auto-selects main bot.
        try FileManager.default.removeItem(at: blocker)
        try FileManager.default.createDirectory(at: blocker, withIntermediateDirectories: true)
        try clickMountedButton("Retry saving bot", in: host)
        try await waitUntil(timeout: .seconds(10)) { FirstRun.state(defaults) == .done }
        #expect(failingStore.bots.map(\.name) == ["Ada", "Codex"])
        #expect(failingStore.bots.allSatisfy { !$0.isDemo })
        #expect(failingStore.selectedBot?.name == "Ada")
        #expect(failingStore.composerFocus == failingStore.selectedBot?.id)
        #expect(!FirstRun.settle(failingStore))
    }
}

@MainActor private func withMountedOnboardingView(_ view: some View, store: AppStore,
                                                  size: CGSize = SetupView.size,
                                                  check: @MainActor (NSView) async throws -> Void) async throws {
    _ = NSApplication.shared
    let content = view.environmentObject(store).frame(width: size.width, alignment: .leading)
        .fixedSize(horizontal: false, vertical: true).background(Color.white).environment(\.colorScheme, .light)
    let host = NSHostingView(rootView: content)
    let window = NSWindow(contentRect: NSRect(origin: .zero, size: size),
                          styleMask: [.borderless], backing: .buffered, defer: true)
    window.isReleasedWhenClosed = false
    host.sizingOptions = [.intrinsicContentSize]
    window.contentView = host
    host.frame = NSRect(origin: .zero, size: size)
    window.setFrameOrigin(NSPoint(x: -10_000, y: -10_000))
    window.orderFrontRegardless()
    defer { window.contentView = nil; window.close() }
    try await check(host)
}
