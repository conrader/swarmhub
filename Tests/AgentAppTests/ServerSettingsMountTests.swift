import AppKit
import SwiftUI
import Testing
import Vision
@testable import AgentApp

@MainActor struct ServerFixture {
    let store: AppStore
    let server: HerdrServer
    let host: String

    init(readOnly: Bool = false, kind: HerdrServer.Kind = .address, _ handler: @escaping MockHTTPProtocol.Handler) {
        let mock = MockHTTPProtocol.serve(handler)
        host = mock.host
        server = HerdrServer(id: UUID().uuidString, name: "Fixture", kind: kind, address: "http://" + host)
        store = AppStore(storeURL: temporaryStore(), autoStart: false, readOnly: readOnly, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
        store.defaults.set(HerdrServerList.json([server]), forKey: HerdrServer.listKey)
        store.setHerdrToken(UUID().uuidString, for: server)
        store.herdrClientSetup = { $0.session = mock.session }
        store.launchWorkEnabled = true
    }

    var paths: [String] { MockHTTPProtocol.recorded(host).compactMap { $0.url?.path } }
}

@MainActor func withMountedBlock(_ view: some View, fixture: ServerFixture,
                               size: CGSize = CGSize(width: 600, height: 480),
                               check: @MainActor (NSView) async throws -> Void) async throws {
    _ = NSApplication.shared
    let content = view.environmentObject(fixture.store).frame(width: size.width, alignment: .leading)
        .fixedSize(horizontal: false, vertical: true).background(Color.white).environment(\.colorScheme, .light)
    let host = NSHostingView(rootView: content)
    let window = NSWindow(contentRect: NSRect(origin: .zero, size: size),
                          styleMask: [.borderless], backing: .buffered, defer: true)
    window.isReleasedWhenClosed = false
    host.sizingOptions = [.intrinsicContentSize]
    window.contentView = host
    host.frame = NSRect(origin: .zero, size: size)
    // An ordered window receives mouse events even when it is offscreen.
    window.setFrameOrigin(NSPoint(x: -10_000, y: -10_000))
    window.orderFrontRegardless()
    defer { window.contentView = nil; window.close() }
    try await check(host)
}

// SwiftUI draws these buttons itself. Click the visible label in the offscreen window.
@MainActor func clickMountedButton(_ label: String, in host: NSView) throws {
    let window = try #require(host.window)
    let bitmap = try #require(host.bitmapImageRepForCachingDisplay(in: host.bounds))
    host.cacheDisplay(in: host.bounds, to: bitmap)
    let request = VNRecognizeTextRequest()
    request.recognitionLanguages = ["en-US"]
    try VNImageRequestHandler(cgImage: #require(bitmap.cgImage)).perform([request])
    let observations = request.results ?? []
    let exactBounds = observations.compactMap { obs -> CGRect? in
        guard let candidate = obs.topCandidates(1).first, candidate.string == label else { return nil }
        return obs.boundingBox
    }.first
    let substringBounds = observations.compactMap { obs -> CGRect? in
        guard let candidate = obs.topCandidates(1).first,
              let range = candidate.string.range(of: label) else { return nil }
        return (try? candidate.boundingBox(for: range)?.boundingBox) ?? obs.boundingBox
    }.first
    let bounds: CGRect = try #require(exactBounds ?? substringBounds)
    let y = host.isFlipped ? 1 - bounds.midY : bounds.midY
    let point = host.convert(CGPoint(x: bounds.midX * host.bounds.width, y: y * host.bounds.height), to: nil)
    for type in [NSEvent.EventType.leftMouseDown, .leftMouseUp] {
        let event = try #require(NSEvent.mouseEvent(with: type, location: point, modifierFlags: [],
            timestamp: ProcessInfo.processInfo.systemUptime, windowNumber: window.windowNumber,
            context: nil, eventNumber: 0, clickCount: 1, pressure: type == .leftMouseDown ? 1 : 0))
        window.sendEvent(event)
    }
}

@Test @MainActor func phonePairingMountLoadsHostsAndExplainsMissingKeyOnClick() async throws {
    let fixture = ServerFixture { _ in
        (200, ["agents": [], "templates": [], "remote_hosts": ["phone.example.test:8444"]] as [String: Any])
    }
    try await withMountedBlock(VStack(alignment: .leading, spacing: 0) {
        Text("Connection")
        PhonePairingBlock(server: fixture.server)
    }, fixture: fixture) { host in
        try await waitUntil(timeout: .seconds(10)) { fixture.paths == ["/api/workspace"] }
        let text = try await mountedText(host)
        #expect(text.contains("Connect your iPhone") && text.contains("Show QR code"))
        #expect(text.contains("TestFlight") && text.contains("How to install it"))

        fixture.store.setHerdrToken("", for: fixture.server)
        try clickMountedButton("Show QR code", in: host)
        let error = try await mountedText(host)
        #expect(error.contains("Save an access key"))
    }
}

@Test @MainActor func phonePairingRetryHidesAnOlderServerWithoutSpacing() async throws {
    let fixture = ServerFixture { _ in (200, ["agents": [], "templates": []] as [String: Any]) }
    fixture.store.setHerdrToken("", for: fixture.server)
    try await withMountedBlock(VStack(spacing: 0) {
        Color.clear.frame(height: 10)
        PhonePairingBlock(server: fixture.server)
    }, fixture: fixture) { host in
        let text = try await mountedText(host)
        #expect(text.contains("load iPhone pairing") && text.contains("Retry"))
        fixture.store.setHerdrToken(UUID().uuidString, for: fixture.server)
        try clickMountedButton("Retry", in: host)
        try await waitUntil(timeout: .seconds(10)) { fixture.paths == ["/api/workspace"] && host.intrinsicContentSize.height == 10 }
    }
}

@Test @MainActor func phonePairingEmptyHostsOffersAutoSetupAndCollapsibleManualInstructions() async throws {
    let localFixture = ServerFixture(kind: .local) { _ in
        (200, ["agents": [], "templates": [], "remote_hosts": []] as [String: Any])
    }
    try await withMountedBlock(PhonePairingBlock(server: localFixture.server), fixture: localFixture, size: CGSize(width: 600, height: 800)) { host in
        try await waitUntil(timeout: .seconds(10)) { localFixture.paths == ["/api/workspace"] }
        let collapsed = try await mountedText(host)
        #expect(collapsed.contains("Enable iPhone access"))
        #expect(collapsed.contains("Download Tailscale") && collapsed.contains("Get it for iPhone"))
        #expect(collapsed.contains("TestFlight") && collapsed.contains("How to install it"))
        #expect(collapsed.contains("Manual instructions"))
        #expect(!collapsed.contains("tailscale serve --bg"))
        try clickMountedButton("Manual instructions", in: host)
        try await waitUntil(timeout: .seconds(10)) { (try? await mountedText(host))?.contains("Copy command") == true }
        let expanded = try await mountedText(host)
        #expect(expanded.contains("tailscale serve --bg --https=8444"))
    }

    let addressFixture = ServerFixture(kind: .address) { _ in
        (200, ["agents": [], "templates": [], "remote_hosts": []] as [String: Any])
    }
    try await withMountedBlock(PhonePairingBlock(server: addressFixture.server), fixture: addressFixture, size: CGSize(width: 600, height: 800)) { host in
        try await waitUntil(timeout: .seconds(10)) { addressFixture.paths == ["/api/workspace"] }
        let collapsed = try await mountedText(host)
        #expect(!collapsed.contains("Enable iPhone access"))
        #expect(collapsed.contains("Download Tailscale"))
        #expect(collapsed.contains("Manual instructions"))
        #expect(!collapsed.contains("tailscale serve --bg"))
        try clickMountedButton("Manual instructions", in: host)
        try await waitUntil(timeout: .seconds(10)) { (try? await mountedText(host))?.contains("<server-port>") == true }
    }
}

@Test @MainActor func fleetNotesDestinationLoadsOnlyNotesAndClearsOnEndpointChange() async throws {
    let fixture = ServerFixture { request in
        guard request.url?.path == "/api/bots/fleet-notes" else { return (404, [:]) }
        return (200, ["notes": [["key": "deploy", "text": "Original note text.", "author": "person", "updated_ms": 42]]])
    }
    let replacement = MockHTTPProtocol.serve { _ in (200, MockHTTPProtocol.PendingResponse()) }
    fixture.store.settingsDestination = .pane(.fleetNotes)

    try await withMountedBlock(SettingsView(), fixture: fixture, size: CGSize(width: 760, height: 560)) { host in
        try await waitUntil { (try? await mountedText(host))?.contains("Original note text.") == true }
        #expect(!fixture.paths.contains("/api/bots/settings"))
        let request = try #require(MockHTTPProtocol.recorded(fixture.host).first { $0.url?.path == "/api/bots/fleet-notes" })
        #expect(request.httpMethod == "GET")
        #expect(request.value(forHTTPHeaderField: "Authorization") == "Bearer \(fixture.store.herdrToken(for: fixture.server))")

        var moved = fixture.server
        moved.address = "http://" + replacement.host
        fixture.store.saveHerdrServers([moved])
        try await waitUntil { MockHTTPProtocol.recorded(replacement.host).contains { $0.url?.path == "/api/bots/fleet-notes" } }
        let text = try await mountedText(host)
        #expect(text.contains("Loading fleet notes"))
        #expect(!text.contains("Original note text.") && !text.contains("Save note"))
    }
}

@Test @MainActor func serverHelpersMountKeepsItsSettingsWithoutLoadingFleetNotes() async throws {
    let fixture = ServerFixture { request in
        switch request.url?.path {
        case "/api/bots/settings":
            let settings: [String: Any] = ["default_models": ["codex": "gpt-6"], "fallback_models": [], "trigger_quiet_seconds": 120]
            return (200, ["settings": settings])
        case "/api/workspace":
            return (200, ["agents": [], "templates": []])
        default:
            return (404, [:])
        }
    }
    try await withMountedBlock(HerdrSettingsSection(part: .helpers), fixture: fixture, size: CGSize(width: 650, height: 850)) { host in
        try await waitUntil { fixture.paths.contains("/api/bots/settings") }
        let text = try await mountedText(host)
        #expect(text.contains("Default models"))
        #expect(text.contains("Fallback when a provider is out of quota"))
        #expect(text.contains("Quiet period for chat messages"))
        #expect(!fixture.paths.contains("/api/bots/fleet-notes"))
    }
}

@Test @MainActor func serverCapabilitiesMountAndRenderFromHiddenState() async throws {
    let fixture = ServerFixture { request in
        switch request.url?.path {
        case "/api/alerts": (200, ["address": "https://alerts.example.test"])
        case "/api/workspace": (200, ["templates": [["name": "Fixture model"]], "agents": []] as [String: Any])
        case "/api/ais": (200, [
            "can_add_ai": true, "verified_install": true,
            "programs": [
                ["id": "fixture", "name": "Fixture program", "installed": true, "template_written": false, "how": ""],
                ["id": "missing", "name": "Missing program", "installed": false, "can_install": false, "how": "Install this program on Fixture."],
            ],
        ] as [String: Any])
        default: (404, [:] as [String: String])
        }
    }
    fixture.store.bots = [Bot(name: "First", backend: .herdr), Bot(name: "Second", backend: .herdr)]
    try await withMountedBlock(VStack(alignment: .leading, spacing: 0) {
        HerdrAlertAddressBlock(server: fixture.server)
        HerdrAllBotsModelBlock(server: fixture.server)
        HerdrServerAIsBlock(server: fixture.server)
    }, fixture: fixture, size: CGSize(width: 600, height: 850)) { host in
        try await waitUntil(timeout: .seconds(10)) { Set(fixture.paths) == ["/api/alerts", "/api/workspace", "/api/ais"] }
        let text = try await mountedText(host)
        #expect(text.contains("Alerts when SwarmHub is closed"))
        #expect(text.contains("All bots on Fixture"))
        // Vision can read a capital I as lowercase l and vary punctuation in the rendered labels.
        #expect(text.contains(/A[Il]s on Fixture/) && text.contains("Fixture program") && text.contains("Scan again"))
        #expect(text.contains("Not installed") && text.contains("Install this program on Fixture."))
        #expect(text.contains("Check installation"))
    }
}


@Test @MainActor func codexPreparationCanBeRetriedFromInventoryWithoutATemplateLoaded() async throws {
    let fixture = ServerFixture { request in
        switch request.url?.path {
        case "/api/ais":
            return (200, ["can_add_ai": true, "programs": [[
                "id": "codex", "name": "Codex", "installed": true,
                "template_written": true, "preparation_needed": true, "how": "",
            ]]] as [String: Any])
        case "/api/workspace":
            return (200, ["agents": [], "templates": []])
        default:
            return (404, [:])
        }
    }
    try await withMountedBlock(HerdrServerAIsBlock(server: fixture.server), fixture: fixture) { host in
        try await waitUntil { fixture.paths.contains("/api/workspace") }
        let text = try await mountedText(host)
        #expect(text.contains("Retry preparation"))
        #expect(text.contains("codex login --device-auth"))
        #expect(MockHTTPProtocol.recorded(fixture.host).allSatisfy { $0.httpMethod == "GET" })
    }
}

@Test @MainActor func legacyAIWorkspaceRequiresAnUpdate() async throws {
    let fixture = ServerFixture(kind: .local) { _ in (404, [:]) }
    try await withMountedBlock(HerdrServerAIsBlock(server: fixture.server), fixture: fixture) { host in
        try await waitUntil { (try? await mountedText(host))?.contains("Software Update") == true }
        #expect(fixture.paths == ["/api/ais"])
        #expect(MockHTTPProtocol.recorded(fixture.host).allSatisfy { $0.httpMethod == "GET" })
    }
}

@Test @MainActor func installUsesTheSelectedWorkspaceAndWaitsForAnExplicitClick() async throws {
    let fixture = ServerFixture { request in
        let pending: [String: Any] = ["id": "claude", "name": "Claude", "installed": false,
                                      "can_install": true, "template": "swarmhub-claude", "how": "Use the official installer."]
        var completed = pending
        completed["installed"] = true
        completed["template_written"] = true
        return switch request.url?.path {
        case "/api/ais": (200, ["can_add_ai": true, "verified_install": true, "programs": [pending]] as [String: Any])
        case "/api/ais/claude/install": (200, ["can_add_ai": true, "verified_install": true, "programs": [completed]] as [String: Any])
        case "/api/workspace": (200, ["agents": [], "templates": [["name": "swarmhub-claude"]]] as [String: Any])
        default: (404, [:] as [String: Any])
        }
    }
    try await withMountedBlock(HerdrServerAIsBlock(server: fixture.server), fixture: fixture) { host in
        try await waitUntil { (try? await mountedText(host))?.contains("Install Claude") == true }
        #expect(fixture.paths == ["/api/ais"])
        try clickMountedButton("Install Claude", in: host)
        try await waitUntil { fixture.paths.contains("/api/workspace") }
        let writes = MockHTTPProtocol.recorded(fixture.host).filter { $0.httpMethod == "POST" }
        #expect(writes.map { $0.url?.path } == ["/api/ais/claude/install"])
        #expect(writes.first?.value(forHTTPHeaderField: "Authorization") == "Bearer \(fixture.store.herdrToken(for: fixture.server))")
    }
}

@Test(arguments: [false, true])
@MainActor func codexSettingsWithholdsSuccessUntilPreparationCompletes(inventoryReportsIncomplete: Bool) async throws {
    let calls = LockedTrace()
    let fixture = ServerFixture { request in
        let attempt: Int
        switch request.url?.path {
        case "/api/ais": attempt = 0
        case "/api/ais/codex":
            calls.add("prepare")
            attempt = calls.read().count
        case "/api/workspace":
            return (200, ["agents": [], "templates": [["name": "swarmhub-codex"]]] as [String: Any])
        default:
            return (404, [:])
        }
        let program: [String: Any] = [
            "id": "codex", "name": "Codex", "installed": true, "template_written": true,
            "preparation_needed": attempt == 0 || (attempt == 1 && inventoryReportsIncomplete), "how": "",
        ]
        let preparation: [[String: Any]] = switch attempt {
        case 0: []
        case 1 where inventoryReportsIncomplete: []
        case 1: [
            ["id": "trust", "done": true, "what": "Workspace trust recorded."],
            ["id": "codex", "done": false, "why": "Codex probe failed."],
        ]
        default: [["id": "codex", "done": true, "what": "Codex probe completed."]]
        }
        return (200, ["can_add_ai": true, "programs": [program], "preparation": preparation] as [String: Any])
    }
    try await withMountedBlock(HerdrServerAIsBlock(server: fixture.server), fixture: fixture) { host in
        try await waitUntil { (try? await mountedText(host))?.contains("Retry preparation") == true }
        let initial = try await mountedText(host)
        #expect(!initial.contains("Added"))
        try clickMountedButton("Retry preparation", in: host)

        try await waitUntil { (try? await mountedText(host))?.contains("Codex preparation is incomplete") == true }
        let incomplete = try await mountedText(host)
        #expect(incomplete.contains("Template written") && incomplete.contains("Retry preparation"))
        #expect(!incomplete.contains("Added") && !incomplete.contains("available to bots"))
        if !inventoryReportsIncomplete {
            #expect(incomplete.contains("Workspace trust recorded") && incomplete.contains("Codex probe failed"))
        }

        try clickMountedButton("Retry preparation", in: host)
        try await waitUntil { (try? await mountedText(host))?.contains("Codex is available to bots") == true }
        #expect(calls.read() == ["prepare", "prepare"])
    }
}

@Test @MainActor func codexSettingsScanClearsSupersededPreparationFailure() async throws {
    let calls = LockedTrace()
    let fixture = ServerFixture { request in
        var preparation: [[String: Any]] = []
        let needed: Bool?
        switch request.url?.path {
        case "/api/ais/codex":
            calls.add("prepare")
            needed = false
            preparation = [
                ["id": "trust", "done": true, "what": "Workspace trust recorded."],
                ["id": "probe", "done": false, "why": "Codex probe failed."],
            ]
        case "/api/ais":
            calls.add("scan")
            switch calls.read().filter({ $0 == "scan" }).count {
            case 1: needed = true
            case 2: return (200, ["can_add_ai": true, "programs": []])
            case 3: needed = nil
            default: needed = false
            }
        case "/api/workspace":
            return (200, ["agents": [], "templates": [["name": "swarmhub-codex"]]] as [String: Any])
        default: return (404, [:])
        }
        var program: [String: Any] = [
            "id": "codex", "name": "Codex", "installed": true, "template_written": true, "how": "",
        ]
        if let needed { program["preparation_needed"] = needed }
        return (200, ["can_add_ai": true, "programs": [program], "preparation": preparation] as [String: Any])
    }
    try await withMountedBlock(HerdrServerAIsBlock(server: fixture.server), fixture: fixture) { host in
        try await waitUntil { (try? await mountedText(host))?.contains("Retry preparation") == true }
        try clickMountedButton("Retry preparation", in: host)
        try await waitUntil {
            let text = try? await mountedText(host)
            return text?.contains("Retry scan") == true && text?.contains("Preparing AI") == false
        }
        try clickMountedButton("Retry scan", in: host)
        try await waitUntil { (try? await mountedText(host))?.contains(/reported no supported A[Il] programs/) == true }
        try clickMountedButton("Scan again", in: host)
        try await waitUntil {
            let text = try? await mountedText(host)
            return text?.contains("Scan again") == true && text?.contains("Retry preparation") == true
                && text?.contains("Scanning") == false
        }
        let incomplete = try await mountedText(host)
        #expect(incomplete.contains("Codex probe failed.") && incomplete.contains("Workspace trust recorded."))
        try clickMountedButton("Scan again", in: host)
        try await waitUntil { (try? await mountedText(host))?.contains("Added") == true }
        let ready = try await mountedText(host)
        #expect(ready.contains("Workspace trust recorded."))
        #expect(!ready.contains("Codex probe failed.") && !ready.contains("Retry preparation"))
        #expect(calls.read() == ["scan", "prepare", "scan", "scan", "scan"])
    }
}

@Test @MainActor func serverAIsShowsDirectSignInButtonWhenTemplateIsSignedOut() async throws {
    let fixture = ServerFixture { request in
        switch request.url?.path {
        case "/api/ais":
            return (200, ["can_add_ai": true, "verified_install": true, "programs": [
                ["id": "antigravity", "name": "Gemini", "installed": true, "template": "swarmhub-antigravity", "template_written": true, "how": ""],
                ["id": "claude", "name": "Claude", "installed": true, "template": "swarmhub-claude", "template_written": true, "how": ""],
            ]] as [String: Any])
        case "/api/workspace":
            return (200, ["agents": [], "templates": [["name": "swarmhub-antigravity"], ["name": "swarmhub-claude"]]] as [String: Any])
        case "/api/runtime-account/swarmhub-antigravity":
            return (200, ["state": "signed_out", "sign_in": true] as [String: Any])
        case "/api/runtime-account/swarmhub-claude":
            return (200, ["state": "signed_in", "billing": "Subscription · Max", "sign_in": true] as [String: Any])
        case "/api/runtime-account/swarmhub-antigravity/sign-in":
            return (400, ["error": "fixture-sign-in-requested"] as [String: Any])
        default:
            return (404, [:] as [String: Any])
        }
    }
    try await withMountedBlock(HerdrServerAIsBlock(server: fixture.server), fixture: fixture, size: CGSize(width: 640, height: 600)) { host in
        try await waitUntil { (try? await mountedText(host))?.contains("Sign In") == true }
        let text = try await mountedText(host)
        #expect(text.contains("Signed out"))
        #expect(text.contains("Sign In"))
        #expect(text.contains(/Signed in [·•-] Subscription [·•-] Max/))
        try clickMountedButton("Sign In", in: host)
        try await waitUntil { fixture.paths.contains("/api/runtime-account/swarmhub-antigravity/sign-in") }
        try await waitUntil { (try? await mountedText(host))?.contains("fixture-sign-in-requested") == true }
    }
}

@Test @MainActor func checkInstallationShowsExplicitFeedbackWhenMissingAndWhenDetected() async throws {
    let calls = LockedTrace()
    let fixture = ServerFixture { request in
        switch request.url?.path {
        case "/api/ais":
            calls.add("ais")
            let installed = calls.read().count >= 3
            return (200, ["can_add_ai": true, "verified_install": true, "programs": [[
                "id": "opencode", "name": "OpenCode", "installed": installed,
                "template": "swarmhub-opencode", "template_written": false,
                "can_install": false, "how": "Install OpenCode.",
            ]]] as [String: Any])
        case "/api/workspace":
            return (200, ["agents": [], "templates": []])
        default:
            return (404, [:] as [String: Any])
        }
    }
    try await withMountedBlock(HerdrServerAIsBlock(server: fixture.server), fixture: fixture, size: CGSize(width: 640, height: 500)) { host in
        try await waitUntil { (try? await mountedText(host))?.contains("Check installation") == true }
        try clickMountedButton("Check installation", in: host)
        try await waitUntil { (try? await mountedText(host))?.contains(/was not found on Fixture[’']s workspace PATH yet\./) == true }
        try clickMountedButton("Check installation", in: host)
        try await waitUntil { (try? await mountedText(host))?.contains("OpenCode was detected on Fixture.") == true }
    }
}
