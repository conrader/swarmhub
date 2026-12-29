import Foundation

/// What a Herdr bot's agent runs on, in the server's own names: the agent program and template its next agent starts
/// from, the model that agent starts on, and the model the agent running now was started on. Nothing here is a
/// placeholder: a bot with no template of its own resolves to the one new bots use, and a bot with no model of its
/// own to the first model the server offers for that template, which is also what `HerdrClient.deliver` sends.
/// The app names no model itself. Foundation only, like the rest of the Herdr client.
struct HerdrAgentReading: Equatable, Sendable {
    /// The agent running now, as the bridge recorded its launch.
    enum Running: Equatable, Sendable {
        /// No agent is running.
        case none
        /// Started on this model.
        case model(id: String, label: String)
        /// Started without a model: the agent program picked one, and the server does not say which.
        case unstated
        /// Running, but the server has no record of its launch.
        case unknown
    }

    /// The template the next agent starts from; nil when the server has none it can start (or the bot's own is gone).
    var runtime: HerdrClient.Template?
    let templates: [HerdrClient.Template]
    let offeredModels: [HerdrClient.Template.Model]
    var catalogServer: HerdrServer?
    /// The bot chose this template itself; false: it is the one new bots use, or the server's first.
    var runtimeIsOwn = false
    /// The model the next agent starts on; nil when the server offers no list and the agent program picks.
    var model: HerdrClient.Template.Model?
    var modelIsOwn = false
    var usesRecommendation = false
    var codexSessionModel: String?
    private var recordedRunning = Running.none
    var running: Running {
        get {
            if let codexSessionModel { return .model(id: codexSessionModel, label: codexSessionModel) }
            return recordedRunning
        }
        set { recordedRunning = newValue }
    }
    var session: HerdrClient.AgentRef?
    var core: String?
    var activeTemplate: String?
    private var activeProgram: String?
    private(set) var launchedProgramName: String?
    var confirmed = false
    var autoRestartPending = false
    /// False when the running session has no terminal to type a model command into.
    var hasTerminal = true
    var reviewDescription: String?

    /// The template a bot starts from: its own, else the one chosen for new bots, else the server's first usable one.
    /// A name the server does not have resolves to nothing, as `deliver` refuses it.
    static func template(own: String?, shared: String?, in usable: [HerdrClient.Template]) -> (template: HerdrClient.Template?, isOwn: Bool) {
        if let own, !own.isEmpty { return (usable.first { $0.name == own }, true) }
        if let shared, !shared.isEmpty { return (usable.first { $0.name == shared }, false) }
        return (usable.first, false)
    }

    /// The default template's own entry in a picker: what "no choice" means for a bot, by name.
    static func defaultLabel(shared: String?, in usable: [HerdrClient.Template]) -> String? {
        template(own: nil, shared: shared, in: usable).template.map { "\($0.label) (default)" }
    }

    /// `offered`: the models the server lists for the resolved template. `agent` and `profiles`: the bot's live agent
    /// and the server's profiles, which hold what each session was launched with.
    init(templates usable: [HerdrClient.Template], ownTemplate: String?, sharedTemplate: String?, ownModel: String?, offered: [HerdrClient.Template.Model],
         agent: HerdrClient.Agent? = nil, profiles: [HerdrClient.Profile] = [], core: String? = nil) {
        templates = usable
        offeredModels = offered
        (runtime, runtimeIsOwn) = Self.template(own: ownTemplate, shared: sharedTemplate, in: usable)
        if runtime?.takesModel == true {
            if ownModel == HerdrModelChoice.recommended {
                usesRecommendation = true
                model = HerdrModelChoice.suggested(program: runtime?.modelAgent ?? runtime?.programName, offered: offered)
            } else if let ownModel, !ownModel.isEmpty { model = offered.first { $0.id == ownModel } ?? .init(id: ownModel, label: nil); modelIsOwn = true }
            else { model = HerdrClient.defaultModel(offered: offered).flatMap { id in offered.first { $0.id == id } } }
        }
        guard let agent else { return }
        codexSessionModel = agent.codexSessionModel
        autoRestartPending = agent.autoRestartPending == true
        hasTerminal = agent.hasTerminal
        reviewDescription = agent.reviewDescription
        self.session = agent.ref; activeTemplate = agent.template
        let session = profiles.lazy.flatMap { $0.sessions ?? [] }.first { (core == nil || $0.core == nil || core == $0.core) && $0.address == agent.address && $0.createdMs == agent.createdMs }
        launchedProgramName = HerdrProgramName.friendly(display: session?.runtime?.displayName, program: session?.runtime?.harness)
        activeProgram = session?.runtime?.displayName ?? session?.runtime?.harness ?? usable.first { $0.name == agent.template }?.label
        guard let session else { running = .unknown; return }
        guard let id = session.runtime?.modelId, !id.isEmpty else { running = .unstated; return }
        // The label the server's list gives the id; a session saved by id alone repeats the id as its label.
        running = .model(id: id, label: offered.first { $0.id == id }?.label ?? session.runtime?.model ?? id)
    }

    static func name(_ model: HerdrClient.Template.Model) -> String {
        if let label = model.label, !label.isEmpty { return label }
        return model.id
    }

    /// Cleans up a server-offered model list for display in pickers:
    /// - Annotates distinct bracketed variants (e.g. `sonnet[1m]` -> `Sonnet 5.5 (1M)`) when omitted by the label.
    /// - For Claude, deduplicates pinned `claude-*` IDs that share the exact same model label and variant as a
    ///   rolling alias (`opus`, `sonnet`, `haiku`, `fable`), and orders rolling aliases first followed by pinned
    ///   versions newest-first.
    /// - Disambiguates any remaining identical display labels with ` · <id>` so two picker rows never show identical text.
    static func normalizedModels(_ models: [HerdrClient.Template.Model], program: String?) -> [HerdrClient.Template.Model] {
        var seenIDs = Set<String>()
        var result: [HerdrClient.Template.Model] = []
        for var model in models where seenIDs.insert(model.id).inserted {
            if let variant = splitBracketVariant(model.id).1,
               let label = model.label, !label.isEmpty,
               !containsTokenCaseInsensitive(label, token: variant) {
                model.label = "\(label) (\(formatVariantTag(variant)))"
            }
            result.append(model)
        }

        let isClaude = HerdrProgramName.friendly(display: nil, program: program)?.lowercased() == "claude"
            || program?.localizedCaseInsensitiveContains("claude") == true
        if isClaude {
            var aliasKeys = Set<String>()
            for model in result {
                let (base, variant) = splitBracketVariant(model.id)
                if isClaudeAlias(base) {
                    aliasKeys.insert(dedupeKey(label: name(model), variant: variant))
                }
            }
            result.removeAll { model in
                let (base, variant) = splitBracketVariant(model.id)
                guard claudePinnedParts(base) != nil else { return false }
                return aliasKeys.contains(dedupeKey(label: name(model), variant: variant))
            }
            result = result.enumerated().sorted { lhs, rhs in
                claudeSortKey(lhs.element, index: lhs.offset) < claudeSortKey(rhs.element, index: rhs.offset)
            }.map(\.element)
        }

        var labelCounts: [String: Int] = [:]
        for model in result {
            labelCounts[normalizedLabelKey(name(model)), default: 0] += 1
        }
        for idx in result.indices {
            let display = name(result[idx])
            if (labelCounts[normalizedLabelKey(display)] ?? 0) > 1,
               display.caseInsensitiveCompare(result[idx].id) != .orderedSame {
                result[idx].label = "\(display) · \(result[idx].id)"
            }
        }
        return result
    }

    private struct ClaudeSortKey: Comparable {
        let tier: Int
        let majorDesc: Int
        let minorDesc: Int
        let familyRank: Int
        let hasVariant: Int
        let variant: String
        let hasDate: Int
        let dateDesc: Int
        let index: Int

        static func < (lhs: Self, rhs: Self) -> Bool {
            let lHead = (lhs.tier, lhs.majorDesc, lhs.minorDesc, lhs.familyRank, lhs.hasVariant)
            let rHead = (rhs.tier, rhs.majorDesc, rhs.minorDesc, rhs.familyRank, rhs.hasVariant)
            if lHead != rHead { return lHead < rHead }
            return (lhs.variant, lhs.hasDate, lhs.dateDesc, lhs.index)
                < (rhs.variant, rhs.hasDate, rhs.dateDesc, rhs.index)
        }
    }

    private static func splitBracketVariant(_ id: String) -> (String, String?) {
        guard id.hasSuffix("]"), let open = id.lastIndex(of: "[") else { return (id, nil) }
        let base = String(id[..<open])
        let innerStart = id.index(after: open)
        let innerEnd = id.index(before: id.endIndex)
        let variant = id[innerStart..<innerEnd].trimmingCharacters(in: .whitespacesAndNewlines)
        guard !base.isEmpty, !variant.isEmpty else { return (id, nil) }
        return (base, variant)
    }

    private static func formatVariantTag(_ variant: String) -> String {
        let digitsPrefix = variant.prefix(while: \.isASCII).prefix(while: \.isNumber)
        let rest = variant.dropFirst(digitsPrefix.count)
        if !digitsPrefix.isEmpty, !rest.isEmpty, rest.allSatisfy({ $0.isASCII && $0.isLetter }) {
            return variant.uppercased()
        }
        return variant
    }

    private static func containsTokenCaseInsensitive(_ text: String, token: String) -> Bool {
        let needle = token.lowercased()
        return text.lowercased()
            .split(whereSeparator: { !$0.isASCII || (!$0.isLetter && !$0.isNumber) })
            .contains(Substring(needle))
    }

    private static func normalizedLabelKey(_ label: String) -> String {
        label.split(whereSeparator: \.isWhitespace).joined(separator: " ").lowercased()
    }

    private static func dedupeKey(label: String, variant: String?) -> String {
        "\(normalizedLabelKey(label))\u{0}\((variant ?? "").lowercased())"
    }

    private static func isClaudeAlias(_ base: String) -> Bool {
        !base.isEmpty
            && !base.lowercased().hasPrefix("claude-")
            && base.allSatisfy { $0.isASCII && $0.isLetter }
    }

    private static func claudeFamilyRank(_ family: String) -> Int {
        switch family {
        case "opus": 0
        case "sonnet": 1
        case "haiku": 2
        case "fable": 3
        case "mythos": 4
        default: 5
        }
    }

    private static func claudePinnedParts(_ base: String) -> (family: String, major: Int, minor: Int, date: Int?)? {
        let lower = base.lowercased()
        guard lower.hasPrefix("claude-") else { return nil }
        let parts = lower.dropFirst("claude-".count).split(separator: "-")
        guard let first = parts.first else { return nil }
        let family = String(first)
        var versionNums: [Int] = []
        var date: Int?
        for part in parts.dropFirst() {
            for sub in part.split(separator: ".") {
                if let num = Int(sub) {
                    if sub.count == 8, num >= 20_000_101 {
                        date = num
                    } else if num < 1000, versionNums.count < 2 {
                        versionNums.append(num)
                    }
                }
            }
        }
        return (family, versionNums.first ?? 0, versionNums.count > 1 ? versionNums[1] : 0, date)
    }

    private static func claudeSortKey(_ model: HerdrClient.Template.Model, index: Int) -> ClaudeSortKey {
        let (base, variant) = splitBracketVariant(model.id)
        let variantLower = (variant ?? "").lowercased()
        let hasVariant = variant == nil ? 0 : 1
        if isClaudeAlias(base) {
            return ClaudeSortKey(
                tier: 0, majorDesc: 0, minorDesc: 0,
                familyRank: claudeFamilyRank(base.lowercased()),
                hasVariant: hasVariant, variant: variantLower,
                hasDate: 0, dateDesc: 0, index: index
            )
        }
        if let parts = claudePinnedParts(base) {
            return ClaudeSortKey(
                tier: 1, majorDesc: -parts.major, minorDesc: -parts.minor,
                familyRank: claudeFamilyRank(parts.family),
                hasVariant: hasVariant, variant: variantLower,
                hasDate: parts.date == nil ? 0 : 1, dateDesc: -(parts.date ?? 0),
                index: index
            )
        }
        return ClaudeSortKey(
            tier: 2, majorDesc: 0, minorDesc: 0, familyRank: 5,
            hasVariant: hasVariant, variant: variantLower,
            hasDate: 0, dateDesc: 0, index: index
        )
    }

    /// The agent program by its friendly name, with "(default)" when the bot did not choose it.
    var runtimeLine: String {
        guard let runtime else { return "None set up on this server" }
        return runtimeIsOwn ? runtime.label : "\(runtime.label) (default)"
    }

    /// The model by the server's name for it, with "(default)" when the bot did not choose it.
    var modelLine: String {
        guard let model else { return Self.programPicks }
        if usesRecommendation { return "\(Self.name(model)) (recommended)" }
        return modelIsOwn ? Self.name(model) : "\(Self.name(model)) (default)"
    }

    static let programPicks = "It picks its own model."
    /// The button that ends the running agent, as the lines below name it.
    static let startFresh = "Start fresh"

    /// What the running agent runs on; nil with none running.
    var runningLine: String? {
        if let codexSessionModel { return "Codex session model: \(codexSessionModel)." }
        return switch running {
        case .none: nil
        case .model(_, let label): confirmed ? "Last confirmed model: \(label)." : "Current session started on \(label)."
        case .unstated: "Running on a model it picked itself."
        case .unknown: "Running, but the server does not say on which model."
        }
    }

    var changesProgram: Bool {
        guard session != nil, let activeTemplate, let runtime else { return false }
        return activeTemplate != runtime.name
    }

    /// The target of a pending change, including the provider when switching programs.
    var pendingTarget: String? {
        if changesProgram, let runtime {
            return [runtime.label, model.map(Self.name)].compactMap { $0 }.joined(separator: " · ")
        }
        guard let model else { return nil }
        switch running {
        case .model(let id, _) where id != model.id: return Self.name(model)
        case .unstated: return Self.name(model)
        default: return nil
        }
    }

    var confirmedModelLabel: String? {
        if let codexSessionModel { return codexSessionModel }
        if confirmed, case .model(_, let label) = running { return label }
        return nil
    }

    var pendingLine: String? {
        guard let target = pendingTarget else { return nil }
        return changesProgram ? "Next new direct turn: \(target). Your chat stays here."
                              : "\(target) will answer your next new direct turn."
    }

    var headerModel: String {
        if let codexSessionModel { return "Codex · \(codexSessionModel)" }
        return switch running {
        case .model(_, let label): confirmed ? "Last confirmed · \(label)" : "Started on \(label)"
        case .unknown, .unstated: activeProgram.map { "\($0) · Model unreported" } ?? "Session model unreported"
        case .none: model.map { "Next direct turn · \(Self.name($0))" } ?? "Model settings"
        }
    }

    /// One short name for a header: the running agent's model, else the one the next agent starts on. nil when
    /// neither is known by name.
    var short: String? {
        if case .model(_, let label) = running { return label }
        if running == .none, let model { return Self.name(model) }
        return nil
    }

    /// Overview's sentences: the agent program, the model, and the running agent when it differs or is unknown.
    var summary: String {
        let program = changesProgram ? "Next AI: \(runtimeLine)." : "AI: \(runtimeLine)."
        if let label = confirmedModelLabel {
            return [program, "Active model: \(label).", pendingLine].compactMap { $0 }.joined(separator: " ")
        }
        var parts = [program, "Model: \(modelLine)" + (modelLine.hasSuffix(".") ? "" : ".")]
        if let pendingLine, let runningLine { parts += [runningLine, pendingLine] }
        else if case .model = running, let runningLine { parts.append(runningLine) }
        else if let runningLine, running != .none { parts.append(runningLine) }
        return parts.joined(separator: " ")
    }
}

extension HerdrClient {
    /// Reads what `agentName`'s bot runs on: the server's templates, the models of the resolved one, the bot's live
    /// agent and what it was launched with.
    func agentReading(agentName: String, ownTemplate: String?, sharedTemplate: String?, ownModel: String?, requireFresh: Bool = false) async throws -> HerdrAgentReading {
        let current = try await workspace(useCache: !requireFresh), usable = current.templates.filter { $0.error == nil }
        let resolved = HerdrAgentReading.template(own: ownTemplate, shared: sharedTemplate, in: usable).template
        var offered: [Template.Model] = []
        if let resolved, resolved.takesModel { offered = (try? await models(for: resolved)) ?? resolved.models ?? [] }
        let agent = liveAgent(named: agentName, in: current)
        // The profiles only matter for a running agent, and a failed read of them leaves its model unknown, not wrong.
        let saved = agent == nil ? [] : ((try? await profiles(useCache: !requireFresh)) ?? [])
        var reading = HerdrAgentReading(templates: usable, ownTemplate: ownTemplate, sharedTemplate: sharedTemplate, ownModel: ownModel, offered: offered, agent: agent, profiles: saved, core: current.core)
        reading.core = current.core
        if let agent, let core = current.core, current.templates.first(where: { $0.name == agent.template })?.modelAgent == "OpenCode",
           let live = try? await sessionModel(agent.ref, core: core), let id = live.effective {
            reading.running = .model(id: id, label: offered.first(where: { $0.id == id })?.label ?? id)
            reading.confirmed = true
        }
        return reading
    }
}
