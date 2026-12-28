import Foundation
import Testing
@testable import AgentApp

private final class LockedState<Value>: @unchecked Sendable {
    private let lock = NSLock()
    private var value: Value
    init(_ value: Value) { self.value = value }
    func withLock<R>(_ body: (inout Value) -> R) -> R {
        lock.lock()
        defer { lock.unlock() }
        return body(&value)
    }
}

private final class AsyncSignal: @unchecked Sendable {
    private let lock = NSLock()
    private var signalled = false
    private var waiters: [CheckedContinuation<Void, Never>] = []

    func signal() {
        let toResume: [CheckedContinuation<Void, Never>] = lock.withLock {
            guard !signalled else { return [] }
            signalled = true
            let list = waiters
            waiters.removeAll()
            return list
        }
        for waiter in toResume { waiter.resume() }
    }

    func wait() async {
        await withCheckedContinuation { continuation in
            let alreadySignalled: Bool = lock.withLock {
                if signalled { return true }
                waiters.append(continuation)
                return false
            }
            if alreadySignalled { continuation.resume() }
        }
    }
}

@Suite struct DirectTransportTests {
    private let tsServer = HerdrServer(
        id: "ts-box",
        name: "Studio",
        kind: .ssh,
        address: HerdrServer.loopback(port: 8787),
        sshHost: "box.tail1234.ts.net",
        sshUser: "deploy"
    )

    @Test func herdrClientOmitsOriginForDirectRemoteHTTPSAndKeepsItForLoopbackAndSSH() throws {
        // Direct non-loopback HTTPS omits Origin.
        let directURL = try #require(URL(string: "https://box.tail1234.ts.net:8444"))
        let directClient = HerdrClient(baseURL: directURL, token: "tok")
        let directReq = try directClient.request("/api/workspace", method: "GET", body: nil)
        #expect(directReq.value(forHTTPHeaderField: "Origin") == nil)
        #expect(directReq.value(forHTTPHeaderField: "Authorization") == "Bearer tok")
        #expect(directReq.value(forHTTPHeaderField: "X-SwarmHub-SSH-Forward") == nil)

        // Local loopback keeps Origin.
        let localClient = HerdrClient(baseURL: try #require(URL(string: "http://127.0.0.1:8787")), token: "tok")
        let localReq = try localClient.request("/api/bots", method: "POST", body: Data("{}".utf8))
        #expect(localReq.value(forHTTPHeaderField: "Origin") == "http://127.0.0.1:8787")

        let localhostClient = HerdrClient(baseURL: try #require(URL(string: "http://localhost:8787")), token: "tok")
        let localhostReq = try localhostClient.request("/api/workspace", method: "GET", body: nil)
        #expect(localhostReq.value(forHTTPHeaderField: "Origin") == "http://localhost:8787")

        let loopbackHTTPSClient = HerdrClient(baseURL: try #require(URL(string: "https://127.0.0.1:8444")), token: "tok")
        let loopbackHTTPSReq = try loopbackHTTPSClient.request("/api/workspace", method: "GET", body: nil)
        #expect(loopbackHTTPSReq.value(forHTTPHeaderField: "Origin") == "https://127.0.0.1:8444")

        // SSH-forwarded loopback keeps Origin, Host, and X-SwarmHub-SSH-Forward.
        var sshClient = HerdrClient(baseURL: try #require(URL(string: "http://127.0.0.1:49152")), token: "tok")
        sshClient.forwardedHost = "127.0.0.1:8787"
        let sshReq = try sshClient.request("/api/workspace", method: "GET", body: nil)
        #expect(sshReq.value(forHTTPHeaderField: "Origin") == "http://127.0.0.1:8787")
        #expect(sshReq.value(forHTTPHeaderField: "Host") == "127.0.0.1:8787")
        #expect(sshReq.value(forHTTPHeaderField: "X-SwarmHub-SSH-Forward") == "1")

        // Retargeting between SSH and direct HTTPS adjusts headers accurately.
        let directRoute = HerdrClient.ResolvedTransport(baseURL: directURL, forwardedHost: nil)
        let toDirect = try sshClient.retargeted(sshReq, to: directRoute)
        #expect(toDirect.url?.absoluteString == "https://box.tail1234.ts.net:8444/api/workspace")
        #expect(toDirect.value(forHTTPHeaderField: "Origin") == nil)
        #expect(toDirect.value(forHTTPHeaderField: "Host") == nil)
        #expect(toDirect.value(forHTTPHeaderField: "X-SwarmHub-SSH-Forward") == nil)

        let sshRoute = HerdrClient.ResolvedTransport(
            baseURL: try #require(URL(string: "http://127.0.0.1:49200")),
            forwardedHost: "127.0.0.1:8787"
        )
        let backToSSH = try directClient.retargeted(directReq, to: sshRoute)
        #expect(backToSSH.url?.absoluteString == "http://127.0.0.1:49200/api/workspace")
        #expect(backToSSH.value(forHTTPHeaderField: "Origin") == "http://127.0.0.1:8787")
        #expect(backToSSH.value(forHTTPHeaderField: "Host") == "127.0.0.1:8787")
        #expect(backToSSH.value(forHTTPHeaderField: "X-SwarmHub-SSH-Forward") == "1")
    }

    @Test func herdrServerLegacyJSONDecodesCleanlyWithAutoTransportMode() throws {
        let legacyJSON = """
        [
          {
            "id": "ssh1",
            "name": "Remote",
            "kind": "ssh",
            "address": "http://127.0.0.1:8787",
            "sshHost": "box.tail1234.ts.net",
            "sshUser": "deploy",
            "sshKeyPath": "~/.ssh/id_ed25519"
          }
        ]
        """
        let decoded = try JSONDecoder().decode([HerdrServer].self, from: Data(legacyJSON.utf8))
        #expect(decoded.count == 1)
        let server = decoded[0]
        #expect(server.id == "ssh1")
        #expect(server.kind == .ssh)
        #expect(server.directAddress == nil)
        #expect(server.transportMode == .auto)
        #expect(server.effectiveDirectURL?.absoluteString == "https://box.tail1234.ts.net:8444")

        // Round-trip with explicit directAddress and transportMode.
        var edited = server
        edited.directAddress = "https://custom.tail.ts.net:8444"
        edited.transportMode = .directHTTPS
        let encoded = HerdrServerList.json([edited])
        let roundTripped = try JSONDecoder().decode([HerdrServer].self, from: Data(encoded.utf8))
        #expect(roundTripped == [edited])
        #expect(roundTripped[0].effectiveDirectURL?.absoluteString == "https://custom.tail.ts.net:8444")

        // Derived URL iterates remoteHosts for the first valid HTTPS entry, falls back to .ts.net :8444, nil otherwise.
        #expect(HerdrServer.derivedDirectHTTPSURL(remoteHosts: ["custom.ts.net:9444"], sshHost: "box.local")?.absoluteString == "https://custom.ts.net:9444")
        #expect(HerdrServer.derivedDirectHTTPSURL(
            remoteHosts: ["  ", "http://insecure.ts.net:8444", "127.0.0.1:8444", "localhost:8444", "valid.tail.ts.net:8444", "later.ts.net:8444"],
            sshHost: "box.local"
        )?.absoluteString == "https://valid.tail.ts.net:8444")
        #expect(HerdrServer.derivedDirectHTTPSURL(
            remoteHosts: ["http://insecure.ts.net:8444", "127.0.0.1:8444"],
            sshHost: "box.tail1234.ts.net:2222"
        )?.absoluteString == "https://box.tail1234.ts.net:8444")
        #expect(HerdrServer.derivedDirectHTTPSURL(remoteHosts: nil, sshHost: "box.tail1234.ts.net:2222")?.absoluteString == "https://box.tail1234.ts.net:8444")
        #expect(HerdrServer.derivedDirectHTTPSURL(remoteHosts: nil, sshHost: "box.example.com") == nil)

        // Draft validation and round-trip.
        var draft = HerdrServerDraft(server: edited)
        #expect(draft.problem == nil)
        #expect(draft.server(id: "ssh1") == edited)
        draft.directAddress = "http://not-https.ts.net:8444"
        #expect(draft.problem != nil)
    }

    @Test func transportRouterDirectToSSHFallbackAndPeriodicRecovery() async throws {
        let probeResult = LockedState(true)
        let probeCount = LockedState(0)
        let openCount = LockedState(0)
        let closedIDs = LockedState<[String]>([])
        let stateHistory = LockedState<[HerdrActiveTransport?]>([])

        let router = HerdrTransportRouter(
            probe: { url, token in
                #expect(url.absoluteString == "https://box.tail1234.ts.net:8444")
                #expect(token == "secret")
                probeCount.withLock { $0 += 1 }
                return probeResult.withLock { $0 }
            },
            openTunnel: { _, _ in
                openCount.withLock { $0 += 1 }
                return 49155
            },
            recoverTunnel: { _, _, _ in 49156 },
            closeTunnel: { id in
                closedIDs.withLock { $0.append(id) }
            },
            reprobeInterval: .milliseconds(30)
        )
        router.onStateChange = { _, state in
            stateHistory.withLock { $0.append(state) }
        }

        #expect(!router.isConnected(tsServer) { true }, "no route was resolved yet")

        // 1. Initial probe succeeds -> Direct HTTPS with zero SSH tunnel opens.
        let initial = try await router.resolve(for: tsServer, token: "secret", avoiding: [])
        #expect(initial.isDirectHTTPS)
        #expect(initial.baseURL.absoluteString == "https://box.tail1234.ts.net:8444")
        #expect(initial.forwardedHost == nil)
        #expect(openCount.withLock { $0 } == 0)
        #expect(router.activeTransport(for: tsServer.id)?.badgeLabel == "Direct HTTPS")

        #expect(router.isConnected(tsServer) { false }, "direct HTTPS needs no tunnel")

        // 2. Runtime transport failure on direct HTTPS -> falls back to SSH tunnel.
        probeResult.withLock { $0 = false }
        let fallback = try await router.handleFailure(
            for: tsServer,
            token: "secret",
            avoiding: [],
            failedRoute: initial,
            error: URLError(.networkConnectionLost)
        )
        let fallbackRoute = try #require(fallback)
        #expect(!fallbackRoute.isDirectHTTPS)
        #expect(fallbackRoute.baseURL.absoluteString == "http://127.0.0.1:49155")
        #expect(fallbackRoute.forwardedHost == "127.0.0.1:8787")
        #expect(openCount.withLock { $0 } == 1)
        #expect(router.activeTransport(for: tsServer.id)?.badgeLabel == "SSH tunnel fallback")

        // 3. Direct HTTPS becomes healthy again -> periodic re-probe recovers and closes idle SSH tunnel.
        probeResult.withLock { $0 = true }
        let deadline = ContinuousClock.now + .seconds(2)
        while ContinuousClock.now < deadline {
            if router.isDirectHTTPS(tsServer.id) { break }
            try await Task.sleep(for: .milliseconds(20))
        }
        #expect(router.isDirectHTTPS(tsServer.id))
        #expect(router.activeTransport(for: tsServer.id)?.badgeLabel == "Direct HTTPS")
        #expect(closedIDs.withLock { $0 } == [tsServer.id])

        // 4. Subsequent resolve uses direct HTTPS directly without reopening SSH.
        let recovered = try await router.resolve(for: tsServer, token: "secret", avoiding: [])
        #expect(recovered.isDirectHTTPS)
        #expect(openCount.withLock { $0 } == 1)
        router.closeAll()
    }

    @Test func transportRouterRespectsExplicitModesAndOAuthTunnelHold() async throws {
        let openCount = LockedState(0)
        let closedIDs = LockedState<[String]>([])
        let probeOK = LockedState(false)

        let router = HerdrTransportRouter(
            probe: { _, _ in probeOK.withLock { $0 } },
            openTunnel: { _, _ in
                openCount.withLock { $0 += 1 }
                return 49160
            },
            recoverTunnel: { _, _, _ in 49161 },
            closeTunnel: { id in closedIDs.withLock { $0.append(id) } },
            reprobeInterval: .milliseconds(25)
        )

        // Explicit .sshTunnel never probes direct HTTPS.
        var sshOnly = tsServer
        sshOnly.transportMode = .sshTunnel
        let sshRoute = try await router.resolve(for: sshOnly, token: "secret", avoiding: [])
        #expect(!sshRoute.isDirectHTTPS)
        #expect(router.activeTransport(for: sshOnly.id) == .sshTunnelOnly(port: 49160))

        // Explicit .directHTTPS never opens SSH even if probe is not run.
        var directOnly = tsServer
        directOnly.id = "direct-only"
        directOnly.transportMode = .directHTTPS
        let directRoute = try await router.resolve(for: directOnly, token: "secret", avoiding: [])
        #expect(directRoute.isDirectHTTPS)
        #expect(openCount.withLock { $0 } == 1)

        // OAuth hold prevents closing the on-demand SSH tunnel when direct HTTPS recovers.
        var autoServer = tsServer
        autoServer.id = "auto-hold"
        _ = try await router.resolve(for: autoServer, token: "secret", avoiding: [])
        #expect(router.activeTransport(for: autoServer.id)?.badgeLabel == "SSH tunnel fallback")
        router.holdSSHTunnel(for: autoServer.id, duration: .seconds(60))
        probeOK.withLock { $0 = true }
        let deadline = ContinuousClock.now + .seconds(2)
        while ContinuousClock.now < deadline {
            if router.isDirectHTTPS(autoServer.id) { break }
            try await Task.sleep(for: .milliseconds(20))
        }
        #expect(router.isDirectHTTPS(autoServer.id))
        #expect(closedIDs.withLock { $0 }.isEmpty)
        router.closeAll()
    }

    @MainActor @Test func storeAutoPopulatesDirectAddressAndExposesSSHTunnelClient() throws {
        let keys = InMemoryKeyStore()
        let store = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: keys, defaults: isolatedDefaults())
        let server = HerdrServer(id: "remote-1", name: "Remote", kind: .ssh, address: HerdrServer.loopback(port: 8787), sshHost: "box.example.com")
        store.saveHerdrServer(server, token: "secret")

        store.autoPopulateDirectAddress(for: server.id, remoteHosts: ["box.tail1234.ts.net:8444"])
        #expect(store.herdrServer(id: server.id)?.directAddress == "https://box.tail1234.ts.net:8444")

        // Does not overwrite an already-populated directAddress.
        store.autoPopulateDirectAddress(for: server.id, remoteHosts: ["other.ts.net:8444"])
        #expect(store.herdrServer(id: server.id)?.directAddress == "https://box.tail1234.ts.net:8444")

        // Explicit SSH loopback client always uses 127.0.0.1 with forwardedHost and no prepareTransport.
        let updated = try #require(store.herdrServer(id: server.id))
        let tunnelClient = try store.herdrSSHTunnelClient(for: updated)
        #expect(HerdrClient.isLoopback(tunnelClient.baseURL))
        #expect(tunnelClient.forwardedHost == "127.0.0.1:8787")
        #expect(tunnelClient.prepare != nil)
        #expect(tunnelClient.prepareTransport == nil)
    }

    @Test func browserBoxScreenReachableAllowsHTTPSAndRejectsNonLoopbackHTTP() throws {
        #expect(BrowserBox.screenReachable(try #require(URL(string: "https://box.tail1234.ts.net:8444"))))
        #expect(BrowserBox.screenReachable(try #require(URL(string: "https://box.example.ts.net"))))
        #expect(BrowserBox.screenReachable(try #require(URL(string: "http://127.0.0.1:8787"))))
        #expect(BrowserBox.screenReachable(try #require(URL(string: "http://localhost:49152"))))
        #expect(!BrowserBox.screenReachable(try #require(URL(string: "http://box.tail1234.ts.net:8787"))))
        #expect(!BrowserBox.screenReachable(try #require(URL(string: "http://10.0.0.5:8787"))))
    }

    @Test func transportRouterTokenRotationUnsticksFallback() async throws {
        let probedTokens = LockedState<[String]>([])
        let closedIDs = LockedState<[String]>([])
        let router = HerdrTransportRouter(
            probe: { _, token in
                probedTokens.withLock { $0.append(token) }
                return token == "good-token"
            },
            openTunnel: { _, _ in 49170 },
            recoverTunnel: { _, _, _ in 49171 },
            closeTunnel: { id in closedIDs.withLock { $0.append(id) } },
            reprobeInterval: .seconds(60)
        )

        // Bad token fails direct probe and enters SSH tunnel fallback.
        let fallbackRoute = try await router.resolve(for: tsServer, token: "bad-token", avoiding: [])
        #expect(!fallbackRoute.isDirectHTTPS)
        #expect(router.activeTransport(for: tsServer.id) == .sshTunnelFallback(port: 49170))

        // Rotating to a valid token unsticks fallback immediately and closes the SSH tunnel.
        let recoveredRoute = try await router.resolve(for: tsServer, token: "good-token", avoiding: [])
        #expect(recoveredRoute.isDirectHTTPS)
        #expect(router.isDirectHTTPS(tsServer.id))
        #expect(closedIDs.withLock { $0 } == [tsServer.id])
        #expect(probedTokens.withLock { $0 } == ["bad-token", "good-token"])
        router.closeAll()
    }

    @Test func transportRouterReprobeTaskUsesUpdatedTokenAfterFallback() async throws {
        let probeAllowsGood = LockedState(false)
        let probedTokens = LockedState<[String]>([])
        let closedIDs = LockedState<[String]>([])
        let router = HerdrTransportRouter(
            probe: { _, token in
                probedTokens.withLock { $0.append(token) }
                return token == "good-token" && probeAllowsGood.withLock { $0 }
            },
            openTunnel: { _, _ in 49172 },
            recoverTunnel: { _, _, _ in 49173 },
            closeTunnel: { id in closedIDs.withLock { $0.append(id) } },
            reprobeInterval: .milliseconds(25)
        )

        // Enter fallback on direct failure with old token, then rotate token while probe still temporarily fails.
        let initial = HerdrClient.ResolvedTransport(baseURL: try #require(tsServer.effectiveDirectURL), forwardedHost: nil)
        _ = try await router.handleFailure(
            for: tsServer,
            token: "old-token",
            avoiding: [],
            failedRoute: initial,
            error: URLError(.networkConnectionLost)
        )
        #expect(router.activeTransport(for: tsServer.id) == .sshTunnelFallback(port: 49172))

        // Resolve with rotated token while direct HTTPS is still down -> stays on fallback with updated token.
        let stillFallback = try await router.resolve(for: tsServer, token: "good-token", avoiding: [])
        #expect(!stillFallback.isDirectHTTPS)

        // Direct HTTPS recovers: background reprobeTask reads the updated token and transitions to direct HTTPS.
        probeAllowsGood.withLock { $0 = true }
        let deadline = ContinuousClock.now + .seconds(2)
        while ContinuousClock.now < deadline {
            if router.isDirectHTTPS(tsServer.id) { break }
            try await Task.sleep(for: .milliseconds(20))
        }
        #expect(router.isDirectHTTPS(tsServer.id))
        #expect(closedIDs.withLock { $0 } == [tsServer.id])
        #expect(probedTokens.withLock { $0.contains("good-token") })
        router.closeAll()
    }

    @MainActor @Test func saveHerdrServerResetsRouterWhenKeychainTokenChanges() async throws {
        let keys = InMemoryKeyStore()
        let store = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: keys, defaults: isolatedDefaults())
        var server = tsServer
        server.transportMode = .directHTTPS
        store.saveHerdrServer(server, token: "old-token")

        // Seed an active transport entry in the router.
        _ = try await store.herdrTransportRouter.resolve(for: server, token: "old-token", avoiding: [])
        #expect(store.herdrTransportRouter.activeTransport(for: server.id) != nil)

        // Saving the identical server record with the same token keeps the entry.
        store.saveHerdrServer(server, token: "old-token")
        #expect(store.herdrTransportRouter.activeTransport(for: server.id) != nil)

        // Saving the identical server record with a rotated Keychain token resets the router.
        store.saveHerdrServer(server, token: "new-token")
        #expect(store.herdrTransportRouter.activeTransport(for: server.id) == nil)
    }

    @Test func transportRouterForegroundResolveUsesFallbackWithoutCompetingProbeWhenReprobeActive() async throws {
        let probeCount = LockedState(0)
        let currentNow = LockedState(ContinuousClock.now)
        let reprobeGate = AsyncSignal()
        let router = HerdrTransportRouter(
            probe: { _, _ in
                probeCount.withLock { $0 += 1 }
                return false
            },
            openTunnel: { _, _ in 49180 },
            recoverTunnel: { _, _, _ in 49181 },
            closeTunnel: { _ in },
            reprobeInterval: .seconds(60),
            sleep: { _ in await reprobeGate.wait() },
            now: { currentNow.withLock { $0 } }
        )

        // Initial resolve probes once, fails, enters SSH fallback, and starts background reprobeTask.
        let first = try await router.resolve(for: tsServer, token: "secret", avoiding: [])
        #expect(!first.isDirectHTTPS)
        #expect(probeCount.withLock { $0 } == 1)
        #expect(router.activeTransport(for: tsServer.id) == .sshTunnelFallback(port: 49180))

        // Advance logical clock past the 60s reprobeInterval while reprobeTask is active.
        currentNow.withLock { $0 += .seconds(120) }

        // Foreground resolve must return SSH fallback directly without launching a competing probe.
        let second = try await router.resolve(for: tsServer, token: "secret", avoiding: [])
        #expect(!second.isDirectHTTPS)
        #expect(second.baseURL.port == 49180)
        #expect(probeCount.withLock { $0 } == 1)

        reprobeGate.signal()
        router.closeAll()
    }

    @Test func transportRouterClosesSSHTunnelAfterSSHTunnelOnlyToDirectHTTPS() async throws {
        let closedIDs = LockedState<[String]>([])
        let router = HerdrTransportRouter(
            probe: { _, _ in true },
            openTunnel: { _, _ in 49190 },
            recoverTunnel: { _, _, _ in 49191 },
            closeTunnel: { id in closedIDs.withLock { $0.append(id) } },
            reprobeInterval: .seconds(60)
        )

        // Start with a non-.ts.net server that has no directAddress yet -> resolves to .sshTunnelOnly.
        var server = HerdrServer(
            id: "auto-pop",
            name: "Remote",
            kind: .ssh,
            address: HerdrServer.loopback(port: 8787),
            sshHost: "box.example.com",
            sshUser: "deploy"
        )
        let sshRoute = try await router.resolve(for: server, token: "secret", avoiding: [])
        #expect(!sshRoute.isDirectHTTPS)
        #expect(router.activeTransport(for: server.id) == .sshTunnelOnly(port: 49190))
        #expect(closedIDs.withLock { $0 }.isEmpty)

        // Simulate autoPopulateDirectAddress discovering a direct HTTPS address.
        server.directAddress = "https://box.tail1234.ts.net:8444"
        let directRoute = try await router.resolve(for: server, token: "secret", avoiding: [])
        #expect(directRoute.isDirectHTTPS)
        #expect(router.activeTransport(for: server.id) == .directHTTPS(try #require(URL(string: "https://box.tail1234.ts.net:8444"))))
        #expect(closedIDs.withLock { $0 } == [server.id])
        router.closeAll()
    }

    @Test func transportRouterGenerationGuardBlocksStaleProbeAndOpenTunnelAfterResetOrCloseAll() async throws {
        // Part 1: reset() while resolve() is awaiting probe does not mutate entries or open a tunnel.
        let probeStarted = AsyncSignal()
        let probeRelease = AsyncSignal()
        let openCount1 = LockedState(0)
        let router1 = HerdrTransportRouter(
            probe: { _, _ in
                probeStarted.signal()
                await probeRelease.wait()
                return false
            },
            openTunnel: { _, _ in
                openCount1.withLock { $0 += 1 }
                return 49200
            },
            recoverTunnel: { _, _, _ in 49201 },
            closeTunnel: { _ in },
            reprobeInterval: .milliseconds(25)
        )

        let resolveProbeTask = Task { try await router1.resolve(for: tsServer, token: "secret", avoiding: []) }
        await probeStarted.wait()
        router1.reset(tsServer.id)
        probeRelease.signal()

        await #expect(throws: CancellationError.self) {
            _ = try await resolveProbeTask.value
        }
        #expect(openCount1.withLock { $0 } == 0)
        #expect(router1.activeTransport(for: tsServer.id) == nil)
        router1.closeAll()

        // Part 2: closeAll() while resolve() is awaiting openTunnel does not mutate entries,
        // does not spawn reprobeTask, and closes the newly opened tunnel.
        let openStarted = AsyncSignal()
        let openRelease = AsyncSignal()
        let closedIDs2 = LockedState<[String]>([])
        let probeCount2 = LockedState(0)
        let router2 = HerdrTransportRouter(
            probe: { _, _ in
                probeCount2.withLock { $0 += 1 }
                return false
            },
            openTunnel: { _, _ in
                openStarted.signal()
                await openRelease.wait()
                return 49210
            },
            recoverTunnel: { _, _, _ in 49211 },
            closeTunnel: { id in closedIDs2.withLock { $0.append(id) } },
            reprobeInterval: .milliseconds(20)
        )

        let resolveOpenTask = Task { try await router2.resolve(for: tsServer, token: "secret", avoiding: []) }
        await openStarted.wait()
        router2.closeAll()
        openRelease.signal()

        await #expect(throws: CancellationError.self) {
            _ = try await resolveOpenTask.value
        }
        #expect(router2.activeTransport(for: tsServer.id) == nil)
        #expect(closedIDs2.withLock { $0 } == [tsServer.id])
        // Wait briefly to confirm no zombie reprobeTask was spawned.
        try await Task.sleep(for: .milliseconds(60))
        #expect(probeCount2.withLock { $0 } == 1)

        // Part 3: reset() while handleFailure() is awaiting openTunnel returns nil,
        // leaves entries empty, does not spawn reprobeTask, and closes the newly opened tunnel.
        let failOpenStarted = AsyncSignal()
        let failOpenRelease = AsyncSignal()
        let closedIDs3 = LockedState<[String]>([])
        let reprobeCount3 = LockedState(0)
        let router3 = HerdrTransportRouter(
            probe: { _, _ in
                reprobeCount3.withLock { $0 += 1 }
                return true
            },
            openTunnel: { _, _ in
                failOpenStarted.signal()
                await failOpenRelease.wait()
                return 49220
            },
            recoverTunnel: { _, _, _ in 49221 },
            closeTunnel: { id in closedIDs3.withLock { $0.append(id) } },
            reprobeInterval: .milliseconds(20)
        )

        let direct = try await router3.resolve(for: tsServer, token: "secret", avoiding: [])
        #expect(direct.isDirectHTTPS)
        let handleFailTask = Task {
            try await router3.handleFailure(
                for: tsServer,
                token: "secret",
                avoiding: [],
                failedRoute: direct,
                error: URLError(.networkConnectionLost)
            )
        }
        await failOpenStarted.wait()
        router3.reset(tsServer.id)
        failOpenRelease.signal()

        let replacement = try await handleFailTask.value
        #expect(replacement == nil)
        #expect(router3.activeTransport(for: tsServer.id) == nil)
        #expect(closedIDs3.withLock { $0 } == [tsServer.id])
        try await Task.sleep(for: .milliseconds(60))
        #expect(reprobeCount3.withLock { $0 } == 1)
        router3.closeAll()
    }

    @MainActor @Test func herdrHelperWatchIncludesDirectHTTPSServersImmediatelyOnColdStartAndPostWake() {
        let keys = InMemoryKeyStore()
        let store = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: keys, defaults: isolatedDefaults())

        let autoTS = HerdrServer(
            id: "ts-auto",
            name: "Tailscale Auto",
            kind: .ssh,
            address: HerdrServer.loopback(port: 8787),
            sshHost: "box.tail1234.ts.net",
            sshUser: "deploy",
            transportMode: .auto
        )
        let directExplicit = HerdrServer(
            id: "direct-only",
            name: "Direct Explicit",
            kind: .ssh,
            address: HerdrServer.loopback(port: 8787),
            sshHost: "box.example.com",
            directAddress: "https://custom.tail.ts.net:8444",
            transportMode: .directHTTPS
        )
        let sshPinned = HerdrServer(
            id: "ssh-pinned",
            name: "SSH Pinned",
            kind: .ssh,
            address: HerdrServer.loopback(port: 8787),
            sshHost: "box.tail1234.ts.net",
            transportMode: .sshTunnel
        )
        let plainSSH = HerdrServer(
            id: "plain-ssh",
            name: "Plain SSH",
            kind: .ssh,
            address: HerdrServer.loopback(port: 8787),
            sshHost: "plain.example.com",
            transportMode: .auto
        )

        store.saveHerdrServers([autoTS, directExplicit, sshPinned, plainSSH])
        let b1 = Bot(name: "TSAuto", backend: .herdr)
        let b2 = Bot(name: "DirectOnly", backend: .herdr)
        let b3 = Bot(name: "SSHPinned", backend: .herdr)
        let b4 = Bot(name: "PlainSSH", backend: .herdr)
        store.bots = [b1, b2, b3, b4]
        store.setHerdrServer(autoTS.id, for: b1)
        store.setHerdrServer(directExplicit.id, for: b2)
        store.setHerdrServer(sshPinned.id, for: b3)
        store.setHerdrServer(plainSSH.id, for: b4)

        // Cold-start / right after wake: nothing connected, no bot selected, no cached helpers.
        #expect(store.selectedBot == nil)
        #expect(!store.isHerdrServerConnected(autoTS.id))
        #expect(!store.isHerdrServerConnected(directExplicit.id))
        let watch = store.herdrHelperWatch(servers: store.herdrServers, sshIsOpen: { _ in false })
        #expect(watch[autoTS.id] == false, "direct-HTTPS .ssh server in .auto mode must be watched immediately")
        #expect(watch[directExplicit.id] == false, "direct-HTTPS .ssh server in .directHTTPS mode must be watched immediately")
        #expect(watch[sshPinned.id] == nil, ".sshTunnel mode must remain gated on SSH connection/open/busy")
        #expect(watch[plainSSH.id] == nil, "plain .ssh server without direct HTTPS must remain gated on SSH connection/open/busy")
    }

    @MainActor @Test func refreshHerdrHelpersPreservesPresenceAndHelpersWhenAutoPopulatingDirectAddress() async throws {
        let keys = InMemoryKeyStore()
        let store = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: keys, defaults: isolatedDefaults())
        let server = HerdrServer(
            id: "auto-pop-srv",
            name: "Studio",
            kind: .ssh,
            address: HerdrServer.loopback(port: 8787),
            sshHost: "box.tail1234.ts.net",
            sshUser: "deploy",
            directAddress: nil,
            transportMode: .auto
        )
        store.saveHerdrServer(server, token: "secret")
        let bot = Bot(name: "Jarvis", backend: .herdr)
        store.bots = [bot]
        store.setHerdrServer(server.id, for: bot)

        let agentName = bot.herdrAgentName
        let mock = MockHTTPProtocol.serve { request in
            let path = request.url?.path ?? ""
            if path == "/api/workspace" {
                return (200, [
                    "core": "c1",
                    "remote_hosts": ["box.tail1234.ts.net:8444"],
                    "templates": [["name": "codex", "runtime": ["harness": "Codex"]]],
                    "agents": [
                        [
                            "address": "t1",
                            "created_ms": 100,
                            "name": agentName,
                            "state": "live",
                            "template": "codex",
                            "status": ["state": "working"]
                        ],
                        [
                            "address": "h1",
                            "created_ms": 200,
                            "name": "worker-t1",
                            "state": "live",
                            "template": "codex",
                            "parent": ["address": "t1", "created_ms": 100],
                            "status": ["state": "working"]
                        ]
                    ]
                ])
            }
            if path == "/api/agents/t1/100/helpers" {
                return (200, [
                    "core": "c1",
                    "parent": ["address": "t1", "created_ms": 100],
                    "helpers": [
                        [
                            "address": "h1",
                            "created_ms": 200,
                            "name": "worker",
                            "state": "live",
                            "status": ["state": "working"],
                            "answered": false
                        ]
                    ]
                ])
            }
            return (404, [:])
        }
        let mockBase = try #require(URL(string: "http://\(mock.host)"))
        let pendingAutoPopulate = LockedState<Task<Void, Never>?>(nil)
        let awaitedInFlightAutoPopulate = LockedState(false)
        store.herdrClientSetup = { client in
            client.session = mock.session
            client.prepareTransport = {
                let pending = pendingAutoPopulate.withLock { task -> Task<Void, Never>? in
                    defer { task = nil }
                    return task
                }
                if let pending {
                    await pending.value
                    awaitedInFlightAutoPopulate.withLock { $0 = true }
                }
                return HerdrClient.ResolvedTransport(baseURL: mockBase, forwardedHost: nil)
            }
            // Spawn autoPopulateDirectAddress asynchronously without blocking a cooperative thread;
            // the follow-up legacy workspace fetch's prepareTransport cooperatively awaits it before
            // workspaceWithHelperParents returns, deterministically exercising the race in refreshHerdrHelpers.
            client.onWorkspaceLoaded = { workspace in
                let hosts = workspace.remoteHosts
                let task = Task { @MainActor in
                    store.autoPopulateDirectAddress(for: server.id, remoteHosts: hosts)
                }
                pendingAutoPopulate.withLock { $0 = task }
            }
        }

        await store.refreshHerdrHelpers(on: server.id)

        // Direct address was auto-populated in flight AND the fetched presence + helpers were NOT discarded.
        #expect(awaitedInFlightAutoPopulate.withLock { $0 } == true)
        #expect(store.herdrServer(id: server.id)?.directAddress == "https://box.tail1234.ts.net:8444")
        let presence = try #require(store.herdrPresence(for: bot))
        #expect(presence.isActive == true)
        #expect(presence.session == HerdrClient.AgentRef(address: "t1", createdMs: 100))
        #expect(store.hasActiveCodingAgent(bot) == true)
        #expect(store.herdrHelpers[bot.id]?.helpers.map(\.name) == ["worker"])
    }

    @Test func matchesAfterAutoPopulateTreatsEmptyAndWhitespaceDirectAddressAsBlank() {
        let base = HerdrServer(
            id: "s1",
            name: "Studio",
            kind: .ssh,
            address: HerdrServer.loopback(port: 8787),
            sshHost: "box.tail1234.ts.net",
            sshUser: "deploy",
            directAddress: nil,
            transportMode: .auto
        )
        var empty = base
        empty.directAddress = ""
        var whitespace = base
        whitespace.directAddress = "   \t\n  "
        var populated = base
        populated.directAddress = "https://box.tail1234.ts.net:8444"
        var different = base
        different.directAddress = "https://other.tail1234.ts.net:8444"

        #expect(empty.matchesAfterAutoPopulate(populated))
        #expect(populated.matchesAfterAutoPopulate(empty))
        #expect(whitespace.matchesAfterAutoPopulate(populated))
        #expect(populated.matchesAfterAutoPopulate(whitespace))
        #expect(base.matchesAfterAutoPopulate(whitespace))
        #expect(!populated.matchesAfterAutoPopulate(different))
    }

    @MainActor @Test func refreshHerdrHelpersFailureDiscardClearsMigratedPresence() async throws {
        let keys = InMemoryKeyStore()
        let store = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: keys, defaults: isolatedDefaults())
        let server = HerdrServer(
            id: "discard-migrated-srv",
            name: "Studio",
            kind: .ssh,
            address: HerdrServer.loopback(port: 8787),
            sshHost: "box.tail1234.ts.net",
            sshUser: "deploy",
            directAddress: nil,
            transportMode: .auto
        )
        store.saveHerdrServer(server, token: "secret")
        let bot = Bot(name: "Jarvis", backend: .herdr)
        store.bots = [bot]
        store.setHerdrServer(server.id, for: bot)

        let agentName = bot.herdrAgentName
        let shouldFail = LockedState(false)
        let mock = MockHTTPProtocol.serve { request in
            if shouldFail.withLock({ $0 }) {
                return (500, ["error": "bridge unavailable"])
            }
            let path = request.url?.path ?? ""
            if path == "/api/workspace" {
                return (200, [
                    "core": "c1",
                    "templates": [["name": "codex", "runtime": ["harness": "Codex"]]],
                    "agents": [
                        [
                            "address": "t1",
                            "created_ms": 100,
                            "name": agentName,
                            "state": "live",
                            "template": "codex",
                            "status": ["state": "working"]
                        ]
                    ]
                ])
            }
            return (200, ["core": "c1", "parent": ["address": "t1", "created_ms": 100], "helpers": []])
        }
        let mockBase = try #require(URL(string: "http://\(mock.host)"))

        // First poll seeds active presence while directAddress is still nil.
        store.herdrClientSetup = { client in
            client.session = mock.session
            client.prepareTransport = {
                HerdrClient.ResolvedTransport(baseURL: mockBase, forwardedHost: nil)
            }
            client.onWorkspaceLoaded = nil
        }
        await store.refreshHerdrHelpers(on: server.id)
        #expect(store.herdrServer(id: server.id)?.directAddress == nil)
        #expect(store.herdrPresence(for: bot)?.isActive == true)
        #expect(store.herdrPresence(for: bot)?.session == HerdrClient.AgentRef(address: "t1", createdMs: 100))

        // Reach the discard threshold while autoPopulateDirectAddress migrates herdrAgentPresence[bot.id].server
        // in flight during the failing poll.
        shouldFail.withLock { $0 = true }
        store.herdrHelperFailures[server.id] = AppStore.herdrHelperFailureLimit - 1
        store.herdrClientSetup = { client in
            client.session = mock.session
            client.prepareTransport = {
                await MainActor.run {
                    store.autoPopulateDirectAddress(for: server.id, remoteHosts: ["box.tail1234.ts.net:8444"])
                }
                return HerdrClient.ResolvedTransport(baseURL: mockBase, forwardedHost: nil)
            }
        }

        await store.refreshHerdrHelpers(on: server.id)

        #expect(store.herdrServer(id: server.id)?.directAddress == "https://box.tail1234.ts.net:8444")
        let cleared = try #require(store.herdrPresence(for: bot))
        #expect(cleared.isActive == false)
        #expect(cleared.session == nil)
        #expect(store.hasActiveCodingAgent(bot) == false)
    }
}
