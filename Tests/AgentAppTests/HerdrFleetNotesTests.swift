import Foundation
import Testing
@testable import AgentApp

struct HerdrFleetNotesTests {
    @Test func theRouteJSONDecodesIntoNotes() throws {
        let json = Data(#"{"notes":[{"key":"deploy","text":"Deploys freeze on Friday.","author":"person","updated_ms":1700000000000},{"key":"models","text":"Default models: Codex gpt-6","author":"workspace","updated_ms":5}]}"#.utf8)
        let decoder = JSONDecoder(); decoder.keyDecodingStrategy = .convertFromSnakeCase
        let notes = try decoder.decode(HerdrFleetNotes.self, from: json).notes
        #expect(notes.count == 2)
        #expect(notes[0] == FleetNote(key: "deploy", text: "Deploys freeze on Friday.", author: "person", updatedMs: 1_700_000_000_000))
        #expect(notes[0].id == "deploy")
        #expect(!notes[0].isReadOnly)
        #expect(notes[1].isReadOnly)
        #expect(notes[0].updatedAt == Date(timeIntervalSince1970: 1_700_000_000))
    }

    @Test func aNoteSurvivesARoundTrip() throws {
        let note = FleetNote(key: "a-1", text: "One line.", author: "person", updatedMs: 42)
        let data = try JSONEncoder().encode(note)
        #expect(try JSONDecoder().decode(FleetNote.self, from: data) == note)
    }

    @Test func setAndClearBodiesMatchTheRoute() throws {
        let set = HerdrClient.fleetNoteBody(key: "deploy", text: "Freeze.")
        #expect(set["key"] as? String == "deploy" && set["text"] as? String == "Freeze.")
        let clear = HerdrClient.fleetNoteBody(key: "deploy", text: nil)
        #expect(clear["key"] as? String == "deploy")
        #expect(clear["text"] is NSNull)
        let wire = try JSONSerialization.data(withJSONObject: clear)
        #expect(try #require(String(data: wire, encoding: .utf8)).contains(#""text":null"#))
    }

    @Test func badInputGetsTheServersSentences() {
        let key = "A fleet note key is 1 to 32 lowercase letters, digits or dashes."
        let text = "A fleet note is one line of at most 300 characters."
        let reserved = "That fleet note key belongs to the workspace and cannot be set."
        #expect(HerdrFleetNotesSection.validationMessage(key: "", text: "x") == key)
        #expect(HerdrFleetNotesSection.validationMessage(key: "Upper", text: "x") == key)
        #expect(HerdrFleetNotesSection.validationMessage(key: String(repeating: "a", count: 33), text: "x") == key)
        #expect(HerdrFleetNotesSection.validationMessage(key: "ok", text: "  ") == text)
        #expect(HerdrFleetNotesSection.validationMessage(key: "ok", text: String(repeating: "a", count: 301)) == text)
        #expect(HerdrFleetNotesSection.validationMessage(key: "ok", text: "two\nlines") == text)
        #expect(HerdrFleetNotesSection.validationMessage(key: "ok", text: "[SwarmHub x") == text)
        #expect(HerdrFleetNotesSection.validationMessage(key: "models", text: "x") == reserved)
        let workspaceNote = FleetNote(key: "browser", text: "Held by Jarvis.", author: "workspace", updatedMs: 42)
        #expect(HerdrFleetNotesSection.validationMessage(key: "browser", text: "x", notes: [workspaceNote]) == reserved)
        #expect(HerdrFleetNotesSection.validationMessage(key: "ok-1", text: String(repeating: "a", count: 300)) == nil)
    }

    @Test func defaultModelsReadFromSettingsAndHideOnOlderServers() throws {
        let decoder = JSONDecoder(); decoder.keyDecodingStrategy = .convertFromSnakeCase
        let newer = try decoder.decode(HerdrBotSettings.self, from: Data(#"{"settings":{"ask_seconds":600,"default_models":{"codex":"gpt-6"}},"bounds":{}}"#.utf8))
        #expect(newer.settings.defaultModels == ["codex": "gpt-6"])
        let older = try decoder.decode(HerdrBotSettings.self, from: Data(#"{"settings":{"ask_seconds":600},"bounds":{}}"#.utf8))
        #expect(older.settings.defaultModels == nil)
    }

    // MARK: Trigger quiet period (0.8.156)

    @Test func theQuietPeriodReadsFromSettingsAndHidesOnOlderServers() throws {
        let decoder = JSONDecoder(); decoder.keyDecodingStrategy = .convertFromSnakeCase
        let newer = try decoder.decode(HerdrBotSettings.self, from: Data(#"{"settings":{"trigger_quiet_seconds":120,"trigger_quiet_max_seconds":600},"bounds":{}}"#.utf8))
        #expect(newer.settings.triggerQuietSeconds == 120 && newer.settings.triggerQuietMaxSeconds == 600)
        let older = try decoder.decode(HerdrBotSettings.self, from: Data(#"{"settings":{"ask_seconds":600},"bounds":{}}"#.utf8))
        #expect(older.settings.triggerQuietSeconds == nil)
        #expect(newer.triggerQuietChanged == nil && older.triggerQuietChanged == nil)
        let changed = try decoder.decode(HerdrBotSettings.self, from: Data(#"{"settings":{"trigger_quiet_seconds":300},"bounds":{},"trigger_quiet_changed":{"by":"Comms","bot":"comms-id","at_ms":1700000000000,"seconds":300,"max_seconds":600}}"#.utf8))
        #expect(changed.triggerQuietChanged == HerdrBotSettings.QuietChange(by: "Comms", atMs: 1_700_000_000_000))
        #expect(HerdrHelperDefaultsSection.quietChangedLine(changed.triggerQuietChanged)?.hasPrefix("Last changed by Comms, ") == true)
        #expect(HerdrHelperDefaultsSection.quietChangedLine(.init(by: "person", atMs: 0))?.hasPrefix("Last changed by you, ") == true)
        #expect(HerdrHelperDefaultsSection.quietChangedLine(nil) == nil)
        let body = HerdrClient.triggerQuietBody(seconds: 90)
        #expect(body.keys.sorted() == ["trigger_quiet_seconds"])
        #expect(body["trigger_quiet_seconds"] as? Int == 90)
    }

    @Test func theQuietPeriodGetsTheServersSentence() {
        let sentence = "trigger_quiet_seconds must be between 0 and 600."
        #expect(HerdrHelperDefaultsSection.quietSeconds("120") == 120)
        #expect(HerdrHelperDefaultsSection.quietSeconds(" 0 ") == 0)
        #expect(HerdrHelperDefaultsSection.quietSeconds("601") == nil)
        #expect(HerdrHelperDefaultsSection.quietSeconds("-1") == nil)
        #expect(HerdrHelperDefaultsSection.quietSeconds("two") == nil)
        #expect(HerdrHelperDefaultsSection.quietValidationMessage("601") == sentence)
        #expect(HerdrHelperDefaultsSection.quietValidationMessage("") == sentence)
        #expect(HerdrHelperDefaultsSection.quietValidationMessage("600") == nil)
    }

    @Test func defaultModelsDraftKeepsUnknownProgramsAndDropsBlanks() {
        var draft = HerdrDefaultModelsDraft(["codex": "gpt-6", "future": "x-1"])
        draft.set("claude", " opus-5 ")
        draft.set("codex", "  ")
        #expect(draft.models == ["claude": "opus-5", "future": "x-1"])
        #expect(HerdrDefaultModelsDraft.validationMessage(program: "codex", model: "gpt 6") != nil)
        #expect(HerdrDefaultModelsDraft.validationMessage(program: "codex", model: String(repeating: "x", count: 65)) != nil)
        #expect(HerdrDefaultModelsDraft.validationMessage(program: "codex", model: "gpt-6") == nil)
        #expect(HerdrDefaultModelsDraft.validationMessage(program: "codex", model: "") == nil)
        #expect(HerdrClient.defaultModelsBody(["codex": "gpt-6"])["default_models"] as? [String: String] == ["codex": "gpt-6"])
    }

    // MARK: Quota fallback (Task 10)

    @Test func theDirectoryDecodesAQuotaFallbackAndOlderServersHaveNone() throws {
        let decoder = JSONDecoder(); decoder.keyDecodingStrategy = .convertFromSnakeCase
        let json = Data(#"{"bots":[{"id":"a","name":"A","fallback":true,"quota_fallback":{"to":{"template":"swarmhub-codex","model":"gpt-6.2-sol"},"until":1700000000000,"provider":"Antigravity"}},{"id":"b","fallback":false,"quota_fallback":null},{"id":"c","quota_fallback":{"to":null,"until":5,"provider":"Codex"}}],"main":"a"}"#.utf8)
        let bots = try decoder.decode(HerdrTeamDirectory.self, from: json).bots
        #expect(bots[0].quotaFallback == HerdrQuotaFallback(to: .init(template: "swarmhub-codex", model: "gpt-6.2-sol"), until: 1_700_000_000_000, provider: "Antigravity"))
        #expect(bots[0].fallback == true)
        #expect(bots[1].quotaFallback == nil && bots[1].fallback == false)
        #expect(bots[2].quotaFallback?.to == nil)
        let older = try decoder.decode(HerdrTeamDirectory.self, from: Data(#"{"bots":[{"id":"a","name":"A"}]}"#.utf8))
        #expect(older.bots[0].quotaFallback == nil && older.bots[0].fallback == nil)
        // A server built before the directory took the feed's spelling still decodes.
        let camel = try decoder.decode(HerdrTeamDirectory.self, from: Data(#"{"bots":[{"id":"a","quotaFallback":{"to":null,"until":5,"provider":"Codex"}}]}"#.utf8))
        #expect(camel.bots[0].quotaFallback?.provider == "Codex")
    }

    @Test func theFallbackLineHasTheExactWords() throws {
        let zone = try #require(TimeZone(identifier: "Europe/Warsaw"))
        let now = Date(timeIntervalSince1970: 1_700_000_000) // 23:13 in Warsaw
        let until = Int64((now.timeIntervalSince1970 + 3 * 3600) * 1000) // 02:13 the next day
        let codex = HerdrQuotaFallback(to: .init(template: "swarmhub-codex", model: "gpt-6.2-sol"), until: until, provider: "Antigravity")
        #expect(codex.line(templateLabel: "Codex", now: now, timeZone: zone) == "On gpt-6.2-sol until Antigravity's quota resets (02:13)")
        // A template without a model is named by its program.
        let bare = HerdrQuotaFallback(to: .init(template: "swarmhub-claude", model: ""), until: until, provider: "Codex")
        #expect(bare.line(templateLabel: "Claude", now: now, timeZone: zone) == "On Claude until Codex's quota resets (02:13)")
        #expect(bare.line(templateLabel: nil, now: now, timeZone: zone) == "On swarmhub-claude until Codex's quota resets (02:13)")
        // More than a day away, or no time at all: no time rather than a wrong one.
        let far = HerdrQuotaFallback(to: codex.to, until: until + 22 * 3_600_000, provider: "Antigravity")
        #expect(far.line(templateLabel: nil, now: now, timeZone: zone) == "On gpt-6.2-sol until Antigravity's quota resets")
        let none = HerdrQuotaFallback(to: codex.to, until: nil, provider: "Antigravity")
        #expect(none.line(templateLabel: nil, now: now, timeZone: zone) == "On gpt-6.2-sol until Antigravity's quota resets")
        // A bot that waits (every fallback out) is on no model.
        #expect(HerdrQuotaFallback(to: nil, until: until, provider: "Codex").line(templateLabel: nil, now: now, timeZone: zone) == nil)
    }

    @Test func theModelChangeDetectorIgnoresAnAgentLaunchedByAFallback() {
        // The bot is set to Antigravity; its fallback agent runs on Codex.
        #expect(AppStore.herdrReplacesAgent(onFallback: false, autoPending: false, staleAuto: false, target: "swarmhub-antigravity", running: "swarmhub-codex", modelPending: false))
        #expect(!AppStore.herdrReplacesAgent(onFallback: true, autoPending: false, staleAuto: false, target: "swarmhub-antigravity", running: "swarmhub-codex", modelPending: false))
        #expect(!AppStore.herdrReplacesAgent(onFallback: true, autoPending: true, staleAuto: true, target: "swarmhub-antigravity", running: "swarmhub-codex", modelPending: true))
        #expect(!AppStore.herdrReplacesAgent(onFallback: false, autoPending: false, staleAuto: false, target: "swarmhub-codex", running: "swarmhub-codex", modelPending: false))
    }

    @Test func fallbackModelsReadFromSettingsAndHideOnOlderServers() throws {
        let decoder = JSONDecoder(); decoder.keyDecodingStrategy = .convertFromSnakeCase
        let newer = try decoder.decode(HerdrBotSettings.self, from: Data(#"{"settings":{"default_models":{},"fallback_models":[{"template":"swarmhub-codex","model":"gpt-6.2-sol"}]},"bounds":{}}"#.utf8))
        #expect(newer.settings.fallbackModels == [HerdrFallbackModel(template: "swarmhub-codex", model: "gpt-6.2-sol")])
        let older = try decoder.decode(HerdrBotSettings.self, from: Data(#"{"settings":{"ask_seconds":600},"bounds":{}}"#.utf8))
        #expect(older.settings.fallbackModels == nil)
        let body = HerdrClient.fallbackModelsBody([HerdrFallbackModel(template: "swarmhub-codex", model: "gpt-6.2-sol")])
        #expect(body.keys.sorted() == ["fallback_models"])
        #expect(body["fallback_models"] as? [[String: String]] == [["template": "swarmhub-codex", "model": "gpt-6.2-sol"]])
    }

    @Test func fallbackModelsDraftKeepsOrderAndGetsTheServersSentences() {
        var draft = HerdrFallbackModelsDraft([HerdrFallbackModel(template: "swarmhub-codex", model: "gpt-6.2-sol")])
        draft.add(template: "swarmhub-claude")
        draft.entries[1].model = " opus-5 "
        draft.move(from: 1, to: 0)
        #expect(draft.models == [HerdrFallbackModel(template: "swarmhub-claude", model: "opus-5"), HerdrFallbackModel(template: "swarmhub-codex", model: "gpt-6.2-sol")])
        #expect(draft.validationMessage == nil)
        draft.entries[0].model = "opus 5"
        #expect(draft.validationMessage == "fallback_models swarmhub-claude must be a model of at most 64 characters without spaces.")
        draft.entries[0].model = ""
        #expect(draft.validationMessage == "fallback_models swarmhub-claude must be a model of at most 64 characters without spaces.")
        draft.remove(at: 0)
        #expect(draft.validationMessage == nil)
        draft.entries[0].template = "Bad Name"
        #expect(draft.validationMessage == "fallback_models has no template \"Bad Name\".")
        var full = HerdrFallbackModelsDraft(Array(repeating: HerdrFallbackModel(template: "swarmhub-codex", model: "m"), count: 8))
        #expect(!full.canAdd)
        full.add(template: "swarmhub-codex")
        #expect(full.entries.count == 8)
    }

    @Test func aResetAlreadyPastDropsTheTime() {
        let now = Date(timeIntervalSince1970: 1_700_000_000)
        let past = HerdrQuotaFallback(to: .init(template: "swarmhub-codex", model: "gpt-6.2-sol"), until: 1_699_999_000_000, provider: "Claude")
        #expect(past.line(templateLabel: nil, now: now) == "On gpt-6.2-sol until Claude's quota resets")
    }

    /// The shape `POST /api/bots/{id}` answers (`routes::update`: `{"bot": Bot}`, the Bot serialized as is).
    @Test func theBotUpdateAnswerCarriesTheFallbackFlag() throws {
        let decoder = JSONDecoder(); decoder.keyDecodingStrategy = .convertFromSnakeCase
        let json = Data(#"{"bot":{"id":"b-1","name":"Gem","agent_name":"gem","main":false,"template":"swarmhub-antigravity","model":"g","instructions":"","projects":[],"may_message":true,"takes_messages":true,"takes_initiative":true,"sleeping":false,"notifications":true,"fallback":false,"read_through":0,"created_ms":1,"updated_ms":2}}"#.utf8)
        let answer = try decoder.decode(HerdrClient.QuotaFallbackAnswer.self, from: json)
        #expect(answer.bot.id == "b-1" && answer.bot.fallback == false)
        let older = try decoder.decode(HerdrClient.QuotaFallbackAnswer.self, from: Data(#"{"bot":{"id":"b-1","name":"Gem"}}"#.utf8))
        #expect(older.bot.fallback == nil)
    }

    @MainActor @Test func aReadingShowsOnTheBotsLine() {
        let store = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
        let gem = Bot(name: "Gem", backend: .herdr), other = Bot(name: "Other", backend: .herdr)
        store.bots = [gem, other]
        let server = store.herdrServer(for: gem)
        store.herdrTemplateLabels[server.id] = ["swarmhub-claude": "Claude"]
        let until = Int64((Date().timeIntervalSince1970 + 3600) * 1000)
        store.applyQuotaFallbacks([HerdrQuotaFallbackEntry(bot: gem.id.uuidString.lowercased(), fallback: true,
                                                           quotaFallback: .init(to: .init(template: "swarmhub-claude", model: ""), until: until, provider: "Antigravity")),
                                   HerdrQuotaFallbackEntry(bot: other.id.uuidString.lowercased(), fallback: false, quotaFallback: nil)], on: server)
        #expect(store.herdrFallbackLine(for: gem, now: Date())?.hasPrefix("On Claude until Antigravity's quota resets (") == true)
        #expect(store.herdrFallbackLine(for: other, now: Date()) == nil)
        #expect(store.usesQuotaFallback(gem) == true && store.usesQuotaFallback(other) == false)
        // The reading ends: the line goes.
        store.applyQuotaFallbacks([], on: server)
        #expect(store.herdrFallbackLine(for: gem, now: Date()) == nil && store.usesQuotaFallback(gem) == nil)
    }

    @MainActor @Test func thePollFillsTheFallbackFromTheHistoryFeed() async throws {
        let store = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
        let bot = Bot(name: "Gem", backend: .herdr)
        let id = bot.id.uuidString.lowercased()
        let feedHasFallbacks = LockedFlag(true)
        let http = MockHTTPProtocol.serve { request in
            switch request.url?.path {
            case "/api/workspace": return (200, ["core": "c", "agents": [], "templates": []])
            case "/api/bots": return request.httpMethod == "POST" ? (200, [:]) : (200, ["bots": []])
            case "/api/bots/history":
                var page: [String: Any] = ["items": [], "more": false]
                if feedHasFallbacks.value {
                    page["quota_fallbacks"] = [["bot": id, "fallback": true,
                                                "quota_fallback": ["to": ["template": "swarmhub-codex", "model": "gpt-6.2-sol"], "until": NSNull(), "provider": "Antigravity"]]]
                }
                return (200, page)
            default: return (404, [:])
            }
        }
        let server = HerdrServer(id: HerdrServer.defaultID, name: "Test", kind: .address, address: "http://\(http.host)")
        store.saveHerdrServer(server, token: "fixture")
        store.herdrClientSetup = { $0.session = http.session }
        store.bots = [bot]
        await store.syncTeam(server)
        #expect(store.herdrFallbackLine(for: bot, now: Date()) == "On gpt-6.2-sol until Antigravity's quota resets")
        #expect(store.usesQuotaFallback(bot) == true)
        // The directory is read only to register a bot the app has not seen there yet (`TeamSync`), never by the poll.
        let directoryReads = { MockHTTPProtocol.recorded(http.host).filter { $0.httpMethod == "GET" && $0.url?.path == "/api/bots" }.count }
        let registering = directoryReads()
        // An older server's feed has no such field: the reading is left as it was.
        feedHasFallbacks.value = false
        await store.syncTeam(server)
        #expect(store.usesQuotaFallback(bot) == true)
        #expect(directoryReads() == registering, "the poll reads no directory")
    }
}
