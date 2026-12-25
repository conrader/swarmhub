import SwiftUI
import SwarmHubCore

// MARK: - Server Runtime Catalog, Effort & Quota Fallback DTOs

/// Response from `POST /api/runtime-models/{template}` — strictly dynamic catalog from the server.
struct RuntimeModelCatalogResponse: Decodable, Sendable, Equatable {
    let models: [Workspace.Template.Model]
    var truncated: Bool? = nil
}

/// Response from `GET` / `POST /api/bot-agent-settings/{bot}`.
struct BotAgentSettingsResponse: Decodable, Sendable, Equatable {
    var reasoningEffort: String? = nil
    var helperReasoningEffort: String? = nil
    var supportsReasoningEffort: Bool? = nil
    var autoMode: Bool? = nil
    var autonomy: String? = nil
}

/// Active quota fallback status from `GET /api/bots` (`quota_fallback`).
struct BotQuotaFallback: Decodable, Sendable, Equatable {
    struct Target: Decodable, Sendable, Equatable {
        let template: String
        let model: String
    }

    let to: Target?
    let until: Int64?
    let provider: String

    func summaryLine(templateLabel: String?, now: Date = .now, timeZone: TimeZone = .current) -> String? {
        guard let to else { return nil }
        let targetLabel = to.model.isEmpty ? (templateLabel ?? to.template) : to.model
        let base = "On \(targetLabel) until \(provider)’s quota resets"
        guard let until else { return base }
        let resetAt = Date(timeIntervalSince1970: Double(until) / 1_000)
        guard resetAt > now, resetAt.timeIntervalSince(now) <= 24 * 3600 else { return base }
        var calendar = Calendar(identifier: .gregorian)
        calendar.timeZone = timeZone
        let parts = calendar.dateComponents([.hour, .minute], from: resetAt)
        return base + String(format: " (%02d:%02d)", parts.hour ?? 0, parts.minute ?? 0)
    }
}

/// Lightweight directory decoder reading per-bot quota fallback settings from `GET /api/bots`.
struct BotFallbackDirectory: Decodable, Sendable, Equatable {
    struct Entry: Decodable, Sendable, Equatable {
        let id: String
        var fallback: Bool? = nil
        var quotaFallback: BotQuotaFallback? = nil
    }

    let bots: [Entry]
}

/// Response from `POST /api/bots/{id}` after updating a bot's template, model, or quota fallback.
struct BotModelUpdateResponse: Decodable, Sendable, Equatable {
    struct SavedBot: Decodable, Sendable, Equatable {
        let id: String
        let template: String
        let model: String
        var fallback: Bool? = nil
    }

    let bot: SavedBot
}

// MARK: - Dynamic Model & Effort Helpers (Zero Hardcoded Model Names)

enum MobileModelChoice {
    /// Sentinel value representing the runtime's recommended/default model (no explicit override).
    static let recommended = ""
    static let legacyRecommended = "@recommended"
    static let providerDefault = "@provider-default"

    static func isRecommended(_ model: String) -> Bool {
        let trimmed = model.trimmingCharacters(in: .whitespacesAndNewlines)
        return trimmed.isEmpty || trimmed == legacyRecommended || trimmed == providerDefault
    }

    /// Merges discovered models from `POST /api/runtime-models/{template}` into the template's
    /// preset list while preserving preset labels/order and applying live effort metadata.
    static func mergeCatalog(
        presets: [Workspace.Template.Model],
        discovered: [Workspace.Template.Model]
    ) -> [Workspace.Template.Model] {
        var merged = presets
        for item in discovered {
            if let index = merged.firstIndex(where: { $0.id == item.id }) {
                if item.supportedEfforts != nil || item.defaultEffort != nil {
                    merged[index].supportedEfforts = item.supportedEfforts
                    merged[index].defaultEffort = item.defaultEffort
                }
                if let label = item.label, !label.isEmpty {
                    merged[index].label = label
                }
            } else {
                merged.append(item)
            }
        }
        return merged
    }

    /// Computes reasoning effort options strictly from the server-provided model metadata.
    static func effortOptions(
        for modelID: String,
        in models: [Workspace.Template.Model]
    ) -> (levels: [String], defaultLevel: String?) {
        let selected: Workspace.Template.Model?
        if isRecommended(modelID) {
            selected = models.first
        } else {
            selected = models.first(where: { $0.id == modelID })
        }
        let rawLevels = selected?.supportedEfforts ?? []
        var seen = Set<String>()
        let levels = rawLevels.filter { !$0.isEmpty && seen.insert($0).inserted }
        let defaultLevel = selected?.defaultEffort.flatMap { $0.isEmpty ? nil : $0 }
        return (levels, defaultLevel)
    }

    /// Returns `effort` when supported by `modelID` in `models`; otherwise `nil` (Default).
    static func resolvedEffort(
        _ effort: String?,
        for modelID: String,
        in models: [Workspace.Template.Model]
    ) -> String? {
        guard let effort, !effort.isEmpty else { return nil }
        let options = effortOptions(for: modelID, in: models)
        return options.levels.contains(effort) ? effort : nil
    }

    /// Clear "Default" label that names the model's default effort level when the server reports one.
    static func defaultEffortLabel(defaultLevel: String?, locale: String? = nil) -> String {
        if let defaultLevel, !defaultLevel.isEmpty {
            return L10n.tr("Default (%@)", defaultLevel, locale: locale)
        }
        return L10n.tr("Default", locale: locale)
    }

    static func unavailableEffortLabel(_ level: String, locale: String? = nil) -> String {
        L10n.tr("%@ (unavailable)", level, locale: locale)
    }

    static func effortFooterText(saving: Bool, defaultLevel: String?, locale: String? = nil) -> String {
        if saving {
            return L10n.tr("Saving effort setting…", locale: locale)
        }
        if let defaultLevel, !defaultLevel.isEmpty {
            return L10n.tr("Applies to new sessions. Default is %@.", defaultLevel, locale: locale)
        }
        return L10n.tr("Applies to new sessions.", locale: locale)
    }

    /// Compact label shown in the ChatView model pill, derived strictly from bot settings and live workspace templates.
    static func pillLabel(bot: Bot, workspace: Workspace?) -> String {
        let templates = workspace?.templates ?? []
        let activeTemplate = templates.first(where: { $0.name == bot.template })
        let liveAgent = workspace?.agents.first(where: {
            $0.state == "live" && $0.parent == nil && $0.name == bot.agentName
        })

        // Prefer live session model if reported by the workspace for the bot's active template.
        if liveAgent?.template == bot.template,
           let sessionModel = liveAgent?.codexSessionModel, !sessionModel.isEmpty {
            if let label = activeTemplate?.models?.first(where: { $0.id == sessionModel })?.displayLabel {
                return label
            }
            return sessionModel
        }

        if !isRecommended(bot.model) {
            if let label = activeTemplate?.models?.first(where: { $0.id == bot.model })?.displayLabel {
                return label
            }
            return bot.model
        }

        if let activeTemplate {
            return activeTemplate.displayLabel
        }
        if !bot.template.isEmpty {
            return bot.template
        }
        return "Model"
    }
}

// MARK: - WorkspaceAPI Extensions

extension WorkspaceAPI {
    /// Discovers live models for a runtime template via `POST /api/runtime-models/{template}`
    /// when `discoverModels` is true, merged with the template's server-provided `models`.
    func runtimeModels(for template: Workspace.Template) async throws -> [Workspace.Template.Model] {
        let presets = template.models ?? []
        guard template.discoverModels == true else { return presets }
        let response: RuntimeModelCatalogResponse = try await post(
            "/api/runtime-models/\(Self.segment(template.name))",
            json: [String: String](),
            timeout: 30
        )
        return MobileModelChoice.mergeCatalog(presets: presets, discovered: response.models)
    }

    /// Reads per-bot agent settings (`GET /api/bot-agent-settings/{id}`), including reasoning effort support.
    func botAgentSettings(botID: String) async throws -> BotAgentSettingsResponse {
        try await get("/api/bot-agent-settings/\(Self.segment(botID.lowercased()))", timeout: 15)
    }

    /// Updates a bot's reasoning effort override (`POST /api/bot-agent-settings/{id}`).
    /// Pass `nil` to reset to the runtime's default (Auto).
    func setBotReasoningEffort(botID: String, effort: String?) async throws -> BotAgentSettingsResponse {
        let payload: [String: Any] = ["reasoning_effort": effort as Any? ?? NSNull()]
        return try await post("/api/bot-agent-settings/\(Self.segment(botID.lowercased()))", json: payload, timeout: 15)
    }

    /// Updates a bot's runtime template and model (`POST /api/bots/{id}`).
    func updateBotModel(botID: String, template: String, model: String) async throws -> BotModelUpdateResponse.SavedBot {
        let payload: [String: Any] = [
            "template": template,
            "model": model,
        ]
        let response: BotModelUpdateResponse = try await post(
            "/api/bots/\(Self.segment(botID.lowercased()))",
            json: payload,
            timeout: 20
        )
        return response.bot
    }

    /// Toggles per-bot quota fallback (`POST /api/bots/{id}` with `{"fallback": enabled}`).
    func setBotQuotaFallback(botID: String, enabled: Bool) async throws -> Bool {
        let response: BotModelUpdateResponse = try await post(
            "/api/bots/\(Self.segment(botID.lowercased()))",
            json: ["fallback": enabled],
            timeout: 20
        )
        guard let saved = response.bot.fallback else {
            throw Failure.http(409, "This server does not support quota fallback.")
        }
        return saved
    }

    /// Reads per-bot quota fallback flags and active fallback states from `GET /api/bots`.
    func botFallbackDirectory() async throws -> BotFallbackDirectory {
        try await get("/api/bots", timeout: 15)
    }
}

// MARK: - MobileStore Extensions

extension MobileStore {
    func loadRuntimeModels(for template: Workspace.Template, in connection: UUID) async throws -> [Workspace.Template.Model] {
        guard connection == connectionID, let api else {
            throw WorkspaceAPI.Failure.unreachable("Not connected to server.")
        }
        return try await api.runtimeModels(for: template)
    }

    func loadBotAgentSettings(for bot: Bot, in connection: UUID) async throws -> BotAgentSettingsResponse {
        guard connection == connectionID, let api else {
            throw WorkspaceAPI.Failure.unreachable("Not connected to server.")
        }
        return try await api.botAgentSettings(botID: bot.id)
    }

    func updateBotModel(
        for bot: Bot,
        template: String,
        model: String,
        in connection: UUID
    ) async throws -> BotModelUpdateResponse.SavedBot {
        guard connection == connectionID, let api else {
            throw WorkspaceAPI.Failure.unreachable("Not connected to server.")
        }
        let saved = try await api.updateBotModel(botID: bot.id, template: template, model: model)
        guard connection == connectionID else { return saved }
        applyBotModelUpdate(botID: bot.id, template: saved.template, model: saved.model)
        return saved
    }

    func updateBotReasoningEffort(
        for bot: Bot,
        effort: String?,
        in connection: UUID
    ) async throws -> BotAgentSettingsResponse {
        guard connection == connectionID, let api else {
            throw WorkspaceAPI.Failure.unreachable("Not connected to server.")
        }
        return try await api.setBotReasoningEffort(botID: bot.id, effort: effort)
    }

    func updateBotQuotaFallback(
        for bot: Bot,
        enabled: Bool,
        in connection: UUID
    ) async throws -> Bool {
        guard connection == connectionID, let api else {
            throw WorkspaceAPI.Failure.unreachable("Not connected to server.")
        }
        return try await api.setBotQuotaFallback(botID: bot.id, enabled: enabled)
    }

    func loadBotQuotaFallbackInfo(for bot: Bot, in connection: UUID) async -> BotFallbackDirectory.Entry? {
        guard connection == connectionID, let api else { return nil }
        guard let directory = try? await api.botFallbackDirectory() else { return nil }
        return directory.bots.first(where: { $0.id.caseInsensitiveCompare(bot.id) == .orderedSame })
    }
}

// MARK: - Compact Pill Button for ChatView

struct ChatModelPillButton: View {
    let label: String
    let action: () -> Void

    var body: some View {
        Button(action: action) {
            HStack(spacing: 4) {
                Image(systemName: "cpu")
                    .font(.caption2.weight(.semibold))
                Text(verbatim: label)
                    .font(.caption.weight(.medium))
                    .lineLimit(1)
                    .truncationMode(.tail)
                Image(systemName: "chevron.up.chevron.down")
                    .font(.system(size: 8, weight: .semibold))
                    .foregroundStyle(.secondary)
            }
            .foregroundStyle(.secondary)
            .padding(.horizontal, 9)
            .padding(.vertical, 4)
            .background(.quaternary.opacity(0.65), in: Capsule())
        }
        .buttonStyle(.plain)
        .accessibilityLabel("Model: \(label)")
        .accessibilityHint("Switch runtime, model, or reasoning effort")
        .accessibilityIdentifier("chat.modelPill")
    }
}

// MARK: - Model & Effort Picker Sheet

struct MobileModelPickerSheet: View {
    @Environment(MobileStore.self) private var store
    @Environment(\.dismiss) private var dismiss

    let bot: Bot
    let connection: UUID

    @State private var selectedTemplate: String
    @State private var selectedModel: String
    @State private var discoveredModels: [String: [Workspace.Template.Model]] = [:]
    @State private var loadingModels = false
    @State private var discoveryError: String?

    @State private var agentSettings: BotAgentSettingsResponse?
    @State private var selectedEffort: String?
    @State private var savingEffort = false

    @State private var fallbackEntry: BotFallbackDirectory.Entry?
    @State private var fallbackEnabled: Bool = true
    @State private var savingFallback = false

    @State private var savingModel = false
    @State private var errorMessage: String?

    init(bot: Bot, connection: UUID) {
        self.bot = bot
        self.connection = connection
        _selectedTemplate = State(initialValue: bot.template)
        _selectedModel = State(initialValue: MobileModelChoice.isRecommended(bot.model) ? MobileModelChoice.recommended : bot.model)
    }

    private var currentBot: Bot {
        store.bots.first(where: { $0.id == bot.id }) ?? bot
    }

    private var availableTemplates: [Workspace.Template] {
        (store.workspace?.templates ?? []).filter { $0.error == nil }
    }

    private var activeTemplate: Workspace.Template? {
        availableTemplates.first(where: { $0.name == selectedTemplate })
            ?? availableTemplates.first
    }

    private var offeredModels: [Workspace.Template.Model] {
        guard let template = activeTemplate else { return [] }
        return discoveredModels[template.name] ?? template.models ?? []
    }

    private var effortOptions: (levels: [String], defaultLevel: String?) {
        MobileModelChoice.effortOptions(for: selectedModel, in: offeredModels)
    }

    private var hasModelChanges: Bool {
        let normalizedCurrent = MobileModelChoice.isRecommended(currentBot.model) ? MobileModelChoice.recommended : currentBot.model
        return selectedTemplate != currentBot.template || selectedModel != normalizedCurrent
    }

    var body: some View {
        NavigationStack {
            Form {
                runtimeSection
                if let template = activeTemplate, template.takesModel {
                    modelSection(for: template)
                }
                if agentSettings?.supportsReasoningEffort == true, !effortOptions.levels.isEmpty {
                    effortSection
                }
                if fallbackEntry?.fallback != nil {
                    quotaFallbackSection
                }
                if let errorMessage {
                    Section {
                        Label(errorMessage, systemImage: "exclamationmark.triangle")
                            .font(.footnote)
                            .foregroundStyle(.orange)
                    }
                }
            }
            .navigationTitle("Model & Runtime")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button("Close") { dismiss() }
                }
                ToolbarItem(placement: .confirmationAction) {
                    Button(savingModel ? "Saving…" : "Apply") {
                        Task { await applyModelSelection() }
                    }
                    .disabled(savingModel || !hasModelChanges || selectedTemplate.isEmpty)
                    .accessibilityIdentifier("modelPicker.apply")
                }
            }
            .task {
                await loadInitialState()
            }
            .onChange(of: selectedTemplate) { _, next in
                guard let template = availableTemplates.first(where: { $0.name == next }) else { return }
                let known = discoveredModels[template.name] ?? template.models ?? []
                if !template.takesModel {
                    selectedModel = MobileModelChoice.recommended
                    selectedEffort = nil
                } else {
                    if !MobileModelChoice.isRecommended(selectedModel),
                       !known.contains(where: { $0.id == selectedModel }) {
                        selectedModel = MobileModelChoice.recommended
                    }
                    if !known.isEmpty {
                        selectedEffort = MobileModelChoice.resolvedEffort(
                            selectedEffort,
                            for: selectedModel,
                            in: known
                        )
                    }
                }
                Task { await discoverModels(for: template, reconcileEffort: true) }
            }
            .onChange(of: selectedModel) { _, next in
                guard let template = activeTemplate else { return }
                if !template.takesModel {
                    selectedEffort = nil
                } else if !offeredModels.isEmpty {
                    selectedEffort = MobileModelChoice.resolvedEffort(
                        selectedEffort,
                        for: next,
                        in: offeredModels
                    )
                }
            }
        }
    }

    @ViewBuilder
    private var runtimeSection: some View {
        Section {
            if availableTemplates.isEmpty {
                LabeledContent("Runtime", value: currentBot.template.isEmpty ? "Default" : currentBot.template)
                Text("Connect to the workspace server to view available runtimes.")
                    .font(.footnote)
                    .foregroundStyle(.secondary)
            } else {
                Picker("Runtime", selection: $selectedTemplate) {
                    ForEach(availableTemplates, id: \.name) { template in
                        Text(verbatim: template.pickerLabel).tag(template.name)
                    }
                }
                .accessibilityIdentifier("modelPicker.runtime")

                if let note = activeTemplate?.note, !note.isEmpty {
                    Text(note)
                        .font(.footnote)
                        .foregroundStyle(.secondary)
                }
            }
        } header: {
            Text("Agent Runtime")
        } footer: {
            Text("Runtimes and models are loaded live from the workspace server.")
        }
    }

    @ViewBuilder
    private func modelSection(for template: Workspace.Template) -> some View {
        Section {
            Button {
                selectedModel = MobileModelChoice.recommended
            } label: {
                HStack {
                    VStack(alignment: .leading, spacing: 2) {
                        Text("Recommended")
                            .foregroundStyle(.primary)
                        Text("Use this runtime’s default model")
                            .font(.caption)
                            .foregroundStyle(.secondary)
                    }
                    Spacer()
                    if MobileModelChoice.isRecommended(selectedModel) {
                        Image(systemName: "checkmark")
                            .foregroundStyle(.tint)
                            .fontWeight(.semibold)
                    }
                }
            }
            .accessibilityIdentifier("modelPicker.recommended")

            if loadingModels && offeredModels.isEmpty {
                HStack(spacing: 8) {
                    ProgressView().controlSize(.small)
                    Text("Loading available models…")
                        .font(.footnote)
                        .foregroundStyle(.secondary)
                }
            }

            ForEach(offeredModels, id: \.id) { model in
                Button {
                    selectedModel = model.id
                } label: {
                    HStack {
                        VStack(alignment: .leading, spacing: 2) {
                            Text(verbatim: model.displayLabel)
                                .foregroundStyle(.primary)
                            if let label = model.label, !label.isEmpty, label != model.id {
                                Text(verbatim: model.id)
                                    .font(.caption2)
                                    .foregroundStyle(.secondary)
                            }
                        }
                        Spacer()
                        if selectedModel == model.id {
                            Image(systemName: "checkmark")
                                .foregroundStyle(.tint)
                                .fontWeight(.semibold)
                        }
                    }
                }
            }

            if let discoveryError {
                VStack(alignment: .leading, spacing: 6) {
                    Label(discoveryError, systemImage: "exclamationmark.triangle")
                        .font(.footnote)
                        .foregroundStyle(.orange)
                    Button("Retry model discovery") {
                        Task { await discoverModels(for: template) }
                    }
                    .font(.footnote)
                }
            }
        } header: {
            HStack {
                Text("Model")
                if loadingModels && !offeredModels.isEmpty {
                    Spacer()
                    ProgressView().controlSize(.mini)
                }
            }
        }
    }

    @ViewBuilder
    private var effortSection: some View {
        Section {
            Picker(L10n.tr("Reasoning Effort"), selection: Binding(
                get: { selectedEffort },
                set: { next in
                    selectedEffort = next
                    if !hasModelChanges {
                        Task { await applyEffort(next) }
                    }
                }
            )) {
                Text(MobileModelChoice.defaultEffortLabel(defaultLevel: effortOptions.defaultLevel)).tag(nil as String?)
                if let current = selectedEffort, !effortOptions.levels.contains(current) {
                    Text(MobileModelChoice.unavailableEffortLabel(current)).tag(Optional(current))
                }
                ForEach(effortOptions.levels, id: \.self) { level in
                    Text(verbatim: level).tag(Optional(level))
                }
            }
            .disabled(savingEffort || savingModel)
            .accessibilityIdentifier("modelPicker.effort")
        } header: {
            Text(L10n.tr("Reasoning Effort"))
        } footer: {
            Text(MobileModelChoice.effortFooterText(saving: savingEffort, defaultLevel: effortOptions.defaultLevel))
        }
    }

    @ViewBuilder
    private var quotaFallbackSection: some View {
        Section {
            Toggle("Automatic Quota Fallback", isOn: Binding(
                get: { fallbackEnabled },
                set: { next in
                    fallbackEnabled = next
                    Task { await applyFallback(next) }
                }
            ))
            .disabled(savingFallback)
            .accessibilityIdentifier("modelPicker.quotaFallback")

            if let active = fallbackEntry?.quotaFallback {
                let templateLabel = active.to.flatMap { target in
                    availableTemplates.first(where: { $0.name == target.template })?.displayLabel
                }
                if let summary = active.summaryLine(templateLabel: templateLabel) {
                    Label(summary, systemImage: "arrow.triangle.branch")
                        .font(.footnote)
                        .foregroundStyle(.orange)
                }
            }
        } header: {
            Text("Quota Fallback")
        } footer: {
            Text("When this bot’s provider runs out of quota, the server temporarily switches it to the fleet’s fallback model until quota resets.")
        }
    }

    private func loadInitialState() async {
        if selectedTemplate.isEmpty, let first = availableTemplates.first {
            selectedTemplate = first.name
        }
        async let settingsTask = try? store.loadBotAgentSettings(for: currentBot, in: connection)
        async let fallbackTask = store.loadBotQuotaFallbackInfo(for: currentBot, in: connection)

        if let template = activeTemplate {
            await discoverModels(for: template)
        }
        if let loadedSettings = await settingsTask {
            agentSettings = loadedSettings
            selectedEffort = loadedSettings.reasoningEffort
        }
        if let entry = await fallbackTask {
            fallbackEntry = entry
            fallbackEnabled = entry.fallback ?? true
        }
    }

    private func discoverModels(for template: Workspace.Template, reconcileEffort: Bool = false) async {
        guard template.takesModel else { return }
        loadingModels = true
        discoveryError = nil
        defer { loadingModels = false }
        do {
            let models = try await store.loadRuntimeModels(for: template, in: connection)
            discoveredModels[template.name] = models
            if reconcileEffort, activeTemplate?.name == template.name {
                selectedEffort = MobileModelChoice.resolvedEffort(
                    selectedEffort,
                    for: selectedModel,
                    in: models
                )
            }
        } catch {
            discoveryError = error.localizedDescription
        }
    }

    private func applyModelSelection() async {
        savingModel = true
        errorMessage = nil
        defer { savingModel = false }
        do {
            _ = try await store.updateBotModel(
                for: currentBot,
                template: selectedTemplate,
                model: selectedModel,
                in: connection
            )
            // Without a model list (still loading, failed, older server) nothing is known about the
            // levels, so a saved effort stays. The server ignores a level the model lacks.
            let levelsKnown = activeTemplate?.takesModel != true || !offeredModels.isEmpty
            if agentSettings?.supportsReasoningEffort == true, levelsKnown {
                let resolved = MobileModelChoice.resolvedEffort(
                    selectedEffort,
                    for: selectedModel,
                    in: offeredModels
                )
                if resolved != agentSettings?.reasoningEffort {
                    let saved = try await store.updateBotReasoningEffort(
                        for: currentBot,
                        effort: resolved,
                        in: connection
                    )
                    agentSettings = saved
                    selectedEffort = saved.reasoningEffort
                }
            }
            dismiss()
        } catch {
            errorMessage = error.localizedDescription
        }
    }

    private func applyEffort(_ value: String?) async {
        savingEffort = true
        errorMessage = nil
        defer { savingEffort = false }
        do {
            let saved = try await store.updateBotReasoningEffort(for: currentBot, effort: value, in: connection)
            agentSettings = saved
            selectedEffort = saved.reasoningEffort
        } catch {
            errorMessage = error.localizedDescription
            selectedEffort = agentSettings?.reasoningEffort
        }
    }

    private func applyFallback(_ enabled: Bool) async {
        savingFallback = true
        errorMessage = nil
        defer { savingFallback = false }
        do {
            let saved = try await store.updateBotQuotaFallback(for: currentBot, enabled: enabled, in: connection)
            fallbackEnabled = saved
            if var entry = fallbackEntry {
                entry.fallback = saved
                fallbackEntry = entry
            } else {
                fallbackEntry = BotFallbackDirectory.Entry(id: currentBot.id, fallback: saved, quotaFallback: nil)
            }
        } catch {
            errorMessage = error.localizedDescription
            fallbackEnabled = fallbackEntry?.fallback ?? true
        }
    }
}
