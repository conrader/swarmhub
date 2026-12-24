import Foundation
import Testing
@testable import AgentApp

@Suite("Facebook Messenger Integration Models & Client")
struct HerdrMessengerTests {
    @Test("Decodes AccountsResponse with connected, needs_login, and needs_pin accounts, grants, and drafts")
    func decodesAccountsResponse() throws {
        let json = """
        {
          "accounts": [
            {
              "id": "fb_personal_1",
              "mode": "browser_bridge",
              "label": "Messenger Personal",
              "account_handle": "alex.example",
              "display_name": "Konrad S",
              "page_id": null,
              "browser_bot_id": "11111111-2222-3333-4444-555555555555",
              "bridge_url": null,
              "cdp_url": null,
              "poll_interval_secs": 20,
              "status": "connected",
              "needs_take_control": false,
              "status_message": null,
              "enabled": true,
              "ingest_groups": true,
              "has_credentials": true,
              "bridge_ready": true,
              "last_connected_ms": 1700000000000,
              "last_sync_ms": 1700000005000,
              "last_error": null,
              "created_ms": 1700000000000,
              "updated_ms": 1700000010000,
              "chat_count": 5,
              "message_count": 42,
              "grants": [
                {
                  "bot_name": "Jarvis",
                  "access": "read_draft",
                  "allow_groups": true,
                  "chat_allowlist": ["100012345678901"],
                  "updated_ms": 1700000002000
                },
                {
                  "bot_name": "Notifier",
                  "access": "read_only",
                  "allow_groups": false,
                  "chat_allowlist": [],
                  "updated_ms": 1700000003000
                }
              ],
              "pending_drafts": [
                {
                  "id": "fbdraft_1",
                  "account_id": "fb_personal_1",
                  "bot_name": "Jarvis",
                  "chat_id": "100012345678901",
                  "recipient_name": "Alice",
                  "body": "See you at 5pm!",
                  "reply_to": "mid_parent_1",
                  "status": "pending",
                  "card_id": "card_fb_1",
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
              "id": "fb_login_1",
              "mode": "browser_bridge",
              "label": "",
              "account_handle": null,
              "display_name": null,
              "page_id": null,
              "browser_bot_id": null,
              "bridge_url": "http://127.0.0.1:8793",
              "cdp_url": null,
              "poll_interval_secs": 30,
              "status": "needs_login",
              "needs_take_control": true,
              "status_message": "Sign in to Facebook at facebook.com/messages via Take Control.",
              "enabled": true,
              "ingest_groups": false,
              "has_credentials": true,
              "bridge_ready": true,
              "last_connected_ms": null,
              "last_sync_ms": null,
              "last_error": null,
              "created_ms": 1700000001000,
              "updated_ms": 1700000001000,
              "chat_count": 0,
              "message_count": 0,
              "grants": [],
              "pending_drafts": []
            },
            {
              "id": "fb_pin_1",
              "mode": "browser_bridge",
              "label": "Work Messenger",
              "account_handle": null,
              "display_name": "Konrad Work",
              "page_id": null,
              "browser_bot_id": "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee",
              "bridge_url": null,
              "cdp_url": "http://127.0.0.1:9222",
              "poll_interval_secs": 15,
              "status": "needs_pin",
              "needs_take_control": true,
              "status_message": null,
              "enabled": true,
              "ingest_groups": true,
              "has_credentials": true,
              "bridge_ready": true,
              "last_connected_ms": null,
              "last_sync_ms": null,
              "last_error": null,
              "created_ms": 1700000002000,
              "updated_ms": 1700000002000,
              "chat_count": 1,
              "message_count": 1,
              "grants": [],
              "pending_drafts": []
            }
          ],
          "bots": ["Jarvis", "Notifier", "Scout"],
          "bridge_ready": true,
          "bridge_hint": "Assign a Browser Box holder to connect Personal Messenger."
        }
        """

        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase
        let response = try decoder.decode(HerdrMessengerAccountsResponse.self, from: Data(json.utf8))

        #expect(response.bridgeReady)
        #expect(response.bridgeHint == "Assign a Browser Box holder to connect Personal Messenger.")
        #expect(response.bots == ["Jarvis", "Notifier", "Scout"])
        #expect(response.accounts.count == 3)

        let connected = response.accounts[0]
        #expect(connected.isBrowserBridge)
        #expect(connected.canSync)
        #expect(connected.modeBadge == "Personal")
        #expect(connected.resolvedName == "Messenger Personal")
        #expect(connected.handle == "alex.example")
        #expect(connected.isConnected)
        #expect(!connected.requiresTakeControl)
        #expect(connected.statusLabel == "Connected")
        #expect(connected.statsSummary == "5 chats · 42 messages")
        #expect(connected.grant(for: "jarvis").access == .readDraft)
        #expect(connected.grant(for: "JARVIS").allowGroups)
        #expect(connected.grant(for: "Jarvis").chatAllowlist == ["100012345678901"])
        #expect(connected.grant(for: "Notifier").access == .read)
        #expect(connected.grant(for: "Scout").access == .none)

        let draft = try #require(connected.pendingDrafts.first)
        #expect(draft.id == "fbdraft_1")
        #expect(draft.recipientLabel == "100012345678901")
        #expect(draft.replyTo == "mid_parent_1")
        #expect(draft.canApprove)
        #expect(!draft.canDismiss)
        #expect(!draft.isInFlight)

        let needsLogin = response.accounts[1]
        #expect(needsLogin.isNeedsLogin)
        #expect(needsLogin.requiresTakeControl)
        #expect(needsLogin.statusLabel == "Sign in required")
        #expect(needsLogin.resolvedName == "Messenger Personal")
        #expect(needsLogin.takeControlHint == "Sign in to Facebook at facebook.com/messages via Take Control.")

        let needsPin = response.accounts[2]
        #expect(needsPin.isNeedsPin)
        #expect(needsPin.requiresTakeControl)
        #expect(needsPin.statusLabel == "E2EE PIN required")
        #expect(needsPin.takeControlHint.contains("E2EE PIN"))
        #expect(needsPin.statsSummary == "1 chat · 1 message")

        let inFlightJSON = json.replacingOccurrences(of: "\"status\": \"pending\"", with: "\"status\": \"approved\"")
        let inFlight = try decoder.decode(HerdrMessengerAccountsResponse.self, from: Data(inFlightJSON.utf8))
        #expect(inFlight.accounts[0].pendingDrafts[0].isInFlight)
        #expect(!inFlight.accounts[0].pendingDrafts[0].canDismiss)

        let unconfirmedJSON = inFlightJSON.replacingOccurrences(
            of: "\"error\": null",
            with: "\"error\": \"Delivery unconfirmed. Check Messenger before resending.\""
        )
        let unconfirmed = try decoder.decode(HerdrMessengerAccountsResponse.self, from: Data(unconfirmedJSON.utf8))
        #expect(!unconfirmed.accounts[0].pendingDrafts[0].isInFlight)
        #expect(unconfirmed.accounts[0].pendingDrafts[0].canDismiss)
    }

    @Test("Encodes create, patch, and grant payloads with exact snake_case keys and read_draft default")
    func encodesCreatePatchAndGrantPayloads() throws {
        let create = HerdrMessenger.CreateRequest.browserBridge(
            label: "  ",
            browserBotId: "11111111-2222-3333-4444-555555555555",
            bridgeUrl: "http://127.0.0.1:8793",
            cdpUrl: "http://127.0.0.1:9222",
            bridgeToken: "tok_123",
            pollIntervalSecs: 25,
            ingestGroups: false
        )
        let createData = try JSONEncoder().encode(create)
        let createJSON = try #require(try JSONSerialization.jsonObject(with: createData) as? [String: Any])
        #expect(createJSON["mode"] as? String == "browser_bridge")
        #expect(createJSON["label"] as? String == "Messenger Personal")
        #expect(createJSON["browser_bot_id"] as? String == "11111111-2222-3333-4444-555555555555")
        #expect(createJSON["bridge_url"] as? String == "http://127.0.0.1:8793")
        #expect(createJSON["cdp_url"] as? String == "http://127.0.0.1:9222")
        #expect(createJSON["bridge_token"] as? String == "tok_123")
        #expect(createJSON["poll_interval_secs"] as? Int == 25)
        #expect(createJSON["ingest_groups"] as? Bool == false)

        let patch = HerdrMessenger.PatchRequest(
            label: "Updated Messenger",
            browserBotId: "bot-uuid-2",
            enabled: false,
            ingestGroups: true
        )
        let patchData = try JSONEncoder().encode(patch)
        let patchJSON = try #require(try JSONSerialization.jsonObject(with: patchData) as? [String: Any])
        #expect(patchJSON["label"] as? String == "Updated Messenger")
        #expect(patchJSON["browser_bot_id"] as? String == "bot-uuid-2")
        #expect(patchJSON["enabled"] as? Bool == false)
        #expect(patchJSON["ingest_groups"] as? Bool == true)

        let defaultGrant = HerdrMessenger.GrantUpdate(botName: "Jarvis")
        #expect(defaultGrant.access == .readDraft)
        let grantData = try JSONEncoder().encode(defaultGrant)
        let grantJSON = try #require(try JSONSerialization.jsonObject(with: grantData) as? [String: Any])
        #expect(grantJSON["bot_name"] as? String == "Jarvis")
        #expect(grantJSON["access"] as? String == "read_draft")
        #expect(grantJSON["allow_groups"] as? Bool == false)
    }

    @Test("Exercises HerdrClient Messenger REST methods and unified IntegrationProvider hooks")
    func clientAndIntegrationProviderRoundTrip() async throws {
        let fixture = MockHTTPProtocol.serve { request in
            let accountJSON: [String: Any] = [
                "id": "fb_1",
                "mode": "browser_bridge",
                "label": "Messenger Personal",
                "account_handle": "alex.example",
                "display_name": "Konrad",
                "poll_interval_secs": 20,
                "status": "needs_pin",
                "needs_take_control": true,
                "status_message": "Enter E2EE PIN via Take Control.",
                "enabled": true,
                "ingest_groups": true,
                "has_credentials": true,
                "bridge_ready": true,
                "created_ms": 1,
                "updated_ms": 2,
                "chat_count": 2,
                "message_count": 7,
                "grants": [
                    [
                        "bot_name": "Comms",
                        "access": "read_draft",
                        "allow_groups": true,
                        "chat_allowlist": ["10001"],
                        "updated_ms": 2,
                    ],
                ],
                "pending_drafts": [],
            ]
            let draftJSON: [String: Any] = [
                "id": "fbdraft_1",
                "account_id": "fb_1",
                "bot_name": "Comms",
                "chat_id": "10001",
                "recipient_name": "Alice",
                "body": "Hello!",
                "status": "sent",
                "created_ms": 1,
                "updated_ms": 2,
            ]
            let path = request.url?.path ?? ""
            let method = request.httpMethod ?? "GET"
            let body = request.bodyData.flatMap { try? JSONSerialization.jsonObject(with: $0) as? [String: Any] } ?? [:]
            switch (method, path) {
            case ("GET", "/api/integrations/messenger/accounts"):
                return (200, [
                    "accounts": [accountJSON],
                    "bots": ["Comms", "Scout"],
                    "bridge_ready": true,
                    "bridge_hint": "Browser Box ready",
                ])
            case ("POST", "/api/integrations/messenger/accounts"):
                #expect(body["mode"] as? String == "browser_bridge")
                return (201, ["account": accountJSON])
            case ("PATCH", "/api/integrations/messenger/accounts/fb_1"):
                #expect(body["enabled"] as? Bool == false)
                return (200, ["account": accountJSON])
            case ("POST", "/api/integrations/messenger/accounts/fb_1/connect"):
                return (200, [
                    "ok": true,
                    "status": "needs_pin",
                    "needs_take_control": true,
                    "message": "Enter E2EE PIN via Take Control.",
                    "account": accountJSON,
                ])
            case ("POST", "/api/integrations/messenger/accounts/fb_1/status"):
                return (200, ["account": accountJSON])
            case ("POST", "/api/integrations/messenger/accounts/fb_1/sync"):
                return (200, [
                    "ok": true,
                    "synced_chats": 2,
                    "synced_messages": 5,
                    "triggered_events": 1,
                    "account": accountJSON,
                ])
            case ("POST", "/api/integrations/messenger/accounts/fb_1/disconnect"):
                return (200, ["ok": true, "status": "disconnected", "account": accountJSON])
            case ("DELETE", "/api/integrations/messenger/accounts/fb_1"):
                return (200, ["ok": true, "deleted_id": "fb_1"])
            case ("PUT", "/api/integrations/messenger/accounts/fb_1/grants"):
                let grants = body["grants"] as? [[String: Any]] ?? []
                #expect(grants.count == 1)
                #expect(grants[0]["bot_name"] as? String == "Comms")
                #expect(grants[0]["access"] as? String == "read_draft")
                return (200, ["grants": grants])
            case ("POST", "/api/integrations/messenger/drafts/fbdraft_1/approve"),
                 ("POST", "/api/integrations/messenger/drafts/fbdraft_1/reject"),
                 ("POST", "/api/integrations/messenger/drafts/fbdraft_1/dismiss"):
                return (200, ["draft": draftJSON])
            default:
                return (404, [:])
            }
        }

        let client = HerdrClient(baseURL: URL(string: "https://\(fixture.host)")!, token: "fixture", session: fixture.session)

        let listing = try await client.integrationAccounts(.messenger)
        #expect(listing.ready)
        #expect(listing.messengerBridgeReady)
        let acct = try #require(listing.accounts.first)
        #expect(!acct.isConnected)
        #expect(acct.connectionIssue == "Enter E2EE PIN via Take Control.")
        #expect(IntegrationCardStatus(accounts: listing.accounts, loadIssue: nil) == .needsAttention)
        #expect(IntegrationsHubView.disconnectDialogTitle(for: acct) == "Remove Messenger account?")
        #expect(IntegrationsHubView.messengerAttentionPollKey(for: listing.accounts) == ["fb_1:needs_pin:true"])
        #expect(IntegrationProvider.messenger.accessChoices(for: acct, current: .none) == [.none, .read, .readDraft, .readSend, .sendOnly])
        #expect(IntegrationAccess.readDraft.title(for: .messenger) == "Read & Draft")

        _ = try await client.messengerCreateAccount(.browserBridge())
        try await client.setIntegrationEnabled(.messenger, id: "fb_1", enabled: false)
        let connectRes = try await client.messengerConnect(accountId: "fb_1")
        #expect(connectRes.ok && connectRes.needsTakeControl)
        let statusMsg = try await client.testIntegration(.messenger, id: "fb_1")
        #expect(statusMsg == "Enter E2EE PIN via Take Control.")
        let syncRes = try await client.messengerSyncAccount(accountId: "fb_1")
        #expect(syncRes.summaryMessage == "Synced 2 chats · 5 messages")
        try await client.setIntegrationGrant(.messenger, id: "fb_1", bot: "Comms", access: .readDraft, allowGroups: true, chatAllowlist: ["10001"])
        try await client.disconnectIntegration(.messenger, id: "fb_1")
        let deleted = try await client.messengerDeleteAccount(accountId: "fb_1")
        #expect(deleted.ok && deleted.deletedId == "fb_1")

        let approved = try await client.decideMessengerDraft("fbdraft_1", action: .approve).decision.get()
        #expect(approved.id == "fbdraft_1")
        _ = try await client.decideMessengerDraft("fbdraft_1", action: .reject).decision.get()
        _ = try await client.decideMessengerDraft("fbdraft_1", action: .dismiss).decision.get()
    }
}
