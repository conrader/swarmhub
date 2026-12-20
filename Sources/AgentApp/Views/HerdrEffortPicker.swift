import SwiftUI

/// The order and tokens belong to the selected Codex installation.
struct HerdrEffortOptions: Equatable, Sendable {
    let levels: [String]
    let defaultLevel: String?

    init(models: [HerdrClient.Template.Model]) {
        // With server settings by difficulty a single override must work for every Codex tier.
        let first = models.first
        var seen = Set<String>()
        levels = (first?.supportedEfforts ?? []).filter { level in
            !level.isEmpty && seen.insert(level).inserted &&
                models.dropFirst().allSatisfy { $0.supportedEfforts?.contains(level) == true }
        }
        defaultLevel = models.allSatisfy { $0.defaultEffort == first?.defaultEffort } ? first?.defaultEffort : nil
    }

    static func selected(program: String?, model: String, offered: [HerdrClient.Template.Model]) -> HerdrClient.Template.Model? {
        guard program?.lowercased() == "codex" else { return nil }
        if model == HerdrModelChoice.recommended {
            return HerdrModelChoice.suggested(program: program, offered: offered)
        }
        return model.isEmpty ? offered.first : offered.first { $0.id == model }
    }
}

struct HerdrEffortPicker: View {
    let options: HerdrEffortOptions
    @Binding var effort: String?
    var accessibilityName = "Reasoning effort"

    var body: some View {
        VStack(alignment: .leading, spacing: 4) {
            Picker("Effort", selection: $effort) {
                Text("Default (Auto)").tag(nil as String?)
                if let effort, !options.levels.contains(effort) {
                    Text("\(effort) (unavailable)").tag(Optional(effort)).disabled(true)
                }
                ForEach(options.levels, id: \.self) { level in
                    Text(verbatim: level).tag(Optional(level))
                }
            }
            .pickerStyle(.menu).accessibilityLabel(accessibilityName)
            .tint(Color(nsColor: .secondaryLabelColor))
            if options.levels.isEmpty {
                Text("No effort options reported for this selection.").font(.caption).foregroundStyle(.secondary)
            } else if let level = options.defaultLevel {
                Text("Codex default is \(level).").font(.caption).foregroundStyle(.secondary)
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
            if settings?.supportsReasoningEffort == true {
                HerdrEffortPicker(options: options, effort: Binding(
                    get: { effort },
                    set: { value in Task { await save(value) } }
                ), accessibilityName: "Bot reasoning effort")
                .disabled(box.savingCodexEffort)
                Text(box.savingCodexEffort ? "Saving…" : "Applies to new sessions.").font(.caption).foregroundStyle(.secondary)
            }
            if !problem.isEmpty {
                Text(problem).font(.callout).foregroundStyle(.secondary)
                if settings == nil { Button("Retry") { Task { await load() } } }
            }
        }
        .task { await load() }
    }

    private func load() async {
        if let preset { settings = preset; return }
        do {
            let result = try await store.herdrClient(for: server).botAgentSettings(for: bot.id)
            try Task.checkCancellation()
            settings = result
            if !box.savingCodexEffort { box.codexEffort = (server, result.reasoningEffort) }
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
