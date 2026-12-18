import SwiftUI

/// Native iOS sheet for viewing, adding, editing, and toggling Standing Rules & Playbooks for a bot.
struct BotRulesPlaybooksSheet: View {
    @Environment(MobileStore.self) private var store
    @Environment(\.dismiss) private var dismiss

    let bot: Bot
    let connection: UUID

    @State private var playbooks: [BotPlaybook]?
    @State private var loading = false
    @State private var saving = false
    @State private var error: String?
    @State private var editor: EditorTarget?

    private enum SaveError: LocalizedError {
        case disconnected
        case connectionChanged

        var errorDescription: String? {
            switch self {
            case .disconnected:
                "Not connected to the workspace server. Reconnect and try again."
            case .connectionChanged:
                "The workspace connection changed. Close and reopen Rules & Playbooks to continue."
            }
        }
    }

    private struct EditorTarget: Identifiable {
        let id = UUID()
        var playbook: BotPlaybook?
        var defaultAlways: Bool
    }

    private var standingRules: [BotPlaybook] {
        (playbooks ?? []).filter(\.isStandingRule)
    }

    private var conditionalPlaybooks: [BotPlaybook] {
        (playbooks ?? []).filter { !$0.isStandingRule }
    }

    private var activeStandingRules: [BotPlaybook] {
        standingRules.filter(\.enabled)
    }

    private var usedBytes: Int {
        activeStandingRules.reduce(0) { $0 + $1.bodyByteCount }
    }

    private var overBudget: Bool {
        usedBytes > BotPlaybookDraft.standingRuleBudgetBytes
            || activeStandingRules.count > BotPlaybookDraft.standingRuleMaxCount
    }

    private var budgetSummary: String {
        let usedKB = Double(usedBytes) / 1024.0
        let capKB = Double(BotPlaybookDraft.standingRuleBudgetBytes) / 1024.0
        return String(
            format: "%d/%d active · %.1f / %.1f KiB",
            activeStandingRules.count,
            BotPlaybookDraft.standingRuleMaxCount,
            usedKB,
            capKB
        )
    }

    var body: some View {
        NavigationStack {
            List {
                if let error, playbooks != nil {
                    Section {
                        Label(error, systemImage: "exclamationmark.triangle")
                            .foregroundStyle(.red)
                            .font(.footnote)
                    }
                }

                if loading && playbooks == nil {
                    Section {
                        HStack {
                            Spacer()
                            ProgressView("Loading rules & playbooks…")
                            Spacer()
                        }
                        .padding(.vertical, 12)
                    }
                } else if playbooks == nil {
                    Section {
                        ContentUnavailableView {
                            Label("Unable to Load Rules & Playbooks", systemImage: "exclamationmark.triangle")
                        } description: {
                            Text(error ?? SaveError.disconnected.errorDescription ?? "Unable to reach the workspace server.")
                        } actions: {
                            Button("Retry") {
                                Task { await reload() }
                            }
                            .buttonStyle(.borderedProminent)
                            .disabled(loading || store.api == nil)
                        }
                    }
                } else if let playbooks, playbooks.isEmpty {
                    Section {
                        ContentUnavailableView {
                            Label("No Standing Rules or Playbooks", systemImage: "pin.slash")
                        } description: {
                            Text("Standing Rules are always included on every turn for \(bot.name).")
                        } actions: {
                            Button("Add Standing Rule") {
                                editor = EditorTarget(playbook: nil, defaultAlways: true)
                            }
                            .buttonStyle(.borderedProminent)
                        }
                    }
                } else {
                    Section {
                        if standingRules.isEmpty {
                            Text("No standing rules yet.")
                                .foregroundStyle(.secondary)
                                .font(.callout)
                        } else {
                            ForEach(standingRules) { item in
                                row(for: item)
                            }
                        }
                    } header: {
                        HStack {
                            Label("Standing Rules", systemImage: "pin.fill")
                            Spacer()
                            Text(budgetSummary)
                                .font(.caption2.monospacedDigit())
                                .foregroundStyle(overBudget ? Color.orange : .secondary)
                        }
                    } footer: {
                        Text("Always included on every turn (up to 3 active rules / 3.0 KiB total). Never evicted by keyword playbooks.")
                    }

                    Section {
                        if conditionalPlaybooks.isEmpty {
                            Text("No conditional playbooks.")
                                .foregroundStyle(.secondary)
                                .font(.callout)
                        } else {
                            ForEach(conditionalPlaybooks) { item in
                                row(for: item)
                            }
                        }
                    } header: {
                        Label("Playbooks", systemImage: "book.closed")
                    }
                }
            }
            .navigationTitle("Rules & Playbooks")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button("Done") { dismiss() }
                }
                ToolbarItem(placement: .primaryAction) {
                    Menu {
                        Button("New Standing Rule", systemImage: "pin") {
                            editor = EditorTarget(playbook: nil, defaultAlways: true)
                        }
                        Button("New Playbook", systemImage: "book.closed") {
                            editor = EditorTarget(playbook: nil, defaultAlways: false)
                        }
                    } label: {
                        Image(systemName: "plus")
                    }
                    .disabled(saving || store.api == nil)
                    .accessibilityLabel("Add Rule or Playbook")
                }
            }
            .refreshable {
                await reload()
            }
            .task {
                await reload()
            }
            .sheet(item: $editor) { target in
                BotPlaybookEditorSheet(
                    playbook: target.playbook,
                    defaultAlways: target.defaultAlways
                ) { draft in
                    try await save(draft, replacing: target.playbook)
                }
            }
        }
    }

    private func row(for item: BotPlaybook) -> some View {
        HStack(alignment: .top, spacing: 12) {
            Button {
                editor = EditorTarget(playbook: item, defaultAlways: item.isStandingRule)
            } label: {
                VStack(alignment: .leading, spacing: 4) {
                    HStack(spacing: 6) {
                        Text(item.title)
                            .font(.body.weight(.semibold))
                            .foregroundStyle(.primary)
                        if item.isFleet {
                            Text("Fleet")
                                .font(.caption2.weight(.semibold))
                                .padding(.horizontal, 6)
                                .padding(.vertical, 2)
                                .background(Color.accentColor.opacity(0.14), in: Capsule())
                                .foregroundStyle(Color.accentColor)
                        }
                    }
                    Text(item.bodyMd)
                        .font(.caption)
                        .foregroundStyle(.secondary)
                        .lineLimit(2)
                    HStack(spacing: 8) {
                        Text(item.triggerSummary)
                            .font(.caption2)
                            .foregroundStyle(.secondary)
                            .lineLimit(1)
                        if item.isStandingRule {
                            Text("\(item.bodyByteCount) B")
                                .font(.caption2.monospacedDigit())
                                .foregroundStyle(.tertiary)
                        }
                    }
                }
                .frame(maxWidth: .infinity, alignment: .leading)
                .contentShape(Rectangle())
            }
            .buttonStyle(.plain)

            Toggle("", isOn: Binding(
                get: { item.enabled },
                set: { next in
                    Task { await toggle(item, enabled: next) }
                }
            ))
            .labelsHidden()
            .disabled(saving)
            .accessibilityLabel("Enable \(item.title)")
        }
        .padding(.vertical, 2)
    }

    private func reload() async {
        guard connection == store.connectionID else {
            error = SaveError.connectionChanged.errorDescription
            return
        }
        guard let api = store.api else {
            error = SaveError.disconnected.errorDescription
            return
        }
        loading = true
        error = nil
        defer { loading = false }
        do {
            playbooks = try await api.listPlaybooks(botID: bot.id)
        } catch {
            self.error = error.localizedDescription
        }
    }

    private func save(_ draft: BotPlaybookDraft, replacing original: BotPlaybook?) async throws {
        guard connection == store.connectionID else {
            throw SaveError.connectionChanged
        }
        guard let api = store.api else {
            throw SaveError.disconnected
        }
        saving = true
        error = nil
        defer { saving = false }
        var saved = try await api.upsertPlaybook(botID: bot.id, draft: draft)
        apply(saved)
        if original?.enabled == false && saved.enabled {
            saved = try await api.setPlaybookEnabled(
                botID: bot.id,
                slug: saved.slug,
                enabled: false,
                isFleet: saved.isFleet
            )
            apply(saved)
        }
    }

    private func toggle(_ item: BotPlaybook, enabled: Bool) async {
        guard connection == store.connectionID else {
            error = SaveError.connectionChanged.errorDescription
            return
        }
        guard let api = store.api else {
            error = SaveError.disconnected.errorDescription
            return
        }
        saving = true
        error = nil
        defer { saving = false }
        do {
            let updated = try await api.setPlaybookEnabled(
                botID: bot.id,
                slug: item.slug,
                enabled: enabled,
                isFleet: item.isFleet
            )
            apply(updated)
        } catch {
            self.error = error.localizedDescription
        }
    }

    private func apply(_ updated: BotPlaybook) {
        var list = playbooks ?? []
        if let index = list.firstIndex(where: { $0.id == updated.id }) {
            list[index] = updated
        } else {
            list.append(updated)
        }
        playbooks = list
    }
}

private struct BotPlaybookEditorSheet: View {
    let playbook: BotPlaybook?
    let onSave: (BotPlaybookDraft) async throws -> Void

    @Environment(\.dismiss) private var dismiss
    @State private var title: String
    @State private var slug: String
    @State private var slugCustomized: Bool
    @State private var always: Bool
    @State private var fleet: Bool
    @State private var keywords: String
    @State private var regex: String
    @State private var errorCodes: String
    @State private var priority: Int
    @State private var bodyMd: String
    @State private var showOptionalTriggers = false
    @State private var saving = false
    @State private var error: String?

    init(
        playbook: BotPlaybook?,
        defaultAlways: Bool,
        onSave: @escaping (BotPlaybookDraft) async throws -> Void
    ) {
        self.playbook = playbook
        self.onSave = onSave
        _title = State(initialValue: playbook?.title ?? "")
        _slug = State(initialValue: playbook?.slug ?? "")
        _slugCustomized = State(initialValue: playbook != nil)
        _always = State(initialValue: playbook?.triggers.always ?? defaultAlways)
        _fleet = State(initialValue: playbook?.isFleet ?? false)
        _keywords = State(initialValue: playbook?.triggers.keywords.joined(separator: ", ") ?? "")
        _regex = State(initialValue: playbook?.triggers.regex.joined(separator: "\n") ?? "")
        _errorCodes = State(initialValue: playbook?.triggers.errorCodes.joined(separator: "\n") ?? "")
        _priority = State(initialValue: playbook?.priority ?? 50)
        _bodyMd = State(initialValue: playbook?.bodyMd ?? "")
    }

    private var editedDraft: BotPlaybookDraft {
        BotPlaybookDraft(
            slug: slug.trimmingCharacters(in: .whitespacesAndNewlines),
            title: title.trimmingCharacters(in: .whitespacesAndNewlines),
            triggers: BotPlaybookTriggers(
                keywords: BotPlaybookTriggers.parseKeywords(keywords),
                regex: BotPlaybookTriggers.parseLines(regex),
                errorCodes: BotPlaybookTriggers.parseLines(errorCodes),
                always: always
            ),
            priority: priority,
            bodyMd: bodyMd,
            staleAfterD: playbook?.staleAfterD ?? 14,
            fleet: fleet
        )
    }

    private var canSubmit: Bool {
        !saving
            && !editedDraft.title.isEmpty
            && !editedDraft.slug.isEmpty
            && !editedDraft.bodyMd.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
    }

    var body: some View {
        NavigationStack {
            Form {
                Section {
                    TextField("Title", text: $title)
                        .onChange(of: title) { _, next in
                            if playbook == nil && !slugCustomized {
                                slug = BotPlaybookDraft.slugify(next)
                            }
                        }
                    if playbook == nil {
                        TextField("Slug", text: Binding(
                            get: { slug },
                            set: {
                                slugCustomized = true
                                slug = $0
                            }
                        ))
                        .textInputAutocapitalization(.never)
                        .autocorrectionDisabled()
                        Toggle("Fleet-wide", isOn: $fleet)
                    } else {
                        LabeledContent("Slug", value: slug)
                        LabeledContent("Scope", value: fleet ? "Fleet" : "This bot")
                    }
                    Toggle("Always include on every turn (Standing Rule)", isOn: $always)
                }

                Section {
                    if always {
                        DisclosureGroup("Optional trigger filters", isExpanded: $showOptionalTriggers) {
                            triggerInputs
                        }
                    } else {
                        triggerInputs
                    }
                    Stepper("Priority: \(priority)", value: $priority, in: 0...100)
                }

                Section {
                    ZStack(alignment: .topLeading) {
                        if bodyMd.isEmpty {
                            Text(always
                                ? "Write concise standing instructions to follow on every turn (usernames & Vault key names only, never plaintext passwords)."
                                : "Write Markdown steps (never plaintext passwords)."
                            )
                            .foregroundStyle(.tertiary)
                            .font(.callout)
                            .padding(.top, 8)
                            .padding(.leading, 4)
                            .allowsHitTesting(false)
                        }
                        TextEditor(text: $bodyMd)
                            .font(.system(.callout, design: .monospaced))
                            .frame(minHeight: 150)
                    }
                } header: {
                    HStack {
                        Text(always ? "Rule instructions" : "Markdown steps")
                        Spacer()
                        let bytes = bodyMd.utf8.count
                        Text("\(bytes) / \(BotPlaybookDraft.standingRuleBudgetBytes) B")
                            .font(.caption2.monospacedDigit())
                            .foregroundStyle(bytes > BotPlaybookDraft.standingRuleBudgetBytes ? Color.red : .secondary)
                    }
                }

                if let error {
                    Section {
                        Text(error)
                            .foregroundStyle(.red)
                            .font(.footnote)
                    }
                }
            }
            .disabled(saving)
            .navigationTitle(playbook == nil
                ? (always ? "New Standing Rule" : "New Playbook")
                : (always ? "Edit Standing Rule" : "Edit Playbook")
            )
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button("Cancel") { dismiss() }
                        .disabled(saving)
                }
                ToolbarItem(placement: .confirmationAction) {
                    Button("Save") { submit() }
                        .disabled(!canSubmit)
                }
            }
        }
    }

    @ViewBuilder
    private var triggerInputs: some View {
        TextField("Keywords (comma-separated)", text: $keywords)
            .textInputAutocapitalization(.never)
            .autocorrectionDisabled()
        TextField("Regex patterns (one per line)", text: $regex, axis: .vertical)
            .lineLimit(1...3)
            .textInputAutocapitalization(.never)
            .autocorrectionDisabled()
        TextField("Error codes (one per line)", text: $errorCodes, axis: .vertical)
            .lineLimit(1...3)
            .textInputAutocapitalization(.never)
            .autocorrectionDisabled()
    }

    private func submit() {
        let draft = editedDraft
        saving = true
        error = nil
        Task {
            defer { saving = false }
            do {
                try await onSave(draft)
                dismiss()
            } catch {
                self.error = error.localizedDescription
            }
        }
    }
}
