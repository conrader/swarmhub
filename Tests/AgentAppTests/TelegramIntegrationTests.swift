import Foundation
import Testing
@testable import AgentApp

@Suite("Telegram Integration Models & Client")
struct TelegramIntegrationTests {
    @Test("Decodes accounts response with Bot API and MTProto accounts, grants, and pending drafts")
    func decodesAccountsResponse() throws {
        let json = """
        {
          "accounts": [
            {
              "id": "tg_bot_1",
              "mode": "bot_api",
              "label": "Ops Bot",
              "bot_user_id": 123456789,
              "username": "swarmhub_ops_bot",
              "phone_number": null,
              "status": "connected",
              "enabled": true,
              "ingest_groups": true,
              "update_offset": 42,
              "last_connected_ms": 1700000000000,
              "last_poll_ms": 1700000010000,
              "last_error": null,
              "created_ms": 1700000000000,
              "updated_ms": 1700000010000,
              "chat_count": 3,
              "message_count": 17,
              "qr": null,
              "qr_expires_ms": null,
              "mtproto_api_id": null,
              "mtproto_bridge_url": null,
              "mtproto_auth_method": null,
              "mtproto_has_session": false,
              "grants": [
                {
                  "bot_name": "Jarvis",
                  "access": "read_draft",
                  "allow_groups": true,
                  "chat_allowlist": ["-1001234567890", "@ops_room"],
                  "updated_ms": 1700000002000
                },
                {
                  "bot_name": "Notifier",
                  "access": "send_only",
                  "allow_groups": false,
                  "chat_allowlist": [],
                  "updated_ms": 1700000003000
                }
              ],
              "pending_drafts": [
                {
                  "id": "tgdraft_1",
                  "account_id": "tg_bot_1",
                  "bot_name": "Jarvis",
                  "chat_id": "-1001234567890",
                  "recipient_name": "Ops Room",
                  "body": "Deployment finished cleanly.",
                  "reply_to": "99",
                  "status": "pending",
                  "card_id": "card_1",
                  "provider_msg_id": null,
                  "decided_by": null,
                  "sent_ms": null,
                  "error": null,
                  "created_ms": 1700000005000,
                  "updated_ms": 1700000005000
                }
              ]
            },
            {
              "id": "tg_personal_1",
              "mode": "mtproto",
              "label": "",
              "bot_user_id": null,
              "username": null,
              "phone_number": "+48123456789",
              "status": "pairing",
              "enabled": true,
              "ingest_groups": false,
              "update_offset": 0,
              "last_connected_ms": null,
              "last_poll_ms": null,
              "last_error": null,
              "created_ms": 1700000006000,
              "updated_ms": 1700000006000,
              "chat_count": 1,
              "message_count": 1,
              "qr": "tg://login?token=SAMPLE",
              "qr_expires_ms": 1700000066000,
              "mtproto_api_id": 998877,
              "mtproto_bridge_url": "http://127.0.0.1:8790",
              "mtproto_auth_method": "qr",
              "mtproto_has_session": true,
              "grants": [],
              "pending_drafts": []
            }
          ],
          "bots": ["Jarvis", "Notifier", "Scout"],
          "vault_configured": true,
          "bot_api_ready": true,
          "mtproto_ready": false,
          "mtproto_hint": "Set SWARMHUB_TELEGRAM_MTPROTO_BRIDGE_URL to enable personal MTProto accounts."
        }
        """

        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase
        let response = try decoder.decode(HerdrTelegram.AccountsResponse.self, from: Data(json.utf8))

        #expect(response.vaultConfigured)
        #expect(response.botApiReady)
        #expect(!response.mtprotoReady)
        #expect(response.mtprotoHint?.contains("SWARMHUB_TELEGRAM_MTPROTO_BRIDGE_URL") == true)
        #expect(response.bots == ["Jarvis", "Notifier", "Scout"])
        #expect(response.accounts.count == 2)

        let bot = response.accounts[0]
        #expect(bot.isBotApi)
        #expect(!bot.isMtproto)
        #expect(bot.modeBadge == "Bot")
        #expect(bot.handle == "@swarmhub_ops_bot")
        #expect(bot.displayName == "Ops Bot")
        #expect(bot.isConnected)
        #expect(bot.statusLabel == "Connected")
        #expect(bot.statsSummary == "3 chats · 17 messages")
        #expect(bot.grant(for: "jarvis").access == .readDraft)
        #expect(bot.grant(for: "JARVIS").allowGroups)
        #expect(bot.grant(for: "Jarvis").chatAllowlist == ["-1001234567890", "@ops_room"])
        #expect(bot.grant(for: "Notifier").access == .sendOnly)
        #expect(bot.grant(for: "Scout").access == .none)

        #expect(bot.pendingDrafts.count == 1)
        let draft = bot.pendingDrafts[0]
        #expect(draft.recipientLabel == "-1001234567890")
        #expect(draft.replyTo == "99")
        #expect(draft.canApprove)
        #expect(!draft.canDismiss)

        let personal = response.accounts[1]
        #expect(personal.isMtproto)
        #expect(personal.modeBadge == "Personal")
        #expect(personal.handle == "+48123456789")
        #expect(personal.displayName == "+48123456789")
        #expect(personal.isPairing)
        #expect(personal.statusLabel == "Pairing")
        #expect(personal.statsSummary == "1 chat · 1 message")
        #expect(personal.mtprotoApiId == 998877)
        #expect(personal.mtprotoBridgeUrl == "http://127.0.0.1:8790")
        #expect(personal.mtprotoAuthMethod == "qr")
        #expect(personal.mtprotoHasSession)
        #expect(personal.qr == "tg://login?token=SAMPLE")

        let unconfirmedJSON = json.replacingOccurrences(of: "\"status\": \"pending\"", with: "\"status\": \"approved\"")
        let unconfirmed = try decoder.decode(HerdrTelegram.AccountsResponse.self, from: Data(unconfirmedJSON.utf8))
        #expect(!unconfirmed.accounts[0].pendingDrafts[0].canApprove)
        #expect(unconfirmed.accounts[0].pendingDrafts[0].canDismiss)
    }

    @Test("Encodes and decodes all five Telegram access levels and maps cleanly to IntegrationAccess")
    func accessLevelCodecAndBridging() throws {
        let cases: [(HerdrTelegram.AccessLevel, String, String, IntegrationAccess)] = [
            (.none, "none", "Off", .none),
            (.readOnly, "read_only", "Read only", .read),
            (.readDraft, "read_draft", "Read & Draft", .readDraft),
            (.readSend, "read_send", "Read & Send", .readSend),
            (.sendOnly, "send_only", "Send only", .sendOnly),
        ]

        for (level, raw, title, unified) in cases {
            let encoded = try JSONEncoder().encode(level)
            #expect(String(decoding: encoded, as: UTF8.self) == "\"\(raw)\"")
            let decoded = try JSONDecoder().decode(HerdrTelegram.AccessLevel.self, from: encoded)
            #expect(decoded == level)
            #expect(level.title == title)
            #expect(level.integrationAccess == unified)
            #expect(HerdrTelegram.AccessLevel(integrationAccess: unified) == level)
        }

        // Legacy/alias "read" decodes cleanly to .readOnly
        let alias = try JSONDecoder().decode(HerdrTelegram.AccessLevel.self, from: Data("\"read\"".utf8))
        #expect(alias == .readOnly)
        #expect(HerdrTelegram.AccessLevel(integrationAccess: .draftOnly) == nil)
        #expect(HerdrTelegram.AccessLevel(integrationAccess: .readWrite) == nil)
    }

    @Test("Encodes Bot API, MTProto create, and patch requests with exact snake_case keys")
    func encodesCreateAndPatchRequests() throws {
        let botCreate = HerdrTelegram.CreateRequest.botApi(
            botToken: " 123456:ABCDEF123456 ",
            label: "   ",
            ingestGroups: false
        )
        let botData = try JSONEncoder().encode(botCreate)
        let botJSON = try #require(try JSONSerialization.jsonObject(with: botData) as? [String: Any])
        #expect(botJSON["mode"] as? String == "bot_api")
        #expect(botJSON["bot_token"] as? String == "123456:ABCDEF123456")
        #expect(botJSON["ingest_groups"] as? Bool == false)
        #expect(botJSON["label"] == nil)
        #expect(botJSON["phone_number"] == nil)

        let mtprotoCreate = HerdrTelegram.CreateRequest.mtproto(
            label: "My Personal TG",
            phoneNumber: "+48123456789",
            apiId: 424242,
            apiHash: "abcdef1234567890",
            sessionString: "1BVtsOH0Bu...",
            authMethod: "session",
            bridgeUrl: "http://127.0.0.1:8790",
            bridgeToken: "secret-bridge",
            ingestGroups: true
        )
        let mtData = try JSONEncoder().encode(mtprotoCreate)
        let mtJSON = try #require(try JSONSerialization.jsonObject(with: mtData) as? [String: Any])
        #expect(mtJSON["mode"] as? String == "mtproto")
        #expect(mtJSON["label"] as? String == "My Personal TG")
        #expect(mtJSON["phone_number"] as? String == "+48123456789")
        #expect(mtJSON["api_id"] as? Int == 424242)
        #expect(mtJSON["api_hash"] as? String == "abcdef1234567890")
        #expect(mtJSON["session_string"] as? String == "1BVtsOH0Bu...")
        #expect(mtJSON["auth_method"] as? String == "session")
        #expect(mtJSON["bridge_url"] as? String == "http://127.0.0.1:8790")
        #expect(mtJSON["bridge_token"] as? String == "secret-bridge")
        #expect(mtJSON["ingest_groups"] as? Bool == true)
        #expect(mtJSON["bot_token"] == nil)

        let patch = HerdrTelegram.PatchRequest(enabled: false, ingestGroups: true)
        let patchData = try JSONEncoder().encode(patch)
        let patchJSON = try #require(try JSONSerialization.jsonObject(with: patchData) as? [String: Any])
        #expect(patchJSON.count == 2)
        #expect(patchJSON["enabled"] as? Bool == false)
        #expect(patchJSON["ingest_groups"] as? Bool == true)
    }

    @Test("Executes create, patch, test, sync, connect, disconnect, grants, drafts, and delete endpoints")
    func clientEndpointRoundTrips() async throws {
        let fixture = MockHTTPProtocol.serve { request in
            let sampleAccount: [String: Any] = [
                "id": "tg_1",
                "mode": "bot_api",
                "label": "Ops Bot",
                "bot_user_id": 777,
                "username": "ops_bot",
                "status": "connected",
                "enabled": true,
                "ingest_groups": true,
                "update_offset": 10,
                "created_ms": 1,
                "updated_ms": 2,
                "chat_count": 2,
                "message_count": 5,
                "mtproto_has_session": false,
                "grants": [
                    [
                        "bot_name": "Jarvis",
                        "access": "read_send",
                        "allow_groups": true,
                        "chat_allowlist": ["-100123"],
                        "updated_ms": 2,
                    ],
                ],
                "pending_drafts": [],
            ]
            let sampleDraft: [String: Any] = [
                "id": "d_1",
                "account_id": "tg_1",
                "bot_name": "Jarvis",
                "chat_id": "12345",
                "recipient_name": "Alice",
                "body": "Hello!",
                "status": "sent",
                "created_ms": 1,
                "updated_ms": 2,
            ]
            let path = request.url?.path ?? ""
            let method = request.httpMethod ?? "GET"
            let bodyJSON = request.bodyData.flatMap { try? JSONSerialization.jsonObject(with: $0) as? [String: Any] } ?? [:]

            switch (method, path) {
            case ("POST", "/api/integrations/telegram/accounts"):
                #expect(bodyJSON["mode"] as? String == "bot_api")
                #expect(bodyJSON["bot_token"] as? String == "123456:SECRETTOKEN")
                return (201, sampleAccount)
            case ("PATCH", "/api/integrations/telegram/accounts/tg_1"):
                #expect(bodyJSON["label"] as? String == "Renamed Bot")
                var updated = sampleAccount
                updated["label"] = "Renamed Bot"
                return (200, updated)
            case ("POST", "/api/integrations/telegram/accounts/tg_1/test"):
                return (200, [
                    "ok": true,
                    "mode": "bot_api",
                    "bot_user_id": 777,
                    "username": "ops_bot",
                ])
            case ("POST", "/api/integrations/telegram/accounts/tg_1/sync"):
                return (200, [
                    "ok": true,
                    "account_id": "tg_1",
                    "synced_messages": 4,
                    "update_offset": 14,
                ])
            case ("POST", "/api/integrations/telegram/accounts/tg_1/disconnect"):
                var disconnected = sampleAccount
                disconnected["status"] = "disconnected"
                disconnected["enabled"] = false
                return (200, disconnected)
            case ("POST", "/api/integrations/telegram/accounts/tg_1/connect"):
                return (200, sampleAccount)
            case ("GET", "/api/integrations/telegram/accounts/tg_1/grants"):
                return (200, [
                    "account_id": "tg_1",
                    "grants": sampleAccount["grants"]!,
                ])
            case ("PUT", "/api/integrations/telegram/accounts/tg_1/grants"):
                let grants = bodyJSON["grants"] as? [[String: Any]] ?? []
                #expect(grants.count == 1)
                #expect(grants[0]["bot_name"] as? String == "Jarvis")
                #expect(grants[0]["access"] as? String == "read_send")
                #expect(grants[0]["allow_groups"] as? Bool == true)
                #expect(grants[0]["chat_allowlist"] as? [String] == ["-100123"])
                return (200, sampleAccount)
            case ("GET", "/api/integrations/telegram/drafts"):
                #expect(request.url?.query == "account_id=tg_1")
                return (200, ["drafts": [sampleDraft]])
            case ("POST", "/api/integrations/telegram/drafts/d_1/approve"):
                return (200, sampleDraft)
            case ("POST", "/api/integrations/telegram/drafts/d_1/reject"):
                #expect(bodyJSON["reason"] as? String == "No longer needed")
                #expect(bodyJSON["dismiss_approved"] as? Bool == true)
                var rejected = sampleDraft
                rejected["status"] = "rejected"
                return (200, rejected)
            case ("DELETE", "/api/integrations/telegram/accounts/tg_1"):
                return (200, ["id": "tg_1", "deleted": true])
            default:
                return (404, ["error": "Unexpected \(method) \(path)"])
            }
        }

        let client = HerdrClient(baseURL: URL(string: "https://\(fixture.host)")!, token: "fixture", session: fixture.session)

        let created = try await client.telegramCreateAccount(.botApi(botToken: "123456:SECRETTOKEN", label: "Ops Bot"))
        #expect(created.id == "tg_1")

        let patched = try await client.telegramUpdateAccount(accountId: "tg_1", .init(label: "Renamed Bot"))
        #expect(patched.label == "Renamed Bot")

        let tested = try await client.telegramTestAccount(accountId: "tg_1")
        #expect(tested.ok)
        #expect(tested.botUserId == 777)
        #expect(tested.summaryMessage == "Connected as @ops_bot")

        let synced = try await client.telegramSyncAccount(accountId: "tg_1")
        #expect(synced.ok)
        #expect(synced.accountId == "tg_1")
        #expect(synced.syncedMessages == 4)
        #expect(synced.updateOffset == 14)
        #expect(synced.summaryMessage == "Synced 4 messages")

        let disconnected = try await client.telegramDisconnect(accountId: "tg_1")
        #expect(disconnected.isDisconnected)

        let reconnected = try await client.telegramConnect(accountId: "tg_1")
        #expect(reconnected.isConnected)

        let grantsResp = try await client.telegramGrants(accountId: "tg_1")
        #expect(grantsResp.accountId == "tg_1")
        #expect(grantsResp.grants.first?.access == .readSend)

        let updatedGrantAcct = try await client.telegramSetGrant(
            accountId: "tg_1",
            botName: "Jarvis",
            access: .readSend,
            allowGroups: true,
            chatAllowlist: ["-100123"]
        )
        #expect(updatedGrantAcct.grant(for: "Jarvis").access == .readSend)

        let drafts = try await client.telegramDrafts(accountId: "tg_1")
        #expect(drafts.drafts.count == 1)

        let approved = try await client.telegramApproveDraft(draftId: "d_1")
        #expect(approved.status == "sent")

        let rejected = try await client.telegramRejectDraft(draftId: "d_1", reason: "No longer needed", dismissApproved: true)
        #expect(rejected.status == "rejected")

        let deleted = try await client.telegramDeleteAccount(accountId: "tg_1")
        #expect(deleted == HerdrTelegram.DeleteResult(id: "tg_1", deleted: true))
    }

    @Test("Rejects unsafe Telegram account or draft IDs before issuing requests")
    func validatesIds() {
        #expect(throws: Error.self) { _ = try HerdrTelegram.validatedId("") }
        #expect(throws: Error.self) { _ = try HerdrTelegram.validatedId("../evil") }
        #expect(throws: Error.self) { _ = try HerdrTelegram.validatedId("id with space") }
        #expect((try? HerdrTelegram.validatedId("tg_acct-123")) == "tg_acct-123")
    }

    @Test("Renders CoreImage QR code for MTProto login payload and rejects empty payload")
    func rendersQrImage() {
        #if canImport(AppKit) && canImport(CoreImage)
        let image = HerdrTelegram.qrImage(from: "tg://login?token=EXAMPLE", scale: 8)
        #expect(image != nil)
        #expect((image?.size.width ?? 0) > 40)
        #expect(HerdrTelegram.qrImage(from: "  \n ") == nil)
        #endif
    }
}
