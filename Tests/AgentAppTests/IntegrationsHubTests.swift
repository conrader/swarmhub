import Foundation
import Testing
@testable import AgentApp

struct IntegrationsHubTests {
    @Test func failedRefreshTakesPrecedenceOverCachedConnectedAccounts() {
        let accounts = [account("cached")]
        #expect(IntegrationCardStatus(accounts: accounts, loadIssue: nil) == .connected)
        #expect(IntegrationCardStatus(accounts: accounts, loadIssue: "Refresh failed") == .loadIssue("Refresh failed"))
    }

    @Test func gmailPreservesDraftGrantsAndSendCapability() async throws {
        let fixture = MockHTTPProtocol.serve { _ in
            var sendAccount = Self.googleAccount(id: "send-enabled", lastError: "")
            sendAccount["can_send"] = true
            sendAccount["scopes"] = "read_send"
            sendAccount["grants"] = [
                ["bot_name": "Chief", "access": "read_draft"],
                ["bot_name": "Scout", "access": "read"],
                ["bot_name": "Watcher", "access": "none"],
            ]
            let readOnlyAccount = Self.googleAccount(id: "read-only", lastError: "")
            return (200, Self.integrationResponse(accounts: [sendAccount, readOnlyAccount]))
        }
        let client = HerdrClient(baseURL: URL(string: "https://\(fixture.host)")!, token: "fixture", session: fixture.session)
        let listing = try await client.integrationAccounts(.gmail)
        let sendAccount = try #require(listing.accounts.first { $0.id == "send-enabled" })
        #expect(sendAccount.elevatedAccess)
        #expect(sendAccount.scopeBadge == "Read & Send")
        #expect(sendAccount.access(for: "Chief") == .readDraft)
        #expect(sendAccount.access(for: "Scout") == .read)
        #expect(sendAccount.access(for: "Watcher") == .none)

        let readOnlyAccount = try #require(listing.accounts.first { $0.id == "read-only" })
        #expect(!readOnlyAccount.elevatedAccess)
        #expect(readOnlyAccount.scopeBadge == "Read-only")

        #expect(IntegrationProvider.gmail.elevatedAccess == .readDraft)
        #expect(IntegrationAccess.none.title(for: .gmail) == "Off")
        #expect(IntegrationAccess.read.title(for: .gmail) == "Read & Search")
        #expect(IntegrationAccess.readDraft.title(for: .gmail) == "Read & Draft")
        #expect(IntegrationAccess.read.title(for: .drive) == "Read")
    }

    @Test(arguments: [IntegrationProvider.gmail, .drive, .calendar])
    func googleListingsPreserveAccountErrors(_ provider: IntegrationProvider) async throws {
        let fixture = MockHTTPProtocol.serve { _ in
            var accounts = [
                Self.googleAccount(id: "healthy", lastError: ""),
                Self.googleAccount(id: "expired", lastError: "Authorization expired"),
            ]
            if provider != .gmail {
                for index in accounts.indices { accounts[index]["grants"] = [String: String]() }
            }
            return (200, Self.integrationResponse(accounts: accounts))
        }
        let client = HerdrClient(baseURL: URL(string: "https://\(fixture.host)")!, token: "fixture", session: fixture.session)
        let listing = try await client.integrationAccounts(provider)
        let expired = try #require(listing.accounts.first { $0.id == "expired" })
        #expect(expired.lastError == "Authorization expired")
        #expect(expired.connectionIssue == "Authorization expired")
        #expect(!expired.isConnected)
        #expect(listing.connectedAccounts.map(\.id) == ["healthy"])
        #expect(IntegrationCardStatus(accounts: listing.accounts, loadIssue: nil) == .needsAttention)
    }

    @Test(arguments: [false, true])
    func sidebarRefreshClearsBadgeOnlyAfterAllProvidersSucceed(_ failOneProvider: Bool) async {
        let fixture = MockHTTPProtocol.serve { request in
            if failOneProvider && request.url?.path == "/api/integrations/gmail/accounts" {
                return (0, URLError(.networkConnectionLost))
            }
            return (200, Self.integrationResponse(accounts: []))
        }
        let client = HerdrClient(baseURL: URL(string: "https://\(fixture.host)")!, token: "fixture", session: fixture.session)
        let connected = await client.integrationConnectionStatus()
        #expect(connected == (failOneProvider ? nil : false))
        #expect(MockHTTPProtocol.recorded(fixture.host).count == IntegrationProvider.allCases.count)
    }

    @Test func upgradeRequiresSelectedAccountWithElevatedAccess() {
        let goal = IntegrationOAuthGoal.elevatedAccess(accountID: "selected")
        #expect(!goal.isComplete(in: [account("other", elevated: true), account("selected", updated: 2)]))
        #expect(goal.isComplete(in: [account("selected", elevated: true)]))
    }

    @Test func connectAnotherRequiresAnAccountOutsideTheBaseline() {
        let goal = IntegrationOAuthGoal.newAccount(existingIDs: ["known"])
        #expect(!goal.isComplete(in: [account("known", elevated: true, updated: 2)]))
        #expect(goal.isComplete(in: [account("known"), account("new")]))
    }

    @Test(arguments: ["", " \n ", "Test Recipient"])
    func draftRecipientAlwaysShowsChatID(_ name: String) {
        let draft = HerdrWhatsApp.OutboundDraft(
            id: "draft", accountId: "account", botName: "Fixture", chatJid: "fixture@s.whatsapp.net",
            recipientName: name, body: "Fixture reply", status: "pending", cardId: nil, providerMsgId: nil,
            error: nil, createdMs: 1, updatedMs: 1
        )
        #expect(draft.recipientLabel == draft.chatJid)
    }

    @Test func whatsappConnectSkipsRetiredAccountsEvenWhenCleanupFailed() async throws {
        let fixture = MockHTTPProtocol.serve { _ in
            let retired: [String: Any] = [
                "id": "retired", "label": "Fixture", "status": "logged_out", "enabled": false,
                "last_error": "Credential cleanup failed", "ingest_groups": false, "self_chat_drafts": false,
                "created_ms": 1, "updated_ms": 2, "chat_count": 1, "message_count": 3,
                "grants": [], "pending_drafts": [],
            ]
            var paused = retired
            paused["id"] = "paused"
            paused["status"] = "disconnected"
            paused["jid"] = "111@s.whatsapp.net"
            paused["last_error"] = nil
            return (200, ["accounts": [retired, paused], "bots": [], "bridge_ready": true, "bridge_dir": "/fixture"])
        }
        let client = HerdrClient(baseURL: URL(string: "https://\(fixture.host)")!, token: "fixture", session: fixture.session)
        var listing = try await client.integrationAccounts(.whatsapp)
        #expect(listing.resumableWhatsAppAccount?.id == "paused")
        listing.accounts.removeAll { $0.id == "paused" }
        #expect(listing.accounts.first?.whatsapp?.lastError == "Credential cleanup failed")
        #expect(listing.resumableWhatsAppAccount == nil)
    }

    @Test func whatsappDisconnectKeepsLogoutExplicit() async throws {
        let fixture = MockHTTPProtocol.serve { _ in
            (200, [
                "id": "fixture", "label": "Fixture", "status": "disconnected", "enabled": false,
                "ingest_groups": false, "self_chat_drafts": false, "created_ms": 1, "updated_ms": 2,
                "chat_count": 0, "message_count": 0, "grants": [], "pending_drafts": [],
            ])
        }
        let client = HerdrClient(baseURL: URL(string: "https://\(fixture.host)")!, token: "fixture", session: fixture.session)
        try await client.disconnectIntegration(.whatsapp, id: "fixture")
        _ = try await client.whatsappLogout(accountId: "fixture")
        #expect(MockHTTPProtocol.recorded(fixture.host).compactMap { $0.url?.path } == [
            "/api/integrations/whatsapp/accounts/fixture/disconnect",
            "/api/integrations/whatsapp/accounts/fixture/logout",
        ])
    }

    @Test(arguments: HerdrWhatsApp.DraftAction.allCases)
    func draftDecisionReadsPendingListEvenWhenThePostResponseIsLost(_ action: HerdrWhatsApp.DraftAction) async throws {
        let fixture = MockHTTPProtocol.serve { request in
            if request.httpMethod == "POST" { return (0, URLError(.networkConnectionLost)) }
            return (200, ["accounts": [], "bots": [], "bridge_ready": true, "bridge_dir": "/fixture"])
        }
        let client = HerdrClient(baseURL: URL(string: "https://\(fixture.host)")!, token: "fixture", session: fixture.session)
        let result = await client.decideIntegrationDraft("draft", action: action)
        if case .success = result.decision { Issue.record("Expected a lost response") }
        let listing = try result.listing.get()
        #expect(listing.accounts.isEmpty)

        let operation = action == .approve ? "approve" : "reject"
        let requests = MockHTTPProtocol.recorded(fixture.host)
        #expect(requests.compactMap(\.httpMethod) == ["POST", "GET"])
        #expect(requests.compactMap { $0.url?.path } == [
            "/api/integrations/whatsapp/drafts/draft/\(operation)",
            "/api/integrations/whatsapp/accounts",
        ])
    }

    @Test func draftActionsStayBlockedUntilReconciledAndCompletedDraftsStayHidden() {
        var decisions = IntegrationDraftDecisions()
        #expect(decisions.canDecide("uncertain"))
        decisions.recordResult(for: "uncertain", succeeded: false)
        decisions.recordResult(for: "completed", succeeded: true)
        #expect(!decisions.canDecide("uncertain"))
        #expect(!decisions.isCompleted("uncertain"))
        #expect(!decisions.canDecide("completed"))

        decisions.reconcile()
        #expect(decisions.canDecide("uncertain"))
        #expect(!decisions.canDecide("completed"))
        #expect(decisions.isCompleted("completed"))
    }

    @Test func defaultsEditorsNormalizeInputAndAllowClearingDriveFolder() {
        #expect(IntegrationDefaults(calendarID: " primary ", timezone: " Europe/Warsaw\n")
                == .calendar(id: "primary", timezone: "Europe/Warsaw"))
        #expect(IntegrationDefaults(calendarID: "  ", timezone: "UTC") == nil)
        #expect(IntegrationDefaults(calendarID: "primary", timezone: " ") == nil)
        #expect(IntegrationDefaults(driveFolderID: " folder-id ") == .drive(folderID: "folder-id"))
        #expect(IntegrationDefaults(driveFolderID: " \n ") == .drive(folderID: nil))
    }

    @Test func accountSettingChangesPatchOnlyTheirOwnFields() async throws {
        let fixture = MockHTTPProtocol.serve { request in
            let data = request.bodyData ?? Data()
            let body = (try? JSONSerialization.jsonObject(with: data)) as? [String: Any] ?? [:]
            guard request.httpMethod == "PATCH" else { return (400, [:]) }
            switch request.url?.path {
            case "/api/integrations/whatsapp/accounts/fixture":
                let key = body.keys.first
                guard body.count == 1, key == "ingest_groups" || key == "self_chat_drafts",
                      let key, body[key] as? Bool == false else { return (400, [:]) }
                return (200, [
                    "id": "fixture", "label": "Fixture", "status": "connected", "enabled": true,
                    "ingest_groups": key != "ingest_groups", "self_chat_drafts": key != "self_chat_drafts",
                    "created_ms": 1, "updated_ms": 2, "chat_count": 0, "message_count": 0,
                    "grants": [], "pending_drafts": [],
                ])
            case "/api/integrations/gcal/accounts/fixture":
                guard body as? [String: String] == ["default_calendar_id": "primary", "timezone": "UTC"] else {
                    return (400, [:])
                }
                return (200, [
                    "id": "fixture", "email": "fixture@example.test", "label": "", "scopes": "readonly",
                    "default_calendar_id": "primary", "timezone": "UTC", "enabled": true,
                    "created_ms": 1, "updated_ms": 2, "grants": [:],
                ])
            case "/api/integrations/gdrive/accounts/fixture":
                guard body.count == 1, body["root_folder_id"] is NSNull else { return (400, [:]) }
                return (200, [
                    "id": "fixture", "email": "fixture@example.test", "label": "", "scopes": "readonly",
                    "root_folder_id": NSNull(), "enabled": true, "created_ms": 1, "updated_ms": 2, "grants": [:],
                ])
            default:
                return (404, [:])
            }
        }
        let client = HerdrClient(baseURL: URL(string: "https://\(fixture.host)")!, token: "fixture", session: fixture.session)
        let groups = try await client.whatsappUpdateAccount(accountId: "fixture", ingestGroups: false)
        #expect(!groups.ingestGroups && groups.selfChatDrafts)
        let previews = try await client.whatsappUpdateAccount(accountId: "fixture", selfChatDrafts: false)
        #expect(previews.ingestGroups && !previews.selfChatDrafts)
        try await client.setIntegrationDefaults(.calendar(id: "primary", timezone: "UTC"), id: "fixture")
        try await client.setIntegrationDefaults(.drive(folderID: nil), id: "fixture")
    }

    static func integrationResponse(accounts: [[String: Any]]) -> [String: Any] {
        [
            "accounts": accounts, "bots": [], "oauth_configured": true, "vault_configured": true,
            "oauth_vault_key": "fixture", "redirect_uri": "https://example.test/oauth",
            "bridge_ready": true, "bridge_dir": "/fixture",
        ]
    }

    static func googleAccount(id: String, lastError: String) -> [String: Any] {
        [
            "id": id, "email": "\(id)@example.test", "label": "", "scopes": "readonly",
            "enabled": true, "created_ms": 1, "updated_ms": 2, "last_error": lastError,
            "can_send": false, "grants": [], "default_calendar_id": "primary", "timezone": "UTC",
        ]
    }

    private func account(_ id: String, elevated: Bool = false, updated: Int64 = 1) -> IntegrationAccount {
        IntegrationAccount(id: id, name: "\(id)@example.test", enabled: true, updatedMs: updated,
                           elevatedAccess: elevated, grants: [:])
    }
}
