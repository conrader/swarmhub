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
                ["bot_name": "Exec", "access": "read_send"],
                ["bot_name": "Sender", "access": "send_only"],
                ["bot_name": "Reactor", "access": "draft_only"],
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
        #expect(sendAccount.access(for: "Exec") == .readSend)
        #expect(sendAccount.access(for: "Sender") == .sendOnly)
        #expect(sendAccount.access(for: "Reactor") == .draftOnly)
        #expect(sendAccount.access(for: "Scout") == .read)
        #expect(sendAccount.access(for: "Watcher") == .none)

        let readOnlyAccount = try #require(listing.accounts.first { $0.id == "read-only" })
        #expect(!readOnlyAccount.elevatedAccess)
        #expect(readOnlyAccount.scopeBadge == "Read-only")

        #expect(IntegrationProvider.gmail.elevatedAccess == .readDraft)
        #expect(IntegrationAccess.none.title(for: .gmail) == "Off")
        #expect(IntegrationAccess.read.title(for: .gmail) == "Read")
        #expect(IntegrationAccess.draftOnly.title(for: .gmail) == "Draft only")
        #expect(IntegrationAccess.sendOnly.title(for: .gmail) == "Send only")
        #expect(IntegrationAccess.readDraft.title(for: .gmail) == "Read & Draft")
        #expect(IntegrationAccess.readSend.title(for: .gmail) == "Read & Send")
        #expect(IntegrationAccess.read.title(for: .drive) == "Read")

        #expect(
            IntegrationProvider.gmail.accessChoices(for: sendAccount, current: .none)
                == [.none, .read, .draftOnly, .sendOnly, .readDraft, .readSend]
        )
        #expect(IntegrationProvider.gmail.accessChoices(for: readOnlyAccount, current: .none) == [.none, .read])
        #expect(IntegrationProvider.gmail.accessChoices(for: readOnlyAccount, current: .draftOnly) == [.none, .read, .draftOnly])
        #expect(IntegrationProvider.gmail.accessChoices(for: readOnlyAccount, current: .sendOnly) == [.none, .read, .sendOnly])
    }

    @Test func gmailSixTierCodecAndBulkGrantHelpers() async throws {
        for (tier, raw, label): (HerdrGmail.Access, String, String) in [
            (.none, "none", "Off"),
            (.read, "read", "Read"),
            (.draftOnly, "draft_only", "Draft only"),
            (.sendOnly, "send_only", "Send only"),
            (.readDraft, "read_draft", "Read & Draft"),
            (.readSend, "read_send", "Read & Send"),
        ] {
            let encoded = try JSONEncoder().encode(tier)
            #expect(String(decoding: encoded, as: UTF8.self) == "\"\(raw)\"")
            let decoded = try JSONDecoder().decode(HerdrGmail.Access.self, from: encoded)
            #expect(decoded == tier)
            #expect(tier.label == label)
        }

        let acct = IntegrationAccount(
            id: "acc-bulk",
            name: "konrad@example.com",
            enabled: true,
            updatedMs: 1,
            elevatedAccess: true,
            grants: [
                "Comms": .readDraft,
                "Exec": .readSend,
                "Scout": .read,
                "AlreadyDraft": .draftOnly,
                "AlreadySend": .sendOnly,
                "Ops": .none,
            ]
        )
        let allBots = ["AlreadyDraft", "AlreadySend", "Comms", "Exec", "Ops", "Reactor", "Scout"]

        let draftUpdates = HerdrGmail.bulkDraftOnlyUpdates(bots: allBots) { acct.access(for: $0) }
        #expect(draftUpdates.map(\.botName) == ["Ops", "Reactor"])
        #expect(draftUpdates.allSatisfy { $0.access == .draftOnly })

        let sendUpdates = HerdrGmail.bulkSendOnlyUpdates(bots: allBots) { acct.access(for: $0) }
        #expect(sendUpdates.map(\.botName) == ["AlreadyDraft", "Ops", "Reactor"])
        #expect(sendUpdates.allSatisfy { $0.access == .sendOnly })

        let allGranted = IntegrationAccount(
            id: "acc-done",
            name: "konrad@example.com",
            enabled: true,
            updatedMs: 1,
            elevatedAccess: true,
            grants: ["Comms": .readDraft, "Ops": .sendOnly]
        )
        #expect(HerdrGmail.bulkDraftOnlyUpdates(bots: ["Comms", "Ops"], currentAccess: { allGranted.access(for: $0) }).isEmpty)
        #expect(HerdrGmail.bulkSendOnlyUpdates(bots: ["Comms", "Ops"], currentAccess: { allGranted.access(for: $0) }).isEmpty)

        let fixture = MockHTTPProtocol.serve { request in
            #expect(request.httpMethod == "PUT")
            #expect(request.url?.path == "/api/integrations/gmail/accounts/acc-bulk/grants")
            let body = request.bodyData ?? Data()
            let json = (try? JSONSerialization.jsonObject(with: body) as? [String: Any]) ?? [:]
            let grants = json["grants"] as? [[String: String]] ?? []
            #expect(grants.count == 3)
            #expect(grants.allSatisfy { $0["access"] == "send_only" })
            return (200, [
                "account_id": "acc-bulk",
                "grants": [
                    ["bot_name": "AlreadyDraft", "access": "send_only"],
                    ["bot_name": "Comms", "access": "read_draft"],
                    ["bot_name": "Ops", "access": "send_only"],
                    ["bot_name": "Reactor", "access": "send_only"],
                ],
            ])
        }
        let client = HerdrClient(baseURL: URL(string: "https://\(fixture.host)")!, token: "fixture", session: fixture.session)
        let result = try await client.gmailUpdateGrants(accountId: "acc-bulk", grants: sendUpdates)
        #expect(result.accountId == "acc-bulk")
        #expect(result.grants.first { $0.botName == "Ops" }?.access == .sendOnly)
        #expect(result.grants.first { $0.botName == "Reactor" }?.access == .sendOnly)
        #expect(result.grants.first { $0.botName == "Comms" }?.access == .readDraft)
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

    @Test func reconnectGoalHandlesExpiredAndHealthyAccountsInPlace() {
        var expired = IntegrationAccount(
            id: "apex",
            name: "apexconsulting.bkk@gmail.com",
            enabled: true,
            updatedMs: 100,
            elevatedAccess: true,
            grants: ["Apex": .readSend],
            lastError: "Token expired"
        )
        let repairGoal = IntegrationOAuthGoal.reconnect(account: expired, requireElevated: true)
        #expect(!repairGoal.isComplete(in: [expired]))
        expired.lastError = nil
        #expect(repairGoal.isComplete(in: [expired]))

        var healthy = IntegrationAccount(
            id: "healthy",
            name: "ops@example.com",
            enabled: true,
            updatedMs: 100,
            elevatedAccess: true,
            grants: ["Jarvis": .read]
        )
        let refreshGoal = IntegrationOAuthGoal.reconnect(account: healthy, requireElevated: true)
        #expect(!refreshGoal.isComplete(in: [healthy]))
        healthy = IntegrationAccount(
            id: "healthy",
            name: "ops@example.com",
            enabled: true,
            updatedMs: 200,
            elevatedAccess: true,
            grants: ["Jarvis": .read]
        )
        #expect(refreshGoal.isComplete(in: [healthy]))
    }

    @Test func botAccessPlanFiltersAndSortsGrantedFirstAcross35Bots() {
        let bots = (1...35).map { String(format: "Bot-%02d", $0) } + ["Apex", "Jarvis"]
        let acct = IntegrationAccount(
            id: "gm-1",
            name: "apexconsulting.bkk@gmail.com",
            enabled: true,
            updatedMs: 1,
            elevatedAccess: true,
            grants: [
                "Bot-25": .read,
                "Apex": .readSend,
                "Bot-03": .readDraft,
                "Jarvis": .none,
            ]
        )

        let counts = IntegrationBotAccessPlan.counts(for: bots, in: acct)
        #expect(counts.total == 37)
        #expect(counts.granted == 3)
        #expect(counts.noAccess == 34)

        // All: granted bots appear first (alphabetical), followed by ungranted (alphabetical).
        let allSorted = IntegrationBotAccessPlan.filteredBots(bots, in: acct, filter: .all, query: "")
        #expect(Array(allSorted.prefix(3)) == ["Apex", "Bot-03", "Bot-25"])
        #expect(allSorted[3] == "Bot-01")
        #expect(allSorted.last == "Jarvis")

        // Segmented filters
        #expect(IntegrationBotAccessPlan.filteredBots(bots, in: acct, filter: .granted, query: "") == ["Apex", "Bot-03", "Bot-25"])
        #expect(IntegrationBotAccessPlan.filteredBots(bots, in: acct, filter: .noAccess, query: "").count == 34)
        #expect(!IntegrationBotAccessPlan.filteredBots(bots, in: acct, filter: .noAccess, query: "").contains("Apex"))

        // Instant search across 35+ bots
        #expect(IntegrationBotAccessPlan.filteredBots(bots, in: acct, filter: .all, query: "ap") == ["Apex"])
        #expect(IntegrationBotAccessPlan.filteredBots(bots, in: acct, filter: .all, query: "25") == ["Bot-25"])
        #expect(IntegrationBotAccessPlan.filteredBots(bots, in: acct, filter: .granted, query: "jar") == [])

        // Safe "Grant all read" only touches ungranted bots (never downgrades read_send / read_draft).
        let grantRead = IntegrationBotAccessPlan.grantReadToUngranted(for: bots, in: acct)
        #expect(grantRead.count == 34)
        #expect(grantRead.allSatisfy { $0.access == .read })
        #expect(!grantRead.contains { $0.bot == "Apex" || $0.bot == "Bot-03" || $0.bot == "Bot-25" })

        // "By Bot" overview aggregates active grants across providers.
        let driveAcct = IntegrationAccount(
            id: "gd-1",
            name: "apexconsulting.bkk@gmail.com",
            enabled: true,
            updatedMs: 1,
            elevatedAccess: true,
            grants: ["Apex": .readWrite],
            lastError: "Expired"
        )
        let listings: [IntegrationProvider: IntegrationListing] = [
            .gmail: IntegrationListing(ready: true, accounts: [acct]),
            .drive: IntegrationListing(ready: true, accounts: [driveAcct]),
        ]
        let apexGrants = IntegrationBotAccessPlan.grants(for: "Apex", in: listings)
        #expect(apexGrants.count == 2)
        #expect(apexGrants.first { $0.provider == .gmail }?.access == .readSend)
        #expect(apexGrants.first { $0.provider == .drive }?.needsAttention == true)
        #expect(IntegrationBotAccessPlan.grants(for: "Jarvis", in: listings).isEmpty)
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

    @Test func whatsappDeleteOnlyUnlinkedSendsQueryAndPreservesLinkedResult() async throws {
        let fixture = MockHTTPProtocol.serve { _ in
            (200, [
                "id": "fixture",
                "deleted": false,
                "already_linked": true,
                "remote_unlinked": false,
            ])
        }
        let client = HerdrClient(baseURL: URL(string: "https://\(fixture.host)")!, token: "fixture", session: fixture.session)
        let result = try await client.whatsappDeleteAccount(accountId: "fixture", onlyUnlinked: true)
        #expect(result.deleted == false)
        #expect(result.alreadyLinked == true)
        let req = try #require(MockHTTPProtocol.recorded(fixture.host).first)
        #expect(req.httpMethod == "DELETE")
        #expect(req.url?.path == "/api/integrations/whatsapp/accounts/fixture")
        #expect(req.url?.query == "only_unlinked=1")
    }

    @Test func whatsappConfirmationDialogTitleAndUnlinkedDetectionStayAligned() {
        func waAccount(status: String, jid: String? = "111@s.whatsapp.net", phone: String? = "+15551112222") -> IntegrationAccount {
            let wa = HerdrWhatsApp.Account(
                id: "wa", label: "Personal", phoneNumber: phone, jid: jid, status: status,
                enabled: status != "disconnected", ingestGroups: true, selfChatDrafts: true,
                lastConnectedMs: nil, lastError: nil, createdMs: 1, updatedMs: 2,
                chatCount: 0, messageCount: 0, qr: nil, qrExpiresMs: nil, grants: [],
                cleanupFailed: nil, remoteUnlinked: nil, deleted: nil, pendingDrafts: []
            )
            return IntegrationAccount(
                id: wa.id, name: wa.label, enabled: wa.enabled, updatedMs: wa.updatedMs,
                elevatedAccess: false, grants: [:], whatsapp: wa
            )
        }

        #expect(waAccount(status: "pairing", jid: nil, phone: nil).whatsapp?.isUnlinked == true)
        #expect(waAccount(status: "disconnected", jid: nil, phone: "+15551112222").whatsapp?.isUnlinked == false)
        #expect(waAccount(status: "disconnected", jid: "111@s.whatsapp.net", phone: nil).whatsapp?.isUnlinked == false)

        #expect(IntegrationsHubView.disconnectDialogTitle(for: waAccount(status: "connected")) == "Disconnect account?")
        #expect(IntegrationsHubView.disconnectDialogTitle(for: waAccount(status: "reconnecting")) == "Disconnect account?")
        #expect(IntegrationsHubView.disconnectDialogTitle(for: waAccount(status: "pairing")) == "Disconnect account?")
        #expect(IntegrationsHubView.disconnectDialogTitle(for: waAccount(status: "disconnected")) == "Log out WhatsApp account?")
        #expect(IntegrationsHubView.disconnectDialogTitle(for: account("google")) == "Disconnect account?")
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

    @Test func telegramListingMapsGrantsAccessChoicesAndHubActions() async throws {
        let fixture = MockHTTPProtocol.serve { request in
            let telegramAccount: [String: Any] = [
                "id": "tg_ops",
                "mode": "bot_api",
                "label": "Ops Bot",
                "bot_user_id": 555,
                "username": "ops_bot",
                "status": "connected",
                "enabled": true,
                "ingest_groups": true,
                "update_offset": 12,
                "created_ms": 1,
                "updated_ms": 2,
                "chat_count": 3,
                "message_count": 11,
                "mtproto_has_session": false,
                "grants": [
                    ["bot_name": "Chief", "access": "read_only", "allow_groups": false, "chat_allowlist": [], "updated_ms": 1],
                    ["bot_name": "Comms", "access": "read_draft", "allow_groups": true, "chat_allowlist": ["-1001"], "updated_ms": 1],
                    ["bot_name": "Exec", "access": "read_send", "allow_groups": true, "chat_allowlist": [], "updated_ms": 1],
                    ["bot_name": "Notifier", "access": "send_only", "allow_groups": false, "chat_allowlist": [], "updated_ms": 1],
                ],
                "pending_drafts": [],
            ]
            let path = request.url?.path ?? ""
            let method = request.httpMethod ?? "GET"
            let body = request.bodyData.flatMap { try? JSONSerialization.jsonObject(with: $0) as? [String: Any] } ?? [:]
            switch (method, path) {
            case ("GET", "/api/integrations/telegram/accounts"):
                return (200, [
                    "accounts": [telegramAccount],
                    "bots": ["Chief", "Comms", "Exec", "Notifier"],
                    "vault_configured": true,
                    "bot_api_ready": true,
                    "mtproto_ready": false,
                    "mtproto_hint": "Configure MTProto bridge to link personal accounts.",
                ])
            case ("PATCH", "/api/integrations/telegram/accounts/tg_ops"):
                #expect(body["enabled"] as? Bool == false)
                return (200, telegramAccount)
            case ("PUT", "/api/integrations/telegram/accounts/tg_ops/grants"):
                let grants = body["grants"] as? [[String: Any]] ?? []
                #expect(grants.count == 1)
                #expect(grants[0]["bot_name"] as? String == "Comms")
                #expect(grants[0]["access"] as? String == "read_only")
                #expect(grants[0]["allow_groups"] as? Bool == true)
                #expect(grants[0]["chat_allowlist"] as? [String] == ["-1001"])
                return (200, telegramAccount)
            case ("POST", "/api/integrations/telegram/accounts/tg_ops/test"):
                return (200, ["ok": true, "mode": "bot_api", "username": "ops_bot"])
            case ("POST", "/api/integrations/telegram/accounts/tg_ops/disconnect"):
                return (200, telegramAccount)
            default:
                return (404, [:])
            }
        }

        let client = HerdrClient(baseURL: URL(string: "https://\(fixture.host)")!, token: "fixture", session: fixture.session)
        let listing = try await client.integrationAccounts(.telegram)
        #expect(listing.ready)
        #expect(listing.botApiReady)
        #expect(!listing.mtprotoReady)
        #expect(listing.mtprotoHint == "Configure MTProto bridge to link personal accounts.")
        let acct = try #require(listing.accounts.first)
        #expect(acct.isConnected)
        #expect(acct.name == "Ops Bot")
        #expect(acct.telegram?.modeBadge == "Bot")
        #expect(acct.access(for: "Chief") == .read)
        #expect(acct.access(for: "Comms") == .readDraft)
        #expect(acct.access(for: "Exec") == .readSend)
        #expect(acct.access(for: "Notifier") == .sendOnly)
        #expect(acct.access(for: "Unknown") == .none)
        #expect(IntegrationProvider.telegram.accessChoices(for: acct, current: .none) == [.none, .read, .readDraft, .readSend, .sendOnly])
        #expect(IntegrationAccess.read.title(for: .telegram) == "Read only")
        #expect(IntegrationAccess.readDraft.title(for: .telegram) == "Read & Draft")
        #expect(IntegrationAccess.readSend.title(for: .telegram) == "Read & Send")
        #expect(IntegrationAccess.sendOnly.title(for: .telegram) == "Send only")
        #expect(IntegrationsHubView.disconnectDialogTitle(for: acct) == "Remove Telegram account?")
        #expect(IntegrationCardStatus(accounts: listing.accounts, loadIssue: nil) == .connected)

        try await client.setIntegrationEnabled(.telegram, id: "tg_ops", enabled: false)
        try await client.setIntegrationGrant(
            .telegram,
            id: "tg_ops",
            bot: "Comms",
            access: .read,
            allowGroups: true,
            chatAllowlist: ["-1001"]
        )
        let testMsg = try await client.testIntegration(.telegram, id: "tg_ops")
        #expect(testMsg == "Connected as @ops_bot")
        try await client.disconnectIntegration(.telegram, id: "tg_ops")
    }

    @Test(arguments: HerdrTelegram.DraftAction.allCases)
    func telegramDraftDecisionRefreshesEvenWhenPostResponseIsLost(_ action: HerdrTelegram.DraftAction) async throws {
        let fixture = MockHTTPProtocol.serve { request in
            if request.httpMethod == "POST" { return (0, URLError(.networkConnectionLost)) }
            return (200, [
                "accounts": [],
                "bots": [],
                "vault_configured": true,
                "bot_api_ready": true,
                "mtproto_ready": false,
            ])
        }
        let client = HerdrClient(baseURL: URL(string: "https://\(fixture.host)")!, token: "fixture", session: fixture.session)
        let result = await client.decideTelegramDraft("tg_draft_1", action: action)
        if case .success = result.decision { Issue.record("Expected a lost response") }
        let listing = try result.listing.get()
        #expect(listing.accounts.isEmpty)

        let operation = action == .approve ? "approve" : "reject"
        let requests = MockHTTPProtocol.recorded(fixture.host)
        #expect(requests.compactMap(\.httpMethod) == ["POST", "GET"])
        #expect(requests.compactMap { $0.url?.path } == [
            "/api/integrations/telegram/drafts/tg_draft_1/\(operation)",
            "/api/integrations/telegram/accounts",
        ])
    }

    @Test func lineListingMapsGrantsAccessChoicesAndHubActions() async throws {
        let fixture = MockHTTPProtocol.serve { request in
            let lineAccount: [String: Any] = [
                "id": "ln_ops",
                "mode": "messaging_api",
                "label": "LINE Support",
                "bot_user_id": "Ubot123456",
                "basic_id": "@line_ops",
                "display_name": "SwarmHub Ops",
                "channel_id": "2000123456",
                "webhook_url": "https://example.test/hooks/line/ln_ops",
                "webhook_path": "/api/integrations/line/accounts/ln_ops/webhook",
                "status": "connected",
                "enabled": true,
                "ingest_groups": true,
                "created_ms": 1,
                "updated_ms": 2,
                "chat_count": 4,
                "message_count": 19,
                "bridge_has_session": false,
                "grants": [
                    ["bot_name": "Chief", "access": "read", "allow_groups": false, "chat_allowlist": [], "updated_ms": 1],
                    ["bot_name": "Comms", "access": "read_draft", "allow_groups": true, "chat_allowlist": ["Cgroup123"], "updated_ms": 1],
                    ["bot_name": "Exec", "access": "read_send", "allow_groups": true, "chat_allowlist": [], "updated_ms": 1],
                    ["bot_name": "Notifier", "access": "send_only", "allow_groups": false, "chat_allowlist": [], "updated_ms": 1],
                ],
                "pending_drafts": [],
            ]
            let path = request.url?.path ?? ""
            let method = request.httpMethod ?? "GET"
            let body = request.bodyData.flatMap { try? JSONSerialization.jsonObject(with: $0) as? [String: Any] } ?? [:]
            switch (method, path) {
            case ("GET", "/api/integrations/line/accounts"):
                return (200, [
                    "accounts": [lineAccount],
                    "bots": ["Chief", "Comms", "Exec", "Notifier"],
                    "vault_configured": true,
                    "messaging_api_ready": true,
                    "bridge_ready": false,
                    "bridge_hint": "Set SWARMHUB_LINE_BRIDGE_URL to enable personal LINE accounts.",
                ])
            case ("PATCH", "/api/integrations/line/accounts/ln_ops"):
                #expect(body["enabled"] as? Bool == false)
                return (200, lineAccount)
            case ("PUT", "/api/integrations/line/accounts/ln_ops/grants"):
                let grants = body["grants"] as? [[String: Any]] ?? []
                #expect(grants.count == 1)
                #expect(grants[0]["bot_name"] as? String == "Comms")
                #expect(grants[0]["access"] as? String == "read")
                #expect(grants[0]["allow_groups"] as? Bool == true)
                #expect(grants[0]["chat_allowlist"] as? [String] == ["Cgroup123"])
                return (200, lineAccount)
            case ("POST", "/api/integrations/line/accounts/ln_ops/test"):
                return (200, ["ok": true, "mode": "messaging_api", "display_name": "SwarmHub Ops", "basic_id": "@line_ops"])
            case ("POST", "/api/integrations/line/accounts/ln_ops/disconnect"):
                return (200, lineAccount)
            default:
                return (404, [:])
            }
        }

        let client = HerdrClient(baseURL: URL(string: "https://\(fixture.host)")!, token: "fixture", session: fixture.session)
        let listing = try await client.integrationAccounts(.line)
        #expect(listing.ready)
        #expect(listing.lineMessagingApiReady)
        #expect(!listing.lineBridgeReady)
        #expect(listing.bridgeHint == "Set SWARMHUB_LINE_BRIDGE_URL to enable personal LINE accounts.")
        let acct = try #require(listing.accounts.first)
        #expect(acct.isConnected)
        #expect(acct.name == "LINE Support")
        #expect(acct.line?.modeBadge == "Official")
        #expect(acct.line?.canSync == false)
        #expect(acct.line?.webhookPath == "/api/integrations/line/accounts/ln_ops/webhook")
        #expect(acct.access(for: "Chief") == .read)
        #expect(acct.access(for: "Comms") == .readDraft)
        #expect(acct.access(for: "Exec") == .readSend)
        #expect(acct.access(for: "Notifier") == .sendOnly)
        #expect(acct.access(for: "Unknown") == .none)
        #expect(IntegrationProvider.line.accessChoices(for: acct, current: .none) == [.none, .read, .readDraft, .readSend, .sendOnly])
        #expect(IntegrationAccess.read.title(for: .line) == "Read only")
        #expect(IntegrationAccess.readDraft.title(for: .line) == "Read & Draft")
        #expect(IntegrationAccess.readSend.title(for: .line) == "Read & Send")
        #expect(IntegrationAccess.sendOnly.title(for: .line) == "Send only")
        #expect(IntegrationsHubView.disconnectDialogTitle(for: acct) == "Remove LINE account?")
        #expect(IntegrationCardStatus(accounts: listing.accounts, loadIssue: nil) == .connected)

        try await client.setIntegrationEnabled(.line, id: "ln_ops", enabled: false)
        try await client.setIntegrationGrant(
            .line,
            id: "ln_ops",
            bot: "Comms",
            access: .read,
            allowGroups: true,
            chatAllowlist: ["Cgroup123"]
        )
        let testMsg = try await client.testIntegration(.line, id: "ln_ops")
        #expect(testMsg == "Connected as SwarmHub Ops (@line_ops)")
        try await client.disconnectIntegration(.line, id: "ln_ops")
    }

    @Test(arguments: HerdrLine.DraftAction.allCases)
    func lineDraftDecisionRefreshesEvenWhenPostResponseIsLost(_ action: HerdrLine.DraftAction) async throws {
        let fixture = MockHTTPProtocol.serve { request in
            if request.httpMethod == "POST" { return (0, URLError(.networkConnectionLost)) }
            return (200, [
                "accounts": [],
                "bots": [],
                "vault_configured": true,
                "messaging_api_ready": true,
                "bridge_ready": false,
            ])
        }
        let client = HerdrClient(baseURL: URL(string: "https://\(fixture.host)")!, token: "fixture", session: fixture.session)
        let result = await client.decideLineDraft("ln_draft_1", action: action)
        if case .success = result.decision { Issue.record("Expected a lost response") }
        let listing = try result.listing.get()
        #expect(listing.accounts.isEmpty)

        let operation = action == .approve ? "approve" : "reject"
        let requests = MockHTTPProtocol.recorded(fixture.host)
        #expect(requests.compactMap(\.httpMethod) == ["POST", "GET"])
        #expect(requests.compactMap { $0.url?.path } == [
            "/api/integrations/line/drafts/ln_draft_1/\(operation)",
            "/api/integrations/line/accounts",
        ])
    }

    @Test func wechatListingMapsGrantsAccessChoicesAndHubActions() async throws {
        let fixture = MockHTTPProtocol.serve { request in
            let wechatAccount: [String: Any] = [
                "id": "wx_ops",
                "mode": "wecom",
                "label": "WeCom Support",
                "corp_id": "ww1234567890abcdef",
                "agent_id": 1000002,
                "account_handle": "gh_wecom_ops",
                "display_name": "SwarmHub WeCom",
                "webhook_url": "https://example.test/hooks/wechat/wx_ops",
                "webhook_path": "/api/integrations/wechat/accounts/wx_ops/webhook",
                "status": "connected",
                "enabled": true,
                "ingest_groups": true,
                "created_ms": 1,
                "updated_ms": 2,
                "chat_count": 4,
                "message_count": 19,
                "bridge_has_session": false,
                "grants": [
                    ["bot_name": "Chief", "access": "read", "allow_groups": false, "chat_allowlist": [], "updated_ms": 1],
                    ["bot_name": "Comms", "access": "read_draft", "allow_groups": true, "chat_allowlist": ["123456@chatroom"], "updated_ms": 1],
                    ["bot_name": "Exec", "access": "read_send", "allow_groups": true, "chat_allowlist": [], "updated_ms": 1],
                    ["bot_name": "Notifier", "access": "send_only", "allow_groups": false, "chat_allowlist": [], "updated_ms": 1],
                ],
                "pending_drafts": [],
            ]
            let path = request.url?.path ?? ""
            let method = request.httpMethod ?? "GET"
            let body = request.bodyData.flatMap { try? JSONSerialization.jsonObject(with: $0) as? [String: Any] } ?? [:]
            switch (method, path) {
            case ("GET", "/api/integrations/wechat/accounts"):
                return (200, [
                    "accounts": [wechatAccount],
                    "bots": ["Chief", "Comms", "Exec", "Notifier"],
                    "vault_configured": true,
                    "wecom_ready": true,
                    "official_account_ready": true,
                    "bridge_ready": false,
                    "bridge_hint": "Set SWARMHUB_WECHAT_BRIDGE_URL to enable personal WeChat accounts.",
                ])
            case ("PATCH", "/api/integrations/wechat/accounts/wx_ops"):
                #expect(body["enabled"] as? Bool == false)
                return (200, wechatAccount)
            case ("PUT", "/api/integrations/wechat/accounts/wx_ops/grants"):
                let grants = body["grants"] as? [[String: Any]] ?? []
                #expect(grants.count == 1)
                #expect(grants[0]["bot_name"] as? String == "Comms")
                #expect(grants[0]["access"] as? String == "read")
                #expect(grants[0]["allow_groups"] as? Bool == true)
                #expect(grants[0]["chat_allowlist"] as? [String] == ["123456@chatroom"])
                return (200, wechatAccount)
            case ("POST", "/api/integrations/wechat/accounts/wx_ops/test"):
                return (200, ["ok": true, "mode": "wecom", "corp_id": "ww1234567890abcdef", "agent_id": 1000002, "status": "connected"])
            case ("POST", "/api/integrations/wechat/accounts/wx_ops/disconnect"):
                return (200, wechatAccount)
            default:
                return (404, [:])
            }
        }

        let client = HerdrClient(baseURL: URL(string: "https://\(fixture.host)")!, token: "fixture", session: fixture.session)
        let listing = try await client.integrationAccounts(.wechat)
        #expect(listing.ready)
        #expect(listing.wechatWecomReady)
        #expect(listing.wechatOfficialAccountReady)
        #expect(!listing.wechatBridgeReady)
        #expect(listing.bridgeHint == "Set SWARMHUB_WECHAT_BRIDGE_URL to enable personal WeChat accounts.")
        let acct = try #require(listing.accounts.first)
        #expect(acct.isConnected)
        #expect(acct.name == "WeCom Support")
        #expect(acct.wechat?.modeBadge == "WeCom")
        #expect(acct.wechat?.canSync == false)
        #expect(acct.wechat?.usesWebhook == true)
        #expect(acct.wechat?.webhookPath == "/api/integrations/wechat/accounts/wx_ops/webhook")
        #expect(acct.access(for: "Chief") == .read)
        #expect(acct.access(for: "Comms") == .readDraft)
        #expect(acct.access(for: "Exec") == .readSend)
        #expect(acct.access(for: "Notifier") == .sendOnly)
        #expect(acct.access(for: "Unknown") == .none)
        #expect(IntegrationProvider.wechat.accessChoices(for: acct, current: .none) == [.none, .read, .readDraft, .readSend, .sendOnly])
        #expect(IntegrationAccess.read.title(for: .wechat) == "Read only")
        #expect(IntegrationAccess.readDraft.title(for: .wechat) == "Read & Draft")
        #expect(IntegrationAccess.readSend.title(for: .wechat) == "Read & Send")
        #expect(IntegrationAccess.sendOnly.title(for: .wechat) == "Send only")
        #expect(IntegrationsHubView.disconnectDialogTitle(for: acct) == "Remove WeChat account?")
        #expect(IntegrationCardStatus(accounts: listing.accounts, loadIssue: nil) == .connected)

        try await client.setIntegrationEnabled(.wechat, id: "wx_ops", enabled: false)
        try await client.setIntegrationGrant(
            .wechat,
            id: "wx_ops",
            bot: "Comms",
            access: .read,
            allowGroups: true,
            chatAllowlist: ["123456@chatroom"]
        )
        let testMsg = try await client.testIntegration(.wechat, id: "wx_ops")
        #expect(testMsg == "Connected to WeCom ww1234567890abcdef (Agent 1000002)")
        try await client.disconnectIntegration(.wechat, id: "wx_ops")
    }

    @Test(arguments: HerdrWeChat.DraftAction.allCases)
    func wechatDraftDecisionRefreshesEvenWhenPostResponseIsLost(_ action: HerdrWeChat.DraftAction) async throws {
        let fixture = MockHTTPProtocol.serve { request in
            if request.httpMethod == "POST" { return (0, URLError(.networkConnectionLost)) }
            return (200, [
                "accounts": [],
                "bots": [],
                "vault_configured": true,
                "wecom_ready": true,
                "official_account_ready": true,
                "bridge_ready": false,
            ])
        }
        let client = HerdrClient(baseURL: URL(string: "https://\(fixture.host)")!, token: "fixture", session: fixture.session)
        let result = await client.decideWeChatDraft("wx_draft_1", action: action)
        if case .success = result.decision { Issue.record("Expected a lost response") }
        let listing = try result.listing.get()
        #expect(listing.accounts.isEmpty)

        let operation = action == .approve ? "approve" : "reject"
        let requests = MockHTTPProtocol.recorded(fixture.host)
        #expect(requests.compactMap(\.httpMethod) == ["POST", "GET"])
        #expect(requests.compactMap { $0.url?.path } == [
            "/api/integrations/wechat/drafts/wx_draft_1/\(operation)",
            "/api/integrations/wechat/accounts",
        ])
    }

    @Test func wechatPairingPollKeyChangesOnRefreshQREvenForSameAccountID() {
        func wechatAccount(id: String, status: String, qr: String?, expiresMs: Int64?) -> IntegrationAccount {
            let wc = HerdrWeChat.Account(
                id: id,
                mode: "browser_bridge",
                label: "Personal",
                corpId: nil,
                agentId: nil,
                appId: nil,
                accountHandle: nil,
                displayName: nil,
                webhookUrl: nil,
                webhookPath: "/api/integrations/wechat/accounts/\(id)/webhook",
                status: status,
                enabled: true,
                ingestGroups: false,
                lastConnectedMs: nil,
                lastSyncMs: nil,
                lastWebhookMs: nil,
                lastError: nil,
                createdMs: 1,
                updatedMs: 2,
                chatCount: 0,
                messageCount: 0,
                qr: qr,
                qrExpiresMs: expiresMs,
                bridgeUrl: nil,
                sessionMode: "browser_box",
                bridgeHasSession: false,
                grants: [],
                pendingDrafts: []
            )
            return IntegrationAccount(
                id: wc.id,
                name: wc.resolvedName,
                enabled: wc.enabled,
                updatedMs: wc.updatedMs,
                elevatedAccess: false,
                grants: [:],
                wechat: wc
            )
        }

        let initial = IntegrationsHubView.wechatPairingPollKey(for: [
            wechatAccount(id: "wc_1", status: "pairing", qr: "https://login.weixin.qq.com/l/UUID1", expiresMs: 1000),
        ])
        let unchanged = IntegrationsHubView.wechatPairingPollKey(for: [
            wechatAccount(id: "wc_1", status: "pairing", qr: "https://login.weixin.qq.com/l/UUID1", expiresMs: 1000),
        ])
        let refreshedQR = IntegrationsHubView.wechatPairingPollKey(for: [
            wechatAccount(id: "wc_1", status: "pairing", qr: "https://login.weixin.qq.com/l/UUID2", expiresMs: 2000),
        ])
        let refreshedExpiryOnly = IntegrationsHubView.wechatPairingPollKey(for: [
            wechatAccount(id: "wc_1", status: "pairing", qr: "https://login.weixin.qq.com/l/UUID1", expiresMs: 2500),
        ])
        let connected = IntegrationsHubView.wechatPairingPollKey(for: [
            wechatAccount(id: "wc_1", status: "connected", qr: nil, expiresMs: nil),
        ])

        #expect(initial == ["wc_1:https://login.weixin.qq.com/l/UUID1:1000"])
        #expect(initial == unchanged)
        #expect(refreshedQR != initial)
        #expect(refreshedExpiryOnly != initial)
        #expect(connected.isEmpty)
    }

    static func integrationResponse(accounts: [[String: Any]]) -> [String: Any] {
        [
            "accounts": accounts, "bots": [], "oauth_configured": true, "vault_configured": true,
            "oauth_vault_key": "fixture", "redirect_uri": "https://example.test/oauth",
            "bridge_ready": true, "bridge_dir": "/fixture",
            "bot_api_ready": true, "mtproto_ready": false,
            "messaging_api_ready": true,
            "wecom_ready": true, "official_account_ready": true,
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
