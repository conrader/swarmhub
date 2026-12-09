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
}
