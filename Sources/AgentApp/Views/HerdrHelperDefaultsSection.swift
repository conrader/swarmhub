import SwiftUI

/// Settings → Servers → Helpers: workspace defaults, quota fallback and the trigger quiet period.
/// Each group is shown when the server reports support for the setting.
struct HerdrHelperDefaultsSection: View {
    @EnvironmentObject private var store: AppStore
    let server: HerdrServer
    @State private var defaults: HerdrDefaultModelsDraft?
    @State private var savedDefaults = HerdrDefaultModelsDraft()
    @State private var fallbacks: HerdrFallbackModelsDraft?
    @State private var savedFallbacks = HerdrFallbackModelsDraft()
    @State private var templates: [HerdrClient.Template] = []
    @State private var fallbacksNote = ""
    @State private var defaultsNote = ""
    @State private var busy = false
    @State private var quiet: String?; @State private var savedQuiet = ""; @State private var quietMax: Int?; @State private var quietNote = ""
    @State private var quietChanged: HerdrBotSettings.QuietChange?

    var body: some View {
        VStack(alignment: .leading, spacing: 22) {
            if defaults != nil { modelsBlock }
            if fallbacks != nil { fallbacksBlock }
            if quiet != nil { quietBlock }
        }
        .task(id: server.id) { if store.launchWorkEnabled { await load() } }
    }

    private var modelsBlock: some View {
        SettingsSectionCard(
            title: "Default models",
            subtitle: "The model a bot or helper of each program starts on when it has none of its own. Leave a row empty for the program’s own default."
        ) {
            VStack(alignment: .leading, spacing: 10) {
                ForEach(HerdrDefaultModelsDraft.programs, id: \.kind) { program in
                    let text = Binding(get: { defaults?.model(for: program.kind) ?? "" }, set: { defaults?.set(program.kind, $0) })
                    HStack(spacing: 10) {
                        Text(program.name)
                            .font(.body.weight(.medium))
                            .frame(width: 140, alignment: .leading)
                        TextField("Model id", text: text)
                            .textFieldStyle(.roundedBorder)
                            .accessibilityLabel("Default model for \(program.name)")
                    }
                }
                let problem = HerdrDefaultModelsDraft.programs.compactMap { HerdrDefaultModelsDraft.validationMessage(program: $0.kind, model: defaults?.model(for: $0.kind) ?? "") }.first
                HStack(spacing: 8) {
                    Button("Save") { saveDefaults() }
                        .buttonStyle(.appleProminent)
                        .controlSize(.small)
                        .disabled(busy || defaults == savedDefaults || problem != nil)
                    if defaults != savedDefaults {
                        Button("Revert") { defaults = savedDefaults; defaultsNote = "" }
                            .buttonStyle(.appleSecondary)
                            .controlSize(.small)
                            .disabled(busy)
                    }
                    Text(problem ?? defaultsNote).font(.callout).foregroundStyle(AppColor.secondaryText)
                }
                .padding(.top, 4)
            }
        }
    }

    private var fallbacksBlock: some View {
        SettingsSectionCard(
            title: "Fallback when a provider is out of quota",
            subtitle: "A bot whose provider says its quota is used up works on the first of these whose provider is not out too, until the quota resets. Its own model stays as set. Turn it off per bot in the bot’s settings."
        ) {
            VStack(alignment: .leading, spacing: 10) {
                ForEach(Array((fallbacks?.entries ?? []).enumerated()), id: \.element.id) { index, entry in
                    let model = Binding(get: { fallbacks?.entry(at: index)?.model ?? "" }, set: { if fallbacks?.entries.indices.contains(index) == true { fallbacks?.entries[index].model = $0 } })
                    HStack(spacing: 8) {
                        Text("\(index + 1).").monospacedDigit().foregroundStyle(.secondary).frame(width: 20, alignment: .trailing)
                        templatePicker(index: index, current: entry.template).frame(width: 185)
                        TextField("Model id", text: model).textFieldStyle(.roundedBorder).accessibilityLabel("Fallback \(index + 1) model")
                        Button { fallbacks?.move(from: index, to: index - 1) } label: { Image(systemName: "arrow.up") }
                            .buttonStyle(.appleIcon).controlSize(.small).disabled(index == 0).help("Try this fallback earlier").accessibilityLabel("Move fallback \(index + 1) up")
                        Button { fallbacks?.move(from: index, to: index + 1) } label: { Image(systemName: "arrow.down") }
                            .buttonStyle(.appleIcon).controlSize(.small).disabled(index == (fallbacks?.entries.count ?? 0) - 1).help("Try this fallback later").accessibilityLabel("Move fallback \(index + 1) down")
                        Button(role: .destructive) { fallbacks?.remove(at: index) } label: { Image(systemName: "minus.circle") }
                            .buttonStyle(.appleIcon).controlSize(.small).help("Remove this fallback").accessibilityLabel("Remove fallback \(index + 1)")
                    }
                }
                if fallbacks?.entries.isEmpty == true {
                    Text("No fallback: a bot out of quota waits until its quota resets.")
                        .font(.callout)
                        .foregroundStyle(AppColor.secondaryText)
                }
                let problem = fallbacks?.validationMessage
                HStack(spacing: 8) {
                    Button("Add fallback") { fallbacks?.add(template: templates.first?.name ?? "swarmhub-codex") }
                        .buttonStyle(.appleSecondary)
                        .controlSize(.small)
                        .disabled(busy || fallbacks?.canAdd != true)
                    Button("Save") { saveFallbacks() }
                        .buttonStyle(.appleProminent)
                        .controlSize(.small)
                        .disabled(busy || fallbacks == savedFallbacks || problem != nil)
                    if fallbacks != savedFallbacks {
                        Button("Revert") { fallbacks = savedFallbacks; fallbacksNote = "" }
                            .buttonStyle(.appleSecondary)
                            .controlSize(.small)
                            .disabled(busy)
                    }
                    Text(problem ?? fallbacksNote).font(.callout).foregroundStyle(AppColor.secondaryText)
                }
                .padding(.top, 4)
            }
        }
    }

    private var quietBlock: some View {
        SettingsSectionCard(
            title: "Quiet period for chat messages",
            subtitle: "Chat messages that arrive through a webhook marked as quiet (WhatsApp and other communicators) wait until no new one came for this long, then wake their bot once with all of them" + (quietMax.map { ", or after \($0 / 60) minutes at most." } ?? ".") + " Email and urgent events do not wait. 0 turns it off."
        ) {
            VStack(alignment: .leading, spacing: 8) {
                let text = Binding(get: { quiet ?? "" }, set: { quiet = $0 })
                let problem = Self.quietValidationMessage(quiet ?? "")
                HStack(spacing: 8) {
                    TextField("Seconds", text: text).textFieldStyle(.roundedBorder).frame(width: 90).accessibilityLabel("Quiet period in seconds")
                    Text("seconds").foregroundStyle(.secondary)
                    Button("Save") { saveQuiet() }
                        .buttonStyle(.appleProminent)
                        .controlSize(.small)
                        .disabled(busy || quiet == savedQuiet || problem != nil)
                    if quiet != savedQuiet {
                        Button("Revert") { quiet = savedQuiet; quietNote = "" }
                            .buttonStyle(.appleSecondary)
                            .controlSize(.small)
                            .disabled(busy)
                    }
                    Text(problem ?? quietNote).font(.callout).foregroundStyle(AppColor.secondaryText)
                }
                if let line = Self.quietChangedLine(quietChanged) { Text(line).font(.caption).foregroundStyle(.secondary) }
            }
        }
    }

    /// "Last changed by Comms, 5 minutes ago"; nil when nobody changed it yet.
    nonisolated static func quietChangedLine(_ change: HerdrBotSettings.QuietChange?, now: Date = Date()) -> String? {
        guard let change else { return nil }
        let at = Date(timeIntervalSince1970: Double(change.atMs) / 1_000)
        let who = change.by == "person" ? "you" : change.by
        return "Last changed by \(who), \(at.formatted(.relative(presentation: .named, unitsStyle: .wide)))"
    }

    /// The server's programs by name; a template the server no longer offers stays listed so it can be seen and changed.
    @ViewBuilder private func templatePicker(index: Int, current: String) -> some View {
        let selection = Binding(get: { fallbacks?.entry(at: index)?.template ?? current }, set: { if fallbacks?.entries.indices.contains(index) == true { fallbacks?.entries[index].template = $0 } })
        if templates.isEmpty {
            TextField("Template", text: selection).textFieldStyle(.roundedBorder).accessibilityLabel("Fallback \(index + 1) program")
        } else {
            Picker("Fallback \(index + 1) program", selection: selection) {
                ForEach(templates, id: \.name) { Text($0.pickerLabel).tag($0.name) }
                if !templates.contains(where: { $0.name == current }) { Text(current).tag(current) }
            }.labelsHidden()
        }
    }

    private func load() async {
        guard let client = try? store.herdrClient(for: server) else { return }
        let answer = try? await client.botSettings()
        let settings = answer?.settings
        if let models = settings?.defaultModels {
            defaults = HerdrDefaultModelsDraft(models); savedDefaults = defaults ?? savedDefaults
        } else { defaults = nil }
        if let list = settings?.fallbackModels {
            templates = (try? await client.workspace().templates.filter { $0.error == nil }) ?? []
            fallbacks = HerdrFallbackModelsDraft(list); savedFallbacks = fallbacks ?? savedFallbacks
        } else { fallbacks = nil }
        if let seconds = settings?.triggerQuietSeconds {
            quiet = String(seconds); savedQuiet = String(seconds); quietMax = settings?.triggerQuietMaxSeconds
            quietChanged = answer?.triggerQuietChanged
        } else { quiet = nil }
    }

    private func saveQuiet() {
        guard let seconds = Self.quietSeconds(quiet ?? "") else { return }
        busy = true; quietNote = ""
        Task {
            do {
                let saved = try await store.herdrClient(for: server).saveTriggerQuiet(seconds: seconds)
                let now = String(saved.settings.triggerQuietSeconds ?? seconds)
                quiet = now; savedQuiet = now; quietMax = saved.settings.triggerQuietMaxSeconds ?? quietMax
                quietChanged = saved.triggerQuietChanged ?? quietChanged
                quietNote = "Saved. It applies to the next message."
            } catch { quietNote = error.localizedDescription }
            busy = false
        }
    }

    /// The quiet period typed into the field, when the server would take it (0 to 600 seconds).
    nonisolated static func quietSeconds(_ text: String) -> Int? {
        guard let seconds = Int(text.trimmingCharacters(in: .whitespacesAndNewlines)), (0...600).contains(seconds) else { return nil }
        return seconds
    }

    /// The server's own refusal sentence, so a bad number is caught before it is sent.
    nonisolated static func quietValidationMessage(_ text: String) -> String? {
        quietSeconds(text) == nil ? "trigger_quiet_seconds must be between 0 and 600." : nil
    }

    private func saveFallbacks() {
        guard let sending = fallbacks?.models else { return }
        busy = true; fallbacksNote = ""
        Task {
            do {
                let saved = try await store.herdrClient(for: server).saveFallbackModels(sending)
                fallbacks = HerdrFallbackModelsDraft(saved.settings.fallbackModels ?? sending); savedFallbacks = fallbacks ?? savedFallbacks
                fallbacksNote = "Saved. It applies the next time a provider is out of quota."
            } catch { fallbacksNote = error.localizedDescription }
            busy = false
        }
    }

    private func saveDefaults() {
        guard let sending = defaults?.models else { return }
        busy = true; defaultsNote = ""
        Task {
            do {
                let saved = try await store.herdrClient(for: server).saveDefaultModels(sending)
                defaults = HerdrDefaultModelsDraft(saved.settings.defaultModels ?? sending); savedDefaults = defaults ?? savedDefaults
                defaultsNote = "Saved. It applies to the next bot or helper that starts."
            } catch { defaultsNote = error.localizedDescription }
            busy = false
        }
    }
}
