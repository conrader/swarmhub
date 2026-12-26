import Foundation
import os
import SwarmHubCore
import Testing
@testable import SwarmHub

// MARK: - Isolated URLProtocol Mock

private final class VaultMockURLProtocol: URLProtocol, @unchecked Sendable {
    typealias Handler = @Sendable (URLRequest) -> (Int, Data)
    private static let lock = NSLock()
    private nonisolated(unsafe) static var handlers: [String: Handler] = [:]
    private nonisolated(unsafe) static var recordedRequests: [String: [URLRequest]] = [:]

    static func makeAPI(scheme: String = "https", handler: @escaping Handler) -> (WorkspaceAPI, String) {
        let host = "vault-\(UUID().uuidString.lowercased()).test"
        lock.withLock {
            handlers[host] = handler
            recordedRequests[host] = []
        }
        let config = URLSessionConfiguration.ephemeral
        config.protocolClasses = [VaultMockURLProtocol.self]
        let session = URLSession(configuration: config)
        let api = WorkspaceAPI(base: URL(string: "\(scheme)://\(host)")!, token: "tok", session: session)
        return (api, host)
    }

    static func recorded(_ host: String) -> [URLRequest] {
        lock.withLock { recordedRequests[host] ?? [] }
    }

    override class func canInit(with request: URLRequest) -> Bool { true }
    override class func canonicalRequest(for request: URLRequest) -> URLRequest { request }

    override func startLoading() {
        let host = request.url?.host ?? ""
        var copy = request
        if copy.httpBody == nil, let stream = copy.httpBodyStream {
            stream.open()
            var data = Data()
            var buf = [UInt8](repeating: 0, count: 4096)
            while stream.hasBytesAvailable {
                let n = stream.read(&buf, maxLength: buf.count)
                if n <= 0 { break }
                data.append(buf, count: n)
            }
            stream.close()
            copy.httpBody = data
        }
        let handler = Self.lock.withLock { () -> Handler? in
            Self.recordedRequests[host, default: []].append(copy)
            return Self.handlers[host]
        }
        guard let handler else {
            client?.urlProtocol(self, didFailWithError: URLError(.cannotFindHost))
            return
        }
        let (status, data) = handler(copy)
        let response = HTTPURLResponse(
            url: request.url!,
            statusCode: status,
            httpVersion: "HTTP/1.1",
            headerFields: ["Content-Type": "application/json"]
        )!
        client?.urlProtocol(self, didReceive: response, cacheStoragePolicy: .notAllowed)
        client?.urlProtocol(self, didLoad: data)
        client?.urlProtocolDidFinishLoading(self)
    }

    override func stopLoading() {}
}

private func requestJSON(_ request: URLRequest) -> [String: Any] {
    guard let body = request.httpBody,
          let obj = try? JSONSerialization.jsonObject(with: body) as? [String: Any] else {
        return [:]
    }
    return obj
}

struct MobileVaultTests {
    private let entryID = "0123456789abcdef0123456789abcdef"
    private let reqID = "abcdef0123456789abcdef0123456789"
    private let grantID = "fedcba9876543210fedcba9876543210"
    private let botID = "801d2dcf-307e-4371-9db6-799d5a39544e"

    @Test func workspaceAPIVaultOperationsSendExactPayloadsAndEnforceTransportSecurity() async throws {
        let eID = entryID
        let rID = reqID
        let gID = grantID
        let (api, host) = VaultMockURLProtocol.makeAPI { request in
            let path = request.url?.path ?? ""
            switch (request.httpMethod, path) {
            case ("GET", "/api/vault"):
                return (200, Data(#"{"configured":true,"entries":[{"id":"\#(eID)","name":"API_KEY","revision":1,"updated_ms":1000}],"bindings":[{"name":"API_KEY","used_by":["Slack events"],"present":true}],"grants":[{"id":"\#(gID)","bot":"DMT","name":"API_KEY"}]}"#.utf8))
            case ("POST", "/api/vault"):
                return (201, Data(#"{"id":"\#(eID)","name":"NEW_KEY","revision":1,"updated_ms":2000}"#.utf8))
            case ("POST", "/api/vault/\(eID)/replace"):
                return (200, Data(#"{"id":"\#(eID)","name":"NEW_KEY","revision":2,"updated_ms":3000}"#.utf8))
            case ("POST", "/api/vault/\(eID)/rename"):
                return (200, Data(#"{"id":"\#(eID)","name":"RENAMED_KEY","revision":3,"updated_ms":4000}"#.utf8))
            case ("POST", "/api/vault/\(eID)/remove"):
                return (200, Data(#"{"removed":true}"#.utf8))
            case ("POST", "/api/vault/secrets/RENAMED_KEY/reveal"):
                return (200, Data(#"{"name":"RENAMED_KEY","value":"sec-2"}"#.utf8))
            case ("POST", "/api/vault/grants/\(gID)/revoke"):
                return (200, Data("true".utf8))
            case ("GET", "/api/vault/requests"):
                return (200, Data(#"[{"id":"\#(rID)","bot":"DMT","name":"PIN","label":"Bank","description":"Enter PIN","needs_value":true,"proposal":false,"can_allow_permanently":false}]"#.utf8))
            case ("POST", "/api/vault/requests/\(rID)"):
                return (200, Data(#"{"status":"resolved","name":"PIN"}"#.utf8))
            default:
                return (404, Data(#"{"error":"not found"}"#.utf8))
            }
        }

        let listing = try await api.vaultListing()
        #expect(listing.configured)
        #expect(listing.entries.first?.name == "API_KEY")
        #expect(listing.bindings.first?.usedBy == ["Slack events"])
        #expect(listing.grants.first?.bot == "DMT")

        let created = try await api.vaultCreate(name: "NEW_KEY", value: "sec-1")
        #expect(created.name == "NEW_KEY" && created.revision == 1)

        let replaced = try await api.vaultReplace(id: eID, revision: 1, value: "sec-2")
        #expect(replaced.revision == 2)

        let renamed = try await api.vaultRename(id: eID, revision: 2, name: "RENAMED_KEY")
        #expect(renamed.name == "RENAMED_KEY" && renamed.revision == 3)

        let revealed = try await api.revealVaultSecret(name: "RENAMED_KEY")
        #expect(revealed.name == "RENAMED_KEY" && revealed.value == "sec-2")

        try await api.vaultRemove(id: eID, revision: 3)
        try await api.vaultRevokeGrant(id: gID)

        let requests = try await api.vaultRequests()
        let pending = try #require(requests.first)
        #expect(pending.needsValue && !pending.canAllowPermanently)

        // Permanent access is rejected client-side when canAllowPermanently is false.
        await #expect(throws: WorkspaceAPI.Failure.self) {
            _ = try await api.vaultDecide(pending, .allowPermanently("1234"))
        }

        let response = try await api.vaultDecide(pending, .allowRepeated("1234"))
        #expect(response.status == "resolved" && response.name == "PIN")

        let recorded = VaultMockURLProtocol.recorded(host)
        #expect(recorded.count == 9)
        #expect(recorded.allSatisfy { $0.cachePolicy == .reloadIgnoringLocalCacheData })
        #expect(requestJSON(recorded[1])["name"] as? String == "NEW_KEY")
        #expect(requestJSON(recorded[1])["value"] as? String == "sec-1")
        #expect(requestJSON(recorded[2])["value"] as? String == "sec-2")
        #expect(requestJSON(recorded[2])["revision"] as? Int == 1)
        #expect(requestJSON(recorded[3])["name"] as? String == "RENAMED_KEY")
        #expect(recorded[4].httpMethod == "POST" && recorded[4].url?.path == "/api/vault/secrets/RENAMED_KEY/reveal")
        #expect(requestJSON(recorded[5])["revision"] as? Int == 3)
        #expect(requestJSON(recorded[8])["action"] as? String == "allow_repeated")
        #expect(requestJSON(recorded[8])["value"] as? String == "1234")

        // Plain HTTP non-loopback rejects Vault writes and reveals.
        let (insecureAPI, _) = VaultMockURLProtocol.makeAPI(scheme: "http") { _ in (200, Data("{}".utf8)) }
        #expect(!insecureAPI.supportsVaultTransport)
        await #expect(throws: WorkspaceAPI.Failure.self) {
            _ = try await insecureAPI.vaultCreate(name: "X", value: "Y")
        }
        await #expect(throws: WorkspaceAPI.Failure.self) {
            _ = try await insecureAPI.revealVaultSecret(name: "X")
        }
    }

    @Test func workspaceAPIVaultRequestsDegradesGracefullyOn404() async throws {
        let (api, _) = VaultMockURLProtocol.makeAPI { _ in
            (404, Data(#"{"error":"not found"}"#.utf8))
        }
        let pending = try await api.vaultRequests()
        #expect(pending.isEmpty)
    }

    @Test @MainActor func mobileStoreIntegratesPendingVaultRequestsBadgeChatFilterAndDecision() async throws {
        let rID = reqID
        let bID = botID
        let lock = NSLock()
        let resolvedState = OSAllocatedUnfairLock(initialState: false)

        let (api, host) = VaultMockURLProtocol.makeAPI { request in
            let path = request.url?.path ?? ""
            switch (request.httpMethod, path) {
            case ("GET", "/api/bots"):
                return (200, Data("""
                {"bots":[{"id":"\(bID)","name":"DMT","agent_name":"dmt-801d2d","main":true,"template":"swarmhub-claude","model":"","instructions":""}],"main":"\(bID)"}
                """.utf8))
            case ("GET", "/api/approvals"):
                return (200, Data(#"{"pending":[]}"#.utf8))
            case ("GET", "/api/email-drafts/pending"):
                return (200, Data(#"{"drafts":[]}"#.utf8))
            case ("GET", "/api/vault/requests"):
                let isResolved = resolvedState.withLock { $0 }
                if isResolved {
                    return (200, Data("[]".utf8))
                }
                return (200, Data("""
                [{"id":"\(rID)","bot":"DMT","name":"REVOLUT_PIN","label":"Revolut","description":"Unlock card","needs_value":true,"proposal":false,"can_allow_permanently":true}]
                """.utf8))
            case ("POST", "/api/vault/requests/\(rID)"):
                resolvedState.withLock { $0 = true }
                return (200, Data(#"{"status":"resolved","name":"REVOLUT_PIN"}"#.utf8))
            case ("GET", "/api/bots/history"):
                return (200, Data(#"{"items":[],"more":false}"#.utf8))
            case ("GET", "/api/workspace"):
                return (200, Data("""
                {"core":"core-1","agents":[{"address":"t1","name":"dmt-801d2d","state":"live","created_ms":100,"bot":"\(bID)","vault_session_stale":true,"status":{"state":"idle"}}],"templates":[]}
                """.utf8))
            case ("POST", "/api/vault/recover-session"):
                return (200, Data(#"{"ended":true}"#.utf8))
            case ("GET", "/api/app/layout"):
                return (404, Data())
            case ("GET", "/api/browser-box/bot"):
                return (200, Data(#"{"bot":null}"#.utf8))
            case ("GET", "/api/fleet/todos"):
                return (200, Data(#"{"generated_ms":1,"todos":[]}"#.utf8))
            default:
                _ = lock
                return (200, Data(#"{"core":"core-1","parent":{"address":"t1","created_ms":100},"helpers":[]}"#.utf8))
            }
        }

        let tmp = FileManager.default.temporaryDirectory.appendingPathComponent("vault-store-\(UUID().uuidString)", isDirectory: true)
        defer { try? FileManager.default.removeItem(at: tmp) }
        let store = MobileStore(defaults: UserDefaults(suiteName: "test.\(UUID().uuidString)")!, api: api, journalDirectory: tmp)
        let conn = store.connectionID

        await store.refresh(in: conn)
        #expect(store.vaultRequests.count == 1)
        #expect(store.pendingApprovalsBadgeCount == 1)
        let bot = try #require(store.bots.first)
        #expect(store.vaultRequests(for: bot).count == 1)
        #expect(store.activity(of: bot) == .waiting)

        // Stale session detection & recovery.
        let stale = store.staleVaultSessions()
        #expect(stale.count == 1)
        #expect(stale.first?.isBusy == false)
        try await store.recoverVaultSession(for: bot, in: conn)
        let recoverReq = try #require(VaultMockURLProtocol.recorded(host).first { $0.url?.path == "/api/vault/recover-session" })
        #expect(requestJSON(recoverReq)["core"] as? String == "core-1")
        #expect(requestJSON(recoverReq)["bot"] as? String == bID)

        // Approving a pending request removes it immediately and updates badge count.
        let request = try #require(store.vaultRequests.first)
        try await store.decideVaultRequest(request, decision: .save("001234"), in: conn)
        #expect(store.vaultRequests.isEmpty)
        #expect(store.pendingApprovalsBadgeCount == 0)
        #expect(store.vaultRequests(for: bot).isEmpty)

        let decideReq = try #require(VaultMockURLProtocol.recorded(host).first { $0.url?.path == "/api/vault/requests/\(rID)" })
        #expect(requestJSON(decideReq)["action"] as? String == "save")
        #expect(requestJSON(decideReq)["value"] as? String == "001234")
    }
}
