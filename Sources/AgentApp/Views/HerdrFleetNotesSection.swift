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
        VStack(alignment: .leading, spacing: SettingsMetrics.sectionSpacing) {
            switch state {
            case .loading:
                StatusCard(kind: .working, title: "Loading fleet notes…")
            case .loaded(let notes):
                notesBlock(notes)
            case .unsupported:
                StatusCard(kind: .info, title: "Update \(server.name) to use Fleet Notes.") {
                    SettingsPaneButton(title: "Software Update…", pane: .updates)
                        .buttonStyle(.appleSecondary)
                        .controlSize(.small)
                        .padding(.top, 4)
                }
            case .failed(let problem):
                StatusCard(kind: .warning, title: "Couldn’t load fleet notes.", detail: problem) {
                    HStack(spacing: 8) {
                        Button("Retry") { attempt += 1 }
                            .buttonStyle(.appleSecondary)
                            .controlSize(.small)
                        SettingsPaneButton(title: "Server Settings…", pane: .servers)
                            .buttonStyle(.appleSecondary)
                            .controlSize(.small)
                    }
                    .padding(.top, 4)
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
        let userCount = notes.filter { !$0.isReadOnly }.count
        let problem = newKey.isEmpty && newText.isEmpty ? nil : Self.validationMessage(key: newKey, text: newText, notes: notes)
        return VStack(alignment: .leading, spacing: SettingsMetrics.sectionSpacing) {
            SettingsSectionCard(
                title: "Notes on \(server.name)",
                subtitle: "Every bot sees a changed note on its next turn, without being woken."
            ) {
                FactChip(text: "\(userCount) / 20 used", tone: userCount >= 20 ? .caution : .neutral)
            } content: {
                if notes.isEmpty {
                    EmptyNote(
                        symbol: "note.text",
                        title: "No notes yet.",
                        detail: "Add a short workspace note below to share context with every bot.",
                        colour: AppColor.clay
                    )
                } else {
                    VStack(alignment: .leading, spacing: 0) {
                        ForEach(Array(notes.enumerated()), id: \.element.id) { index, note in
                            if index > 0 { SettingsRowDivider() }
                            HStack(alignment: .top, spacing: 12) {
                                VStack(alignment: .leading, spacing: 4) {
                                    HStack(spacing: 8) {
                                        Text(note.key)
                                            .font(.system(.callout, design: .monospaced).weight(.semibold))
                                            .padding(.horizontal, 7)
                                            .padding(.vertical, 2)
                                            .background(AppColor.raised, in: RoundedRectangle(cornerRadius: 6, style: .continuous))
                                        if note.isReadOnly {
                                            FactChip(text: "Workspace", tone: .neutral)
                                        }
                                    }
                                    Text(note.text)
                                        .font(.callout)
                                        .textSelection(.enabled)
                                        .fixedSize(horizontal: false, vertical: true)
                                    Text("\(note.author) · \(note.updatedAt.formatted(.relative(presentation: .named)))" + (note.isReadOnly ? " · set by the workspace" : ""))
                                        .font(.caption)
                                        .foregroundStyle(AppColor.secondaryText)
                                }
                                Spacer(minLength: 8)
                                if !note.isReadOnly {
                                    HStack(spacing: 6) {
                                        Button("Edit") {
                                            newKey = note.key
                                            newText = note.text
                                            editError = nil
                                        }
                                        .buttonStyle(.appleSecondary)
                                        .controlSize(.small)
                                        .disabled(editTask != nil)
                                        .accessibilityLabel("Edit fleet note \(note.key)")
                                        Button("Remove", role: .destructive) { save(key: note.key, text: nil) }
                                            .buttonStyle(.appleDestructive)
                                            .controlSize(.small)
                                            .disabled(editTask != nil)
                                            .accessibilityLabel("Remove fleet note \(note.key)")
                                    }
                                }
                            }
                        }
                    }
                }
            }

            SettingsSectionCard(title: "Add or update a note") {
                VStack(alignment: .leading, spacing: 10) {
                    HStack(spacing: 8) {
                        TextField("key", text: $newKey)
                            .textFieldStyle(.roundedBorder)
                            .font(.system(.body, design: .monospaced))
                            .frame(width: 150)
                            .accessibilityLabel("Fleet note key")
                        TextField("One line, at most 300 characters", text: $newText)
                            .textFieldStyle(.roundedBorder)
                            .accessibilityLabel("Fleet note text")
                        Button("Save note") { save(key: newKey, text: newText) }
                            .buttonStyle(.appleProminent)
                            .controlSize(.small)
                            .disabled(newKey.isEmpty || problem != nil)
                    }
                    .disabled(editTask != nil)
                    Text(problem ?? "A key is 1 to 32 lowercase letters, digits or dashes. A note is one line of at most 300 characters. \(userCount) of 20 notes used.")
                        .font(.caption)
                        .foregroundStyle(problem != nil ? AppColor.caution : AppColor.secondaryText)
                        .fixedSize(horizontal: false, vertical: true)
                    if let editError { StatusCard(kind: .warning, title: editError) }
                }
            }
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
