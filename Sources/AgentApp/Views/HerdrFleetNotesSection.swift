import SwiftUI

/// Settings → Fleet Notes, scoped to the active workspace.
struct HerdrFleetNotesSection: View {
    @EnvironmentObject private var store: AppStore
    let server: HerdrServer
    @State private var state = LoadState.loading
    @State private var attempt = 0
    @State private var newKey = ""
    @State private var newText = ""
    @State private var editError: String?
    @State private var editTask: Task<Void, Never>?

    private enum LoadState {
        case loading, loaded([FleetNote]), unsupported, failed(String)
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 12) {
            GroupHeading(title: "Notes on \(server.name)",
                         detail: "Every bot sees a changed note on its next turn, without being woken.")
            switch state {
            case .loading:
                StatusCard(kind: .working, title: "Loading fleet notes…")
            case .loaded(let notes):
                notesBlock(notes)
            case .unsupported:
                StatusCard(kind: .info, title: "Update \(server.name) to use Fleet Notes.")
                SettingsPaneButton(title: "Software Update…", pane: .updates)
            case .failed(let problem):
                StatusCard(kind: .warning, title: "Couldn’t load fleet notes.", detail: problem)
                HStack {
                    Button("Retry") { attempt += 1 }
                    SettingsPaneButton(title: "Server Settings…", pane: .servers)
                }
            }
        }
        .task(id: attempt) {
            if store.launchWorkEnabled { await load() }
        }
        .onDisappear {
            editTask?.cancel()
            editTask = nil
        }
    }

    private func notesBlock(_ notes: [FleetNote]) -> some View {
        VStack(alignment: .leading, spacing: 12) {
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
                        Button("Edit") {
                            newKey = note.key
                            newText = note.text
                            editError = nil
                        }
                        .disabled(editTask != nil)
                        .accessibilityLabel("Edit fleet note \(note.key)")
                        Button("Remove", role: .destructive) { save(key: note.key, text: nil) }.disabled(editTask != nil)
                            .accessibilityLabel("Remove fleet note \(note.key)")
                    }
                }
            }
            if notes.isEmpty { Text("No notes yet.").font(.callout).foregroundStyle(.secondary) }
            let problem = newKey.isEmpty && newText.isEmpty ? nil : Self.validationMessage(key: newKey, text: newText, notes: notes)
            HStack(spacing: 8) {
                TextField("key", text: $newKey).textFieldStyle(.roundedBorder).frame(width: 150).accessibilityLabel("Fleet note key")
                TextField("One line, at most 300 characters", text: $newText).textFieldStyle(.roundedBorder).accessibilityLabel("Fleet note text")
                Button("Save note") { save(key: newKey, text: newText) }
                    .buttonStyle(.appleProminent).disabled(newKey.isEmpty || problem != nil)
            }
            .disabled(editTask != nil)
            Text(problem ?? "A key is 1 to 32 lowercase letters, digits or dashes. A note is one line of at most 300 characters. \(notes.filter { !$0.isReadOnly }.count) of 20 notes used.")
                .font(.callout).foregroundStyle(.secondary)
            if let editError { StatusCard(kind: .warning, title: editError) }
        }
    }

    private func load() async {
        guard isCurrent else { return }
        state = .loading
        do {
            let notes = try await store.herdrClient(for: server).fleetNotes()
            guard isCurrent else { return }
            state = .loaded(notes)
        } catch {
            guard isCurrent else { return }
            if case .http(404, _)? = error as? HerdrClient.Failure {
                state = .unsupported
            } else {
                state = .failed(error.localizedDescription)
            }
        }
    }

    private func save(key: String, text: String?) {
        guard editTask == nil, isCurrent, case .loaded(let notes) = state else { return }
        if let text {
            guard Self.validationMessage(key: key, text: text, notes: notes) == nil else { return }
        } else {
            guard notes.contains(where: { $0.key == key && !$0.isReadOnly }) else { return }
        }
        editError = nil
        editTask = Task {
            defer { if !Task.isCancelled { editTask = nil } }
            guard isCurrent else { return }
            do {
                let notes = try await store.herdrClient(for: server).setFleetNote(key: key, text: text)
                guard isCurrent else { return }
                state = .loaded(notes)
                if text != nil {
                    newKey = ""
                    newText = ""
                }
            } catch {
                guard isCurrent else { return }
                editError = error.localizedDescription
            }
        }
    }

    private var isCurrent: Bool { !Task.isCancelled && store.theHerdrServer == server }

    /// The server's own refusal sentences, so a bad note is caught before it is sent.
    nonisolated static func validationMessage(key: String, text: String, notes: [FleetNote] = []) -> String? {
        let keyOK = (1...32).contains(key.utf8.count) && key.utf8.allSatisfy { ($0 >= 97 && $0 <= 122) || ($0 >= 48 && $0 <= 57) || $0 == 45 }
        if !keyOK { return "A fleet note key is 1 to 32 lowercase letters, digits or dashes." }
        if text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty || text.count > 300 || text.unicodeScalars.contains(where: { CharacterSet.controlCharacters.contains($0) || $0 == "\n" || $0 == "\r" })
            || text.contains("[SwarmHub") || text.contains("[/SwarmHub") {
            return "A fleet note is one line of at most 300 characters."
        }
        if FleetNote.reservedKeys.contains(key) || notes.contains(where: { $0.key == key && $0.isReadOnly }) {
            return "That fleet note key belongs to the workspace and cannot be set."
        }
        return nil
    }
}
