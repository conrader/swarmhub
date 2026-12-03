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
        #expect(serverInstructions() == changed && store.teamKeptEdits[bot.id] == nil)
    }
}
