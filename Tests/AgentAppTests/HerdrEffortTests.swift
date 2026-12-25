import AppKit
import Foundation
import SwiftUI
import Testing
@testable import AgentApp

private func effortBody(_ request: URLRequest) -> [String: Any] {
    var data = request.httpBody ?? Data()
    if data.isEmpty, let stream = request.httpBodyStream {
        stream.open()
        defer { stream.close() }
        var buffer = [UInt8](repeating: 0, count: 4096)
        while stream.hasBytesAvailable {
            let count = stream.read(&buffer, maxLength: buffer.count)
            guard count > 0 else { break }
            data.append(buffer, count: count)
        }
    }
    return (try? JSONSerialization.jsonObject(with: data)) as? [String: Any] ?? [:]
}

@Test func claudeDiscoveryRefreshesStalePresetLabelsForOpus56() async throws {
    let (host, session) = MockHTTPProtocol.serve { request in
        guard request.url?.path == "/api/runtime-models/swarmhub-claude", request.httpMethod == "POST" else { return (404, [:]) }
        return (200, ["models": [
            ["id": "opus", "label": "Opus 5.6", "provider": "Anthropic"],
            ["id": "claude-opus-5-5", "label": "Opus 5.5", "provider": "Anthropic"],
            ["id": "sonnet", "label": "Sonnet 5.6", "provider": "Anthropic"]
        ]])
    }
    let client = HerdrClient(baseURL: try #require(URL(string: "http://\(host)")), token: "test", session: session)
    let decoder = JSONDecoder()
    decoder.keyDecodingStrategy = .convertFromSnakeCase
    let template = try decoder.decode(HerdrClient.Template.self, from: Data(#"""
    {"name":"swarmhub-claude","model_agent":"Claude Code","discover_models":true,"models":[
        {"id":"sonnet","label":"Sonnet 5.5","provider":"Anthropic"},
        {"id":"opus","label":"Opus 5.5","provider":"Anthropic"}]}
    """#.utf8))
    let models = try await client.models(for: template)
    #expect(models.first(where: { $0.id == "opus" })?.label == "Opus 5.6")
    #expect(models.first(where: { $0.id == "sonnet" })?.label == "Sonnet 5.6")
    #expect(models.first(where: { $0.id == "claude-opus-5-5" })?.label == "Opus 5.5")
}

@Test func codexEffortFollowsLiveCatalogAndSelectedModel() async throws {
    let (host, session) = MockHTTPProtocol.serve { request in
        guard request.url?.path == "/api/runtime-models/personal", request.httpMethod == "POST" else { return (404, [:]) }
        return (200, ["models": [
            ["id": "a", "supported_efforts": ["future-v2", "none"], "default_effort": "future-v2"],
            ["id": "test-sol", "supported_efforts": ["other", "none"], "default_effort": "other"]
        ]])
    }
    let client = HerdrClient(baseURL: try #require(URL(string: "http://\(host)")), token: "test", session: session)
    let decoder = JSONDecoder()
    decoder.keyDecodingStrategy = .convertFromSnakeCase
    let template = try decoder.decode(HerdrClient.Template.self, from: Data(#"""
    {"name":"personal","model_agent":"Codex","discover_models":true,"models":[
        {"id":"a","label":"A","supported_efforts":["stale"],"default_effort":"stale"},{"id":"legacy"}]}
    """#.utf8))
    #expect(template.models?.first?.defaultEffort == "stale")
    let models = try await client.models(for: template)
    #expect(models.map(\.id) == ["a", "legacy", "test-sol"])
    #expect(models[0].label == "A")
    func options(_ value: String) throws -> HerdrEffortOptions {
        let model = try #require(HerdrEffortOptions.selected(program: template.modelAgent, model: value, offered: models))
        return HerdrEffortOptions(models: [model])
    }
    #expect(try options("").levels == ["future-v2", "none"])
    #expect(try options("a").defaultLevel == "future-v2")
    #expect(try options(HerdrModelChoice.recommended).levels == ["other", "none"])
    #expect(try options("test-sol").defaultLevel == "other")
    #expect(try options("legacy").levels.isEmpty)
    #expect(!HerdrEffortOptions(models: [try #require(models.first(where: { $0.id == "legacy" }))]).isAvailable)
    #expect(HerdrEffortOptions.selected(program: "Claude Code", model: "a", offered: models)?.id == "a")
    #expect(HerdrEffortOptions.selected(program: "OpenCode", model: HerdrModelChoice.recommended, offered: models) == nil)
    let shared = HerdrEffortOptions(models: [models[0], models[2]])
    #expect(shared.levels == ["none"] && shared.defaultLevel == nil)
}

@Test func codexEffortBotSavesIndependentOverridesAndExplicitResets() async throws {
    let bot = UUID()
    let (host, session) = MockHTTPProtocol.serve { request in
        guard request.url?.path == "/api/bot-agent-settings/\(bot.uuidString.lowercased())",
              request.httpMethod == "POST" else { return (404, [:]) }
        var body = effortBody(request)
        if body["choice"] != nil {
            #expect(body["existing_agents"] as? [String] == ["builder"])
            #expect(body["helper_reasoning_effort"] as? String == "future-v2")
        } else {
            #expect(body.count == 1)
            #expect(body["reasoning_effort"] != nil || body["helper_reasoning_effort"] != nil)
        }
        body["auto_mode"] = true
        body["supports_reasoning_effort"] = true
        return (200, body)
    }
    let client = HerdrClient(baseURL: try #require(URL(string: "http://\(host)")), token: "test", session: session)
    let main = try await client.setReasoningEffort("none", for: bot)
    #expect(main.supportsReasoningEffort == true && main.reasoningEffort == "none")
    let helper = try await client.setReasoningEffort("other", for: bot, helper: true)
    #expect(helper.helperReasoningEffort == "other")
    let choice = HerdrHelperPolicy.Tier(template: "personal", model: "a")
    let combined = try await client.setHelperModel(choice, for: bot, existingAgents: ["builder"], effort: "future-v2", sendEffort: true)
    #expect(combined.choice == choice && combined.helperReasoningEffort == "future-v2")
    let reset = try await client.setReasoningEffort(nil, for: bot)
    let inherited = try await client.setReasoningEffort(nil, for: bot, helper: true)
    #expect(reset.reasoningEffort == nil && inherited.helperReasoningEffort == nil)
}

@Test func codexEffortPolicyRoundTripsAllTiersAndResetsOnModelChange() async throws {
    let (host, session) = MockHTTPProtocol.serve { request in
        guard request.url?.path == "/api/helper-policy" else { return (404, [:]) }
        if request.httpMethod == "GET" {
            return (200, ["supports_review": true, "supports_reasoning_effort": true, "policy": NSNull()] as [String: Any])
        }
        let body = effortBody(request)
        let tiers = body["difficulties"] as? [String: [String: Any]]
        #expect(tiers?["easy"]?["reasoning_effort"] as? String == "none")
        #expect(tiers?["medium"]?["reasoning_effort"] as? String == "future-v2")
        #expect(tiers?["hard"]?["reasoning_effort"] is NSNull)
        #expect((body["review"] as? [String: Any])?["reasoning_effort"] as? String == "review-depth")
        return (200, ["supports_review": true, "supports_reasoning_effort": true, "policy": body] as [String: Any])
    }
    let client = HerdrClient(baseURL: try #require(URL(string: "http://\(host)")), token: "test", session: session)
    var draft = HerdrHelperPolicyDraft(try await client.helperSettings())
    #expect(draft.supportsReasoningEffort)
    for difficulty in HerdrHelperNote.difficulties {
        draft.tiers[difficulty] = .init(template: "personal", model: "a", reasoningEffort: "future-v2")
    }
    draft.tiers["easy"]?.reasoningEffort = "none"
    draft.tiers["hard"]?.model = "b"
    draft.review = .init(template: "personal", model: "b", reasoningEffort: "review-depth")
    let saved = try await client.saveHelperPolicy(draft.policy)
    #expect(saved.policy?.difficulties == draft.tiers)
    #expect(saved.policy?.review == draft.review)
    draft.setReviewModel("a")
    #expect(draft.review?.reasoningEffort == nil)
    let legacy = HerdrHelperPolicy.Tier(template: "legacy", model: "a")
    #expect(legacy.body(sendEffort: false)["reasoning_effort"] == nil)
}

@MainActor @Test func codexEffortNewBotAndChatShareSavedChoice() async throws {
    let store = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
    let bridge = MockHTTPProtocol.serve { request in
        let body = effortBody(request)
        return (200, ["auto_mode": true, "supports_reasoning_effort": true,
                      "reasoning_effort": body["reasoning_effort"] ?? NSNull()] as [String: Any])
    }
    store.saveHerdrServer(.init(id: HerdrServer.defaultID, name: "Test", kind: .address, address: "http://\(bridge.host)"), token: "t")
    store.herdrClientSetup = { $0.session = bridge.session }
    let bot = try #require(store.addBot(name: "Builder", persona: "", backend: .herdr, avatarName: nil, template: "personal", model: "a"))
    let server = store.herdrServer(for: bot)
    let box = store.herdrPolling.botBox(for: bot.id)
    try await store.saveCodexEffort("future-v2", for: bot, on: server)
    #expect(box.codexEffort?.server == server)
    #expect(box.codexEffort?.level == "future-v2")
    try await store.saveCodexEffort(nil, for: bot, on: server)
    #expect(box.codexEffort?.level == nil)
    #expect(!box.savingCodexEffort)
    let paths = MockHTTPProtocol.recorded(bridge.host).compactMap { $0.url?.path }
    #expect(paths.filter { $0 == "/api/bot-agent-settings/\(bot.id.uuidString.lowercased())" }.count == 2)
}

@Test func codexEffortIntersectsOnlyTiersThatReportOptions() {
    typealias Model = HerdrClient.Template.Model
    let unknown = Model(id: "unknown", label: nil)
    let empty = Model(id: "empty", label: nil, supportedEfforts: [])
    let a = Model(id: "a", label: nil, supportedEfforts: ["future", "low", "other", "low"])
    let b = Model(id: "b", label: nil, supportedEfforts: ["low", "future"])
    #expect(HerdrEffortOptions(models: [unknown, a, empty, b]).levels == ["future", "low"])
    #expect(HerdrEffortOptions(models: [empty, b, unknown]).levels == ["low", "future"])
    #expect(HerdrEffortOptions(models: [unknown, empty]).levels.isEmpty)
    #expect(HerdrEffortOptions(models: [a, unknown, Model(id: "c", label: nil, supportedEfforts: ["high"])]).levels.isEmpty)
}

@MainActor @Test func codexEffortChatLoadsBeforeInspectorAndTracksWorkspaceUpdates() async throws {
    let store = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
    let bot = Bot(name: "Builder", backend: .herdr)
    let id = bot.id.uuidString.lowercased()
    let bridge = MockHTTPProtocol.serve { request in
        switch request.url?.path {
        case "/api/workspace":
            let polls = MockHTTPProtocol.recorded(request.url?.host ?? "").filter { $0.url?.query == "helper_parents=true" }.count
            return (200, [
                "agents": [], "helper_session_parents": [], "archived_helper_parents": [],
                "templates": [["name": "personal", "model_agent": "Codex", "models": [
                    ["id": "a", "supported_efforts": ["future", "low"]]
                ]]],
                "bot_reasoning_efforts": polls == 1 ? [id: "future"] : [:]
            ] as [String: Any])
        case "/api/bot-agent-settings/\(id)":
            return (200, ["auto_mode": true, "supports_reasoning_effort": true, "reasoning_effort": NSNull()] as [String: Any])
        default: return (404, [:])
        }
    }
    let server = HerdrServer(id: HerdrServer.defaultID, name: "Test", kind: .address, address: "http://\(bridge.host)")
    store.saveHerdrServer(server, token: "t")
    store.herdrClientSetup = { $0.session = bridge.session }
    store.bots = [bot]
    store.setHerdrServer(server.id, for: bot)
    let box = store.herdrPolling.botBox(for: bot.id)
    #expect(!box.selectsCodexEffort(nil, on: server))
    await store.refreshChatModel(for: bot)
    #expect(box.selectsCodexEffort(nil, on: server))
    await store.refreshHerdrHelpers(on: server.id)
    #expect(box.selectsCodexEffort("future", on: server))
    #expect(!box.selectsCodexEffort(nil, on: server))
    await store.refreshHerdrHelpers(on: server.id)
    #expect(box.selectsCodexEffort(nil, on: server))
    let stale = ContinuousClock.now
    box.recordCodexEffort("low", on: server)
    box.recordCodexEffort(nil, on: server, readStarted: stale)
    #expect(box.selectsCodexEffort("low", on: server))
}

@Test func claudeModelsDeduplicateAliasesOrderCleanlyAndLabelDistinctVariants() async throws {
    let (host, session) = MockHTTPProtocol.serve { request in
        guard request.url?.path == "/api/runtime-models/swarmhub-claude", request.httpMethod == "POST" else { return (404, [:]) }
        return (200, ["models": [
            ["id": "sonnet", "label": "Sonnet 5.5", "provider": "Anthropic"],
            ["id": "fable", "label": "Fable 5.2", "provider": "Anthropic"],
            ["id": "opus", "label": "Opus 5.5", "provider": "Anthropic"],
            ["id": "haiku", "label": "Haiku 5.5", "provider": "Anthropic"],
            ["id": "claude-opus-5-5", "label": "Opus 5.5", "provider": "Anthropic"],
            ["id": "claude-sonnet-5-5", "label": "Sonnet 5.5", "provider": "Anthropic"],
            ["id": "sonnet[1m]", "label": "Sonnet 5.5", "provider": "Anthropic"],
            ["id": "claude-sonnet-5-5[1m]", "label": "Sonnet 5.5", "provider": "Anthropic"],
            ["id": "claude-haiku-4-5-20251001", "label": "Haiku 4.5", "provider": "Anthropic"],
            ["id": "claude-opus-4-6", "label": "Opus 4.6", "provider": "Anthropic"],
            ["id": "claude-mythos-5-2", "label": "Mythos 5.2", "provider": "Anthropic"],
            ["id": "claude-opus-5", "label": "Opus 5", "provider": "Anthropic"]
        ]])
    }
    let client = HerdrClient(baseURL: try #require(URL(string: "http://\(host)")), token: "test", session: session)
    let decoder = JSONDecoder()
    decoder.keyDecodingStrategy = .convertFromSnakeCase
    let template = try decoder.decode(HerdrClient.Template.self, from: Data(#"""
    {"name":"swarmhub-claude","model_agent":"Claude Code","discover_models":true,"models":[
        {"id":"sonnet","label":"Sonnet 5.5","provider":"Anthropic"},
        {"id":"fable","label":"Fable 5.2","provider":"Anthropic"},
        {"id":"opus","label":"Opus 5.5","provider":"Anthropic"},
        {"id":"haiku","label":"Haiku 5.5","provider":"Anthropic"}]}
    """#.utf8))
    let models = try await client.models(for: template)
    #expect(models.map(\.id) == [
        "opus",
        "sonnet",
        "sonnet[1m]",
        "haiku",
        "fable",
        "claude-mythos-5-2",
        "claude-opus-5",
        "claude-opus-4-6",
        "claude-haiku-4-5-20251001"
    ])
    #expect(models.map { HerdrAgentReading.name($0) } == [
        "Opus 5.5",
        "Sonnet 5.5",
        "Sonnet 5.5 (1M)",
        "Haiku 5.5",
        "Fable 5.2",
        "Mythos 5.2",
        "Opus 5",
        "Opus 4.6",
        "Haiku 4.5"
    ])
    // Every displayed label must be unique.
    let labels = models.map { HerdrAgentReading.name($0).lowercased() }
    #expect(Set(labels).count == labels.count)
}

@Test func duplicateLabelsAcrossDistinctIDsAreDisambiguatedInPickersAndReviewerOptions() throws {
    let pinnedDupes = HerdrAgentReading.normalizedModels([
        .init(id: "claude-haiku-4-5", label: "Haiku 4.5"),
        .init(id: "claude-haiku-4-5-20251001", label: "Haiku 4.5")
    ], program: "Claude Code")
    #expect(pinnedDupes.map { HerdrAgentReading.name($0) } == [
        "Haiku 4.5 · claude-haiku-4-5",
        "Haiku 4.5 · claude-haiku-4-5-20251001"
    ])

    let agyDupes = HerdrAgentReading.normalizedModels([
        .init(id: "gemini-4-neon-a", label: "Gemini Neon"),
        .init(id: "gemini-4-neon-b", label: "Gemini Neon")
    ], program: "Antigravity CLI")
    #expect(agyDupes.map { HerdrAgentReading.name($0) } == [
        "Gemini Neon · gemini-4-neon-a",
        "Gemini Neon · gemini-4-neon-b"
    ])

    let decoder = JSONDecoder()
    decoder.keyDecodingStrategy = .convertFromSnakeCase
    let settings = try decoder.decode(HerdrClient.BotAgentSettings.self, from: Data(#"""
    {"choice":null,"auto_mode":true,"command_reviewer":"off"}
    """#.utf8))
    let claudeTemplate = try decoder.decode(HerdrClient.Template.self, from: Data(#"""
    {"name":"swarmhub-claude","model_agent":"Claude Code","runtime":{"harness":"Claude Code","display_name":"Claude"},"models":[
        {"id":"sonnet","label":"Sonnet 5.5"},
        {"id":"claude-sonnet-5-5","label":"Sonnet 5.5"},
        {"id":"sonnet[1m]","label":"Sonnet 5.5"}]}
    """#.utf8))
    let options = HerdrHelperModelSection.commandReviewerOptions(
        saved: settings,
        templates: [claudeTemplate],
        selectedTemplate: claudeTemplate
    )
    #expect(options == [
        .init(id: "sonnet", label: "Sonnet 5.5"),
        .init(id: "sonnet[1m]", label: "Sonnet 5.5 (1M)")
    ])
}

@Test func claudeEffortSelectionAvailabilityAndDefaultLabelsWorkAcrossAllLocales() throws {
    typealias Model = HerdrClient.Template.Model
    let opus56 = Model(id: "opus", label: "Opus 5.6", supportedEfforts: ["low", "medium", "high", "xhigh", "max"], defaultEffort: "high")
    let sonnet56 = Model(id: "sonnet", label: "Sonnet 5.6", supportedEfforts: ["low", "medium", "high", "xhigh", "max"], defaultEffort: "high")
    let opus46 = Model(id: "claude-opus-4-6", label: "Opus 4.6", supportedEfforts: ["low", "medium", "high", "max"], defaultEffort: "high")
    let haiku45 = Model(id: "claude-haiku-4-5-20251001", label: "Haiku 4.5")
    let claudeModels = [opus56, sonnet56, opus46, haiku45]

    // Picker appears for any model with server-sent levels (Claude, custom runtimes, etc.).
    let selectedOpus = try #require(HerdrEffortOptions.selected(program: "Claude Code", model: "opus", offered: claudeModels))
    let opusOptions = HerdrEffortOptions(models: [selectedOpus])
    #expect(opusOptions.isAvailable)
    #expect(opusOptions.levels == ["low", "medium", "high", "xhigh", "max"])
    #expect(opusOptions.defaultLevel == "high")

    let selectedRecommended = try #require(HerdrEffortOptions.selected(program: "Claude Code", model: HerdrModelChoice.recommended, offered: claudeModels))
    #expect(selectedRecommended.id == "sonnet")
    #expect(HerdrEffortOptions(models: [selectedRecommended]).isAvailable)

    let customSelected = try #require(HerdrEffortOptions.selected(program: "FutureRuntime", model: "opus", offered: claudeModels))
    #expect(HerdrEffortOptions(models: [customSelected]).isAvailable)

    // Model without levels (e.g. Haiku 4.5 or older server with no levels) shows no picker.
    let selectedHaiku = try #require(HerdrEffortOptions.selected(program: "Claude Code", model: "claude-haiku-4-5-20251001", offered: claudeModels))
    let haikuOptions = HerdrEffortOptions(models: [selectedHaiku])
    #expect(!haikuOptions.isAvailable)
    #expect(haikuOptions.levels.isEmpty)
    #expect(haikuOptions.defaultCaption(locale: "en") == nil)

    let olderServerModels = [Model(id: "opus", label: "Opus"), Model(id: "gpt-5", label: "GPT-5")]
    #expect(!HerdrEffortOptions(models: olderServerModels).isAvailable)

    // Mixed helper tiers intersect supported levels across Claude and Codex.
    let codex = Model(id: "gpt-5.4", label: "GPT-5.4", supportedEfforts: ["low", "medium", "high", "xhigh"], defaultEffort: "medium")
    let mixed = HerdrEffortOptions(models: [opus46, codex])
    #expect(mixed.isAvailable)
    #expect(mixed.levels == ["low", "medium", "high"])
    #expect(mixed.defaultLevel == nil)
    #expect(mixed.defaultChoiceLabel(locale: "en") == "Default")
    #expect(mixed.defaultCaption(locale: "en") == nil)

    // Clear "Default" choice names the default level and never mentions Codex in any of the 12 locales.
    #expect(opusOptions.defaultChoiceLabel(locale: "en") == "Default (high)")
    #expect(opusOptions.defaultCaption(locale: "en") == "Default is high.")
    #expect(HerdrEffortOptions.helperOverrideCaption(locale: "en") == "Overrides the server effort for this bot’s helpers.")
    for locale in L10n.supportedLocales {
        let defaultWithLevel = opusOptions.defaultChoiceLabel(locale: locale)
        let defaultPlain = mixed.defaultChoiceLabel(locale: locale)
        let caption = try #require(opusOptions.defaultCaption(locale: locale))
        let unavailable = HerdrEffortOptions.unavailableChoiceLabel("xhigh", locale: locale)
        let helperOverride = HerdrEffortOptions.helperOverrideCaption(locale: locale)
        let menuTitle = L10n.tr("Effort for new sessions", locale: locale)
        for text in [defaultWithLevel, defaultPlain, caption, unavailable, helperOverride, menuTitle] {
            #expect(!text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty, "Empty effort label in \(locale)")
            #expect(!text.lowercased().contains("codex"), "Effort label must not mention Codex in \(locale): \(text)")
        }
        #expect(defaultWithLevel.contains("high"), "Default choice must name the default level in \(locale): \(defaultWithLevel)")
        #expect(caption.contains("high"), "Default caption must name the default level in \(locale): \(caption)")
    }
}

@Test func helperPolicyTiersAndReviewPreserveSupportedEffortAndResetUnsupportedToDefault() {
    typealias Model = HerdrClient.Template.Model
    let opus56 = Model(id: "opus", label: "Opus 5.6", supportedEfforts: ["low", "medium", "high", "xhigh", "max"], defaultEffort: "high")
    let sonnet56 = Model(id: "sonnet", label: "Sonnet 5.6", supportedEfforts: ["low", "medium", "high", "xhigh", "max"], defaultEffort: "high")
    let opus46 = Model(id: "claude-opus-4-6", label: "Opus 4.6", supportedEfforts: ["low", "medium", "high", "max"], defaultEffort: "high")
    let haiku45 = Model(id: "claude-haiku-4-5-20251001", label: "Haiku 4.5")
    let offered = [opus56, sonnet56, opus46, haiku45]

    var draft = HerdrHelperPolicyDraft()
    draft.supportsReasoningEffort = true
    draft.supportsReview = true
    draft.tiers["hard"] = .init(template: "swarmhub-claude", model: "opus", reasoningEffort: "xhigh")
    draft.review = .init(template: "swarmhub-claude", model: "opus", reasoningEffort: "xhigh")

    // Supported level stays when switching to another model that supports it.
    draft.setModel("sonnet", for: "hard", offered: offered)
    #expect(draft.tiers["hard"]?.reasoningEffort == "xhigh")

    // Unsupported level returns to Default (nil) when switching to Opus 4.6 (no xhigh).
    draft.setModel("claude-opus-4-6", for: "hard", offered: offered)
    #expect(draft.tiers["hard"]?.reasoningEffort == nil)

    // Supported level on Opus 4.6 returns to Default (nil) when switching to Haiku 4.5 (no levels).
    draft.tiers["hard"]?.reasoningEffort = "max"
    draft.setModel("claude-haiku-4-5-20251001", for: "hard", offered: offered)
    #expect(draft.tiers["hard"]?.reasoningEffort == nil)

    // Same behavior for review tier.
    draft.setReviewModel("sonnet", offered: offered)
    #expect(draft.review?.reasoningEffort == "xhigh")
    draft.setReviewModel("claude-opus-4-6", offered: offered)
    #expect(draft.review?.reasoningEffort == nil)
    draft.review?.reasoningEffort = "high"
    draft.setReviewModel("claude-haiku-4-5-20251001", offered: offered)
    #expect(draft.review?.reasoningEffort == nil)
}

@MainActor @Test func botModelSwitchResetsUnsupportedClaudeEffortAndLoadsChatEffortForClaude() async throws {
    typealias Model = HerdrClient.Template.Model
    let opus56 = Model(id: "opus", label: "Opus 5.6", supportedEfforts: ["low", "medium", "high", "xhigh", "max"], defaultEffort: "high")
    let sonnet56 = Model(id: "sonnet", label: "Sonnet 5.6", supportedEfforts: ["low", "medium", "high", "xhigh", "max"], defaultEffort: "high")
    let opus46 = Model(id: "claude-opus-4-6", label: "Opus 4.6", supportedEfforts: ["low", "medium", "high", "max"], defaultEffort: "high")
    let haiku45 = Model(id: "claude-haiku-4-5-20251001", label: "Haiku 4.5")

    let store = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
    let bot = Bot(name: "ClaudeBot", backend: .herdr)
    let botID = bot.id.uuidString.lowercased()
    let bridge = MockHTTPProtocol.serve { request in
        switch (request.httpMethod ?? "GET", request.url?.path ?? "") {
        case ("GET", "/api/workspace"):
            return (200, [
                "agents": [], "helper_session_parents": [], "archived_helper_parents": [],
                "templates": [[
                    "name": "swarmhub-claude",
                    "model_agent": "Claude Code",
                    "models": [
                        ["id": "opus", "label": "Opus 5.6", "supported_efforts": ["low", "medium", "high", "xhigh", "max"], "default_effort": "high"],
                        ["id": "claude-haiku-4-5-20251001", "label": "Haiku 4.5"]
                    ]
                ]]
            ] as [String: Any])
        case ("GET", "/api/bot-agent-settings/\(botID)"):
            return (200, ["auto_mode": true, "supports_reasoning_effort": true, "reasoning_effort": "xhigh"] as [String: Any])
        case ("POST", "/api/bot-agent-settings/\(botID)"):
            let body = effortBody(request)
            return (200, ["auto_mode": true, "supports_reasoning_effort": true, "reasoning_effort": body["reasoning_effort"] ?? NSNull()] as [String: Any])
        default:
            return (404, [:])
        }
    }
    let server = HerdrServer(id: HerdrServer.defaultID, name: "Test", kind: .address, address: "http://\(bridge.host)")
    store.saveHerdrServer(server, token: "t")
    store.herdrClientSetup = { $0.session = bridge.session }
    store.bots = [bot]
    store.setHerdrServer(server.id, for: bot)
    store.setHerdrTemplate("swarmhub-claude", for: bot)
    store.setHerdrModel("opus", for: bot)

    // Opening chat loads saved effort for a Claude model with supported_efforts.
    #expect(HerdrEffortOptions(models: [opus56]).isAvailable)
    let box = store.herdrPolling.botBox(for: bot.id)
    await store.refreshChatModel(for: bot)
    #expect(box.selectsCodexEffort("xhigh", on: server))

    // Switching to Sonnet 5.6 (supports xhigh) keeps xhigh and makes no POST.
    let kept = await store.resetUnsupportedEffortIfNeeded(for: bot, on: server, options: HerdrEffortOptions(models: [sonnet56]))
    #expect(!kept)
    #expect(box.selectsCodexEffort("xhigh", on: server))

    // A model that is not known (list still loading or failed) says nothing, so the saved effort stays.
    let resetForUnknown = await store.resetUnsupportedEffortIfNeeded(for: bot, on: server, options: HerdrEffortOptions(models: []))
    #expect(!resetForUnknown)
    #expect(box.selectsCodexEffort("xhigh", on: server))

    // Switching to Opus 4.6 (does not support xhigh) returns to Default (nil) on server and locally.
    let resetForOpus46 = await store.resetUnsupportedEffortIfNeeded(for: bot, on: server, options: HerdrEffortOptions(models: [opus46]))
    #expect(resetForOpus46)
    #expect(box.selectsCodexEffort(nil, on: server))

    // Set "high" then switch to Haiku 4.5 (no levels): returns to Default (nil).
    try await store.saveCodexEffort("high", for: bot, on: server)
    #expect(box.selectsCodexEffort("high", on: server))
    let resetForHaiku = await store.resetUnsupportedEffortIfNeeded(for: bot, on: server, options: HerdrEffortOptions(models: [haiku45]))
    #expect(resetForHaiku)
    #expect(box.selectsCodexEffort(nil, on: server))

    // Older server sending no levels makes no bot-agent-settings calls on refreshChatModel or reset check.
    let legacyBot = Bot(name: "LegacyBot", backend: .herdr)
    let legacyID = legacyBot.id.uuidString.lowercased()
    let legacyBridge = MockHTTPProtocol.serve { request in
        if request.url?.path == "/api/workspace" {
            return (200, [
                "agents": [], "helper_session_parents": [], "archived_helper_parents": [],
                "templates": [[
                    "name": "swarmhub-claude",
                    "model_agent": "Claude Code",
                    "models": [["id": "opus", "label": "Opus"]]
                ]]
            ] as [String: Any])
        }
        return (200, ["auto_mode": true] as [String: Any])
    }
    let legacyServer = HerdrServer(id: UUID().uuidString, name: "Legacy", kind: .address, address: "http://\(legacyBridge.host)")
    store.saveHerdrServer(legacyServer, token: "t")
    store.bots.append(legacyBot)
    store.setHerdrServer(legacyServer.id, for: legacyBot)
    store.setHerdrTemplate("swarmhub-claude", for: legacyBot)
    store.setHerdrModel("opus", for: legacyBot)
    await store.refreshChatModel(for: legacyBot)
    let legacyReset = await store.resetUnsupportedEffortIfNeeded(for: legacyBot, on: legacyServer, options: HerdrEffortOptions(models: [haiku45]))
    #expect(!legacyReset)
    let legacyPosts = MockHTTPProtocol.recorded(legacyBridge.host).filter { $0.httpMethod == "POST" && $0.url?.path == "/api/bot-agent-settings/\(legacyID)" }
    #expect(legacyPosts.isEmpty)
}

@MainActor @Test func claudeEffortSettingsRendersLightAndDark() async throws {
    let store = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
    let server = HerdrServer(id: UUID().uuidString, name: "Workspace", kind: .address, address: "http://127.0.0.1:9")
    store.saveHerdrServer(server, token: "test")
    let bot = Bot(name: "Opus Bot", backend: .herdr)
    store.bots = [bot]
    store.setHerdrServer(server.id, for: bot)
    store.setHerdrTemplate("swarmhub-claude", for: bot)
    store.setHerdrModel("opus", for: bot)

    let decoder = JSONDecoder()
    decoder.keyDecodingStrategy = .convertFromSnakeCase
    let template = try decoder.decode(HerdrClient.Template.self, from: Data(#"""
    {
      "name": "swarmhub-claude",
      "description": "Claude Code",
      "model_agent": "Claude Code",
      "runtime": { "harness": "Claude Code", "provider": "Anthropic", "display_name": "Claude" },
      "models": [
        {
          "id": "opus",
          "label": "Opus 5.6",
          "provider": "Anthropic",
          "supported_efforts": ["low", "medium", "high", "xhigh", "max"],
          "default_effort": "medium"
        },
        {
          "id": "sonnet",
          "label": "Sonnet 5.6",
          "provider": "Anthropic",
          "supported_efforts": ["low", "medium", "high", "xhigh", "max"],
          "default_effort": "medium"
        }
      ]
    }
    """#.utf8))
    let settings = try decoder.decode(HerdrClient.BotAgentSettings.self, from: Data(#"""
    {
      "choice": { "template": "swarmhub-claude", "model": "opus" },
      "auto_mode": true,
      "supports_review_choice": true,
      "supports_reasoning_effort": true,
      "reasoning_effort": "high",
      "helper_reasoning_effort": "xhigh",
      "command_reviewer": "off",
      "autonomy": "balanced"
    }
    """#.utf8))
    let preset = HerdrAgentControls.Preset(
        templates: [template],
        models: template.models ?? [],
        helper: settings
    )

    let size = NSSize(width: 420, height: 820)
    let outDir = ProcessInfo.processInfo.environment["SWARMHUB_EFFORT_SNAPSHOT_DIR"]
        .flatMap { $0.isEmpty ? nil : URL(fileURLWithPath: $0, isDirectory: true) }
    if let outDir {
        try FileManager.default.createDirectory(at: outDir, withIntermediateDirectories: true)
    }

    var rendered: [ColorScheme: Data] = [:]
    for (scheme, suffix) in [(ColorScheme.light, "light"), (ColorScheme.dark, "dark")] {
        let view = ScrollView {
            HerdrAgentControls(bot: bot, preset: preset)
                .padding(16)
        }
        .frame(width: size.width, height: size.height)
        .background(AppColor.panel)
        .environmentObject(store)
        let data = try #require(await SnapshotRenderer.png(view, size: size, scale: 2, scheme: scheme))
        let image = try #require(NSBitmapImageRep(data: data))
        #expect(image.pixelsWide == Int(size.width * 2))
        #expect(image.pixelsHigh == Int(size.height * 2))
        rendered[scheme] = data
        if let outDir {
            try data.write(to: outDir.appendingPathComponent("settings-effort-\(suffix).png"))
        }
    }
    #expect(rendered[.light] != rendered[.dark])
}
