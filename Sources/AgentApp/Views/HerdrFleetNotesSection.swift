import SwiftUI

/// Settings → Advanced → Servers and keys → Helpers, under each Herdr server: its fleet notes (short facts every bot
/// sees on its next turn) and the default model per agent program. An older server without the notes route shows
/// no notes block, and one without the `default_models` setting shows no model rows; neither is an error.
struct HerdrFleetNotesSection: View {
    @EnvironmentObject private var store: AppStore
    let server: HerdrServer
    let named: Bool
    @State private var notes: [FleetNote]?
    @State private var defaults: HerdrDefaultModelsDraft?
    @State private var savedDefaults = HerdrDefaultModelsDraft()
    @State private var newKey = ""; @State private var newText = ""
    @State private var failure = ""; @State private var defaultsNote = ""; @State private var busy = false

    init(server: HerdrServer, named: Bool = false, preset: [FleetNote]? = nil, presetDefaults: [String: String]? = nil) {
        self.server = server; self.named = named
        _notes = State(initialValue: preset); _defaults = State(initialValue: presetDefaults.map { HerdrDefaultModelsDraft($0) })
        _savedDefaults = State(initialValue: HerdrDefaultModelsDraft(presetDefaults ?? [:]))
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 22) {
            if let notes { notesBlock(notes) }
            if defaults != nil { modelsBlock }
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

    private func load() async {
        guard let client = try? store.herdrClient(for: server) else { return }
        // An older server answers 404 (or something else we cannot read): the block is simply not shown.
        notes = try? await client.fleetNotes()
        if let models = try? await client.botSettings().settings.defaultModels {
            defaults = HerdrDefaultModelsDraft(models); savedDefaults = defaults ?? savedDefaults
        } else { defaults = nil }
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
