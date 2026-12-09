import Foundation
import Testing
@testable import AgentApp

@Test func gdriveModelsDecodeWithoutManglingUnderscoreBotNames() throws {
    let payload = """
    {
      "oauth_configured": true,
      "vault_configured": true,
      "redirect_uri": "http://127.0.0.1:8787/api/integrations/google/oauth/callback",
      "bots": [
        { "id": "b1", "name": "ops_bot" },
        { "id": "b2", "name": "Planner" }
      ],
      "accounts": [
        {
          "id": "acc_1",
          "email": "team@example.com",
          "label": "Team Drive",
          "scopes": "read_write",
          "root_folder_id": "folder_42",
          "enabled": true,
          "last_sync_ms": 1700000000000,
          "last_error": null,
          "created_ms": 1699999000000,
          "updated_ms": 1700000000000,
          "grants": {
            "ops_bot": "read_write",
            "Planner": "read"
          }
        }
      ]
    }
    """
    let decoded = try JSONDecoder().decode(GDriveAccountsResponse.self, from: Data(payload.utf8))
    #expect(decoded.oauthConfigured)
    #expect(decoded.vaultConfigured)
    #expect(decoded.redirectUri == "http://127.0.0.1:8787/api/integrations/google/oauth/callback")
    #expect(decoded.accounts.count == 1)
    let account = try #require(decoded.accounts.first)
    #expect(account.email == "team@example.com")
    #expect(account.isReadWriteScope)
    #expect(account.scopeBadgeLabel == "Read & Write")
    #expect(account.rootFolderId == "folder_42")
    #expect(account.access(for: "ops_bot") == .readWrite)
    #expect(account.access(for: "Planner") == .read)
    #expect(account.access(for: "UnknownBot") == .none)
}

@Test func gdriveAccountPathRejectsTraversal() throws {
    #expect(try HerdrClient.gdriveAccountPath("acc_123", suffix: "/grants") == "/api/integrations/gdrive/accounts/acc_123/grants")
    #expect(throws: Error.self) {
        _ = try HerdrClient.gdriveAccountPath("../evil")
    }
    #expect(throws: Error.self) {
        _ = try HerdrClient.gdriveAccountPath("")
    }
}
