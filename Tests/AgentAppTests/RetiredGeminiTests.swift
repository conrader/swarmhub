import Foundation
import Testing
@testable import AgentApp

// Gemini CLI is retired: no picker offers it, a request for it is refused, its bots move to Antigravity with their chat,
// and a moved bot whose server has no Antigravity says so in one line.

private func decoded<T: Decodable>(_ type: T.Type, _ json: String) throws -> T {
    let decoder = JSONDecoder(); decoder.keyDecodingStrategy = .convertFromSnakeCase
    return try decoder.decode(type, from: Data(json.utf8))
}

private let workspaceJSON = #"""
{"core":"c1","version":"1","agents":[],"templates":[
 {"name":"swarmhub-codex","description":null,"error":null,"runtime":{"harness":"Codex","provider":null,"model":null,"display_name":"Codex"}},
 {"name":"swarmhub-gemini","description":"Gemini CLI (beta)","error":null,"runtime":{"harness":"Gemini CLI","provider":"Google","model":null,"display_name":"Gemini"},"model_agent":"Gemini CLI","beta":true},
 {"name":"my-gemini","description":null,"error":null,"runtime":{"harness":"Gemini CLI","provider":null,"model":null}},
 {"name":"swarmhub-antigravity","description":null,"error":null,"runtime":{"harness":"Antigravity CLI","provider":"Google","model":null,"display_name":"Gemini"},"beta":true}]}
"""#

@Test func noPickerListsGeminiCLIEvenFromAnOlderServer() throws {
    let sent = try decoded(HerdrClient.Workspace.self, workspaceJSON)
    #expect(sent.templates.count == 4, "an older server still lists it")
    let offered = HerdrClient.offered(sent)
    #expect(offered.templates.map(\.name) == ["swarmhub-codex", "swarmhub-antigravity"])
    #expect(offered.launchTemplate(named: "swarmhub-gemini") == nil)
    // "Gemini" is the Gemini that Antigravity runs.
    #expect(HerdrBotRequest.template(for: "gemini", in: offered.templates)?.name == "swarmhub-antigravity")
    #expect(HerdrRetiredProgram.isRetired(name: "swarmhub-gemini") && !HerdrRetiredProgram.isRetired(name: "swarmhub-antigravity"))
}

@Test func aRequestForGeminiCLIIsRefusedWithAntigravityNamed() throws {
    for name in ["Gemini CLI", "gemini-cli", "swarmhub-gemini", "Gemini CLI (beta)"] { #expect(HerdrRetiredProgram.named(name), "\(name)") }
    for name in ["Gemini", "Antigravity", "Codex"] { #expect(!HerdrRetiredProgram.named(name), "\(name)") }
    let templates = HerdrClient.offered(try decoded(HerdrClient.Workspace.self, workspaceJSON)).templates
    let bot = HerdrModelPlan.Target(id: UUID(), name: "Legal", ownTemplate: "", template: "swarmhub-codex", model: "")
    let refused = HerdrModelPlan.make(HerdrModelRequest(all: true, runtime: "Gemini CLI", model: nil), bots: [bot], templates: templates, offered: [:])
    guard case .failure(let why) = refused else { Issue.record("a plan for Gemini CLI"); return }
    #expect(why == .retired)
    #expect(HerdrModelRefusal.retired.text == HerdrRetiredProgram.refusal && HerdrRetiredProgram.refusal.contains("Antigravity"))
    #expect(!HerdrModelRefusal.retired.isTemporary)
    let unread = HerdrModelRefusal.unreadable("Not signed in")
    #expect(unread.miss == .tellAndKeep(unread.text))
    #expect(HerdrModelRefusal.retired.miss == .tellAndFinish(HerdrModelRefusal.retired.text))
}

@MainActor @Test func theMainBotIsToldPlainlyThatNoGeminiCLIBotIsCreated() throws {
    let store = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
    store.saveHerdrServer(store.herdrServers[0], token: "t")
    let jarvis = Bot(name: "Jarvis", backend: .herdr)
    store.bots = [jarvis]
    store.setCanManageBots(jarvis, true)
    let row = ChatMessage(role: .assistant, content: "```swarmhub\n" + #"{"op":"create_bot","decision":"decided","name":"Gem","runtime":"Gemini CLI","instructions":"Research."}"# + "\n```")
    jarvis.messages.append(row)
    let pending = try #require(store.herdrRequests(in: row, of: jarvis).first)
    #expect(store.createHerdrBot(pending, manager: jarvis) == nil)
    #expect(store.bots.map(\.name) == ["Jarvis"])
    #expect(jarvis.messages.contains { $0.content.contains(HerdrRetiredProgram.refusal) })
    #expect(store.pendingHerdrBots(for: jarvis).isEmpty, "the request is answered, not left waiting")
}

@MainActor @Test func aGeminiCLIBotMovesToAntigravityKeepingItsChat() throws {
    let defaults = isolatedDefaults()
    let store = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: defaults)
    let gem = Bot(name: "Gem", persona: "Research things.", backend: .herdr)
    gem.messages = [ChatMessage(role: .user, content: "Find the paper."), ChatMessage(role: .assistant, content: "Found it.")]
    let shared = Bot(name: "Shared", backend: .herdr), codex = Bot(name: "Codex", backend: .herdr)
    store.bots = [gem, shared, codex]
    store.setHerdrTemplate("swarmhub-gemini", for: gem)
    store.setHerdrModel("pro", for: gem)
    store.setHerdrTemplate("swarmhub-codex", for: codex)
    store.clearModelSwitch(gem.id); store.clearModelSwitch(codex.id)
    defaults.set("swarmhub-gemini", forKey: HerdrBackend.templateKey)
    let moved = store.migrateRetiredGeminiTemplates()
    #expect(Set(moved.map(\.id)) == [gem.id, shared.id], "a bot on the retired choice for new bots moves too")
    #expect(store.herdrTemplate(for: gem) == "swarmhub-antigravity" && store.herdrModel(for: gem) == "")
    #expect(store.herdrTemplate(for: shared) == "swarmhub-antigravity")
    #expect(store.herdrTemplate(for: codex) == "swarmhub-codex" && !store.modelSwitchPending(codex))
    #expect(defaults.string(forKey: HerdrBackend.templateKey) == nil)
    // A program change like one made in its Details: the next agent starts fresh and reads the chat first.
    #expect(store.modelSwitchPending(gem))
    #expect(gem.name == "Gem" && gem.persona == "Research things." && gem.messages.map(\.content) == ["Find the paper.", "Found it."])
    #expect(store.migrateRetiredGeminiTemplates().isEmpty, "a bot moves once")
}

@Test func aMovedBotWithoutAntigravityOnItsServerSaysWhyInOneLine() {
    let why = HerdrRetiredProgram.missing("swarmhub-antigravity", else: HerdrClient.Failure.noTemplate).localizedDescription
    #expect(why == HerdrRetiredProgram.unavailable && !why.contains("\n"))
    #expect(why.contains("Settings → Your AIs"), "it points to the install and sign-in already there")
    let other = HerdrRetiredProgram.missing("swarmhub-codex", else: HerdrClient.Failure.noTemplate)
    #expect((other as? HerdrClient.Failure) == .noTemplate)
}
