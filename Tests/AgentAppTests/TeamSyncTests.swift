import Foundation
import Testing
@testable import AgentApp

/// The Mac app keeps bot changes made on the server (`TeamSync`): it adopts what the server changed and the person
/// did not, and sends only what the person changed.
struct TeamSyncTests {
    typealias Member = HerdrClient.TeamMember

    private func member(instructions: String = "Use model 6.1", model: String = "gpt-6.1", revision: Int64? = nil) -> Member {
        var member = Member(id: "bot-1", name: "Builder", agentName: "builder-bot1", template: "swarmhub-codex", model: model,
                            instructions: instructions, projects: [7], main: false, takesMessages: true,
                            takesInitiative: true, notifications: true)
        member.revision = revision
        return member
    }

    @Test func aServerEditIsAdoptedWhenNotEditedLocally() {
        let synced = member(revision: 4)
        let server = member(instructions: "Use model 6.2", revision: 5)
        let plan = TeamSync.plan(local: member(), synced: synced, server: server)
        #expect(plan.adopt?.instructions == "Use model 6.2")
        #expect(plan.adopt?.model == "gpt-6.1")
        #expect(plan.send == nil)
    }

    @Test func anUneditedBotSendsNothing() {
        let synced = member(revision: 4)
        let plan = TeamSync.plan(local: member(), synced: synced, server: synced)
        #expect(plan.adopt == nil && plan.send == nil)
    }

    @Test func aLocalEditSendsOnlyThatField() throws {
        let synced = member(revision: 4)
        let plan = TeamSync.plan(local: member(model: "gpt-6.2-sol"), synced: synced, server: synced)
        #expect(plan.adopt == nil)
        let send = try #require(plan.send)
        #expect(send.fields == TeamSync.Fields(model: "gpt-6.2-sol"))
        #expect(send.baseRevision == 4 && send.base == TeamSync.Fields(model: "gpt-6.1"))
        // On the wire: the id, the field, and the copy it was changed from.
        let encoder = JSONEncoder(); encoder.keyEncodingStrategy = .convertToSnakeCase
        let wire = try #require(try JSONSerialization.jsonObject(with: encoder.encode(send)) as? NSDictionary)
        #expect(wire == ["id": "bot-1", "model": "gpt-6.2-sol", "base_revision": 4, "base": ["model": "gpt-6.1"]] as NSDictionary)
    }

    @Test func bothSidesEditingDifferentFieldsMerge() throws {
        let synced = member(revision: 4)
        let server = member(instructions: "Use model 6.2", revision: 5)
        let plan = TeamSync.plan(local: member(model: "gpt-6.2-sol"), synced: synced, server: server)
        #expect(plan.adopt?.instructions == "Use model 6.2" && plan.adopt?.model == "gpt-6.2-sol")
        let send = try #require(plan.send)
        #expect(send.fields == TeamSync.Fields(model: "gpt-6.2-sol"))
        #expect(send.baseRevision == 5 && send.base == TeamSync.Fields(model: "gpt-6.1"))
        #expect(TeamSync.conflicts(local: member(model: "gpt-6.2-sol"), synced: synced, server: server).isEmpty)
    }

    @Test func bothEditingTheSameFieldKeepsTheLocalEditAndReportsIt() throws {
        let synced = member(revision: 4)
        let server = member(instructions: "Use model 6.2", revision: 5)
        let local = member(instructions: "Use model 6.1, and test first")
        let plan = TeamSync.plan(local: local, synced: synced, server: server)
        #expect(plan.adopt == nil)
        let send = try #require(plan.send)
        // Kept and sent again on the server's copy, so the server takes it.
        #expect(send.fields == TeamSync.Fields(instructions: "Use model 6.1, and test first"))
        #expect(send.baseRevision == 5 && send.base == TeamSync.Fields(instructions: "Use model 6.2"))
        #expect(TeamSync.conflicts(local: local, synced: synced, server: server) == [.instructions])
        #expect(TeamSync.keptNotice([.instructions]) == "Changed on the server too — kept yours (instructions).")
    }

    @Test func aBotTheServerHasNeverSeenIsSentWhole() throws {
        let local = member()
        for synced in [nil, member(revision: 4)] {
            let plan = TeamSync.plan(local: local, synced: synced, server: nil)
            #expect(plan.adopt == nil)
            let send = try #require(plan.send)
            #expect(send.baseRevision == nil && send.base == nil && send.agentName == "builder-bot1")
            #expect(send.fields == TeamSync.Fields(name: "Builder", template: "swarmhub-codex", model: "gpt-6.1",
                instructions: "Use model 6.1", projects: [7], main: false, takesMessages: true, takesInitiative: true, notifications: true))
        }
        // A bot the server has but this app never read (an app from before revisions): the server's copy is kept.
        let plan = TeamSync.plan(local: local, synced: nil, server: member(instructions: "Use model 6.2", revision: 9))
        #expect(plan.adopt?.instructions == "Use model 6.2" && plan.send == nil)
    }

    @Test func syncedCopiesSurviveARestart() {
        let defaults = isolatedDefaults()
        #expect(TeamSync.copies(in: defaults, server: "s1").isEmpty)
        let copies = ["bot-1": TeamSync.Copy(member: member(instructions: "Use model 6.2", revision: 5), modelFrom: "@recommended")]
        TeamSync.save(copies, in: defaults, server: "s1")
        // What a restarted app reads: the same copies, revision included, and none for another server.
        #expect(TeamSync.copies(in: defaults, server: "s1") == copies)
        #expect(TeamSync.copies(in: defaults, server: "s1")["bot-1"]?.member.revision == 5)
        #expect(TeamSync.copies(in: defaults, server: "s2").isEmpty)
        // A model chosen as "recommended" compares as the model it was resolved to.
        #expect(TeamSync.localModel("@recommended", copy: copies["bot-1"]) == "gpt-6.1")
        #expect(TeamSync.localModel("gpt-7", copy: copies["bot-1"]) == "gpt-7")
    }

    private static func object(_ data: Data?) -> [String: Any]? {
        data.flatMap { try? JSONSerialization.jsonObject(with: $0) as? [String: Any] }
    }

    /// The incident: the server's instructions were changed (6.1 → 6.2) and the app's next sync put the old ones
    /// back. Now the app adopts them, and a later edit in the app sends only that edit, on the server's revision.
    @MainActor @Test func theAppKeepsAServerEditAndSendsOnlyItsOwnEdits() async throws {
        let row = LockedValue<Data?>(nil)   // The server's copy of the bot, as JSON.
        let writes = AwaitableLog<Data>()   // Each bot the app wrote, as JSON.
        let http = MockHTTPProtocol.serve { request in
            switch (request.httpMethod, request.url?.path) {
            case (_, "/api/workspace"): return (200, ["core": "c", "agents": [], "templates": []])
            case ("GET", "/api/bots"): return (200, ["bots": Self.object(row.current).map { [$0] } ?? []])
            case ("POST", "/api/bots"):
                guard let body = Self.object(request.bodyData), let sent = (body["bots"] as? [[String: Any]])?.first,
                      let data = try? JSONSerialization.data(withJSONObject: sent) else { return (422, [:]) }
                writes.append(data)
                var bot = Self.object(row.current) ?? ["revision": 0]
                for (key, value) in sent where key != "base_revision" && key != "base" { bot[key] = value }
                bot["revision"] = (bot["revision"] as? Int ?? 0) + 1
                _ = row.swap(try? JSONSerialization.data(withJSONObject: bot))
                return (200, ["bots": [bot]])
            default: return (404, [:])
            }
        }
        func written(_ index: Int) -> [String: String] {
            (Self.object(writes.all[index]) ?? [:]).mapValues { "\($0)" }
        }
        func serverInstructions() -> String? { Self.object(row.current)?["instructions"] as? String }
        let store = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
        let server = HerdrServer(id: HerdrServer.defaultID, name: "Fixture", kind: .address, address: "http://\(http.host)")
        store.saveHerdrServer(server, token: "fixture")
        store.herdrClientSetup = { $0.session = http.session; $0.following = .polling }
        let bot = Bot(name: "Builder", persona: "Use model 6.1.", backend: .herdr)
        store.bots = [bot]
        let id = bot.id.uuidString.lowercased()

        // A bot the server has never seen goes whole, once.
        #expect(try await store.ensureTeam(server))
        #expect(writes.all.count == 1 && written(0)["name"] == "Builder")
        #expect(TeamSync.copies(in: store.defaults, server: server.id)[id]?.member.revision == 1)
        #expect(try await store.ensureTeam(server))
        #expect(writes.all.count == 1)

        // Edited on the server; the feed shows a newer revision.
        var edited = try #require(Self.object(row.current))
        let changed = (edited["instructions"] as? String ?? "").replacingOccurrences(of: "6.1", with: "6.2")
        #expect(changed.hasPrefix("Use model 6.2."))
        edited["instructions"] = changed
        edited["revision"] = 2
        _ = row.swap(try JSONSerialization.data(withJSONObject: edited))
        store.teamFeedRevisions[server.id] = [id: 2]
        #expect(try await store.ensureTeam(server))
        #expect(bot.persona == "Use model 6.2.")
        #expect(writes.all.count == 1)
        #expect(try await store.ensureTeam(server))
        #expect(writes.all.count == 1 && serverInstructions() == changed)

        // The person changes the model: only the model goes, on the server's revision.
        store.setHerdrModel("gpt-6.2-sol", for: bot)
        #expect(try await store.ensureTeam(server))
        #expect(writes.all.count == 2)
        let sent = written(1)
        #expect(Set(sent.keys) == ["id", "model", "base_revision", "base"])
        #expect(sent["model"] == "gpt-6.2-sol" && sent["base_revision"] == "2")
        #expect(serverInstructions() == changed && store.teamSyncNotice(for: bot) == nil)
    }

    // MARK: The bot's own instructions, apart from the notes each Mac adds

    private func member(persona: String, notes: String, revision: Int64? = nil) -> Member {
        member(instructions: TeamSync.instructions(persona: persona, notes: notes), revision: revision)
    }

    @Test func aServerEditUnderOtherNotesAdoptsOnlyThePersona() throws {
        let synced = member(persona: "Use model 6.1.", notes: "Choice cards for the person: old wording.", revision: 4)
        let server = member(persona: "Use model 6.2.", notes: "Choice cards for the person: another Mac's wording.", revision: 5)
        let local = member(persona: "Use model 6.1.", notes: "Choice cards for the person: this Mac's wording.")
        let plan = TeamSync.plan(local: local, synced: synced, server: server)
        #expect(plan.send == nil)
        let adopted = try #require(plan.adopt)
        #expect(TeamSync.persona(of: adopted.instructions) == "Use model 6.2.")
        #expect(!TeamSync.persona(of: adopted.instructions).contains("Choice cards"))
    }

    @Test func theFirstSyncAfterAnUpgradeReadsThePersonaOutOfAnOldNotesBlock() throws {
        // An app from before the marker sent the persona and its notes, one after the other.
        let old = "Use model 6.2.\n\n\(HerdrBackend.operationalMarker) old approvals.\n\n\(HerdrBackend.choiceMarker): old wording."
        #expect(TeamSync.persona(of: old) == "Use model 6.2.")
        #expect(TeamSync.persona(of: "\(HerdrBackend.choiceMarker): only notes.") == "")
        #expect(TeamSync.persona(of: "Just a persona.\n\nWith two paragraphs.") == "Just a persona.\n\nWith two paragraphs.")
        let local = member(persona: "Use model 6.1.", notes: "\(HerdrBackend.choiceMarker): new wording.")
        let plan = TeamSync.plan(local: local, synced: nil, server: member(instructions: old, revision: 9))
        #expect(plan.send == nil)
        #expect(TeamSync.persona(of: try #require(plan.adopt).instructions) == "Use model 6.2.")
        // The same persona under an old notes block is no edit: nothing to adopt, nothing to send.
        let same = TeamSync.plan(local: member(persona: "Use model 6.2.", notes: "x"), synced: nil, server: member(instructions: old, revision: 9))
        #expect(same.adopt == nil && same.send == nil)
    }

    @Test func twoMacsWithDifferentNotesConvergeAfterOneRound() {
        // Mac A wrote the bot with its notes; Mac B has the same persona under other notes.
        let written = member(persona: "Build things.", notes: "Notes of Mac A.", revision: 3)
        let macB = member(persona: "Build things.", notes: "Notes of Mac B.")
        let first = TeamSync.plan(local: macB, synced: nil, server: written)
        #expect(first.send == nil)
        // From then on Mac B's synced copy is the server's: neither side writes again.
        let next = TeamSync.plan(local: macB, synced: written, server: written)
        #expect(next.adopt == nil && next.send == nil)
        let macA = member(persona: "Build things.", notes: "Notes of Mac A.")
        #expect(TeamSync.plan(local: macA, synced: written, server: written).send == nil)
        // An edit to the persona sends the persona with this Mac's notes.
        let edited = member(persona: "Build better things.", notes: "Notes of Mac B.")
        #expect(TeamSync.plan(local: edited, synced: written, server: written).send?.fields.instructions == edited.instructions)
        #expect(TeamSync.conflicts(local: edited, synced: written, server: written).isEmpty)
    }

    // MARK: The app's writes when it cannot read the server, and a bot removed there

    @MainActor private func store(_ handler: @escaping MockHTTPProtocol.Handler) -> (AppStore, HerdrServer, String) {
        let http = MockHTTPProtocol.serve(handler)
        let store = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
        let server = HerdrServer(id: HerdrServer.defaultID, name: "Fixture", kind: .address, address: "http://\(http.host)")
        store.saveHerdrServer(server, token: "fixture")
        store.herdrClientSetup = { $0.session = http.session; $0.following = .polling }
        return (store, server, http.host)
    }

    @MainActor @Test func aBotSentWithoutReadingTheServerCannotOverwriteIt() async throws {
        let writes = AwaitableLog<Data>()
        let (store, server, _) = store { request in
            switch (request.httpMethod, request.url?.path) {
            case (_, "/api/workspace"): return (200, ["core": "c", "agents": [], "templates": []])
            case ("GET", "/api/bots"): return (503, [:])
            case ("POST", "/api/bots"):
                if let data = request.bodyData { writes.append(data) }
                return (200, [:])
            default: return (404, [:])
            }
        }
        store.bots = [Bot(name: "Builder", persona: "Use model 6.1.", backend: .herdr)]
        _ = try await store.ensureTeam(server)
        let body = try #require(writes.all.first.flatMap { Self.object($0) })
        let sent = try #require((body["bots"] as? [[String: Any]])?.first)
        let revision = sent["base_revision"] as? Int
        // Revision 0: an existing bot refuses whatever differs (the server's copy wins); a new bot is created.
        #expect(revision == 0)
    }

    @MainActor @Test func aBotRemovedOnTheServerIsNotRegisteredAgainAndIsShown() async throws {
        let listed = LockedValue(true)
        let writes = AwaitableLog<Data>()
        let bot = Bot(name: "Builder", persona: "Use model 6.1.", backend: .herdr)
        let id = bot.id.uuidString.lowercased()
        let (store, server, host) = store { request in
            switch (request.httpMethod, request.url?.path) {
            case (_, "/api/workspace"): return (200, ["core": "c", "agents": [], "templates": []])
            case ("GET", "/api/bots"):
                return (200, ["bots": listed.current ? [["id": id, "name": "Builder", "agent_name": "builder", "template": "",
                    "model": "", "instructions": "Use model 6.1.", "projects": [], "main": false, "takes_messages": true,
                    "takes_initiative": true, "notifications": true, "revision": 3]] : []])
            case ("POST", "/api/bots"):
                if let data = request.bodyData { writes.append(data) }
                return (200, [:])
            default: return (404, [:])
            }
        }
        store.bots = [bot]
        #expect(try await store.ensureTeam(server))
        #expect(TeamSync.copies(in: store.defaults, server: server.id)[id] != nil)
        // Removed on the server: the next read does not list it.
        _ = listed.swap(false)
        store.teamFeedRevisions[server.id] = [:]
        #expect(try await store.ensureTeam(server))
        #expect(try await store.ensureTeam(server))
        #expect(writes.all.isEmpty, "a bot removed on the server is not registered again")
        #expect(store.bots.contains { $0 === bot })
        #expect(store.teamSyncNotice(for: bot) == "Removed on the server: Builder")
        let reads = MockHTTPProtocol.recorded(host).filter { $0.httpMethod == "GET" && $0.url?.path == "/api/bots" }.count
        #expect(try await store.ensureTeam(server))
        #expect(MockHTTPProtocol.recorded(host).filter { $0.httpMethod == "GET" && $0.url?.path == "/api/bots" }.count == reads)
    }

    @MainActor @Test func aKeptEditNoticeStaysUntilDismissedOrADayHasPassed() async throws {
        let row = LockedValue<Data?>(nil)
        let (store, server, _) = store { request in
            switch (request.httpMethod, request.url?.path) {
            case (_, "/api/workspace"): return (200, ["core": "c", "agents": [], "templates": []])
            case ("GET", "/api/bots"): return (200, ["bots": Self.object(row.current).map { [$0] } ?? []])
            case ("POST", "/api/bots"):
                guard let sent = (Self.object(request.bodyData)?["bots"] as? [[String: Any]])?.first else { return (422, [:]) }
                var bot = Self.object(row.current) ?? ["revision": 0]
                for (key, value) in sent where key != "base_revision" && key != "base" { bot[key] = value }
                bot["revision"] = (bot["revision"] as? Int ?? 0) + 1
                _ = row.swap(try? JSONSerialization.data(withJSONObject: bot))
                return (200, ["bots": [bot]])
            default: return (404, [:])
            }
        }
        let bot = Bot(name: "Builder", persona: "Use model 6.1.", backend: .herdr)
        store.bots = [bot]
        #expect(try await store.ensureTeam(server))
        // Both change the model.
        var edited = try #require(Self.object(row.current))
        edited["model"] = "server-model"
        edited["revision"] = (edited["revision"] as? Int ?? 0) + 1
        _ = row.swap(try JSONSerialization.data(withJSONObject: edited))
        store.teamFeedRevisions[server.id] = [bot.id.uuidString.lowercased(): Int64(edited["revision"] as? Int ?? 0)]
        store.setHerdrModel("my-model", for: bot)
        #expect(try await store.ensureTeam(server))
        #expect(store.herdrModel(for: bot) == "my-model")
        #expect(Self.object(row.current)?["model"] as? String == "my-model")
        // Sent and taken, and still said: the person sees it until they dismiss it.
        let kept = "Changed on the server too — kept yours (model)."
        #expect(store.teamSyncNotice(for: bot) == kept)
        #expect(try await store.ensureTeam(server))
        #expect(store.teamSyncNotice(for: bot) == kept, "a later round does not clear it")
        store.dismissTeamSyncNotice(for: bot)
        #expect(store.teamSyncNotice(for: bot) == nil)
        // Or a day passes.
        store.showTeamSyncNotice(kept, for: bot)
        let start = Date()
        store.now = { start.addingTimeInterval(23 * 3600) }
        #expect(store.teamSyncNotice(for: bot) == kept)
        store.now = { start.addingTimeInterval(25 * 3600) }
        #expect(store.teamSyncNotice(for: bot) == nil)
    }

    @Test func aPersonaThatOpensLikeANoteIsKeptWholeWithoutANotesBlock() {
        let persona = "For a model change, ask Jarvis first.\n\nStanding operational approvals: none, ask the person."
        #expect(TeamSync.persona(of: persona) == persona)
        let paragraph = "You build things.\n\nFor a model change, ask Jarvis first."
        #expect(TeamSync.persona(of: paragraph) == paragraph)
        // With the notes block of an older app after it, the notes are cut off.
        let older = TeamSync.persona(of: paragraph + "\n\n\(HerdrBackend.operationalMarker) x\n\n\(HerdrBackend.choiceMarker): y")
        #expect(older.hasPrefix("You build things.") && !older.contains(HerdrBackend.operationalMarker) && !older.contains(HerdrBackend.choiceMarker))
    }

    @MainActor @Test func aBotRemovedOnTheServerThatThisMacNeverReadIsNotRestored() async throws {
        let writes = AwaitableLog<Data>()
        let bot = Bot(name: "Builder", persona: "Use model 6.1.", backend: .herdr)
        let id = bot.id.uuidString.lowercased()
        let (store, server, _) = store { request in
            switch (request.httpMethod, request.url?.path) {
            case (_, "/api/workspace"): return (200, ["core": "c", "agents": [], "templates": []])
            case ("GET", "/api/bots"): return (200, ["bots": []])
            case ("POST", "/api/bots"):
                if let data = request.bodyData { writes.append(data) }
                return (200, ["bots": [], "conflicts": [["id": id, "conflict": true, "removed": true, "bot": ["id": id, "name": "Builder",
                    "agent_name": "builder", "template": "", "model": "", "instructions": "Use model 6.1.", "projects": [],
                    "main": false, "takes_messages": true, "takes_initiative": true, "notifications": true, "revision": 4]]]])
            default: return (404, [:])
            }
        }
        store.bots = [bot]
        _ = try await store.ensureTeam(server)
        #expect(writes.all.count == 1)
        #expect(store.teamSyncNotice(for: bot) == "Removed on the server: Builder")
        _ = try await store.ensureTeam(server)
        #expect(writes.all.count == 1, "not sent again")
        #expect(store.bots.contains { $0 === bot })
    }
}
