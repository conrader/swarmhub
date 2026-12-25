import Foundation
import SwarmHubCore
import Testing
@testable import SwarmHub

private final class BoardRequests: URLProtocol, @unchecked Sendable {
    private static let lock = NSLock()
    nonisolated(unsafe) private static var pending: [BoardRequests] = []

    override class func canInit(with request: URLRequest) -> Bool {
        request.url?.host?.hasSuffix(".board.test") == true
    }

    override class func canonicalRequest(for request: URLRequest) -> URLRequest { request }

    override func startLoading() {
        Self.lock.withLock { Self.pending.append(self) }
    }

    override func stopLoading() {
        Self.lock.withLock { Self.pending.removeAll { $0 === self } }
    }

    static func next(_ path: String, method: String? = nil, host: String) async throws -> BoardRequests {
        for _ in 0..<500 {
            if let found = lock.withLock({
                pending.firstIndex {
                    $0.request.url?.path == path
                        && $0.request.url?.host == host
                        && (method == nil || $0.request.httpMethod == method)
                }.map { pending.remove(at: $0) }
            }) {
                return found
            }
            try await Task.sleep(for: .milliseconds(10))
        }
        throw NSError(domain: "Expected BoardRequests fixture for \(method ?? "ANY") \(path)", code: 1)
    }

    func finish(_ json: String, status: Int = 200) {
        let response = HTTPURLResponse(url: request.url!, statusCode: status, httpVersion: nil, headerFields: nil)!
        client?.urlProtocol(self, didReceive: response, cacheStoragePolicy: .notAllowed)
        client?.urlProtocol(self, didLoad: Data(json.utf8))
        client?.urlProtocolDidFinishLoading(self)
    }
}

@MainActor private struct BoardStoreFixture {
    let host = UUID().uuidString.lowercased() + ".board.test"
    let store: MobileStore
    let connection: UUID
    let directory = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)

    init() {
        let config = URLSessionConfiguration.ephemeral
        config.protocolClasses = [BoardRequests.self]
        var api = WorkspaceAPI(base: URL(string: "https://" + host)!, token: "fixture")
        api.session = URLSession(configuration: config)
        store = MobileStore(api: api, journalDirectory: directory)
        connection = store.connectionID
    }

    func next(_ path: String, method: String? = nil) async throws -> BoardRequests {
        try await BoardRequests.next(path, method: method, host: host)
    }
}

@MainActor
@Test func mobileStoreRefreshesBoardAndLoadsDetailHistory() async throws {
    let fixture = BoardStoreFixture()
    let listJSON = """
    {
      "generated_ms": 1798010000000,
      "counts": { "open": 1, "claimed": 0, "closed": 0 },
      "entries": [
        {
          "id": 77,
          "created_ms": 1798008800000,
          "updated_ms": 1798008800000,
          "channel": "email",
          "sender": "Northwind Supply",
          "subject": "Sample customs hold",
          "summary": "Broker requested invoice.",
          "urgency": "urgent",
          "suggested_bots": ["Logistics"],
          "state": "open",
          "posted_by": "bot-router",
          "posted_by_name": "Router"
        }
      ]
    }
    """

    let refreshTask = Task { await fixture.store.refreshFleetBoard(in: fixture.connection) }
    try await fixture.next("/api/fleet/board", method: "GET").finish(listJSON)
    await refreshTask.value

    #expect(fixture.store.fleetBoardLoaded)
    #expect(!fixture.store.fleetBoardUnsupported)
    #expect(fixture.store.fleetBoardProblem == nil)
    #expect(fixture.store.fleetBoard.entries.map(\.id) == [77])

    let detailJSON = """
    {
      "entry": {
        "id": 77,
        "created_ms": 1798008800000,
        "updated_ms": 1798008800000,
        "channel": "email",
        "sender": "Northwind Supply",
        "subject": "Sample customs hold",
        "summary": "Broker requested invoice.",
        "urgency": "urgent",
        "suggested_bots": ["Logistics"],
        "state": "open",
        "posted_by": "bot-router",
        "posted_by_name": "Router"
      },
      "history": [
        {
          "id": 1,
          "entry_id": 77,
          "action": "posted",
          "actor": "bot-router",
          "actor_name": "Router",
          "detail": "urgent",
          "at_ms": 1798008800000
        }
      ]
    }
    """

    let detailTask = Task { try await fixture.store.fetchFleetBoardEntry(id: 77, in: fixture.connection) }
    try await fixture.next("/api/fleet/board/77", method: "GET").finish(detailJSON)
    let detail = try await detailTask.value
    #expect(detail.entry.id == 77)
    #expect(detail.history.count == 1)
    #expect(detail.history[0].parsedAction == .posted)
}

@MainActor
@Test func mobileStoreHandlesOldServer404AndOfflineForBoard() async throws {
    let fixture = BoardStoreFixture()

    let task404 = Task { await fixture.store.refreshFleetBoard(in: fixture.connection) }
    try await fixture.next("/api/fleet/board", method: "GET").finish(#"{"error":"Not Found"}"#, status: 404)
    await task404.value

    #expect(fixture.store.fleetBoardUnsupported)
    #expect(fixture.store.fleetBoardProblem == nil)
    #expect(fixture.store.fleetBoard.isEmpty)

    let task503 = Task { await fixture.store.refreshFleetBoard(in: fixture.connection) }
    try await fixture.next("/api/fleet/board", method: "GET").finish(#"{"error":"Service unavailable"}"#, status: 503)
    await task503.value

    #expect(fixture.store.fleetBoardProblem != nil)
}
