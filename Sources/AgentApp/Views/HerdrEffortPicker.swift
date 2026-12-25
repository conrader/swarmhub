import SwiftUI

/// The order and tokens belong to the selected runtime's server-reported model metadata.
struct HerdrEffortOptions: Equatable, Sendable {
    let levels: [String]
    let defaultLevel: String?
    /// False when the model itself is unknown (list not loaded, failed, or without this model).
    /// That says nothing about its levels, unlike a known model without any.
    let isKnown: Bool

    var isAvailable: Bool { !levels.isEmpty }

    init(models: [HerdrClient.Template.Model]) {
        isKnown = !models.isEmpty
        // With server settings by difficulty a single override must work for every tier that reports effort options.
        // A model without a list imposes no restriction on the intersection (Catalog.supports_effort).
        let constraints = models.compactMap(\.supportedEfforts).filter { !$0.isEmpty }
        var seen = Set<String>()
        levels = (constraints.first ?? []).filter { level in
            !level.isEmpty && seen.insert(level).inserted &&
                constraints.dropFirst().allSatisfy { $0.contains(level) }
        }
        let first = models.first?.defaultEffort.flatMap { $0.isEmpty ? nil : $0 }
        defaultLevel = first != nil && models.allSatisfy { $0.defaultEffort == first } ? first : nil
    }

    static func selected(program: String?, model: String, offered: [HerdrClient.Template.Model]) -> HerdrClient.Template.Model? {
        if model == HerdrModelChoice.recommended {
            return HerdrModelChoice.suggested(program: program, offered: offered)
        }
        return model.isEmpty ? offered.first : offered.first { $0.id == model }
    }

    func supports(_ effort: String) -> Bool {
        levels.contains(effort)
    }

    /// Returns `effort` when supported by this selection; otherwise `nil` (Default).
    func resolvedEffort(_ effort: String?) -> String? {
        guard let effort, !effort.isEmpty, supports(effort) else { return nil }
        return effort
    }

    func defaultChoiceLabel(locale: String? = nil) -> String {
        Self.defaultChoiceLabel(defaultLevel: defaultLevel, locale: locale)
    }

    static func defaultChoiceLabel(defaultLevel: String?, locale: String? = nil) -> String {
        if let defaultLevel, !defaultLevel.isEmpty {
            return L10n.tr("Default (%@)", defaultLevel, locale: locale)
        }
        return L10n.tr("Default", locale: locale)
    }

    func defaultCaption(locale: String? = nil) -> String? {
        guard isAvailable, let level = defaultLevel, !level.isEmpty else { return nil }
        return L10n.tr("Default is %@.", level, locale: locale)
    }

    static func unavailableChoiceLabel(_ level: String, locale: String? = nil) -> String {
        L10n.tr("%@ (unavailable)", level, locale: locale)
    }

    static func helperOverrideCaption(locale: String? = nil) -> String {
        L10n.tr("Overrides the server effort for this bot’s helpers.", locale: locale)
    }
}

struct HerdrEffortPicker: View {
    let options: HerdrEffortOptions
    @Binding var effort: String?
    var accessibilityName = L10n.tr("Reasoning effort")

    var body: some View {
        if options.isAvailable {
            VStack(alignment: .leading, spacing: 4) {
                Picker(L10n.tr("Effort"), selection: $effort) {
                    Text(options.defaultChoiceLabel()).tag(nil as String?)
                    if let effort, !options.supports(effort) {
                        Text(HerdrEffortOptions.unavailableChoiceLabel(effort)).tag(Optional(effort)).disabled(true)
                    }
                    ForEach(options.levels, id: \.self) { level in
                        Text(verbatim: level).tag(Optional(level))
                    }
                }
                .pickerStyle(.menu).accessibilityLabel(accessibilityName)
                .tint(Color(nsColor: .secondaryLabelColor))
                if let caption = options.defaultCaption() {
                    Text(caption).font(.caption).foregroundStyle(.secondary)
                }
            }
        }
    }
}

struct HerdrBotEffortPicker: View {
    let store: AppStore
    let bot: Bot
    let server: HerdrServer
    let options: HerdrEffortOptions
    let preset: HerdrClient.BotAgentSettings?
    @State private var settings: HerdrClient.BotAgentSettings?
    private var box: HerdrPollingState.BotBox { store.herdrPolling.botBox(for: bot.id) }
    private var effort: String? {
        if preset == nil, let saved = box.codexEffort, saved.server == server { return saved.level }
        return settings?.reasoningEffort
    }
    @State private var problem = ""

    var body: some View {
        VStack(alignment: .leading, spacing: 4) {
            if settings?.supportsReasoningEffort == true, options.isAvailable {
                HerdrEffortPicker(options: options, effort: Binding(
                    get: { effort },
                    set: { value in Task { await save(value) } }
                ), accessibilityName: L10n.tr("Bot reasoning effort"))
                .disabled(box.savingCodexEffort)
                Text(box.savingCodexEffort ? L10n.tr("Saving…") : L10n.tr("Applies to new sessions.")).font(.caption).foregroundStyle(.secondary)
            }
            if !problem.isEmpty {
                Text(problem).font(.callout).foregroundStyle(.secondary)
                if settings == nil { Button(L10n.tr("Retry")) { Task { await load() } } }
            }
        }
        .task { await load() }
    }

    private func load() async {
        if let preset { settings = preset; return }
        do {
            settings = try await store.loadCodexEffort(for: bot, on: server)
            problem = ""
        } catch is CancellationError { return }
        catch HerdrClient.Failure.http(404, _) { return }
        catch { problem = error.localizedDescription }
    }

    private func save(_ value: String?) async {
        guard value != effort else { return }
        do {
            try await store.saveCodexEffort(value, for: bot, on: server)
            problem = ""
        } catch { problem = error.localizedDescription }
    }
}
