import Foundation
import Testing
@testable import AgentApp

@Suite("LINE Integration Models & Client")
struct LineIntegrationTests {
    @Test("Decodes accounts response with Official Messaging API and Personal Browser Box accounts, grants, and pending drafts")
    func decodesAccountsResponse() throws {
        let json = """
        {
          "accounts": [
            {
              "id": "ln_official_1",
              "mode": "messaging_api",
              "label": "Support Channel",
              "bot_user_id": "U9988776655",
              "basic_id": "@swarmhub_line",
              "display_name": "SwarmHub Support",
              "channel_id": "2000112233",
              "webhook_url": "https://hooks.example.test/hooks/line/ln_official_1",
              "webhook_path": "/api/integrations/line/accounts/ln_official_1/webhook",
              "status": "connected",
              "enabled": true,
              "ingest_groups": true,
              "last_connected_ms": 1700000000000,
              "last_sync_ms": 1700000005000,
              "last_webhook_ms": 1700000010000,
              "last_error": null,
              "created_ms": 1700000000000,
              "updated_ms": 1700000010000,
              "chat_count": 4,
              "message_count": 23,
              "qr": null,
              "qr_expires_ms": null,
              "bridge_url": null,
              "session_mode": null,
              "bridge_has_session": false,
              "grants": [
                {
                  "bot_name": "Jarvis",
                  "access": "read_draft",
                  "allow_groups": true,
                  "chat_allowlist": ["Cgroup001", "Uuser002"],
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
                  "id": "lndraft_1",
                  "account_id": "ln_official_1",
                  "bot_name": "Jarvis",
                  "chat_id": "Cgroup001",
                  "recipient_name": "Ops Room",
                  "body": "Deployment completed cleanly.",
                  "reply_to": "quote_token_abc",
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
              "id": "ln_personal_1",
              "mode": "browser_bridge",
              "label": "",
              "bot_user_id": null,
              "basic_id": null,
              "display_name": "Konrad LINE",
              "channel_id": null,
              "webhook_url": null,
              "webhook_path": "/api/integrations/line/accounts/ln_personal_1/webhook",
              "status": "pairing",
              "enabled": true,
              "ingest_groups": false,
              "last_connected_ms": null,
              "last_sync_ms": null,
              "last_webhook_ms": null,
              "last_error": null,
              "created_ms": 1700000006000,
              "updated_ms": 1700000006000,
              "chat_count": 1,
              "message_count": 1,
              "qr": "https://line.me/R/au/q/SAMPLETOKEN",
              "qr_expires_ms": 1700000066000,
              "bridge_url": "http://127.0.0.1:8791",
              "session_mode": "browser_box",
              "bridge_has_session": true,
              "grants": [],
              "pending_drafts": []
            }
          ],
          "bots": ["Jarvis", "Notifier", "Scout"],
          "vault_configured": true,
          "messaging_api_ready": true,
          "bridge_ready": false,
          "bridge_hint": "Set SWARMHUB_LINE_BRIDGE_URL to enable personal LINE accounts."
        }
        """

        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase
        let response = try decoder.decode(HerdrLine.AccountsResponse.self, from: Data(json.utf8))

        #expect(response.vaultConfigured)
        #expect(response.messagingApiReady)
        #expect(!response.bridgeReady)
        #expect(response.bridgeHint?.contains("SWARMHUB_LINE_BRIDGE_URL") == true)
        #expect(response.bots == ["Jarvis", "Notifier", "Scout"])
        #expect(response.accounts.count == 2)

        let official = response.accounts[0]
        #expect(official.isMessagingApi)
        #expect(!official.isBrowserBridge)
        #expect(!official.canSync)
        #expect(official.modeBadge == "Official")
        #expect(official.handle == "@swarmhub_line")
        #expect(official.resolvedName == "Support Channel")
        #expect(official.webhookPath == "/api/integrations/line/accounts/ln_official_1/webhook")
        #expect(official.isConnected)
        #expect(official.statusLabel == "Connected")
        #expect(official.statsSummary == "4 chats · 23 messages")
        #expect(official.grant(for: "jarvis").access == .readDraft)
        #expect(official.grant(for: "JARVIS").allowGroups)
        #expect(official.grant(for: "Jarvis").chatAllowlist == ["Cgroup001", "Uuser002"])
        #expect(official.grant(for: "Notifier").access == .sendOnly)
        #expect(official.grant(for: "Scout").access == .none)

        #expect(official.pendingDrafts.count == 1)
        let draft = official.pendingDrafts[0]
        #expect(draft.recipientLabel == "Cgroup001")
        #expect(draft.replyTo == "quote_token_abc")
        #expect(draft.canApprove)
        #expect(!draft.canDismiss)

        let personal = response.accounts[1]
        #expect(personal.isBrowserBridge)
        #expect(personal.canSync)
        #expect(personal.modeBadge == "Personal")
        #expect(personal.resolvedName == "Konrad LINE")
        #expect(personal.isPairing)
        #expect(personal.statusLabel == "Pairing")
        #expect(personal.statsSummary == "1 chat · 1 message")
        #expect(personal.bridgeUrl == "http://127.0.0.1:8791")
        #expect(personal.sessionMode == "browser_box")
        #expect(personal.bridgeHasSession)
        #expect(personal.qr == "https://line.me/R/au/q/SAMPLETOKEN")

        let inFlightJSON = json.replacingOccurrences(of: "\"status\": \"pending\"", with: "\"status\": \"approved\"")
        let inFlight = try decoder.decode(HerdrLine.AccountsResponse.self, from: Data(inFlightJSON.utf8))
        #expect(!inFlight.accounts[0].pendingDrafts[0].canApprove)
        #expect(!inFlight.accounts[0].pendingDrafts[0].canDismiss)

        let unconfirmedJSON = inFlightJSON.replacingOccurrences(
            of: "\"error\": null",
            with: "\"error\": \"Delivery unconfirmed. Check LINE before resending.\""
        )
        let unconfirmed = try decoder.decode(HerdrLine.AccountsResponse.self, from: Data(unconfirmedJSON.utf8))
        #expect(!unconfirmed.accounts[0].pendingDrafts[0].canApprove)
        #expect(unconfirmed.accounts[0].pendingDrafts[0].canDismiss)
    }

    @Test("Encodes and decodes all five LINE access levels and maps cleanly to IntegrationAccess")
    func accessLevelCodecAndBridging() throws {
        let cases: [(HerdrLine.AccessLevel, String, String, IntegrationAccess)] = [
            (.none, "none", "Off", .none),
            (.read, "read", "Read only", .read),
            (.readDraft, "read_draft", "Read & Draft", .readDraft),
            (.readSend, "read_send", "Read & Send", .readSend),
            (.sendOnly, "send_only", "Send only", .sendOnly),
        ]

        for (level, raw, title, unified) in cases {
            let encoded = try JSONEncoder().encode(level)
            #expect(String(decoding: encoded, as: UTF8.self) == "\"\(raw)\"")
            let decoded = try JSONDecoder().decode(HerdrLine.AccessLevel.self, from: encoded)
            #expect(decoded == level)
            #expect(level.title == title)
            #expect(level.integrationAccess == unified)
            #expect(HerdrLine.AccessLevel(integrationAccess: unified) == level)
        }

        // Alias "read_only" decodes cleanly to .read
        let alias = try JSONDecoder().decode(HerdrLine.AccessLevel.self, from: Data("\"read_only\"".utf8))
        #expect(alias == .read)
        #expect(HerdrLine.AccessLevel(integrationAccess: .draftOnly) == nil)
        #expect(HerdrLine.AccessLevel(integrationAccess: .readWrite) == nil)
    }

    @Test("Encodes Official Messaging API, Personal Browser Box create, and patch requests with exact snake_case keys")
    func encodesCreateAndPatchRequests() throws {
        let officialCreate = HerdrLine.CreateRequest.messagingApi(
            channelAccessToken: " line_channel_access_token_1234567890 ",
            channelSecret: " line_channel_secret_abcdef ",
            label: "   ",
            channelId: "2000123456",
            webhookUrl: "https://hooks.example.test/line",
            ingestGroups: false
        )
        let officialData = try JSONEncoder().encode(officialCreate)
        let officialJSON = try #require(try JSONSerialization.jsonObject(with: officialData) as? [String: Any])
        #expect(officialJSON["mode"] as? String == "messaging_api")
        #expect(officialJSON["channel_access_token"] as? String == "line_channel_access_token_1234567890")
        #expect(officialJSON["channel_secret"] as? String == "line_channel_secret_abcdef")
        #expect(officialJSON["channel_id"] as? String == "2000123456")
        #expect(officialJSON["webhook_url"] as? String == "https://hooks.example.test/line")
        #expect(officialJSON["ingest_groups"] as? Bool == false)
        #expect(officialJSON["label"] == nil)
        #expect(officialJSON["bridge_url"] == nil)

        let bridgeCreate = HerdrLine.CreateRequest.browserBridge(
            label: "My Personal LINE",
            bridgeUrl: "http://127.0.0.1:8791",
            bridgeToken: "secret-bridge",
            sessionMode: "browser_box",
            sessionToken: "sess-tok-1",
            ingestGroups: true
        )
        let bridgeData = try JSONEncoder().encode(bridgeCreate)
        let bridgeJSON = try #require(try JSONSerialization.jsonObject(with: bridgeData) as? [String: Any])
        #expect(bridgeJSON["mode"] as? String == "browser_bridge")
        #expect(bridgeJSON["label"] as? String == "My Personal LINE")
        #expect(bridgeJSON["bridge_url"] as? String == "http://127.0.0.1:8791")
        #expect(bridgeJSON["bridge_token"] as? String == "secret-bridge")
        #expect(bridgeJSON["session_mode"] as? String == "browser_box")
        #expect(bridgeJSON["session_token"] as? String == "sess-tok-1")
        #expect(bridgeJSON["ingest_groups"] as? Bool == true)
        #expect(bridgeJSON["channel_access_token"] == nil)

        let patch = HerdrLine.PatchRequest(enabled: false, ingestGroups: true)
        let patchData = try JSONEncoder().encode(patch)
        let patchJSON = try #require(try JSONSerialization.jsonObject(with: patchData) as? [String: Any])
        #expect(patchJSON.count == 2)
        #expect(patchJSON["enabled"] as? Bool == false)
        #expect(patchJSON["ingest_groups"] as? Bool == true)
    }

    @Test("Executes create, patch, test, sync, connect, disconnect, grants, chats, messages, drafts, and delete endpoints")
    func clientEndpointRoundTrips() async throws {
        let fixture = MockHTTPProtocol.serve { request in
            let sampleAccount: [String: Any] = [
                "id": "ln_1",
                "mode": "browser_bridge",
                "label": "Personal LINE",
                "display_name": "Ops LINE",
                "webhook_path": "/api/integrations/line/accounts/ln_1/webhook",
                "status": "connected",
                "enabled": true,
                "ingest_groups": true,
                "created_ms": 1,
                "updated_ms": 2,
                "chat_count": 2,
                "message_count": 5,
                "bridge_url": "http://127.0.0.1:8791",
                "session_mode": "browser_box",
                "bridge_has_session": true,
                "grants": [
                    [
                        "bot_name": "Jarvis",
                        "access": "read_send",
                        "allow_groups": true,
                        "chat_allowlist": ["Cgroup001"],
                        "updated_ms": 2,
                    ],
                ],
                "pending_drafts": [],
            ]
            let sampleDraft: [String: Any] = [
                "id": "d_1",
                "account_id": "ln_1",
                "bot_name": "Jarvis",
                "chat_id": "Uuser001",
                "recipient_name": "Alice",
                "body": "Hello via LINE!",
                "status": "sent",
                "created_ms": 1,
                "updated_ms": 2,
            ]
            let path = request.url?.path ?? ""
            let method = request.httpMethod ?? "GET"
            let bodyJSON = request.bodyData.flatMap { try? JSONSerialization.jsonObject(with: $0) as? [String: Any] } ?? [:]

            switch (method, path) {
            case ("POST", "/api/integrations/line/accounts"):
                #expect(bodyJSON["mode"] as? String == "messaging_api")
                #expect(bodyJSON["channel_access_token"] as? String == "token_1234567890abcdef")
                #expect(bodyJSON["channel_secret"] as? String == "secret_1234567890abcdef")
                return (201, sampleAccount)
            case ("PATCH", "/api/integrations/line/accounts/ln_1"):
                #expect(bodyJSON["label"] as? String == "Renamed LINE")
                var updated = sampleAccount
                updated["label"] = "Renamed LINE"
                return (200, updated)
            case ("POST", "/api/integrations/line/accounts/ln_1/test"):
                return (200, [
                    "ok": true,
                    "mode": "messaging_api",
                    "bot_user_id": "Ubot777",
                    "basic_id": "@ops_line",
                    "display_name": "Ops LINE",
                    "status": "connected",
                ])
            case ("POST", "/api/integrations/line/accounts/ln_1/sync"):
                return (200, [
                    "ok": true,
                    "account_id": "ln_1",
                    "synced_messages": 4,
                    "triggered_events": 2,
                ])
            case ("POST", "/api/integrations/line/accounts/ln_1/disconnect"):
                var disconnected = sampleAccount
                disconnected["status"] = "disconnected"
                disconnected["enabled"] = false
                return (200, disconnected)
            case ("POST", "/api/integrations/line/accounts/ln_1/connect"):
                return (200, sampleAccount)
            case ("GET", "/api/integrations/line/accounts/ln_1/grants"):
                return (200, [
                    "account_id": "ln_1",
                    "grants": sampleAccount["grants"]!,
                ])
            case ("PUT", "/api/integrations/line/accounts/ln_1/grants"):
                let grants = bodyJSON["grants"] as? [[String: Any]] ?? []
                #expect(grants.count == 1)
                if grants[0]["access"] as? String == "none" {
                    var cleared = sampleAccount
                    cleared["grants"] = []
                    return (200, cleared)
                }
                #expect(grants[0]["bot_name"] as? String == "Jarvis")
                #expect(grants[0]["access"] as? String == "read_send")
                #expect(grants[0]["allow_groups"] as? Bool == true)
                #expect(grants[0]["chat_allowlist"] as? [String] == ["Cgroup001"])
                return (200, sampleAccount)
            case ("GET", "/api/integrations/line/accounts/ln_1/chats"):
                #expect(request.url?.query == "limit=10")
                return (200, [
                    "account_id": "ln_1",
                    "chats": [
                        [
                            "chat_id": "Cgroup001",
                            "chat_type": "group",
                            "title": "Ops Room",
                            "is_group": true,
                            "last_message_ms": 1700000010000,
                            "unread_count": 2,
                        ],
                    ],
                ])
            case ("GET", "/api/integrations/line/accounts/ln_1/messages"):
                #expect(request.url?.query == "chat_id=Cgroup001&limit=15")
                return (200, [
                    "account_id": "ln_1",
                    "chat_id": "Cgroup001",
                    "messages": [
                        [
                            "id": "m_1",
                            "sender_id": "Ualice",
                            "sender_name": "Alice",
                            "from_me": false,
                            "body": "Status check?",
                            "media_type": NSNull(),
                            "reply_to_message_id": NSNull(),
                            "timestamp_ms": 1700000010000,
                        ],
                    ],
                ])
            case ("GET", "/api/integrations/line/drafts"):
                #expect(request.url?.query == "account_id=ln_1")
                return (200, ["drafts": [sampleDraft]])
            case ("POST", "/api/integrations/line/drafts/d_1/approve"):
                return (200, sampleDraft)
            case ("POST", "/api/integrations/line/drafts/d_1/reject"):
                #expect(bodyJSON["reason"] as? String == "No longer needed")
                #expect(bodyJSON["dismiss_approved"] as? Bool == true)
                var rejected = sampleDraft
                rejected["status"] = "rejected"
                return (200, rejected)
            case ("DELETE", "/api/integrations/line/accounts/ln_1"):
                return (200, ["id": "ln_1", "deleted": true])
            default:
                return (404, ["error": "Unexpected \(method) \(path)"])
            }
        }

        let client = HerdrClient(baseURL: URL(string: "https://\(fixture.host)")!, token: "fixture", session: fixture.session)

        let created = try await client.lineCreateAccount(
            .messagingApi(
                channelAccessToken: "token_1234567890abcdef",
                channelSecret: "secret_1234567890abcdef",
                label: "Ops LINE"
            )
        )
        #expect(created.id == "ln_1")

        let patched = try await client.lineUpdateAccount(accountId: "ln_1", .init(label: "Renamed LINE"))
        #expect(patched.label == "Renamed LINE")

        let tested = try await client.lineTestAccount(accountId: "ln_1")
        #expect(tested.ok)
        #expect(tested.botUserId == "Ubot777")
        #expect(tested.summaryMessage == "Connected as Ops LINE (@ops_line)")

        let synced = try await client.lineSyncAccount(accountId: "ln_1")
        #expect(synced.ok)
        #expect(synced.accountId == "ln_1")
        #expect(synced.syncedMessages == 4)
        #expect(synced.triggeredEvents == 2)
        #expect(synced.summaryMessage == "Synced 4 messages")

        let disconnected = try await client.lineDisconnect(accountId: "ln_1")
        #expect(disconnected.isDisconnected)

        let reconnected = try await client.lineConnect(accountId: "ln_1")
        #expect(reconnected.isConnected)

        let grantsResp = try await client.lineGrants(accountId: "ln_1")
        #expect(grantsResp.accountId == "ln_1")
        #expect(grantsResp.grants.first?.access == .readSend)

        let updatedGrantAcct = try await client.lineSetGrant(
            accountId: "ln_1",
            botName: "Jarvis",
            access: .readSend,
            allowGroups: true,
            chatAllowlist: ["Cgroup001"]
        )
        #expect(updatedGrantAcct.grant(for: "Jarvis").access == .readSend)

        let deletedGrantAcct = try await client.lineDeleteGrant(accountId: "ln_1", botName: "Jarvis")
        #expect(deletedGrantAcct.grant(for: "Jarvis").access == .none)

        let chats = try await client.lineChats(accountId: "ln_1", limit: 10)
        #expect(chats.accountId == "ln_1")
        #expect(chats.chats.count == 1)
        #expect(chats.chats[0].title == "Ops Room")
        #expect(chats.chats[0].isGroup)

        let messages = try await client.lineMessages(accountId: "ln_1", chatId: "Cgroup001", limit: 15)
        #expect(messages.chatId == "Cgroup001")
        #expect(messages.messages.count == 1)
        #expect(messages.messages[0].body == "Status check?")

        let drafts = try await client.lineDrafts(accountId: "ln_1")
        #expect(drafts.drafts.count == 1)

        let approved = try await client.lineApproveDraft(draftId: "d_1")
        #expect(approved.status == "sent")

        let rejected = try await client.lineRejectDraft(draftId: "d_1", reason: "No longer needed", dismissApproved: true)
        #expect(rejected.status == "rejected")

        let deleted = try await client.lineDeleteAccount(accountId: "ln_1")
        #expect(deleted == HerdrLine.DeleteResult(id: "ln_1", deleted: true))
    }

    @Test("Rejects unsafe LINE account, draft, or chat IDs before issuing requests")
    func validatesIds() {
        #expect(throws: Error.self) { _ = try HerdrLine.validatedId("") }
        #expect(throws: Error.self) { _ = try HerdrLine.validatedId("../evil") }
        #expect(throws: Error.self) { _ = try HerdrLine.validatedId("id with space") }
        #expect((try? HerdrLine.validatedId("ln_acct-123")) == "ln_acct-123")

        #expect(throws: Error.self) { _ = try HerdrLine.validatedChatId("") }
        #expect(throws: Error.self) { _ = try HerdrLine.validatedChatId(" Cgroup ") }
        #expect(throws: Error.self) { _ = try HerdrLine.validatedChatId("bad/chat") }
        #expect((try? HerdrLine.validatedChatId("Cgroup_01:main")) == "Cgroup_01:main")
    }

    @Test("Renders CoreImage QR code for Browser Box pairing payload and rejects empty payload")
    func rendersQrImage() {
        #if canImport(AppKit) && canImport(CoreImage)
        let image = HerdrLine.qrImage(from: "https://line.me/R/au/q/EXAMPLE", scale: 8)
        #expect(image != nil)
        #expect((image?.size.width ?? 0) > 40)
        #expect(HerdrLine.qrImage(from: "  \n ") == nil)
        #endif
    }

    @Test("OutboundDraft.canDismiss requires approved status AND non-empty error")
    func outboundDraftCanDismissRequiresApprovedAndError() {
        func makeDraft(status: String, error: String?) -> HerdrLine.OutboundDraft {
            HerdrLine.OutboundDraft(
                id: "d1",
                accountId: "ln_1",
                botName: "Jarvis",
                chatId: "U123456",
                recipientName: "Alice",
                body: "Hello",
                replyTo: nil,
                status: status,
                cardId: nil,
                providerMsgId: nil,
                decidedBy: "operator",
                sentMs: nil,
                error: error,
                createdMs: 1_700_000_000_000,
                updatedMs: 1_700_000_000_000
            )
        }

        let inFlight = makeDraft(status: "approved", error: nil)
        #expect(!inFlight.canApprove)
        #expect(!inFlight.canDismiss)

        let whitespaceErr = makeDraft(status: "approved", error: "   \n ")
        #expect(!whitespaceErr.canDismiss)

        let unconfirmed = makeDraft(
            status: "approved",
            error: "Delivery unconfirmed. Check LINE before resending."
        )
        #expect(!unconfirmed.canApprove)
        #expect(unconfirmed.canDismiss)

        let pending = makeDraft(status: "pending", error: "prior note")
        #expect(pending.canApprove)
        #expect(!pending.canDismiss)
    }
}
