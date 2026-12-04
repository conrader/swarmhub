import SwiftUI

/// Settings → Advanced → Servers and keys → Helpers, under each Herdr server: its fleet notes (short facts every bot
/// sees on its next turn), the default model per agent program, and the fallback list a bot moves to when its
/// provider is out of quota. An older server without the notes route shows no notes block, and one without the
/// `default_models` or `fallback_models` setting shows no such rows; none of that is an error. The same goes for the
/// trigger quiet period (0.8.156).
struct HerdrFleetNotesSection: View {
    @EnvironmentObject private var store: AppStore
    let server: HerdrServer
    let named: Bool
    @State private var notes: [FleetNote]?
    @State private var defaults: HerdrDefaultModelsDraft?
    @State private var savedDefaults = HerdrDefaultModelsDraft()
    @State private var fallbacks: HerdrFallbackModelsDraft?
    @State private var savedFallbacks = HerdrFallbackModelsDraft()
    @State private var templates: [HerdrClient.Template] = []
    @State private var fallbacksNote = ""
    @State private var newKey = ""; @State private var newText = ""
    @State private var failure = ""; @State private var defaultsNote = ""; @State private var busy = false
    @State private var quiet: String?; @State private var savedQuiet = ""; @State private var quietMax: Int?; @State private var quietNote = ""
    @State private var quietChanged: HerdrBotSettings.QuietChange?

    init(server: HerdrServer, named: Bool = false, preset: [FleetNote]? = nil, presetDefaults: [String: String]? = nil) {
        self.server = server; self.named = named
        _notes = State(initialValue: preset); _defaults = State(initialValue: presetDefaults.map { HerdrDefaultModelsDraft($0) })
        _savedDefaults = State(initialValue: HerdrDefaultModelsDraft(presetDefaults ?? [:]))
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 22) {
            if let notes { notesBlock(notes) }
            if defaults != nil { modelsBlock }
            if fallbacks != nil { fallbacksBlock }
            if quiet != nil { quietBlock }
        }
        .task(id: server.id) { if store.launchWorkEnabled { await load() } }
    }

    private func notesBlock(_ notes: [FleetNote]) -> some View {
        VStack(alignment: .leading, spacing: 12) {
            GroupHeading(title: named ? "Fleet notes on \(server.name)" : "Fleet notes",
                         detail: "Every bot sees a changed note on its next turn, without being woken.")
            ForEach(notes) { note in
                HStack(alignment: .firstTextBaseline, spacing: 10) {
                    VStack(alignment: .leading, spacing: 2) {
                        Text(note.key).font(.headline.monospaced())
                        Text(note.text).font(.callout).textSelection(.enabled).fixedSize(horizontal: false, vertical: true)
                        Text("\(note.author) · \(note.updatedAt.formatted(.relative(presentation: .named)))" + (note.isReadOnly ? " · set by the workspace" : ""))
                            .font(.caption).foregroundStyle(.secondary)
                    }
                    Spacer(minLength: 8)
                    if !note.isReadOnly {
                        Button("Edit") { newKey = note.key; newText = note.text; failure = "" }.disabled(busy)
                        Button("Remove", role: .destructive) { save(key: note.key, text: nil) }.disabled(busy)
                            .accessibilityLabel("Remove fleet note \(note.key)")
                    }
                }
            }
            if notes.isEmpty { Text("No notes yet.").font(.callout).foregroundStyle(.secondary) }
            let problem = newKey.isEmpty && newText.isEmpty ? nil : Self.validationMessage(key: newKey, text: newText)
            HStack(spacing: 8) {
                TextField("key", text: $newKey).textFieldStyle(.roundedBorder).frame(width: 150).accessibilityLabel("Fleet note key")
                TextField("One line, at most 300 characters", text: $newText).textFieldStyle(.roundedBorder).accessibilityLabel("Fleet note text")
                Button("Save note") { save(key: newKey, text: newText) }
                    .buttonStyle(.appleProminent).disabled(busy || newKey.isEmpty || problem != nil)
            }
            Text(problem ?? "A key is 1 to 32 lowercase letters, digits or dashes. A note is one line of at most 300 characters. \(notes.filter { !$0.isReadOnly }.count) of 20 notes used.")
                .font(.callout).foregroundStyle(.secondary)
            if !failure.isEmpty { StatusCard(kind: .warning, title: failure) }
        }
    }

    private var modelsBlock: some View {
        VStack(alignment: .leading, spacing: 10) {
            GroupHeading(title: "Default models", detail: "The model a bot or helper of each program starts on when it has none of its own. Leave a row empty for the program’s own default.")
            ForEach(HerdrDefaultModelsDraft.programs, id: \.kind) { program in
                let text = Binding(get: { defaults?.model(for: program.kind) ?? "" }, set: { defaults?.set(program.kind, $0) })
                HStack {
                    Text(program.name).frame(width: 150, alignment: .leading)
                    TextField("Model id", text: text).textFieldStyle(.roundedBorder).accessibilityLabel("Default model for \(program.name)")
                }
            }
            let problem = HerdrDefaultModelsDraft.programs.compactMap { HerdrDefaultModelsDraft.validationMessage(program: $0.kind, model: defaults?.model(for: $0.kind) ?? "") }.first
            HStack(spacing: 10) {
                Button("Save") { saveDefaults() }.buttonStyle(.appleProminent).disabled(busy || defaults == savedDefaults || problem != nil)
                if defaults != savedDefaults { Button("Revert") { defaults = savedDefaults; defaultsNote = "" }.disabled(busy) }
                Text(problem ?? defaultsNote).font(.callout).foregroundStyle(.secondary)
            }.controlSize(.large)
        }
    }

    private var fallbacksBlock: some View {
        VStack(alignment: .leading, spacing: 10) {
            GroupHeading(title: "Fallback when a provider is out of quota",
                         detail: "A bot whose provider says its quota is used up works on the first of these whose provider is not out too, until the quota resets. Its own model stays as set. Turn it off per bot in the bot’s settings.")
            ForEach(Array((fallbacks?.entries ?? []).enumerated()), id: \.element.id) { index, entry in
                let model = Binding(get: { fallbacks?.entry(at: index)?.model ?? "" }, set: { if fallbacks?.entries.indices.contains(index) == true { fallbacks?.entries[index].model = $0 } })
                HStack {
                    Text("\(index + 1).").monospacedDigit().foregroundStyle(.secondary).frame(width: 22, alignment: .trailing)
                    templatePicker(index: index, current: entry.template).frame(width: 190)
                    TextField("Model id", text: model).textFieldStyle(.roundedBorder).accessibilityLabel("Fallback \(index + 1) model")
                    Button { fallbacks?.move(from: index, to: index - 1) } label: { Image(systemName: "arrow.up") }
                        .buttonStyle(.borderless).disabled(index == 0).accessibilityLabel("Move fallback \(index + 1) up")
                    Button { fallbacks?.move(from: index, to: index + 1) } label: { Image(systemName: "arrow.down") }
                        .buttonStyle(.borderless).disabled(index == (fallbacks?.entries.count ?? 0) - 1).accessibilityLabel("Move fallback \(index + 1) down")
                    Button(role: .destructive) { fallbacks?.remove(at: index) } label: { Image(systemName: "minus.circle") }
                        .buttonStyle(.borderless).accessibilityLabel("Remove fallback \(index + 1)")
                }
            }
            if fallbacks?.entries.isEmpty == true { Text("No fallback: a bot out of quota waits until its quota resets.").font(.callout).foregroundStyle(.secondary) }
            let problem = fallbacks?.validationMessage
            HStack(spacing: 10) {
                Button("Add fallback") { fallbacks?.add(template: templates.first?.name ?? "swarmhub-codex") }.disabled(busy || fallbacks?.canAdd != true)
                Button("Save") { saveFallbacks() }.buttonStyle(.appleProminent).disabled(busy || fallbacks == savedFallbacks || problem != nil)
                if fallbacks != savedFallbacks { Button("Revert") { fallbacks = savedFallbacks; fallbacksNote = "" }.disabled(busy) }
                Text(problem ?? fallbacksNote).font(.callout).foregroundStyle(.secondary)
            }.controlSize(.large)
        }
    }

    private var quietBlock: some View {
        VStack(alignment: .leading, spacing: 10) {
            GroupHeading(title: "Quiet period for chat messages",
                         detail: "Chat messages that arrive through a webhook marked as quiet (WhatsApp and other communicators) wait until no new one came for this long, then wake their bot once with all of them" + (quietMax.map { ", or after \($0 / 60) minutes at most." } ?? ".") + " Email and urgent events do not wait. 0 turns it off.")
            let text = Binding(get: { quiet ?? "" }, set: { quiet = $0 })
            let problem = Self.quietValidationMessage(quiet ?? "")
            HStack(spacing: 10) {
                TextField("Seconds", text: text).textFieldStyle(.roundedBorder).frame(width: 90).accessibilityLabel("Quiet period in seconds")
                Text("seconds").foregroundStyle(.secondary)
                Button("Save") { saveQuiet() }.buttonStyle(.appleProminent).disabled(busy || quiet == savedQuiet || problem != nil)
                if quiet != savedQuiet { Button("Revert") { quiet = savedQuiet; quietNote = "" }.disabled(busy) }
                Text(problem ?? quietNote).font(.callout).foregroundStyle(.secondary)
            }.controlSize(.large)
            if let line = Self.quietChangedLine(quietChanged) { Text(line).font(.caption).foregroundStyle(.secondary) }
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
        // An older server answers 404 (or something else we cannot read): the block is simply not shown.
        notes = try? await client.fleetNotes()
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

    private func save(key: String, text: String?) {
        failure = ""; busy = true
        Task {
            do {
                notes = try await store.herdrClient(for: server).setFleetNote(key: key, text: text)
                if text != nil { newKey = ""; newText = "" }
            } catch { failure = error.localizedDescription }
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

    /// The server's own refusal sentences, so a bad note is caught before it is sent.
    nonisolated static func validationMessage(key: String, text: String) -> String? {
        let keyOK = (1...32).contains(key.utf8.count) && key.utf8.allSatisfy { ($0 >= 97 && $0 <= 122) || ($0 >= 48 && $0 <= 57) || $0 == 45 }
        if !keyOK { return "A fleet note key is 1 to 32 lowercase letters, digits or dashes." }
        if text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty || text.count > 300 || text.unicodeScalars.contains(where: { CharacterSet.controlCharacters.contains($0) || $0 == "\n" || $0 == "\r" })
            || text.contains("[SwarmHub") || text.contains("[/SwarmHub") {
            return "A fleet note is one line of at most 300 characters."
        }
        if FleetNote.reservedKeys.contains(key) { return "That fleet note key belongs to the workspace and cannot be set." }
        return nil
    }
}
