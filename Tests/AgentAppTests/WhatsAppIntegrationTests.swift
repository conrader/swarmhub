import Foundation
import Testing
@testable import AgentApp

@Suite("WhatsApp Integration Models & QR")
struct WhatsAppIntegrationTests {
    @Test("Decodes accounts listing payload with grants, QR, and pending drafts")
    func decodesAccountsListing() throws {
        let json = """
        {
          "accounts": [
            {
              "id": "acct1234",
              "label": "Personal",
              "phone_number": "+15551234567",
              "jid": "15551234567@s.whatsapp.net",
              "status": "pairing",
              "enabled": true,
              "ingest_groups": true,
              "self_chat_drafts": true,
              "last_connected_ms": 1700000000000,
              "last_error": null,
              "created_ms": 1700000000000,
              "updated_ms": 1700000005000,
              "chat_count": 4,
              "message_count": 29,
              "qr": "2@SAMPLE_QR_TOKEN",
              "qr_expires_ms": 1700000065000,
              "grants": [
                {
                  "bot_name": "Jarvis",
                  "access": "read_draft",
                  "allow_groups": true,
                  "updated_ms": 1700000001000
                }
              ],
              "pending_drafts": [
                {
                  "id": "draft1",
                  "account_id": "acct1234",
                  "bot_name": "Jarvis",
                  "chat_jid": "15559990000@s.whatsapp.net",
                  "recipient_name": "Alice",
                  "body": "See you at 10am!",
                  "status": "pending",
                  "card_id": null,
                  "provider_msg_id": null,
                  "error": null,
                  "created_ms": 1700000004000,
                  "updated_ms": 1700000004000
                }
              ]
            }
          ],
          "bots": ["Jarvis", "Comms"],
          "bridge_ready": true,
          "bridge_dir": "/tmp/whatsapp/bridge",
          "bridge_hint": null
        }
        """
        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase
        let listing = try decoder.decode(HerdrWhatsApp.AccountsListing.self, from: Data(json.utf8))
        #expect(listing.bridgeReady)
        #expect(listing.accounts.count == 1)
        let acct = listing.accounts[0]
        #expect(acct.isPairing)
        #expect(acct.statusLabel == "Scan QR")
        #expect(acct.qr == "2@SAMPLE_QR_TOKEN")
        #expect(acct.grant(for: "Jarvis").access == .readDraft)
        #expect(IntegrationAccount(whatsapp: acct).access(for: "Jarvis") == .readDraft)
        #expect(IntegrationProvider.whatsapp.accessChoices(for: IntegrationAccount(whatsapp: acct), current: .none) == [.none, .read, .readDraft, .readSend, .sendOnly])
        #expect(HerdrWhatsApp.Access(rawValue: "read_send")?.title == "Read & Send")
        #expect(HerdrWhatsApp.Access(rawValue: "send_only")?.title == "Send only")
        #expect(IntegrationAccess.readSend.title(for: .whatsapp) == "Read & Send")
        #expect(IntegrationAccess.sendOnly.title(for: .whatsapp) == "Send only")
        #expect(acct.grant(for: "Jarvis").allowGroups)
        #expect(acct.grant(for: "Comms").access == .none)
        #expect(acct.pendingDrafts.count == 1)
        #expect(acct.pendingDrafts[0].recipientLabel == "15559990000@s.whatsapp.net")
        #expect(acct.pendingDrafts[0].canApprove)
        #expect(!acct.pendingDrafts[0].canDismiss)
        let uncertain = json.replacingOccurrences(of: "\"pending\"", with: "\"approved\"")
        let updated = try decoder.decode(HerdrWhatsApp.AccountsListing.self, from: Data(uncertain.utf8))
        #expect(!updated.accounts[0].pendingDrafts[0].canApprove)
        #expect(updated.accounts[0].pendingDrafts[0].canDismiss)
        #expect(acct.pendingDrafts[0].body == "See you at 10am!")
    }

    @Test("Reads owner and contact requests of a bot's number beside the account")
    func readsBotOwnedNumber() async throws {
        let fixture = MockHTTPProtocol.serve { _ in
            (200, ["accounts": [[
                "id": "bot1", "label": "Front desk", "status": "relink_required", "enabled": true,
                "phone_number": "+48111222333", "jid": "48111222333@s.whatsapp.net",
                "last_error": "Link it again to go on.", "ingest_groups": true, "self_chat_drafts": false,
                "created_ms": 1, "updated_ms": 2, "chat_count": 1, "message_count": 3,
                "purpose": "bot", "owner_bot_id": "b-1", "owner_bot_name": "Reception",
                "contact_policy": "approved_only", "inbound_wake_enabled": true, "rate_limit_account_10m": 60,
                "needs_relink": true, "contact_requests": 2, "grants": [], "pending_drafts": [],
            ] as [String: Any]], "bots": ["Reception"], "bridge_ready": true, "bridge_dir": "/fixture"])
        }
        let client = HerdrClient(baseURL: URL(string: "https://\(fixture.host)")!, token: "fixture", session: fixture.session)
        let listing = try await client.integrationAccounts(.whatsapp)
        let account = try #require(listing.accounts.first)
        #expect(account.whatsapp?.needsRelink == true)
        #expect(account.connectionIssue == "Link it again to go on.")
        #expect(account.whatsappNumber?.ownerBotName == "Reception")
        #expect(account.whatsappNumber?.rateLimitAccount10m == 60)
        #expect(listing.whatsappNumbers.map(\.contactRequests) == [2])
        #expect(listing.resumableWhatsAppAccount?.id == "bot1")
    }

    @Test("Decodes logout and delete responses including remoteUnlinked and deleted flags")
    func decodesLogoutAndDeleteResponses() throws {
        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase

        let logoutJSON = """
        {
          "id": "acct_gone",
          "label": "Personal",
          "phone_number": null,
          "jid": null,
          "status": "logged_out",
          "enabled": false,
          "ingest_groups": true,
          "self_chat_drafts": true,
          "last_connected_ms": null,
          "last_error": "Local access retired.",
          "created_ms": 1,
          "updated_ms": 2,
          "chat_count": 0,
          "message_count": 0,
          "grants": [],
          "pending_drafts": [],
          "remote_unlinked": false,
          "deleted": true
        }
        """
        let acct = try decoder.decode(HerdrWhatsApp.Account.self, from: Data(logoutJSON.utf8))
        #expect(acct.isLoggedOut)
        #expect(acct.deleted == true)
        #expect(acct.remoteUnlinked == false)
        #expect(acct.lastError == "Local access retired.")

        let deleteJSON = """
        {
          "id": "acct_gone",
          "deleted": true,
          "remote_unlinked": true,
          "last_error": null
        }
        """
        let del = try decoder.decode(HerdrWhatsApp.DeleteResult.self, from: Data(deleteJSON.utf8))
        #expect(del == HerdrWhatsApp.DeleteResult(id: "acct_gone", deleted: true, remoteUnlinked: true, lastError: nil))
    }
}
