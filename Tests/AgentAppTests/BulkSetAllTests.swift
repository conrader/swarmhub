import Foundation
import Testing
@testable import AgentApp

struct BulkSetAllTests {
    private static func decode<T: Decodable>(_ type: T.Type, json: [String: Any]) throws -> T {
        let data = try JSONSerialization.data(withJSONObject: json)
        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase
        return try decoder.decode(T.self, from: data)
    }

    private static func whatsappAccountJSON(
        id: String = "wa-1",
        ingestGroups: Bool = true,
        grants: [[String: Any]] = []
    ) -> [String: Any] {
        [
            "id": id,
            "label": "Work WhatsApp",
            "phone_number": "+15550001111",
            "jid": "15550001111@s.whatsapp.net",
            "status": "connected",
            "enabled": true,
            "ingest_groups": ingestGroups,
            "self_chat_drafts": false,
            "chat_count": 0,
            "message_count": 0,
            "created_ms": 1,
            "updated_ms": 2,
            "grants": grants,
            "pending_drafts": [],
        ]
    }

    private static func telegramAccountJSON(
        id: String = "tg-1",
        ingestGroups: Bool = true,
        grants: [[String: Any]] = []
    ) -> [String: Any] {
        [
            "id": id,
            "mode": "bot_api",
            "label": "Ops Telegram",
            "status": "connected",
            "enabled": true,
            "ingest_groups": ingestGroups,
            "update_offset": 0,
            "chat_count": 0,
            "message_count": 0,
            "mtproto_has_session": false,
            "created_ms": 1,
            "updated_ms": 2,
            "grants": grants,
            "pending_drafts": [],
        ]
    }

    private static func lineAccountJSON(
        id: String = "line-1",
        ingestGroups: Bool = true,
        grants: [[String: Any]] = []
    ) -> [String: Any] {
        [
            "id": id,
            "mode": "messaging_api",
            "label": "Support LINE",
            "webhook_path": "/webhook/line",
            "status": "connected",
            "enabled": true,
            "ingest_groups": ingestGroups,
            "chat_count": 0,
            "message_count": 0,
            "bridge_has_session": false,
            "created_ms": 1,
            "updated_ms": 2,
            "grants": grants,
            "pending_drafts": [],
        ]
    }

    private static func wechatAccountJSON(
        id: String = "wx-1",
        ingestGroups: Bool = true,
        grants: [[String: Any]] = []
    ) -> [String: Any] {
        [
            "id": id,
            "mode": "wecom",
            "label": "Team WeCom",
            "webhook_path": "/webhook/wechat",
            "status": "connected",
            "enabled": true,
            "ingest_groups": ingestGroups,
            "chat_count": 0,
            "message_count": 0,
            "bridge_has_session": false,
            "created_ms": 1,
            "updated_ms": 2,
            "grants": grants,
            "pending_drafts": [],
        ]
    }

    @Test func bulkAccessChoicesMatchEveryProvider() throws {
        let gmailElevated = IntegrationAccount(id: "g1", name: "a@example.com", enabled: true, updatedMs: 1, elevatedAccess: true, grants: [:])
        let gmailReadOnly = IntegrationAccount(id: "g2", name: "b@example.com", enabled: true, updatedMs: 1, elevatedAccess: false, grants: [:])
        #expect(IntegrationProvider.gmail.bulkAccessChoices(for: gmailElevated) == [.none, .read, .draftOnly, .sendOnly, .readDraft, .readSend])
        #expect(IntegrationProvider.gmail.bulkAccessChoices(for: gmailReadOnly) == [.none, .read])

        let driveElevated = IntegrationAccount(id: "d1", name: "a@example.com", enabled: true, updatedMs: 1, elevatedAccess: true, grants: [:])
        let driveReadOnly = IntegrationAccount(id: "d2", name: "b@example.com", enabled: true, updatedMs: 1, elevatedAccess: false, grants: [:])
        #expect(IntegrationProvider.drive.bulkAccessChoices(for: driveElevated) == [.none, .read, .readWrite])
        #expect(IntegrationProvider.drive.bulkAccessChoices(for: driveReadOnly) == [.none, .read])
        #expect(IntegrationProvider.calendar.bulkAccessChoices(for: driveElevated) == [.none, .read, .readWrite])
        #expect(IntegrationProvider.calendar.bulkAccessChoices(for: driveReadOnly) == [.none, .read])

        let wa = IntegrationAccount(whatsapp: try Self.decode(HerdrWhatsApp.Account.self, json: Self.whatsappAccountJSON()))
        let tg = IntegrationAccount(telegram: try Self.decode(HerdrTelegram.Account.self, json: Self.telegramAccountJSON()))
        let line = IntegrationAccount(line: try Self.decode(HerdrLine.Account.self, json: Self.lineAccountJSON()))
        let wx = IntegrationAccount(wechat: try Self.decode(HerdrWeChat.Account.self, json: Self.wechatAccountJSON()))
        for (provider, account) in [
            (IntegrationProvider.whatsapp, wa),
            (.telegram, tg),
            (.line, line),
            (.wechat, wx),
        ] {
            #expect(provider.bulkAccessChoices(for: account) == [.none, .read, .readDraft, .readSend, .sendOnly])
        }
    }

    @Test func bulkPlanPreservesAllowGroupsAndChatAllowlistWhenSettingAccess() throws {
        let bots = ["Alpha", "Beta", "Gamma"]

        let waAccount = IntegrationAccount(whatsapp: try Self.decode(
            HerdrWhatsApp.Account.self,
            json: Self.whatsappAccountJSON(grants: [
                ["bot_name": "Alpha", "access": "read", "allow_groups": true, "updated_ms": 1],
                ["bot_name": "Beta", "access": "read_send", "allow_groups": false, "updated_ms": 1],
            ])
        ))
        let waUpdates = IntegrationBulkGrantPlan.setAccess(.readSend, for: bots, in: waAccount)
        #expect(waUpdates == [
            IntegrationBulkGrantUpdate(bot: "Alpha", access: .readSend, allowGroups: true, chatAllowlist: nil),
            IntegrationBulkGrantUpdate(bot: "Gamma", access: .readSend, allowGroups: false, chatAllowlist: nil),
        ])

        let tgAccount = IntegrationAccount(telegram: try Self.decode(
            HerdrTelegram.Account.self,
            json: Self.telegramAccountJSON(grants: [
                ["bot_name": "Alpha", "access": "read", "allow_groups": true, "chat_allowlist": ["chat-1", "chat-2"]],
                ["bot_name": "Beta", "access": "read_draft", "allow_groups": false, "chat_allowlist": ["chat-9"]],
            ])
        ))
        let tgUpdates = IntegrationBulkGrantPlan.setAccess(.readDraft, for: bots, in: tgAccount)
        #expect(tgUpdates == [
            IntegrationBulkGrantUpdate(bot: "Alpha", access: .readDraft, allowGroups: true, chatAllowlist: ["chat-1", "chat-2"]),
            IntegrationBulkGrantUpdate(bot: "Gamma", access: .readDraft, allowGroups: false, chatAllowlist: nil),
        ])

        let lineAccount = IntegrationAccount(line: try Self.decode(
            HerdrLine.Account.self,
            json: Self.lineAccountJSON(grants: [
                ["bot_name": "Alpha", "access": "read", "allow_groups": true, "chat_allowlist": ["room-a"]],
            ])
        ))
        let lineUpdates = IntegrationBulkGrantPlan.setAccess(.readSend, for: ["Alpha"], in: lineAccount)
        #expect(lineUpdates == [
            IntegrationBulkGrantUpdate(bot: "Alpha", access: .readSend, allowGroups: true, chatAllowlist: ["room-a"]),
        ])

        let wxAccount = IntegrationAccount(wechat: try Self.decode(
            HerdrWeChat.Account.self,
            json: Self.wechatAccountJSON(grants: [
                ["bot_name": "Alpha", "access": "read", "allow_groups": true, "chat_allowlist": ["wx-room"]],
            ])
        ))
        let wxUpdates = IntegrationBulkGrantPlan.setAccess(.readSend, for: ["Alpha"], in: wxAccount)
        #expect(wxUpdates == [
            IntegrationBulkGrantUpdate(bot: "Alpha", access: .readSend, allowGroups: true, chatAllowlist: ["wx-room"]),
        ])
    }

    @Test func bulkPlanPreservesAccessAndAllowlistWhenTogglingGroups() throws {
        let bots = ["Alpha", "Beta", "Gamma", "Delta"]
        let tgAccount = IntegrationAccount(telegram: try Self.decode(
            HerdrTelegram.Account.self,
            json: Self.telegramAccountJSON(grants: [
                ["bot_name": "Alpha", "access": "read", "allow_groups": false, "chat_allowlist": ["c1"]],
                ["bot_name": "Beta", "access": "read_send", "allow_groups": true, "chat_allowlist": ["c2"]],
                ["bot_name": "Gamma", "access": "none", "allow_groups": false, "chat_allowlist": []],
            ])
        ))

        // Enabling groups updates only granted bots currently at allowGroups == false (skips Beta already true, skips Gamma/Delta at .none).
        let allowAll = IntegrationBulkGrantPlan.setAllowGroups(true, for: bots, in: tgAccount)
        #expect(allowAll == [
            IntegrationBulkGrantUpdate(bot: "Alpha", access: .read, allowGroups: true, chatAllowlist: ["c1"]),
        ])

        // Disabling groups updates only granted bots currently at allowGroups == true, preserving Beta's .readSend & allowlist.
        let denyAll = IntegrationBulkGrantPlan.setAllowGroups(false, for: bots, in: tgAccount)
        #expect(denyAll == [
            IntegrationBulkGrantUpdate(bot: "Beta", access: .readSend, allowGroups: false, chatAllowlist: ["c2"]),
        ])

        // Search filtering matches case-insensitively and preserves order.
        #expect(IntegrationBulkGrantPlan.filterBots(bots, query: "  ga  ") == ["Gamma"])
        #expect(IntegrationBulkGrantPlan.filterBots(bots, query: "") == bots)
    }

    private final class LockedBox<Value>: @unchecked Sendable {
        private let lock = NSLock()
        private var value: Value
        init(_ value: Value) { self.value = value }
        func withLock<R>(_ body: (inout Value) -> R) -> R {
            lock.lock()
            defer { lock.unlock() }
            return body(&value)
        }
    }

    @Test func bulkClientExecutionUsesSingleBatchForSixProviders() async throws {
        let recorded = LockedBox<(paths: [String], bodies: [String: Data])>(([], [:]))

        let fixture = MockHTTPProtocol.serve { request in
            let path = request.url?.path ?? ""
            let body = request.bodyData ?? Data()
            recorded.withLock {
                $0.paths.append(path)
                $0.bodies[path] = body
            }
            if path.contains("/gmail/") {
                return (200, ["account_id": "g1", "grants": []])
            }
            if path.contains("/gdrive/") {
                return (200, [
                    "id": "d1",
                    "email": "a@example.com",
                    "label": "Drive",
                    "scopes": "drive",
                    "enabled": true,
                    "created_ms": 1,
                    "updated_ms": 2,
                    "grants": ["Alpha": "read", "Beta": "read"],
                ])
            }
            if path.contains("/gcal/") {
                return (200, [
                    "id": "c1",
                    "email": "a@example.com",
                    "label": "Calendar",
                    "scopes": "calendar",
                    "default_calendar_id": "primary",
                    "timezone": "UTC",
                    "enabled": true,
                    "created_ms": 1,
                    "updated_ms": 2,
                    "grants": ["Alpha": "read_write", "Beta": "read_write"],
                ])
            }
            if path.contains("/telegram/") {
                return (200, Self.telegramAccountJSON(id: "tg-1"))
            }
            if path.contains("/line/") {
                return (200, Self.lineAccountJSON(id: "line-1"))
            }
            if path.contains("/wechat/") {
                return (200, Self.wechatAccountJSON(id: "wx-1"))
            }
            return (404, ["error": "unexpected \(path)"])
        }
        let client = HerdrClient(baseURL: URL(string: "https://\(fixture.host)")!, token: "fixture", session: fixture.session)

        let gmailResult = try await client.setIntegrationGrantsBulk(.gmail, id: "g1", updates: [
            IntegrationBulkGrantUpdate(bot: "Alpha", access: .readDraft, allowGroups: false, chatAllowlist: nil),
            IntegrationBulkGrantUpdate(bot: "Beta", access: .readDraft, allowGroups: false, chatAllowlist: nil),
        ])
        #expect(gmailResult == IntegrationBulkGrantResult(updated: 2, failedBots: [], firstError: nil))

        let driveResult = try await client.setIntegrationGrantsBulk(.drive, id: "d1", updates: [
            IntegrationBulkGrantUpdate(bot: "Alpha", access: .read, allowGroups: false, chatAllowlist: nil),
            IntegrationBulkGrantUpdate(bot: "Beta", access: .read, allowGroups: false, chatAllowlist: nil),
        ])
        #expect(driveResult.updated == 2)

        let calResult = try await client.setIntegrationGrantsBulk(.calendar, id: "c1", updates: [
            IntegrationBulkGrantUpdate(bot: "Alpha", access: .readWrite, allowGroups: false, chatAllowlist: nil),
            IntegrationBulkGrantUpdate(bot: "Beta", access: .readWrite, allowGroups: false, chatAllowlist: nil),
        ])
        #expect(calResult.updated == 2)

        let tgResult = try await client.setIntegrationGrantsBulk(.telegram, id: "tg-1", updates: [
            IntegrationBulkGrantUpdate(bot: "Alpha", access: .readSend, allowGroups: true, chatAllowlist: ["chat-1"]),
            IntegrationBulkGrantUpdate(bot: "Beta", access: .readSend, allowGroups: false, chatAllowlist: nil),
        ])
        #expect(tgResult.updated == 2)

        let lineResult = try await client.setIntegrationGrantsBulk(.line, id: "line-1", updates: [
            IntegrationBulkGrantUpdate(bot: "Alpha", access: .readDraft, allowGroups: true, chatAllowlist: ["r1"]),
            IntegrationBulkGrantUpdate(bot: "Beta", access: .readDraft, allowGroups: false, chatAllowlist: nil),
        ])
        #expect(lineResult.updated == 2)

        let wxResult = try await client.setIntegrationGrantsBulk(.wechat, id: "wx-1", updates: [
            IntegrationBulkGrantUpdate(bot: "Alpha", access: .sendOnly, allowGroups: true, chatAllowlist: ["w1"]),
            IntegrationBulkGrantUpdate(bot: "Beta", access: .sendOnly, allowGroups: false, chatAllowlist: nil),
        ])
        #expect(wxResult.updated == 2)

        // Exactly 1 HTTP call per provider (6 total), not 2 per provider!
        let paths = recorded.withLock { $0.paths }
        #expect(paths.count == 6)

        // Verify Telegram payload preserved allow_groups & chat_allowlist.
        let tgBody = try #require(recorded.withLock { $0.bodies["/api/integrations/telegram/accounts/tg-1/grants"] })
        let tgJSON = try #require(try JSONSerialization.jsonObject(with: tgBody) as? [String: Any])
        let tgGrants = try #require(tgJSON["grants"] as? [[String: Any]])
        #expect(tgGrants.count == 2)
        let alphaGrant = try #require(tgGrants.first { ($0["bot_name"] as? String) == "Alpha" })
        #expect(alphaGrant["allow_groups"] as? Bool == true)
        #expect(alphaGrant["chat_allowlist"] as? [String] == ["chat-1"])
    }

    @Test func whatsappBulkExecutionPreservesAllowGroupsAndReportsPartialFailures() async throws {
        let received = LockedBox<[String: (access: String, allowGroups: Bool)]>([:])

        let fixture = MockHTTPProtocol.serve { request in
            let body = request.bodyData ?? Data()
            let json = (try? JSONSerialization.jsonObject(with: body) as? [String: Any]) ?? [:]
            let bot = json["bot_name"] as? String ?? ""
            let access = json["access"] as? String ?? ""
            let allowGroups = json["allow_groups"] as? Bool ?? false
            received.withLock { $0[bot] = (access, allowGroups) }
            if bot == "BotFail" {
                return (500, ["error": "bridge busy"])
            }
            return (200, Self.whatsappAccountJSON(id: "wa-1"))
        }
        let client = HerdrClient(baseURL: URL(string: "https://\(fixture.host)")!, token: "fixture", session: fixture.session)

        let result = try await client.setIntegrationGrantsBulk(.whatsapp, id: "wa-1", updates: [
            IntegrationBulkGrantUpdate(bot: "BotA", access: .readSend, allowGroups: true, chatAllowlist: nil),
            IntegrationBulkGrantUpdate(bot: "BotFail", access: .readSend, allowGroups: false, chatAllowlist: nil),
            IntegrationBulkGrantUpdate(bot: "BotC", access: .readSend, allowGroups: false, chatAllowlist: nil),
        ])

        #expect(result.updated == 2)
        #expect(result.failedBots == ["BotFail"])
        #expect(result.hasFailures)
        let summary = try #require(result.summaryMessage)
        #expect(summary.contains("Updated 2 of 3 bots"))
        #expect(summary.contains("BotFail"))

        let snapshot = received.withLock { $0 }
        #expect(snapshot["BotA"]?.access == "read_send")
        #expect(snapshot["BotA"]?.allowGroups == true)
        #expect(snapshot["BotC"]?.access == "read_send")
        #expect(snapshot["BotC"]?.allowGroups == false)

        // When every bot fails, throw the error rather than silently returning 0 updated.
        await #expect(throws: Error.self) {
            _ = try await client.setIntegrationGrantsBulk(.whatsapp, id: "wa-1", updates: [
                IntegrationBulkGrantUpdate(bot: "BotFail", access: .read, allowGroups: false, chatAllowlist: nil),
            ])
        }
    }

    @Test func vaultRevokeBulkReportsPartialFailuresCleanly() async throws {
        let g1 = HerdrVault.Grant(id: "11111111111111111111111111111111", bot: "Alpha", name: "api_key")
        let g2 = HerdrVault.Grant(id: "22222222222222222222222222222222", bot: "Beta", name: "api_key")
        let g3 = HerdrVault.Grant(id: "33333333333333333333333333333333", bot: "Gamma", name: "api_key")

        let fixture = MockHTTPProtocol.serve { request in
            let path = request.url?.path ?? ""
            if path.contains(g2.id) {
                return (500, ["error": "vault locked"])
            }
            return (200, ["ok": true])
        }
        let client = HerdrClient(baseURL: URL(string: "https://\(fixture.host)")!, token: "fixture", session: fixture.session)

        let result = try await client.vaultRevokeBulk([g1, g2, g3])
        #expect(result.revoked == 2)
        #expect(result.failed == ["Beta (api_key)"])
        let summary = try #require(result.summaryMessage)
        #expect(summary.contains("Revoked 2 of 3 grants"))
        #expect(summary.contains("Beta (api_key)"))
    }

    @Test @MainActor func skillsModelSetAllTriggersSingleSync() async throws {
        let state = LockedBox<(skills: [(String, Bool)], enableCalls: Int, syncCalls: Int)>((
            [("alpha", false), ("beta", true), ("gamma", false)],
            0,
            0
        ))

        let fixture = MockHTTPProtocol.serve { request in
            let path = request.url?.path ?? ""
            let body = (request.bodyData.flatMap { try? JSONSerialization.jsonObject(with: $0) as? [String: Any] }) ?? [:]
            return state.withLock { s in
                func payload(changed: [String] = []) -> [String: Any] {
                    [
                        "installed": true,
                        "version": "1.0",
                        "problem": NSNull(),
                        "source": "/skills",
                        "skill_count": s.skills.count,
                        "skills": s.skills.map { ["name": $0.0, "path": $0.0, "description": NSNull(), "enabled": $0.1, "origin": "local", "source": NSNull()] },
                        "targets": [["name": "claude", "path": "/c", "mode": "merge", "status": "merged", "linked": s.skills.filter(\.1).count, "skills_enabled": true]],
                        "changed": changed,
                        "output": "",
                    ]
                }
                if path == "/api/skillshare" { return (200, payload()) }
                if path == "/api/skillshare/enable" {
                    s.enableCalls += 1
                    let name = body["name"] as? String ?? ""
                    if let idx = s.skills.firstIndex(where: { $0.0 == name }) { s.skills[idx].1 = true }
                    return (200, payload(changed: [name]))
                }
                if path == "/api/skillshare/sync" {
                    if body["dry_run"] as? Bool != true { s.syncCalls += 1 }
                    return (200, ["pending": false, "targets": [["name": "claude", "path": "/c", "mode": "merge", "status": "merged", "linked": 3, "skills_enabled": true]]])
                }
                return (404, ["error": "unexpected"])
            }
        }
        let client = HerdrClient(baseURL: URL(string: "https://\(fixture.host)")!, token: "fixture", session: fixture.session)
        let model = HerdrSkillsModel { client }
        await model.load()

        let all = try #require(model.library?.skills)
        model.setAll(all, on: true)
        await model.settled()

        // Only the 2 off skills ("alpha" and "gamma") were toggled, and sync ran exactly ONCE.
        #expect(state.withLock { $0.enableCalls } == 2)
        #expect(state.withLock { $0.syncCalls } == 1)
        #expect(model.library?.enabledCount == 3)
    }

    @Test @MainActor func fleetBulkProjectAndPermissionHelpersApplyAcrossEligibleBots() async {
        let store = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
        let server = store.theHerdrServer
        let botA = Bot(name: "Alpha", backend: .herdr)
        let botB = Bot(name: "Beta", backend: .herdr)
        let archived = Bot(name: "Old", backend: .herdr)
        archived.archivedMembers = ["Old"]
        store.bots = [botA, botB, archived]
        for bot in [botA, botB, archived] {
            store.setHerdrServer(server.id, for: bot)
        }

        // Bulk project grant & revoke across eligible bots (excluding read-only archive).
        let project = HerdrProject(id: 42, name: "SwarmHub", machine: "box", folder: "/src/swarmhub", note: "", createdMs: 100)
        #expect(store.herdrProjectBulkTargets(on: server).map(\.name) == ["Alpha", "Beta"])
        #expect(store.herdrProjectGrantCount(for: project, on: server) == 0)

        let grantResult = await store.setHerdrProject(project, enabled: true, forAllBotsOn: server)
        #expect(grantResult.updated == 2)
        #expect(grantResult.total == 2)
        #expect(store.herdrProjectGrantCount(for: project, on: server) == 2)
        #expect(store.herdrProjects(for: archived).isEmpty)

        let revokeResult = await store.setHerdrProject(project, enabled: false, forAllBotsOn: server)
        #expect(revokeResult.updated == 2)
        #expect(store.herdrProjectGrantCount(for: project, on: server) == 0)

        // Bulk fleet permissions: notifications, peer messages, initiative, helpers.
        let muteResult = await store.applyHerdrFleetBulkSetting(.notifications, enabled: false, on: server)
        #expect(muteResult.updated == 2)
        #expect(!botA.notificationsEnabled && !botB.notificationsEnabled)
        #expect(archived.notificationsEnabled)

        let repeatMute = await store.applyHerdrFleetBulkSetting(.notifications, enabled: false, on: server)
        #expect(repeatMute.updated == 0)
        #expect(repeatMute.summary == "All 2 bots already matched.")

        let msgResult = await store.applyHerdrFleetBulkSetting(.peerMessages, enabled: false, on: server)
        #expect(msgResult.updated == 2)
        #expect(!store.herdrTakesMessages(botA) && !store.herdrTakesMessages(botB))

        let initResult = await store.applyHerdrFleetBulkSetting(.initiative, enabled: false, on: server)
        #expect(initResult.updated == 2)
        #expect(!store.takesInitiative(botA) && !store.takesInitiative(botB))

        let helperResult = await store.applyHerdrFleetBulkSetting(.helpers, enabled: false, on: server)
        #expect(helperResult.updated == 2)
        #expect(!store.startsHerdrHelpers(botA) && !store.startsHerdrHelpers(botB))
    }

    @Test @MainActor func bulkProjectRevokeAndGrantHandleLegacyAssignmentsCleanly() async {
        let store = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
        let server = store.theHerdrServer
        let botA = Bot(name: "Alpha", backend: .herdr)
        let botB = Bot(name: "Beta", backend: .herdr)
        store.bots = [botA, botB]
        for bot in [botA, botB] {
            store.setHerdrServer(server.id, for: bot)
        }

        // Legacy project without createdMs matches by id + name + machine and is removed on bulk revoke.
        let legacyProject = HerdrProject(id: 77, name: "LegacyApp", machine: "box", folder: "/src/legacy", note: "", createdMs: nil)
        let legacyEntry = HerdrBotProject(id: 77, name: "LegacyApp", machine: "box", createdMs: nil)
        let unrelated = HerdrBotProject(id: 99, name: "Other", machine: "box", createdMs: 1)
        store.setHerdrProjects([legacyEntry, unrelated], for: botA)
        store.setHerdrProjects([legacyEntry], for: botB)
        #expect(store.herdrProjectGrantCount(for: legacyProject, on: server) == 2)

        let legacyRevoke = await store.setHerdrProject(legacyProject, enabled: false, forAllBotsOn: server)
        #expect(legacyRevoke.updated == 2)
        #expect(store.herdrProjectGrantCount(for: legacyProject, on: server) == 0)
        #expect(store.herdrProjects(for: botA) == [unrelated])
        #expect(store.herdrProjects(for: botB).isEmpty)

        // Legacy saved entry (createdMs == nil) against a modern project (createdMs != nil):
        // bulk revoke cleans out the stale entry and bulk grant replaces it without duplicating the project ID.
        let modernProject = HerdrProject(id: 88, name: "ModernApp", machine: "box", folder: "/src/modern", note: "", createdMs: 500)
        let staleLegacy = HerdrBotProject(id: 88, name: "ModernApp", machine: "box", createdMs: nil)
        store.setHerdrProjects([staleLegacy, unrelated], for: botA)

        let staleRevoke = await store.setHerdrProject(modernProject, enabled: false, forAllBotsOn: server)
        #expect(staleRevoke.updated == 1)
        #expect(store.herdrProjects(for: botA) == [unrelated])

        store.setHerdrProjects([staleLegacy, unrelated], for: botA)
        let upgradeGrant = await store.setHerdrProject(modernProject, enabled: true, forAllBotsOn: server)
        #expect(upgradeGrant.updated == 2)
        #expect(store.herdrProjects(for: botA) == [unrelated, HerdrBotProject(modernProject)])
        #expect(store.herdrProjects(for: botB) == [HerdrBotProject(modernProject)])
    }

    @Test func botProjectsBulkSelectionClearsAndUpgradesLegacyAssignmentsWithoutDuplicates() {
        let modern = HerdrProject(id: 1, name: "App", machine: "box", folder: "/src/app", note: "", createdMs: 100)
        let legacyServerProject = HerdrProject(id: 2, name: "Docs", machine: "box", folder: "/src/docs", note: "", createdMs: nil)
        let serverProjects = [modern, legacyServerProject]

        let orphan = HerdrBotProject(id: 99, name: "Removed", machine: "box", createdMs: 50)
        let legacyModernEntry = HerdrBotProject(id: 1, name: "App", machine: "box", createdMs: nil)
        let legacyPlainEntry = HerdrBotProject(id: 2, name: "Docs", machine: "box", createdMs: nil)
        let current = [orphan, legacyModernEntry, legacyPlainEntry]

        // Clear all removes both legacy server assignments while preserving truly orphaned entries.
        let cleared = HerdrBotProjectsSection.bulkUpdatedSelection(
            current: current,
            serverProjects: serverProjects,
            selectAll: false
        )
        #expect(cleared == [orphan])

        // Select all upgrades legacy entries to current server projects with no duplicate project IDs.
        let selected = HerdrBotProjectsSection.bulkUpdatedSelection(
            current: current,
            serverProjects: serverProjects,
            selectAll: true
        )
        #expect(selected == [orphan, HerdrBotProject(modern), HerdrBotProject(legacyServerProject)])
        #expect(Set(selected.map(\.id)).count == selected.count)
    }

    @Test @MainActor func fleetBulkSleepDistinguishesInProgressChangesFromAlreadyMatching() async {
        let store = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
        let server = store.theHerdrServer
        let botA = Bot(name: "Alpha", backend: .herdr)
        let botB = Bot(name: "Beta", backend: .herdr)
        store.bots = [botA, botB]
        for bot in [botA, botB] {
            store.setHerdrServer(server.id, for: bot)
        }
        store.applySleepingBots([], on: server)
        #expect(store.supportsSleep(botA) && store.supportsSleep(botB))

        // One bot is already transitioning while the other is awake: waking all reports in-progress rather than already matched.
        store.sleepChanges.insert(botA.id)
        let oneInProgress = await store.applyHerdrFleetBulkSetting(.sleep, enabled: false, on: server)
        #expect(oneInProgress.updated == 0)
        #expect(oneInProgress.failed == 0)
        #expect(oneInProgress.inProgress == 1)
        #expect(oneInProgress.summary == "Sleep change already in progress for 1 bot.")

        // Both bots transitioning: plural message.
        store.sleepChanges.insert(botB.id)
        let twoInProgress = await store.applyHerdrFleetBulkSetting(.sleep, enabled: false, on: server)
        #expect(twoInProgress.updated == 0)
        #expect(twoInProgress.inProgress == 2)
        #expect(twoInProgress.summary == "Sleep changes already in progress for 2 bots.")

        // Once no changes are in progress and both bots are already awake, report already matched.
        store.sleepChanges.removeAll()
        let alreadyMatched = await store.applyHerdrFleetBulkSetting(.sleep, enabled: false, on: server)
        #expect(alreadyMatched.updated == 0)
        #expect(alreadyMatched.inProgress == 0)
        #expect(alreadyMatched.summary == "All 2 bots already matched.")

        // Mixed result summary includes skipped in-progress count.
        let mixed = HerdrFleetBulkResult(updated: 1, total: 2, failed: 0, inProgress: 1)
        #expect(mixed.summary == "Updated 1 of 2 bots (1 already in progress).")
    }
}
