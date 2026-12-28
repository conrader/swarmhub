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

    @MainActor @Test func aChangedAboutYouReachesTheServerOnceUnderItsPersona() async throws {
        let row = LockedValue<Data?>(nil)
        let writes = AwaitableLog<Data>()
        let (store, server, _) = store { request in
            switch (request.httpMethod, request.url?.path) {
            case (_, "/api/workspace"): return (200, ["core": "c", "agents": [], "templates": []])
            case ("GET", "/api/bots"): return (200, ["bots": Self.object(row.current).map { [$0] } ?? []])
            case ("POST", "/api/bots"):
                guard let sent = (Self.object(request.bodyData)?["bots"] as? [[String: Any]])?.first,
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
        let bot = Bot(name: "Builder", persona: "Use model 6.1.", backend: .herdr)
        let id = bot.id.uuidString.lowercased()
        store.bots = [bot]
        #expect(try await store.ensureTeam(server))
        #expect(writes.all.count == 1)
        // Edited on the server.
        var edited = try #require(Self.object(row.current))
        edited["instructions"] = (edited["instructions"] as? String ?? "").replacingOccurrences(of: "6.1", with: "6.2")
        edited["revision"] = (edited["revision"] as? Int ?? 0) + 1
        _ = row.swap(try JSONSerialization.data(withJSONObject: edited))
        store.teamFeedRevisions[server.id] = [id: Int64(edited["revision"] as? Int ?? 0)]
        // About you changes on this Mac.
        store.aboutYou = "Goes by Sam."
        #expect(try await store.ensureTeam(server))
        try #require(writes.all.count == 2)
        let sent = try #require(Self.object(writes.all[1]))
        #expect(Set(sent.keys) == ["id", "instructions", "base_revision", "base"])
        let instructions = try #require(sent["instructions"] as? String)
        #expect(TeamSync.persona(of: instructions) == "Use model 6.2." && instructions.contains("Goes by Sam."))
        #expect(bot.persona == "Use model 6.2.")
        // Nothing changed since: nothing is sent again.
        #expect(try await store.ensureTeam(server))
        #expect(try await store.ensureTeam(server))
        #expect(writes.all.count == 2)
    }

    @MainActor @Test func aBotRemovedOnTheServerInAnEarlierBatchIsNotSentAgain() async throws {
        let posts = AwaitableLog<Data>()
        let bots = (0..<25).map { Bot(name: "Bot \($0)", persona: "Build things carefully. " + String(repeating: "word ", count: 1_300), backend: .herdr) }
        let first = bots[0].id.uuidString.lowercased()
        let (store, server, _) = store { request in
            switch (request.httpMethod, request.url?.path) {
            case (_, "/api/workspace"): return (200, ["core": "c", "agents": [], "templates": []])
            case ("GET", "/api/bots"): return (200, ["bots": []])
            case ("POST", "/api/bots"):
                guard let data = request.bodyData else { return (422, [:]) }
                posts.append(data)
                let ids = ((Self.object(data)?["bots"] as? [[String: Any]]) ?? []).compactMap { $0["id"] as? String }
                // The first bot was removed on the server: its batch says so, the later one does not.
                guard ids.contains(first) else { return (200, ["bots": []]) }
                return (200, ["bots": [], "conflicts": [["id": first, "conflict": true, "removed": true, "bot": ["id": first, "name": "Bot 0",
                    "agent_name": "bot-0", "template": "", "model": "", "instructions": "x", "projects": [], "main": false,
                    "takes_messages": true, "takes_initiative": true, "notifications": true, "revision": 4]]]])
            default: return (404, [:])
            }
        }
        store.bots = bots
        _ = try await store.ensureTeam(server)
        let firstRound = posts.all.count
        #expect(firstRound >= 2, "the bots go in more than one batch")
        _ = try await store.ensureTeam(server)
        let resent = posts.all.dropFirst(firstRound).contains { data in
            ((Self.object(data)?["bots"] as? [[String: Any]]) ?? []).contains { $0["id"] as? String == first }
        }
        #expect(!resent, "a bot removed on the server is not sent again")
        #expect(store.teamSyncNotice(for: bots[0]) == "Removed on the server: Bot 0")
    }

    // MARK: The bot's own instructions, apart from the notes each Mac adds

    private func member(persona: String, notes: String, revision: Int64? = nil) -> Member {
        member(instructions: TeamSync.instructions(persona: persona, notes: notes), revision: revision)
    }

    @Test func aServerEditUnderOtherNotesAdoptsOnlyThePersona() throws {
        let synced = member(persona: "Use model 6.1.", notes: "Choice cards for the person: old wording.", revision: 4)
        let server = member(persona: "Use model 6.2.", notes: "Choice cards for the person: another Mac's wording.", revision: 5)
        let local = member(persona: "Use model 6.1.", notes: "Choice cards for the person: this Mac's wording.")
        // This Mac sent its notes before: another Mac's notes on the server are no change of this Mac's.
        let plan = TeamSync.plan(local: local, synced: synced, server: server, notesSent: "Choice cards for the person: this Mac's wording.")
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
        #expect(TeamSync.persona(of: try #require(plan.adopt).instructions) == "Use model 6.2.")
        // The server's persona is kept; this Mac's notes, never sent from it, go after it once.
        let rewritten = TeamSync.instructions(persona: "Use model 6.2.", notes: "\(HerdrBackend.choiceMarker): new wording.")
        #expect(plan.send?.fields == TeamSync.Fields(instructions: rewritten))
        #expect(plan.send?.base == TeamSync.Fields(instructions: old) && plan.send?.baseRevision == 9)
        // The same persona under an old notes block is no edit of it: nothing to adopt, only the notes go.
        let same = TeamSync.plan(local: member(persona: "Use model 6.2.", notes: "x"), synced: nil, server: member(instructions: old, revision: 9))
        #expect(same.adopt == nil && same.send?.fields == TeamSync.Fields(instructions: TeamSync.instructions(persona: "Use model 6.2.", notes: "x")))
    }

    @Test func twoMacsWithDifferentNotesConverge() {
        // Mac A wrote the bot with its notes; Mac B has the same persona under other notes and never sent them.
        var server = member(persona: "Build things.", notes: "Notes of Mac A.", revision: 3)
        var notes = ["Notes of Mac A.", "Notes of Mac B."]
        var copies: [TeamSync.Copy?] = [TeamSync.Copy(member: server, notesSent: "Notes of Mac A."), nil]
        var writes: [Int] = []
        // One round of a Mac, as `absorbTeam` does it: plan, send, then read the server's answer back.
        func round(_ mac: Int) {
            let local = member(persona: "Build things.", notes: notes[mac])
            let plan = TeamSync.plan(local: local, synced: copies[mac]?.member, server: server, notesSent: copies[mac]?.notesSent)
            copies[mac] = TeamSync.Copy(member: server, notesSent: plan.notesSent)
            guard let send = plan.send else { return }
            #expect(send.base?.instructions == server.instructions && send.baseRevision == server.revision)
            writes.append(mac)
            server.instructions = send.fields.instructions ?? server.instructions
            server.revision = (server.revision ?? 0) + 1
            let answer = TeamSync.plan(local: local, synced: copies[mac]?.member, server: server, notesSent: copies[mac]?.notesSent)
            #expect(answer.send == nil && answer.adopt == nil)
            copies[mac] = TeamSync.Copy(member: server, notesSent: answer.notesSent)
        }
        for _ in 0..<4 { round(0); round(1) }
        // Mac B sends its notes once. Mac A's notes did not change since it sent them, so it does not answer.
        #expect(writes == [1])
        #expect(TeamSync.notes(of: server.instructions) == "Notes of Mac B.")
        #expect(TeamSync.persona(of: server.instructions) == "Build things.")
        // Mac A's notes change (an app update, About you): it sends once, and Mac B does not answer.
        notes[0] = "New notes of Mac A."
        for _ in 0..<4 { round(0); round(1) }
        #expect(writes == [1, 0])
        #expect(TeamSync.notes(of: server.instructions) == "New notes of Mac A.")
        // An edit to the persona sends the persona with this Mac's notes.
        let written = server
        let edited = member(persona: "Build better things.", notes: "Notes of Mac B.")
        #expect(TeamSync.plan(local: edited, synced: written, server: written, notesSent: "Notes of Mac B.").send?.fields.instructions == edited.instructions)
        #expect(TeamSync.conflicts(local: edited, synced: written, server: written).isEmpty)
    }

    @Test func notesUnderALongServerPersonaFitAndAreSentOnce() throws {
        // The server's persona leaves too little room for all of this Mac's notes: what is sent is cut to the
        // server's limit, and once the server holds it, nothing is sent again.
        let persona = String(repeating: "Build things. ", count: 700)
        let notes = String(repeating: "About you: plenty. ", count: 300)
        let server = member(persona: persona, notes: "Old.", revision: 5)
        let local = member(persona: persona, notes: notes)
        let send = try #require(TeamSync.plan(local: local, synced: server, server: server, notesSent: "Old.").send)
        let sent = try #require(send.fields.instructions)
        #expect(sent.utf8.count <= 12 * 1024 && TeamSync.persona(of: sent) == TeamSync.persona(of: server.instructions))
        var taken = server; taken.instructions = sent; taken.revision = 6
        let after = TeamSync.plan(local: local, synced: taken, server: taken, notesSent: "Old.")
        #expect(after.send == nil && after.notesSent == TeamSync.notes(of: local.instructions))
    }

    @Test func aNotesChangeSendsTheServersPersonaWithTheNewNotes() throws {
        // About you changed on this Mac; the persona did not. The server's persona was edited meanwhile.
        let synced = member(persona: "Use model 6.1.", notes: "About you: old.", revision: 4)
        let server = member(persona: "Use model 6.2.", notes: "About you: old.", revision: 5)
        let local = member(persona: "Use model 6.1.", notes: "About you: new.")
        let plan = TeamSync.plan(local: local, synced: synced, server: server, notesSent: "About you: old.")
        let send = try #require(plan.send)
        #expect(send.fields == TeamSync.Fields(instructions: TeamSync.instructions(persona: "Use model 6.2.", notes: "About you: new.")))
        #expect(send.baseRevision == 5 && send.base == TeamSync.Fields(instructions: server.instructions))
        #expect(TeamSync.persona(of: try #require(plan.adopt).instructions) == "Use model 6.2.", "the server's persona is adopted, not overwritten")
        #expect(TeamSync.conflicts(local: local, synced: synced, server: server).isEmpty)
        #expect(plan.notesSent == "About you: old.", "recorded once the server has them")
        // Unchanged notes send nothing, whatever notes the server holds.
        let adopted = member(persona: "Use model 6.2.", notes: "About you: new.")
        #expect(TeamSync.plan(local: adopted, synced: server, server: server, notesSent: "About you: new.").send == nil)
        // The server has them: recorded as sent.
        let taken = member(persona: "Use model 6.2.", notes: "About you: new.", revision: 6)
        #expect(TeamSync.plan(local: adopted, synced: taken, server: taken, notesSent: "About you: old.").notesSent == "About you: new.")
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
        let instructions = LockedValue("Use model 6.1.")
        let writes = AwaitableLog<Data>()
        let bot = Bot(name: "Builder", persona: "Use model 6.1.", backend: .herdr)
        let id = bot.id.uuidString.lowercased()
        let row: @Sendable (Int) -> [String: Any] = { revision in
            ["id": id, "name": "Builder", "agent_name": "builder", "template": "", "model": "", "instructions": instructions.current,
             "projects": [], "main": false, "takes_messages": true, "takes_initiative": true, "notifications": true, "revision": revision]
        }
        let (store, server, host) = store { request in
            switch (request.httpMethod, request.url?.path) {
            case (_, "/api/workspace"): return (200, ["core": "c", "agents": [], "templates": []])
            case ("GET", "/api/bots"): return (200, ["bots": listed.current ? [row(3 + writes.all.count)] : []])
            case ("POST", "/api/bots"):
                if let data = request.bodyData { writes.append(data) }
                // The first round writes this Mac's notes under the server's persona, once.
                if let sent = (Self.object(request.bodyData)?["bots"] as? [[String: Any]])?.first?["instructions"] as? String {
                    _ = instructions.swap(sent)
                }
                return (200, ["bots": listed.current ? [row(3 + writes.all.count)] : []])
            default: return (404, [:])
            }
        }
        store.bots = [bot]
        #expect(try await store.ensureTeam(server))
        #expect(TeamSync.copies(in: store.defaults, server: server.id)[id] != nil)
        #expect(writes.all.count == 1 && TeamSync.persona(of: instructions.current) == "Use model 6.1.")
        // Removed on the server: the next read does not list it.
        _ = listed.swap(false)
        store.teamFeedRevisions[server.id] = [:]
        #expect(try await store.ensureTeam(server))
        #expect(try await store.ensureTeam(server))
        #expect(writes.all.count == 1, "a bot removed on the server is not registered again")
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

    @MainActor @Test func serverCreatedBotIsImportedWithoutOverwriteOrRemovalAndAdoptsUpdates() async throws {
        let jarvis = Bot(name: "Jarvis", persona: "Coordinate the team.", backend: .herdr)
        let jarvisID = jarvis.id.uuidString.lowercased()
        let jetID = UUID()
        let jetKey = jetID.uuidString.lowercased()
        let removedKey = UUID().uuidString.lowercased()
        let serverBots = LockedValue<Data?>(nil)
        let writes = AwaitableLog<Data>()
        let removals = LockedTrace()
        let encodeBots: @Sendable ([[String: Any]]) -> Data? = { list in
            try? JSONSerialization.data(withJSONObject: list)
        }
        let decodeBots: @Sendable (Data?) -> [[String: Any]] = { data in
            (data.flatMap { try? JSONSerialization.jsonObject(with: $0) as? [[String: Any]] }) ?? []
        }
        let (store, server, _) = store { request in
            let path = request.url?.path ?? ""
            if path.hasSuffix("/remove") {
                removals.add(path)
                return (200, [:])
            }
            switch (request.httpMethod, path) {
            case (_, "/api/workspace"): return (200, ["core": "c", "agents": [], "templates": []])
            case ("GET", "/api/bots"): return (200, ["bots": decodeBots(serverBots.current)])
            case ("POST", "/api/bots"):
                guard let body = Self.object(request.bodyData), let sent = body["bots"] as? [[String: Any]],
                      let data = request.bodyData else { return (422, [:]) }
                writes.append(data)
                var current = decodeBots(serverBots.current)
                for row in sent {
                    guard let id = row["id"] as? String else { continue }
                    if let idx = current.firstIndex(where: { $0["id"] as? String == id }) {
                        var updated = current[idx]
                        for (k, v) in row where k != "base_revision" && k != "base" { updated[k] = v }
                        updated["revision"] = (updated["revision"] as? Int ?? 0) + 1
                        current[idx] = updated
                    } else {
                        var created = row
                        created.removeValue(forKey: "base_revision")
                        created.removeValue(forKey: "base")
                        created["revision"] = 1
                        current.append(created)
                    }
                }
                _ = serverBots.swap(encodeBots(current))
                return (200, ["bots": current])
            default: return (404, [:])
            }
        }
        // Jarvis has the avatar the server's new bot would derive from its id.
        let derived = GrokDefaultLook.mark(for: jetKey)
        jarvis.avatarMark = derived
        store.bots = [jarvis]
        store.setCanManageBots(jarvis, true)
        store.removedBots[server.id] = [removedKey]
        #expect(try await store.ensureTeam(server))
        #expect(writes.all.count == 1)

        // Server creates JetClerk directly (e.g. via MCP bot_create from mobile or desktop) and also still lists a locally-removed bot.
        let jetRow: [String: Any] = [
            "id": jetKey,
            "name": "JetClerk",
            "agent_name": "jetclerk-abcdef",
            "template": "swarmhub-codex",
            "model": "custom-model-1",
            "instructions": "Handle flight ops.",
            "projects": [7],
            "main": false,
            "takes_messages": true,
            "takes_initiative": true,
            "notifications": true,
            "document_read_only": true,
            "revision": 1
        ]
        let removedRow: [String: Any] = [
            "id": removedKey,
            "name": "OldDeleted",
            "agent_name": "olddeleted-123456",
            "template": "swarmhub-codex",
            "model": "custom-model-1",
            "instructions": "Already removed locally.",
            "projects": [],
            "main": false,
            "takes_messages": true,
            "takes_initiative": true,
            "notifications": true,
            "revision": 1
        ]
        var list = decodeBots(serverBots.current)
        list.append(contentsOf: [jetRow, removedRow])
        _ = serverBots.swap(encodeBots(list))
        store.teamFeedRevisions[server.id] = [jarvisID: 1, jetKey: 1, removedKey: 1]

        // Next sync reads /api/bots, imports JetClerk, skips the locally removed bot, and sends zero POSTs or /remove calls.
        #expect(try await store.ensureTeam(server))
        #expect(writes.all.count == 1)
        #expect(removals.read().isEmpty)
        let imported = try #require(store.bots.first { $0.id == jetID })
        #expect(!store.bots.contains { $0.id.uuidString.lowercased() == removedKey })
        #expect(imported.name == "JetClerk")
        #expect(imported.herdrAgentName == "jetclerk-abcdef")
        #expect(imported.avatarMark != nil && imported.avatarMark != derived && imported.avatarLook != jarvis.avatarLook, "an avatar no other bot has")
        #expect(store.unsettledAvatars == [jetID], "one the server's layout has for it still comes first")
        #expect(imported.persona == "Handle flight ops.")
        #expect(store.herdrTemplate(for: imported) == "swarmhub-codex")
        #expect(store.herdrModel(for: imported) == "custom-model-1")
        #expect(imported.documentReadOnly)
        #expect(store.bridgeCoordinates(imported))
        #expect(TeamSync.copies(in: store.defaults, server: server.id)[jetKey]?.member.revision == 1)

        // Subsequent syncs (including after simulated restart with empty teamSynced) neither delete nor overwrite JetClerk.
        #expect(try await store.ensureTeam(server))
        store.teamSynced[server.id] = nil
        #expect(try await store.ensureTeam(server))
        #expect(writes.all.count == 1)
        #expect(removals.read().isEmpty)
        #expect(store.bots.contains { $0.id == jetID })

        // Server updates JetClerk's instructions and model (revision 2): Mac adopts the update cleanly without posting back.
        var updatedList = decodeBots(serverBots.current)
        if let idx = updatedList.firstIndex(where: { $0["id"] as? String == jetKey }) {
            updatedList[idx]["instructions"] = "Handle international flight ops."
            updatedList[idx]["model"] = "custom-model-2"
            updatedList[idx]["revision"] = 2
        }
        _ = serverBots.swap(encodeBots(updatedList))
        store.teamFeedRevisions[server.id] = [jarvisID: 1, jetKey: 2, removedKey: 1]

        #expect(try await store.ensureTeam(server))
        #expect(writes.all.count == 1)
        #expect(imported.persona == "Handle international flight ops.")
        #expect(store.herdrModel(for: imported) == "custom-model-2")
        #expect(TeamSync.copies(in: store.defaults, server: server.id)[jetKey]?.member.revision == 2)
    }

    @MainActor @Test func localDocumentReadOnlyToggleFalseIsPreservedOnSync() async throws {
        let bot = Bot(name: "Reader", persona: "Read docs.", backend: .herdr)
        bot.documentReadOnly = true
        let id = bot.id.uuidString.lowercased()
        let serverRow: @Sendable () -> [String: Any] = {
            [
                "id": id,
                "name": "Reader",
                "agent_name": "reader-123456",
                "template": "t",
                "model": "m",
                "instructions": "Read docs.",
                "projects": [],
                "main": false,
                "takes_messages": true,
                "takes_initiative": true,
                "notifications": true,
                "document_read_only": true,
                "revision": 2
            ]
        }
        let (store, server, _) = store { request in
            switch (request.httpMethod, request.url?.path) {
            case (_, "/api/workspace"): return (200, ["core": "c", "agents": [], "templates": []])
            case ("GET", "/api/bots"): return (200, ["bots": [serverRow()]])
            case ("POST", "/api/bots"): return (200, ["bots": [serverRow()]])
            default: return (404, [:])
            }
        }
        store.bots = [bot]
        #expect(try await store.ensureTeam(server))
        #expect(bot.documentReadOnly)

        // Person toggles documentReadOnly locally from true to false; next sync must not clobber it back to true.
        bot.documentReadOnly = false
        store.teamSynced[server.id] = nil
        store.teamFeedRevisions[server.id] = [id: 2]
        #expect(try await store.ensureTeam(server))
        #expect(!bot.documentReadOnly)
    }

    @MainActor @Test func uppercaseRevisionKeyNormalizesKnownAndRemovedBots() async throws {
        let jarvis = Bot(name: "Jarvis", persona: "Coordinate.", backend: .herdr)
        let jarvisKey = jarvis.id.uuidString.lowercased()
        let removedKey = UUID().uuidString.lowercased()
        let reads = LockedTrace()
        let jarvisRow: @Sendable () -> [String: Any] = {
            [
                "id": jarvisKey,
                "name": "Jarvis",
                "agent_name": "jarvis-123456",
                "template": "t",
                "model": "m",
                "instructions": "Coordinate.",
                "projects": [],
                "main": true,
                "takes_messages": true,
                "takes_initiative": true,
                "notifications": true,
                "revision": 1
            ]
        }
        let (store, server, _) = store { request in
            switch (request.httpMethod, request.url?.path) {
            case (_, "/api/workspace"): return (200, ["core": "c", "agents": [], "templates": []])
            case ("GET", "/api/bots"):
                reads.add("GET")
                return (200, ["bots": [jarvisRow()]])
            case ("POST", "/api/bots"):
                return (200, ["bots": [jarvisRow()]])
            default: return (404, [:])
            }
        }
        store.bots = [jarvis]
        store.removedBots[server.id] = [removedKey]
        #expect(try await store.ensureTeam(server))
        let readsAfterInitial = reads.read().count

        // Uppercase UUID revision key for an already-removed bot must normalize and NOT trigger a full GET /api/bots read.
        store.teamSynced[server.id] = nil
        store.teamFeedRevisions[server.id] = [jarvisKey: 1, removedKey.uppercased(): 1]
        #expect(try await store.ensureTeam(server))
        #expect(reads.read().count == readsAfterInitial)
    }

    @MainActor @Test func coldLaunchReadsDirectoryToImportServerBotsAndSkipServerRemovedBots() async throws {
        let jarvis = Bot(name: "Jarvis", persona: "Coordinate.", backend: .herdr)
        let removedTmp = Bot(name: "BenchFastV3Tmp", persona: "Benchmark.", backend: .herdr)
        let carMemoryID = UUID()
        let jarvisKey = jarvis.id.uuidString.lowercased()
        let removedKey = removedTmp.id.uuidString.lowercased()
        let carKey = carMemoryID.uuidString.lowercased()
        let postedIDs = LockedTrace()
        let jarvisRow: @Sendable () -> [String: Any] = {
            [
                "id": jarvisKey, "name": "Jarvis", "agent_name": "jarvis-123456",
                "template": "t", "model": "m", "instructions": "Coordinate.",
                "projects": [], "main": true, "takes_messages": true,
                "takes_initiative": true, "notifications": true, "revision": 1
            ]
        }
        let carRow: @Sendable () -> [String: Any] = {
            [
                "id": carKey, "name": "CarMemory", "agent_name": "carmemory-dbed53",
                "template": "t", "model": "m", "instructions": "Build CarMemory.",
                "projects": [], "main": false, "takes_messages": true,
                "takes_initiative": true, "notifications": true, "revision": 1
            ]
        }
        let (store, server, _) = store { request in
            switch (request.httpMethod, request.url?.path) {
            case (_, "/api/workspace"): return (200, ["core": "c", "agents": [], "templates": []])
            case ("GET", "/api/bots"): return (200, ["bots": [jarvisRow(), carRow()]])
            case ("POST", "/api/bots"):
                let bots = (Self.object(request.bodyData)?["bots"] as? [[String: Any]]) ?? []
                for row in bots { if let id = row["id"] as? String { postedIDs.add(id) } }
                return (200, ["bots": [jarvisRow(), carRow()]])
            default: return (404, [:])
            }
        }
        store.bots = [jarvis, removedTmp]
        // Simulate cold launch: UserDefaults has stale synced copies for Jarvis + removedTmp,
        // while in-memory teamFeedRevisions is empty (nil).
        let staleCopies: [String: TeamSync.Copy] = [
            jarvisKey: TeamSync.Copy(member: HerdrClient.TeamMember(
                id: jarvisKey, name: "Jarvis", agentName: "jarvis-123456", template: "t", model: "m",
                instructions: "Coordinate.", projects: [], main: true, takesMessages: true,
                takesInitiative: true, notifications: true, revision: 1
            )),
            removedKey: TeamSync.Copy(member: HerdrClient.TeamMember(
                id: removedKey, name: "BenchFastV3Tmp", agentName: "bench-123456", template: "t", model: "m",
                instructions: "Benchmark.", projects: [], main: false, takesMessages: true,
                takesInitiative: true, notifications: true, revision: 1
            ))
        ]
        TeamSync.save(staleCopies, in: store.defaults, server: server.id)
        store.aboutYou = "Updated notes triggering partial sync."

        #expect(try await store.ensureTeam(server))
        // Must have read /api/bots on cold launch: CarMemory imported, and removedTmp marked removed and never POSTed.
        #expect(store.bots.contains { $0.id == carMemoryID && $0.name == "CarMemory" })
        #expect(TeamSync.copies(in: store.defaults, server: server.id)[removedKey]?.removed == true)
        #expect(!postedIDs.read().contains(removedKey))
    }

    @MainActor @Test func syncTeamStillImportsHistoryAndServerBotsWhenRegistrationFails() async throws {
        let jarvis = Bot(name: "Jarvis", persona: "Coordinate.", backend: .herdr)
        let swarmhub = Bot(name: "SwarmHub", persona: "Build.", backend: .herdr)
        let carMemoryID = UUID()
        let jarvisKey = jarvis.id.uuidString.lowercased()
        let swarmhubKey = swarmhub.id.uuidString.lowercased()
        let carKey = carMemoryID.uuidString.lowercased()
        let jarvisRow: @Sendable () -> [String: Any] = {
            [
                "id": jarvisKey, "name": "Jarvis", "agent_name": "jarvis-123456",
                "template": "t", "model": "m", "instructions": "Coordinate.",
                "projects": [], "main": true, "takes_messages": true,
                "takes_initiative": true, "notifications": true, "revision": 1
            ]
        }
        let swarmhubRow: @Sendable () -> [String: Any] = {
            [
                "id": swarmhubKey, "name": "SwarmHub", "agent_name": "swarmhub-123456",
                "template": "t", "model": "m", "instructions": "Build.",
                "projects": [], "main": false, "takes_messages": true,
                "takes_initiative": true, "notifications": true, "revision": 1
            ]
        }
        let carRow: @Sendable () -> [String: Any] = {
            [
                "id": carKey, "name": "CarMemory", "agent_name": "carmemory-dbed53",
                "template": "t", "model": "m", "instructions": "Build CarMemory.",
                "projects": [], "main": false, "takes_messages": true,
                "takes_initiative": true, "notifications": true, "revision": 1
            ]
        }
        let (store, server, _) = store { request in
            switch (request.httpMethod, request.url?.path) {
            case (_, "/api/workspace"): return (200, ["core": "c", "agents": [], "templates": []])
            case ("GET", "/api/bots"): return (200, ["bots": [jarvisRow(), swarmhubRow(), carRow()]])
            case ("POST", "/api/bots"):
                // Simulate a hard 422 failure during team registration batch write.
                return (422, ["error": "This bot could not be saved: stale-id (Send a bot name of 1 to 40 characters.)"])
            case ("GET", "/api/bots/history"):
                return (200, [
                    "items": [
                        [
                            "id": 38247,
                            "bot": jarvisKey,
                            "kind": "message",
                            "code": "ask",
                            "text": "Urgent UX check (#10769)",
                            "at_ms": 1797697719757,
                            "unread": false,
                            "notify": false,
                            "message": [
                                "id": 10769,
                                "kind": "ask",
                                "state": "answered",
                                "text": "Urgent UX check (#10769)",
                                "wakes": true,
                                "from": ["id": jarvisKey, "name": "Jarvis"],
                                "to": ["id": swarmhubKey, "name": "SwarmHub"]
                            ]
                        ],
                        [
                            "id": 38248,
                            "bot": swarmhubKey,
                            "kind": "message",
                            "code": "ask",
                            "text": "Urgent UX check (#10769)",
                            "at_ms": 1797697719757,
                            "unread": false,
                            "notify": false,
                            "message": [
                                "id": 10769,
                                "kind": "ask",
                                "state": "answered",
                                "text": "Urgent UX check (#10769)",
                                "wakes": true,
                                "from": ["id": jarvisKey, "name": "Jarvis"],
                                "to": ["id": swarmhubKey, "name": "SwarmHub"]
                            ]
                        ]
                    ],
                    "more": false,
                    "bot_revisions": [jarvisKey: 1, swarmhubKey: 1, carKey: 1]
                ])
            default: return (404, [:])
            }
        }
        store.bots = [jarvis, swarmhub]

        await store.syncTeam(server)
        // Registration error is recorded, but history + server-created bot import MUST still succeed.
        #expect(store.teamErrors[server.id] != nil)
        #expect(store.bots.contains { $0.id == carMemoryID && $0.name == "CarMemory" })
        #expect(jarvis.messages.contains { $0.metadata["herdrExchangeID"] == "10769" })
        #expect(swarmhub.messages.contains { $0.metadata["herdrExchangeID"] == "10769" })
    }
}
