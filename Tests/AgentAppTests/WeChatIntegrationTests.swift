import Foundation
import Testing
@testable import AgentApp

@Suite("WeChat Integration Models & Client")
struct WeChatIntegrationTests {
    @Test("Decodes accounts response with WeCom, Official Account, and Personal Browser Box accounts, grants, and pending drafts")
    func decodesAccountsResponse() throws {
        let json = """
        {
          "accounts": [
            {
              "id": "wx_wecom_1",
              "mode": "wecom",
              "label": "WeCom Ops",
              "corp_id": "ww1234567890abcdef",
              "agent_id": 1000002,
              "app_id": null,
              "account_handle": "wecom_ops",
              "display_name": "SwarmHub WeCom",
              "webhook_url": "https://hooks.example.test/hooks/wechat/wx_wecom_1",
              "webhook_path": "/api/integrations/wechat/accounts/wx_wecom_1/webhook",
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
                  "chat_allowlist": ["12345678@chatroom", "wxid_user002"],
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
                  "id": "wxdraft_1",
                  "account_id": "wx_wecom_1",
                  "bot_name": "Jarvis",
                  "chat_id": "12345678@chatroom",
                  "recipient_name": "Ops Room",
                  "body": "Deployment completed cleanly.",
                  "reply_to": "msg_parent_1",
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
              "id": "wx_oa_1",
              "mode": "official_account",
              "label": "",
              "corp_id": null,
              "agent_id": null,
              "app_id": "wx1234567890abcdef",
              "account_handle": "gh_swarmhub",
              "display_name": "SwarmHub Official",
              "webhook_url": null,
              "webhook_path": "/api/integrations/wechat/accounts/wx_oa_1/webhook",
              "status": "connected",
              "enabled": true,
              "ingest_groups": false,
              "last_connected_ms": 1700000001000,
              "last_sync_ms": null,
              "last_webhook_ms": null,
              "last_error": null,
              "created_ms": 1700000001000,
              "updated_ms": 1700000001000,
              "chat_count": 2,
              "message_count": 9,
              "qr": null,
              "qr_expires_ms": null,
              "bridge_url": null,
              "session_mode": null,
              "bridge_has_session": false,
              "grants": [],
              "pending_drafts": []
            },
            {
              "id": "wx_personal_1",
              "mode": "browser_bridge",
              "label": "",
              "corp_id": null,
              "agent_id": null,
              "app_id": null,
              "account_handle": null,
              "display_name": "Konrad WeChat",
              "webhook_url": null,
              "webhook_path": "/api/integrations/wechat/accounts/wx_personal_1/webhook",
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
              "qr": "https://login.weixin.qq.com/l/SAMPLETOKEN",
              "qr_expires_ms": 1700000066000,
              "bridge_url": "http://127.0.0.1:8792",
              "session_mode": "browser_box",
              "bridge_has_session": true,
              "grants": [],
              "pending_drafts": []
            }
          ],
          "bots": ["Jarvis", "Notifier", "Scout"],
          "vault_configured": true,
          "wecom_ready": true,
          "official_account_ready": true,
          "bridge_ready": false,
          "bridge_hint": "Set SWARMHUB_WECHAT_BRIDGE_URL to enable personal WeChat accounts."
        }
        """

        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase
        let response = try decoder.decode(HerdrWeChat.AccountsResponse.self, from: Data(json.utf8))

        #expect(response.vaultConfigured)
        #expect(response.wecomReady)
        #expect(response.officialAccountReady)
        #expect(!response.bridgeReady)
        #expect(response.bridgeHint?.contains("SWARMHUB_WECHAT_BRIDGE_URL") == true)
        #expect(response.bots == ["Jarvis", "Notifier", "Scout"])
        #expect(response.accounts.count == 3)

        let wecom = response.accounts[0]
        #expect(wecom.isWecom)
        #expect(wecom.usesWebhook)
        #expect(!wecom.isBrowserBridge)
        #expect(!wecom.canSync)
        #expect(wecom.modeBadge == "WeCom")
        #expect(wecom.handle == "wecom_ops")
        #expect(wecom.resolvedName == "WeCom Ops")
        #expect(wecom.webhookPath == "/api/integrations/wechat/accounts/wx_wecom_1/webhook")
        #expect(wecom.isConnected)
        #expect(wecom.statusLabel == "Connected")
        #expect(wecom.statsSummary == "4 chats · 23 messages")
        #expect(wecom.grant(for: "jarvis").access == .readDraft)
        #expect(wecom.grant(for: "JARVIS").allowGroups)
        #expect(wecom.grant(for: "Jarvis").chatAllowlist == ["12345678@chatroom", "wxid_user002"])
        #expect(wecom.grant(for: "Notifier").access == .sendOnly)
        #expect(wecom.grant(for: "Scout").access == .none)

        #expect(wecom.pendingDrafts.count == 1)
        let draft = wecom.pendingDrafts[0]
        #expect(draft.recipientLabel == "12345678@chatroom")
        #expect(draft.replyTo == "msg_parent_1")
        #expect(draft.canApprove)
        #expect(!draft.canDismiss)

        let oa = response.accounts[1]
        #expect(oa.isOfficialAccount)
        #expect(oa.usesWebhook)
        #expect(!oa.canSync)
        #expect(oa.modeBadge == "Official")
        #expect(oa.resolvedName == "SwarmHub Official")
        #expect(oa.handle == "gh_swarmhub")

        let personal = response.accounts[2]
        #expect(personal.isBrowserBridge)
        #expect(!personal.usesWebhook)
        #expect(personal.canSync)
        #expect(personal.modeBadge == "Personal")
        #expect(personal.resolvedName == "Konrad WeChat")
        #expect(personal.isPairing)
        #expect(personal.statusLabel == "Pairing")
        #expect(personal.statsSummary == "1 chat · 1 message")
        #expect(personal.bridgeUrl == "http://127.0.0.1:8792")
        #expect(personal.sessionMode == "browser_box")
        #expect(personal.bridgeHasSession)
        #expect(personal.qr == "https://login.weixin.qq.com/l/SAMPLETOKEN")

        let inFlightJSON = json.replacingOccurrences(of: "\"status\": \"pending\"", with: "\"status\": \"approved\"")
        let inFlight = try decoder.decode(HerdrWeChat.AccountsResponse.self, from: Data(inFlightJSON.utf8))
        #expect(!inFlight.accounts[0].pendingDrafts[0].canApprove)
        #expect(!inFlight.accounts[0].pendingDrafts[0].canDismiss)

        let unconfirmedJSON = inFlightJSON.replacingOccurrences(
            of: "\"error\": null",
            with: "\"error\": \"Delivery unconfirmed. Check WeChat before resending.\""
        )
        let unconfirmed = try decoder.decode(HerdrWeChat.AccountsResponse.self, from: Data(unconfirmedJSON.utf8))
        #expect(!unconfirmed.accounts[0].pendingDrafts[0].canApprove)
        #expect(unconfirmed.accounts[0].pendingDrafts[0].canDismiss)
    }

    @Test("Encodes and decodes all five WeChat access levels and maps cleanly to IntegrationAccess")
    func accessLevelCodecAndBridging() throws {
        let cases: [(HerdrWeChat.AccessLevel, String, String, IntegrationAccess)] = [
            (.none, "none", "Off", .none),
            (.read, "read", "Read only", .read),
            (.readDraft, "read_draft", "Read & Draft", .readDraft),
            (.readSend, "read_send", "Read & Send", .readSend),
            (.sendOnly, "send_only", "Send only", .sendOnly),
        ]

        for (level, raw, title, unified) in cases {
            let encoded = try JSONEncoder().encode(level)
            #expect(String(decoding: encoded, as: UTF8.self) == "\"\(raw)\"")
            let decoded = try JSONDecoder().decode(HerdrWeChat.AccessLevel.self, from: encoded)
            #expect(decoded == level)
            #expect(level.title == title)
            #expect(level.integrationAccess == unified)
            #expect(HerdrWeChat.AccessLevel(integrationAccess: unified) == level)
        }

        let alias = try JSONDecoder().decode(HerdrWeChat.AccessLevel.self, from: Data("\"read_only\"".utf8))
        #expect(alias == .read)
        #expect(HerdrWeChat.AccessLevel(integrationAccess: .draftOnly) == nil)
        #expect(HerdrWeChat.AccessLevel(integrationAccess: .readWrite) == nil)
    }

    @Test("Encodes WeCom, Official Account, Personal Browser Box create, and patch requests with exact snake_case keys")
    func encodesCreateAndPatchRequests() throws {
        let wecomCreate = HerdrWeChat.CreateRequest.wecom(
            corpId: " ww1234567890abcdef ",
            agentId: 1000002,
            corpSecret: " wecom_secret_abcdef ",
            callbackToken: "cb_tok_1",
            encodingAesKey: " jWmYm7qr5nMoAUwZRjGtBxmz3KA1tkAj3ykkR6q2B2C ",
            label: "   ",
            webhookUrl: "https://hooks.example.test/wechat",
            ingestGroups: false
        )
        let wecomData = try JSONEncoder().encode(wecomCreate)
        let wecomJSON = try #require(try JSONSerialization.jsonObject(with: wecomData) as? [String: Any])
        #expect(wecomJSON["mode"] as? String == "wecom")
        #expect(wecomJSON["corp_id"] as? String == "ww1234567890abcdef")
        #expect(wecomJSON["agent_id"] as? Int == 1000002)
        #expect(wecomJSON["corp_secret"] as? String == "wecom_secret_abcdef")
        #expect(wecomJSON["callback_token"] as? String == "cb_tok_1")
        #expect(wecomJSON["encoding_aes_key"] as? String == "jWmYm7qr5nMoAUwZRjGtBxmz3KA1tkAj3ykkR6q2B2C")
        #expect(wecomJSON["webhook_url"] as? String == "https://hooks.example.test/wechat")
        #expect(wecomJSON["ingest_groups"] as? Bool == false)
        #expect(wecomJSON["label"] == nil)
        #expect(wecomJSON["bridge_url"] == nil)

        let oaCreate = HerdrWeChat.CreateRequest.officialAccount(
            appId: " wx1234567890abcdef ",
            appSecret: " oa_secret_123456 ",
            callbackToken: "oa_cb_tok",
            encodingAesKey: "ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789abcdefg",
            label: "Support OA",
            accountHandle: "gh_support",
            displayName: "SwarmHub Support",
            ingestGroups: true
        )
        let oaData = try JSONEncoder().encode(oaCreate)
        let oaJSON = try #require(try JSONSerialization.jsonObject(with: oaData) as? [String: Any])
        #expect(oaJSON["mode"] as? String == "official_account")
        #expect(oaJSON["app_id"] as? String == "wx1234567890abcdef")
        #expect(oaJSON["app_secret"] as? String == "oa_secret_123456")
        #expect(oaJSON["callback_token"] as? String == "oa_cb_tok")
        #expect(oaJSON["encoding_aes_key"] as? String == "ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789abcdefg")
        #expect(oaJSON["account_handle"] as? String == "gh_support")
        #expect(oaJSON["display_name"] as? String == "SwarmHub Support")

        let bridgeCreate = HerdrWeChat.CreateRequest.browserBridge(
            label: "My Personal WeChat",
            bridgeUrl: "http://127.0.0.1:8792",
            bridgeToken: "secret-bridge",
            sessionMode: "browser_box",
            sessionToken: "sess-tok-1",
            ingestGroups: true
        )
        let bridgeData = try JSONEncoder().encode(bridgeCreate)
        let bridgeJSON = try #require(try JSONSerialization.jsonObject(with: bridgeData) as? [String: Any])
        #expect(bridgeJSON["mode"] as? String == "browser_bridge")
        #expect(bridgeJSON["label"] as? String == "My Personal WeChat")
        #expect(bridgeJSON["bridge_url"] as? String == "http://127.0.0.1:8792")
        #expect(bridgeJSON["bridge_token"] as? String == "secret-bridge")
        #expect(bridgeJSON["session_mode"] as? String == "browser_box")
        #expect(bridgeJSON["session_token"] as? String == "sess-tok-1")
        #expect(bridgeJSON["ingest_groups"] as? Bool == true)
        #expect(bridgeJSON["corp_secret"] == nil)

        let patch = HerdrWeChat.PatchRequest(
            enabled: false,
            ingestGroups: true,
            encodingAesKey: "jWmYm7qr5nMoAUwZRjGtBxmz3KA1tkAj3ykkR6q2B2C"
        )
        let patchData = try JSONEncoder().encode(patch)
        let patchJSON = try #require(try JSONSerialization.jsonObject(with: patchData) as? [String: Any])
        #expect(patchJSON.count == 3)
        #expect(patchJSON["enabled"] as? Bool == false)
        #expect(patchJSON["ingest_groups"] as? Bool == true)
        #expect(patchJSON["encoding_aes_key"] as? String == "jWmYm7qr5nMoAUwZRjGtBxmz3KA1tkAj3ykkR6q2B2C")
    }

    @Test("WeChat mode labels clearly mark Personal as Legacy Web WeChat and recommend WeCom")
    func modeLabelsReflectLegacyPersonalAndRecommendedWeCom() {
        #expect(HerdrWeChat.Mode.browserBridge.displayName == "Personal (Legacy Web WeChat)")
        #expect(HerdrWeChat.Mode.browserBridge.pickerTitle == "Personal (Legacy Web WeChat)")
        #expect(HerdrWeChat.Mode.wecom.displayName == "WeCom")
        #expect(HerdrWeChat.Mode.wecom.pickerTitle == "WeCom (Recommended)")
        #expect(HerdrWeChat.Mode.officialAccount.displayName == "Official Account")
    }

    @Test("Executes create, patch, test, sync, connect, disconnect, grants, chats, messages, drafts, and delete endpoints")
    func clientEndpointRoundTrips() async throws {
        let fixture = MockHTTPProtocol.serve { request in
            let sampleAccount: [String: Any] = [
                "id": "wx_1",
                "mode": "browser_bridge",
                "label": "Personal WeChat",
                "display_name": "Ops WeChat",
                "webhook_path": "/api/integrations/wechat/accounts/wx_1/webhook",
                "status": "connected",
                "enabled": true,
                "ingest_groups": true,
                "created_ms": 1,
                "updated_ms": 2,
                "chat_count": 2,
                "message_count": 5,
                "bridge_url": "http://127.0.0.1:8792",
                "session_mode": "browser_box",
                "bridge_has_session": true,
                "grants": [
                    [
                        "bot_name": "Jarvis",
                        "access": "read_send",
                        "allow_groups": true,
                        "chat_allowlist": ["123456@chatroom"],
                        "updated_ms": 2,
                    ],
                ],
                "pending_drafts": [],
            ]
            let sampleDraft: [String: Any] = [
                "id": "d_1",
                "account_id": "wx_1",
                "bot_name": "Jarvis",
                "chat_id": "wxid_user001",
                "recipient_name": "Alice",
                "body": "Hello via WeChat!",
                "status": "sent",
                "created_ms": 1,
                "updated_ms": 2,
            ]
            let path = request.url?.path ?? ""
            let method = request.httpMethod ?? "GET"
            let bodyJSON = request.bodyData.flatMap { try? JSONSerialization.jsonObject(with: $0) as? [String: Any] } ?? [:]

            switch (method, path) {
            case ("POST", "/api/integrations/wechat/accounts"):
                #expect(bodyJSON["mode"] as? String == "wecom")
                #expect(bodyJSON["corp_id"] as? String == "ww1234567890abcdef")
                #expect(bodyJSON["agent_id"] as? Int == 1000002)
                #expect(bodyJSON["corp_secret"] as? String == "secret_1234567890abcdef")
                return (201, sampleAccount)
            case ("PATCH", "/api/integrations/wechat/accounts/wx_1"):
                #expect(bodyJSON["label"] as? String == "Renamed WeChat")
                var updated = sampleAccount
                updated["label"] = "Renamed WeChat"
                return (200, updated)
            case ("POST", "/api/integrations/wechat/accounts/wx_1/test"):
                return (200, [
                    "ok": true,
                    "mode": "browser_bridge",
                    "account_handle": "wxid_ops",
                    "display_name": "Ops WeChat",
                    "status": "connected",
                ])
            case ("POST", "/api/integrations/wechat/accounts/wx_1/sync"):
                return (200, [
                    "ok": true,
                    "account_id": "wx_1",
                    "synced_messages": 4,
                    "triggered_events": 2,
                ])
            case ("POST", "/api/integrations/wechat/accounts/wx_1/disconnect"):
                var disconnected = sampleAccount
                disconnected["status"] = "disconnected"
                disconnected["enabled"] = false
                return (200, disconnected)
            case ("POST", "/api/integrations/wechat/accounts/wx_1/connect"):
                return (200, sampleAccount)
            case ("GET", "/api/integrations/wechat/accounts/wx_1/grants"):
                return (200, [
                    "account_id": "wx_1",
                    "grants": sampleAccount["grants"]!,
                ])
            case ("PUT", "/api/integrations/wechat/accounts/wx_1/grants"):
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
                #expect(grants[0]["chat_allowlist"] as? [String] == ["123456@chatroom"])
                return (200, sampleAccount)
            case ("GET", "/api/integrations/wechat/accounts/wx_1/chats"):
                #expect(request.url?.query == "limit=10")
                return (200, [
                    "account_id": "wx_1",
                    "chats": [
                        [
                            "chat_id": "123456@chatroom",
                            "chat_type": "group",
                            "title": "Ops Room",
                            "is_group": true,
                            "last_message_ms": 1700000010000,
                            "unread_count": 2,
                        ],
                    ],
                ])
            case ("GET", "/api/integrations/wechat/accounts/wx_1/messages"):
                let items = URLComponents(url: request.url!, resolvingAgainstBaseURL: false)?.queryItems ?? []
                #expect(items.first(where: { $0.name == "chat_id" })?.value == "123456@chatroom")
                #expect(items.first(where: { $0.name == "limit" })?.value == "15")
                return (200, [
                    "account_id": "wx_1",
                    "chat_id": "123456@chatroom",
                    "messages": [
                        [
                            "id": "m_1",
                            "sender_id": "wxid_alice",
                            "sender_name": "Alice",
                            "from_me": false,
                            "body": "Status check?",
                            "media_type": NSNull(),
                            "reply_to_message_id": NSNull(),
                            "timestamp_ms": 1700000010000,
                        ],
                    ],
                ])
            case ("GET", "/api/integrations/wechat/drafts"):
                #expect(request.url?.query == "account_id=wx_1")
                return (200, ["drafts": [sampleDraft]])
            case ("POST", "/api/integrations/wechat/drafts/d_1/approve"):
                return (200, sampleDraft)
            case ("POST", "/api/integrations/wechat/drafts/d_1/reject"):
                #expect(bodyJSON["reason"] as? String == "No longer needed")
                #expect(bodyJSON["dismiss_approved"] as? Bool == true)
                var rejected = sampleDraft
                rejected["status"] = "rejected"
                return (200, rejected)
            case ("DELETE", "/api/integrations/wechat/accounts/wx_1"):
                return (200, ["id": "wx_1", "deleted": true])
            default:
                return (404, ["error": "Unexpected \(method) \(path)"])
            }
        }

        let client = HerdrClient(baseURL: URL(string: "https://\(fixture.host)")!, token: "fixture", session: fixture.session)

        let created = try await client.wechatCreateAccount(
            .wecom(
                corpId: "ww1234567890abcdef",
                agentId: 1000002,
                corpSecret: "secret_1234567890abcdef",
                label: "Ops WeChat"
            )
        )
        #expect(created.id == "wx_1")

        let patched = try await client.wechatUpdateAccount(accountId: "wx_1", .init(label: "Renamed WeChat"))
        #expect(patched.label == "Renamed WeChat")

        let tested = try await client.wechatTestAccount(accountId: "wx_1")
        #expect(tested.ok)
        #expect(tested.accountHandle == "wxid_ops")
        #expect(tested.summaryMessage == "Connected as Ops WeChat (wxid_ops)")

        let synced = try await client.wechatSyncAccount(accountId: "wx_1")
        #expect(synced.ok)
        #expect(synced.accountId == "wx_1")
        #expect(synced.syncedMessages == 4)
        #expect(synced.triggeredEvents == 2)
        #expect(synced.summaryMessage == "Synced 4 messages")

        let disconnected = try await client.wechatDisconnect(accountId: "wx_1")
        #expect(disconnected.isDisconnected)

        let reconnected = try await client.wechatConnect(accountId: "wx_1")
        #expect(reconnected.isConnected)

        let grantsResp = try await client.wechatGrants(accountId: "wx_1")
        #expect(grantsResp.accountId == "wx_1")
        #expect(grantsResp.grants.first?.access == .readSend)

        let updatedGrantAcct = try await client.wechatSetGrant(
            accountId: "wx_1",
            botName: "Jarvis",
            access: .readSend,
            allowGroups: true,
            chatAllowlist: ["123456@chatroom"]
        )
        #expect(updatedGrantAcct.grant(for: "Jarvis").access == .readSend)

        let deletedGrantAcct = try await client.wechatDeleteGrant(accountId: "wx_1", botName: "Jarvis")
        #expect(deletedGrantAcct.grant(for: "Jarvis").access == .none)

        let chats = try await client.wechatChats(accountId: "wx_1", limit: 10)
        #expect(chats.accountId == "wx_1")
        #expect(chats.chats.count == 1)
        #expect(chats.chats[0].title == "Ops Room")
        #expect(chats.chats[0].isGroup)

        let messages = try await client.wechatMessages(accountId: "wx_1", chatId: "123456@chatroom", limit: 15)
        #expect(messages.chatId == "123456@chatroom")
        #expect(messages.messages.count == 1)
        #expect(messages.messages[0].body == "Status check?")

        let drafts = try await client.wechatDrafts(accountId: "wx_1")
        #expect(drafts.drafts.count == 1)

        let approved = try await client.wechatApproveDraft(draftId: "d_1")
        #expect(approved.status == "sent")

        let rejected = try await client.wechatRejectDraft(draftId: "d_1", reason: "No longer needed", dismissApproved: true)
        #expect(rejected.status == "rejected")

        let deleted = try await client.wechatDeleteAccount(accountId: "wx_1")
        #expect(deleted == HerdrWeChat.DeleteResult(id: "wx_1", deleted: true))
    }

    @Test("Rejects unsafe WeChat account, draft, or chat IDs before issuing requests")
    func validatesIds() {
        #expect(throws: Error.self) { _ = try HerdrWeChat.validatedId("") }
        #expect(throws: Error.self) { _ = try HerdrWeChat.validatedId("../evil") }
        #expect(throws: Error.self) { _ = try HerdrWeChat.validatedId("id with space") }
        #expect((try? HerdrWeChat.validatedId("wx_acct-123")) == "wx_acct-123")

        #expect(throws: Error.self) { _ = try HerdrWeChat.validatedChatId("") }
        #expect(throws: Error.self) { _ = try HerdrWeChat.validatedChatId(" wxid_1 ") }
        #expect(throws: Error.self) { _ = try HerdrWeChat.validatedChatId("bad/chat") }
        #expect((try? HerdrWeChat.validatedChatId("123456@chatroom")) == "123456@chatroom")
        #expect((try? HerdrWeChat.validatedChatId("wxid_01:main")) == "wxid_01:main")
    }

    @Test("Renders CoreImage QR code for Browser Box pairing payload and rejects empty payload")
    func rendersQrImage() {
        #if canImport(AppKit) && canImport(CoreImage)
        let image = HerdrWeChat.qrImage(from: "https://login.weixin.qq.com/l/EXAMPLE", scale: 8)
        #expect(image != nil)
        #expect((image?.size.width ?? 0) > 40)
        #expect(HerdrWeChat.qrImage(from: "  \n ") == nil)
        #endif
    }

    @Test("OutboundDraft.canDismiss requires approved status AND non-empty error")
    func outboundDraftCanDismissRequiresApprovedAndError() {
        func makeDraft(status: String, error: String?) -> HerdrWeChat.OutboundDraft {
            HerdrWeChat.OutboundDraft(
                id: "d1",
                accountId: "wx_1",
                botName: "Jarvis",
                chatId: "wxid_123456",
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
        #expect(inFlight.isInFlight)
        #expect(!inFlight.canDismiss)

        let inFlightWithMarker = makeDraft(
            status: "approved",
            error: "Delivery in flight; verify WeChat before retrying."
        )
        #expect(!inFlightWithMarker.canApprove)
        #expect(inFlightWithMarker.isInFlight)
        #expect(!inFlightWithMarker.canDismiss)

        let whitespaceErr = makeDraft(status: "approved", error: "   \n ")
        #expect(whitespaceErr.isInFlight)
        #expect(!whitespaceErr.canDismiss)

        let unconfirmed = makeDraft(
            status: "approved",
            error: "Delivery unconfirmed. Check WeChat before resending."
        )
        #expect(!unconfirmed.canApprove)
        #expect(!unconfirmed.isInFlight)
        #expect(unconfirmed.canDismiss)

        let pending = makeDraft(status: "pending", error: "prior note")
        #expect(pending.canApprove)
        #expect(!pending.isInFlight)
        #expect(!pending.canDismiss)
    }

    @Test("WeChat ConnectReadiness enables 1-click Personal connect and collapses custom bridge when built-in bridge is ready")
    func connectReadinessEvaluatesZeroConfigAndFallback() {
        let zeroConfig = HerdrWeChat.ConnectReadiness.evaluate(
            mode: .browserBridge,
            bridgeReady: true,
            bridgeHint: nil
        )
        #expect(zeroConfig.canSubmit)
        #expect(zeroConfig.collapsesAdvancedBridge)
        #expect(!zeroConfig.showsBridgeHint)

        let zeroConfigSaving = HerdrWeChat.ConnectReadiness.evaluate(
            mode: .browserBridge,
            bridgeReady: true,
            bridgeHint: nil,
            saving: true
        )
        #expect(!zeroConfigSaving.canSubmit)

        let fallbackEmpty = HerdrWeChat.ConnectReadiness.evaluate(
            mode: .browserBridge,
            bridgeReady: false,
            bridgeHint: "Configure custom bridge URL",
            bridgeUrl: "  "
        )
        #expect(!fallbackEmpty.canSubmit)
        #expect(!fallbackEmpty.collapsesAdvancedBridge)
        #expect(fallbackEmpty.showsBridgeHint)

        let fallbackCustomUrl = HerdrWeChat.ConnectReadiness.evaluate(
            mode: .browserBridge,
            bridgeReady: false,
            bridgeHint: "Configure custom bridge URL",
            bridgeUrl: "http://127.0.0.1:8792"
        )
        #expect(fallbackCustomUrl.canSubmit)
        #expect(!fallbackCustomUrl.collapsesAdvancedBridge)
        #expect(fallbackCustomUrl.showsBridgeHint)

        let wecomReady = HerdrWeChat.ConnectReadiness.evaluate(
            mode: .wecom,
            bridgeReady: true,
            bridgeHint: nil,
            corpId: "ww123",
            agentIdText: "1000002",
            corpSecret: "secret123"
        )
        #expect(wecomReady.canSubmit)
        #expect(!wecomReady.collapsesAdvancedBridge)
        #expect(!wecomReady.showsBridgeHint)
    }
}
