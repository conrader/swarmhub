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

@Suite struct DirectTransportTests {
    private let tsServer = HerdrServer(
        id: "ts-box",
        name: "Studio",
        kind: .ssh,
        address: HerdrServer.loopback(port: 8787),
        sshHost: "sb.tail9861ea.ts.net",
        sshUser: "deploy"
    )

    @Test func herdrClientOmitsOriginForDirectRemoteHTTPSAndKeepsItForLoopbackAndSSH() throws {
        // Direct non-loopback HTTPS omits Origin.
        let directURL = try #require(URL(string: "https://sb.tail9861ea.ts.net:8444"))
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
        #expect(toDirect.url?.absoluteString == "https://sb.tail9861ea.ts.net:8444/api/workspace")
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
            "sshHost": "sb.tail9861ea.ts.net",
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
        #expect(server.effectiveDirectURL?.absoluteString == "https://sb.tail9861ea.ts.net:8444")

        // Round-trip with explicit directAddress and transportMode.
        var edited = server
        edited.directAddress = "https://custom.tail.ts.net:8444"
        edited.transportMode = .directHTTPS
        let encoded = HerdrServerList.json([edited])
        let roundTripped = try JSONDecoder().decode([HerdrServer].self, from: Data(encoded.utf8))
        #expect(roundTripped == [edited])
        #expect(roundTripped[0].effectiveDirectURL?.absoluteString == "https://custom.tail.ts.net:8444")

        // Derived URL prefers remoteHosts[0], falls back to .ts.net :8444, nil otherwise.
        #expect(HerdrServer.derivedDirectHTTPSURL(remoteHosts: ["custom.ts.net:9444"], sshHost: "box.local")?.absoluteString == "https://custom.ts.net:9444")
        #expect(HerdrServer.derivedDirectHTTPSURL(remoteHosts: nil, sshHost: "sb.tail9861ea.ts.net:2222")?.absoluteString == "https://sb.tail9861ea.ts.net:8444")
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
                #expect(url.absoluteString == "https://sb.tail9861ea.ts.net:8444")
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

        // 1. Initial probe succeeds -> Direct HTTPS with zero SSH tunnel opens.
        let initial = try await router.resolve(for: tsServer, token: "secret", avoiding: [])
        #expect(initial.isDirectHTTPS)
        #expect(initial.baseURL.absoluteString == "https://sb.tail9861ea.ts.net:8444")
        #expect(initial.forwardedHost == nil)
        #expect(openCount.withLock { $0 } == 0)
        #expect(router.activeTransport(for: tsServer.id)?.badgeLabel == "Direct HTTPS")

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

        store.autoPopulateDirectAddress(for: server.id, remoteHosts: ["sb.tail9861ea.ts.net:8444"])
        #expect(store.herdrServer(id: server.id)?.directAddress == "https://sb.tail9861ea.ts.net:8444")

        // Does not overwrite an already-populated directAddress.
        store.autoPopulateDirectAddress(for: server.id, remoteHosts: ["other.ts.net:8444"])
        #expect(store.herdrServer(id: server.id)?.directAddress == "https://sb.tail9861ea.ts.net:8444")

        // Explicit SSH loopback client always uses 127.0.0.1 with forwardedHost and no prepareTransport.
        let updated = try #require(store.herdrServer(id: server.id))
        let tunnelClient = try store.herdrSSHTunnelClient(for: updated)
        #expect(HerdrClient.isLoopback(tunnelClient.baseURL))
        #expect(tunnelClient.forwardedHost == "127.0.0.1:8787")
        #expect(tunnelClient.prepare != nil)
        #expect(tunnelClient.prepareTransport == nil)
    }

    @Test func browserBoxScreenReachableAllowsHTTPSAndRejectsNonLoopbackHTTP() throws {
        #expect(BrowserBox.screenReachable(try #require(URL(string: "https://sb.tail9861ea.ts.net:8444"))))
        #expect(BrowserBox.screenReachable(try #require(URL(string: "https://box.example.ts.net"))))
        #expect(BrowserBox.screenReachable(try #require(URL(string: "http://127.0.0.1:8787"))))
        #expect(BrowserBox.screenReachable(try #require(URL(string: "http://localhost:49152"))))
        #expect(!BrowserBox.screenReachable(try #require(URL(string: "http://sb.tail9861ea.ts.net:8787"))))
        #expect(!BrowserBox.screenReachable(try #require(URL(string: "http://10.0.0.5:8787"))))
    }
}
