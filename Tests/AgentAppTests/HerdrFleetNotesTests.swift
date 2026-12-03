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
        #expect(HerdrFleetNotesSection.validationMessage(key: "ok-1", text: String(repeating: "a", count: 300)) == nil)
    }

    @Test func defaultModelsReadFromSettingsAndHideOnOlderServers() throws {
        let decoder = JSONDecoder(); decoder.keyDecodingStrategy = .convertFromSnakeCase
        let newer = try decoder.decode(HerdrBotSettings.self, from: Data(#"{"settings":{"ask_seconds":600,"default_models":{"codex":"gpt-6"}},"bounds":{}}"#.utf8))
        #expect(newer.settings.defaultModels == ["codex": "gpt-6"])
        let older = try decoder.decode(HerdrBotSettings.self, from: Data(#"{"settings":{"ask_seconds":600},"bounds":{}}"#.utf8))
        #expect(older.settings.defaultModels == nil)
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
}
