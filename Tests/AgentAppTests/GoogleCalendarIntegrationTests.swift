import Foundation
import Testing
@testable import AgentApp

@Suite("Google Calendar integration models and client helpers")
struct GoogleCalendarIntegrationTests {
    @Test func decodesAccountsResponseAndGrants() throws {
        let json = """
        {
          "oauth_configured": true,
          "oauth_source": "vault",
          "vault_configured": true,
          "redirect_uri": "http://127.0.0.1:8787/api/integrations/google/oauth/callback",
          "bots": [
            { "id": "b1", "name": "Chief" },
            { "id": "b2", "name": "Research" }
          ],
          "accounts": [
            {
              "id": "acc123",
              "email": "alice@example.com",
              "label": "Work",
              "scopes": "read_write",
              "default_calendar_id": "primary",
              "timezone": "Europe/Warsaw",
              "enabled": true,
              "last_sync_ms": 1700000000000,
              "last_error": null,
              "created_ms": 1700000000000,
              "updated_ms": 1700000000000,
              "grants": {
                "Chief": "read_write",
                "Research": "read"
              }
            }
          ]
        }
        """
        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase
        let decoded = try decoder.decode(GcalAccountsResponse.self, from: Data(json.utf8))
        #expect(decoded.oauthConfigured)
        #expect(decoded.oauthSource == "vault")
        #expect(decoded.vaultConfigured)
        #expect(decoded.bots.count == 2)
        #expect(decoded.accounts.count == 1)

        let account = decoded.accounts[0]
        #expect(account.scopeKind == .readWrite)
        #expect(account.scopeKind.allowsWrite)
        #expect(account.defaultCalendarId == "primary")
        #expect(account.grant(for: "Chief") == .readWrite)
        #expect(account.grant(for: "chief") == .readWrite)
        #expect(account.grant(for: "Research") == .read)
        #expect(account.grant(for: "Unlisted") == .none)
        #expect(account.lastSyncDate != nil)
    }

    @Test func buildsSafeOAuthStartAndAccountPaths() throws {
        #expect(
            HerdrClient.gcalOAuthStartPath(label: "Work Team", write: true)
                == "/api/integrations/gcal/oauth/start?label=Work%20Team&write=1"
        )
        #expect(
            HerdrClient.gcalOAuthStartPath(label: "  ", write: false)
                == "/api/integrations/gcal/oauth/start?write=0"
        )
        #expect(try HerdrClient.gcalAccountPath("abc_123-def", suffix: "/grants")
                == "/api/integrations/gcal/accounts/abc_123-def/grants")
        #expect(throws: HerdrClient.Failure.invalidURL) {
            _ = try HerdrClient.gcalAccountPath("../escape")
        }
    }

    @Test func buildsGrantsAndPatchPayloads() throws {
        let grantsBody = HerdrClient.gcalGrantsBody(["Chief": .readWrite, "Research": .read, "Ops": .none])
        let grants = try #require(grantsBody["grants"] as? [String: String])
        #expect(grants["Chief"] == "read_write")
        #expect(grants["Research"] == "read")
        #expect(grants["Ops"] == "none")

        let patchBody = HerdrClient.gcalPatchBody(label: "Personal", defaultCalendarId: "primary", timezone: "UTC")
        #expect(patchBody["label"] as? String == "Personal")
        #expect(patchBody["default_calendar_id"] as? String == "primary")
        #expect(patchBody["timezone"] as? String == "UTC")
    }

    @Test func acceptsCustomConfiguredRedirectURIOnServerPortAndDynamicTunnelPort() async throws {
        final class LocalURLProtocol: URLProtocol, @unchecked Sendable {
            nonisolated(unsafe) static var handler: (@Sendable (URLRequest) -> (Int, [String: String]))?
            nonisolated(unsafe) static var recorded: [URLRequest] = []
            private static let lock = NSLock()

            override class func canInit(with request: URLRequest) -> Bool { true }
            override class func canonicalRequest(for request: URLRequest) -> URLRequest { request }
            override func startLoading() {
                Self.lock.lock()
                Self.recorded.append(request)
                let fn = Self.handler
                Self.lock.unlock()
                let (status, body) = fn?(request) ?? (404, [:])
                let data = (try? JSONSerialization.data(withJSONObject: body)) ?? Data()
                let response = HTTPURLResponse(url: request.url!, statusCode: status, httpVersion: nil, headerFields: ["Content-Type": "application/json"])!
                client?.urlProtocol(self, didReceive: response, cacheStoragePolicy: .notAllowed)
                client?.urlProtocol(self, didLoad: data)
                client?.urlProtocolDidFinishLoading(self)
            }
            override func stopLoading() {}
        }

        let customRedirect = "https://custom.example/callback"
        let encodedCustom = "https%3A%2F%2Fcustom.example%2Fcallback"
        LocalURLProtocol.recorded = []
        LocalURLProtocol.handler = { request in
            let items = request.url.flatMap { URLComponents(url: $0, resolvingAgainstBaseURL: false) }?.queryItems
            let label = items?.first { $0.name == "label" }?.value
            let callbackPort = items?.first { $0.name == "callback_port" }?.value
            switch label {
            case "custom":
                return (200, [
                    "url": "https://accounts.google.com/o/oauth2/v2/auth?client_id=cid&redirect_uri=\(encodedCustom)&state=s1",
                    "redirect_uri": customRedirect,
                    "scopes": "readonly",
                ])
            case "tunnel":
                let port = callbackPort ?? "54321"
                let redirect = "http://127.0.0.1:\(port)/api/integrations/google/oauth/callback"
                let encoded = redirect.addingPercentEncoding(withAllowedCharacters: .urlQueryAllowed) ?? redirect
                return (200, [
                    "url": "https://accounts.google.com/o/oauth2/v2/auth?client_id=cid&redirect_uri=\(encoded)&state=s2",
                    "redirect_uri": redirect,
                    "scopes": "readonly",
                ])
            case "mismatch":
                let redirect = "http://127.0.0.1:8787/api/integrations/google/oauth/callback"
                return (200, [
                    "url": "https://accounts.google.com/o/oauth2/v2/auth?client_id=cid&redirect_uri=http%3A%2F%2F127.0.0.1%3A8787%2Fapi%2Fintegrations%2Fgoogle%2Foauth%2Fcallback&state=s3",
                    "redirect_uri": redirect,
                    "scopes": "readonly",
                ])
            default:
                return (200, [
                    "url": "https://accounts.google.com/o/oauth2/v2/auth?client_id=cid&redirect_uri=javascript%3Aalert(1)&state=s4",
                    "redirect_uri": "javascript:alert(1)",
                    "scopes": "readonly",
                ])
            }
        }
        let config = URLSessionConfiguration.ephemeral
        config.protocolClasses = [LocalURLProtocol.self]
        let session = URLSession(configuration: config)

        // Case A: Direct loopback on server's own port preserves custom SWARMHUB_GCAL_REDIRECT_URI.
        let directClient = HerdrClient(
            baseURL: URL(string: "http://127.0.0.1:8787")!,
            token: "fixture",
            session: session,
            prepare: { 8787 }
        )
        let directReply = try await directClient.gcalStartOAuth(label: "custom", write: false)
        #expect(directReply.redirectUri == customRedirect)

        // Case B: SSH tunnel on dynamic port uses dynamic loopback callback and rejects stale port.
        let tunnelClient = HerdrClient(
            baseURL: URL(string: "http://127.0.0.1:8787")!,
            token: "fixture",
            session: session,
            prepare: { 54321 }
        )
        let tunnelReply = try await tunnelClient.gcalStartOAuth(label: "tunnel", write: false)
        #expect(tunnelReply.redirectUri == "http://127.0.0.1:54321/api/integrations/google/oauth/callback")

        await #expect(throws: HerdrGmail.AuthorizationError.callbackPort) {
            try await tunnelClient.gcalStartOAuth(label: "mismatch", write: false)
        }
        await #expect(throws: HerdrGmail.AuthorizationError.invalidLink) {
            try await directClient.gcalStartOAuth(label: "invalid", write: false)
        }

        let requests = LocalURLProtocol.recorded
        #expect(requests.count == 4)
        let firstQuery = requests[0].url.flatMap { URLComponents(url: $0, resolvingAgainstBaseURL: false) }?.queryItems
        #expect(firstQuery?.first { $0.name == "callback_port" }?.value == "8787")
        let secondQuery = requests[1].url.flatMap { URLComponents(url: $0, resolvingAgainstBaseURL: false) }?.queryItems
        #expect(secondQuery?.first { $0.name == "callback_port" }?.value == "54321")
    }
}
