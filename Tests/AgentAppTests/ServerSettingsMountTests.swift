import AppKit
import SwiftUI
import Testing
import Vision
@testable import AgentApp

@MainActor struct ServerFixture {
    let store: AppStore
    let server: HerdrServer
    let host: String

    init(readOnly: Bool = false, _ handler: @escaping MockHTTPProtocol.Handler) {
        let mock = MockHTTPProtocol.serve(handler)
        host = mock.host
        server = HerdrServer(id: UUID().uuidString, name: "Fixture", kind: .address, address: "http://" + host)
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
    let bounds = try #require(request.results?.first { $0.topCandidates(1).first?.string == label }?.boundingBox)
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
        #expect(text.contains("load phone pairing") && text.contains("Retry"))
        fixture.store.setHerdrToken(UUID().uuidString, for: fixture.server)
        try clickMountedButton("Retry", in: host)
        try await waitUntil(timeout: .seconds(10)) { fixture.paths == ["/api/workspace"] && host.intrinsicContentSize.height == 10 }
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
            "can_add_ai": true,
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
    }, fixture: fixture) { host in
        try await waitUntil(timeout: .seconds(10)) { Set(fixture.paths) == ["/api/alerts", "/api/workspace", "/api/ais"] }
        let text = try await mountedText(host)
        #expect(text.contains("Alerts when SwarmHub is closed"))
        #expect(text.contains("All bots on Fixture"))
        #expect(text.contains("AIs on Fixture") && text.contains("Fixture program") && text.contains("Scan again"))
        #expect(text.contains("Not installed") && text.contains("Install this program on Fixture."))
    }
}
