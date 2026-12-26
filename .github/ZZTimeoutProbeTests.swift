import Foundation
import Network
import Testing
@testable import SwarmHub

// Only on a ci/ branch: how long the app waits for a server that never answers.
private final class SilentProtocol: URLProtocol, @unchecked Sendable {
    override class func canInit(with request: URLRequest) -> Bool { true }
    override class func canonicalRequest(for request: URLRequest) -> URLRequest { request }
    override func startLoading() {}
    override func stopLoading() {}
}

@Suite(.serialized) struct ZZTimeoutProbeTests {
    @Test func stubbedSilentServer() async throws {
        let config = URLSessionConfiguration.ephemeral
        config.protocolClasses = [SilentProtocol.self]
        var api = WorkspaceAPI(base: URL(string: "https://silent.test")!, token: "t")
        api.session = URLSession(configuration: config)
        let start = ContinuousClock.now
        _ = try? await api.vaultRequests()
        print("PROBE stubbed vault wait: \(ContinuousClock.now - start)")
    }

    @Test func realSilentServer() async throws {
        let listener = try NWListener(using: .tcp, on: .any)
        let held = LockedConnections()
        listener.newConnectionHandler = { connection in
            held.add(connection)
            connection.start(queue: .global())
        }
        listener.start(queue: .global())
        for _ in 0..<200 where listener.port == nil || listener.port?.rawValue == 0 { try await Task.sleep(for: .milliseconds(10)) }
        let port = try #require(listener.port?.rawValue)
        let api = WorkspaceAPI(base: URL(string: "http://127.0.0.1:\(port)")!, token: "t")
        let start = ContinuousClock.now
        var said = "answered"
        do { _ = try await api.vaultRequests() } catch { said = "\(error)" }
        print("PROBE real vault wait: \(ContinuousClock.now - start) \(said) connections \(held.count)")
        listener.cancel()
    }
}

private final class LockedConnections: @unchecked Sendable {
    private let lock = NSLock()
    private var all: [NWConnection] = []
    func add(_ connection: NWConnection) { lock.withLock { all.append(connection) } }
    var count: Int { lock.withLock { all.count } }
}
