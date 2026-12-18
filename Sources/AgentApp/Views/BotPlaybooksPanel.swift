import SwiftUI

struct BotPlaybooksPanel: View {
    let store: AppStore
    let bot: Bot

    @State private var expanded = false

    var body: some View {
        let server = store.herdrServer(for: bot)
        let botID = bot.id.uuidString.lowercased()
        BotPlaybooksContent(store: store, botID: botID, server: server, expanded: $expanded)
            .id("\(server.id):\(botID)")
    }
    nonisolated static func isUnavailableResponse(_ error: Error) -> Bool {
        guard case HerdrClient.Failure.http(404, let message) = error else { return false }
        return message == "The Herdr workspace answered HTTP 404."
    }
}

private struct PlaybooksHeading: View {
    @Binding var expanded: Bool

    var body: some View {
        Button {
            expanded.toggle()
        } label: {
            HStack(spacing: 5) {
                Image(systemName: expanded ? "chevron.down" : "chevron.right")
                    .font(.caption2.weight(.semibold))
                    .foregroundStyle(.secondary)
                Text("Rules & Playbooks").font(.subheadline.weight(.semibold))
            }
        }
        .buttonStyle(.plain)
        .accessibilityAddTraits(.isHeader)
        .accessibilityValue(expanded ? "Expanded" : "Collapsed")
    }
}

private struct BotPlaybooksContent: View {
    let store: AppStore
    let botID: String
    let server: HerdrServer
    @Binding var expanded: Bool
    @Environment(\.inspectorVisible) private var inspectorVisible
    @Environment(\.visibleWorkspaceDetails) private var detailsVisible
    @Environment(\.pooledHostActiveBox) private var activeBox

    @State private var playbooks: [BotPlaybook]?
    @State private var loading = false
    @State private var saving = false
    @State private var unavailable = false
    @State private var error: String?
    @State private var refresh = 0
    @State private var editor: Editor?
    @State private var showingSteps: Set<String> = []

    private struct Editor: Identifiable {
        let id = UUID()
        var playbook: BotPlaybook?
        var defaultAlways = false
    }

    private struct LoadKey: Equatable {
        let serverID: HerdrServer.ID
        let botID: String
        let panelVisible: Bool
        let refresh: Int
    }

    private var panelVisible: Bool {
        store.launchWorkEnabled && inspectorVisible && detailsVisible != false && (activeBox?.isActive ?? true)
    }

    private var canEdit: Bool { panelVisible && !loading && !saving && !unavailable && playbooks != nil }

    private var standingRules: [BotPlaybook] {
        (playbooks ?? []).filter(\.isStandingRule)
    }

    private var conditionalPlaybooks: [BotPlaybook] {
        (playbooks ?? []).filter { !$0.isStandingRule }
    }

    private var activeStandingRules: [BotPlaybook] {
        standingRules.filter(\.enabled)
    }

    private var standingRulesUsedBytes: Int {
        activeStandingRules.reduce(0) { $0 + $1.bodyByteCount }
    }

    private var standingRulesBudgetText: String {
        let usedKB = Double(standingRulesUsedBytes) / 1024.0
        let capKB = Double(BotPlaybookDraft.standingRuleBudgetBytes) / 1024.0
        return String(format: "%.1f / %.1f KiB", usedKB, capKB)
    }

    private var standingRulesOverBudget: Bool {
        standingRulesUsedBytes > BotPlaybookDraft.standingRuleBudgetBytes
            || activeStandingRules.count > BotPlaybookDraft.standingRuleMaxCount
    }

    var body: some View {
        let load = LoadKey(serverID: server.id, botID: botID, panelVisible: panelVisible, refresh: refresh)
        VStack(alignment: .leading, spacing: 8) {
            HStack(spacing: 6) {
                PlaybooksHeading(expanded: $expanded)
                if let playbooks {
                    if !activeStandingRules.isEmpty {
                        Text("\(activeStandingRules.count) \(activeStandingRules.count == 1 ? "rule" : "rules")")
                            .font(.caption2.monospacedDigit().weight(.semibold))
                            .foregroundStyle(standingRulesOverBudget ? Color.orange : Color.accentColor)
                            .padding(.horizontal, 6)
                            .padding(.vertical, 1)
                            .background(
                                (standingRulesOverBudget ? Color.orange : Color.accentColor).opacity(0.14),
                                in: Capsule()
                            )
                            .accessibilityLabel("\(activeStandingRules.count) active standing rules")
                    }
                    if !conditionalPlaybooks.isEmpty || activeStandingRules.isEmpty {
                        Text(playbooks.count.formatted())
                            .font(.caption2.monospacedDigit().weight(.semibold))
                            .foregroundStyle(.secondary)
                            .padding(.horizontal, 5)
                            .padding(.vertical, 1)
                            .background(Color.primary.opacity(0.07), in: Capsule())
                            .accessibilityLabel("\(playbooks.count) total rules and playbooks")
                    }
                }
                Spacer(minLength: 4)
                if expanded {
                    Button("Refresh Playbooks", systemImage: "arrow.clockwise") { refresh += 1 }
                        .labelStyle(.iconOnly)
                        .buttonStyle(.appleGhost)
                        .controlSize(.small)
                        .disabled(!panelVisible || loading || saving)
                        .help("Refresh Standing Rules & Playbooks")
                }
            }

            if expanded {
                HStack(spacing: 6) {
                    Button("Standing Rule", systemImage: "plus") {
                        editor = Editor(playbook: nil, defaultAlways: true)
                    }
                    .buttonStyle(.appleSecondary)
                    .controlSize(.small)
                    .disabled(!canEdit)

                    Button("Playbook", systemImage: "plus") {
                        editor = Editor(playbook: nil, defaultAlways: false)
                    }
                    .buttonStyle(.appleSecondary)
                    .controlSize(.small)
                    .disabled(!canEdit)
                }

                if loading && playbooks == nil {
                    ProgressView("Loading rules & playbooks…").controlSize(.small)
                }
                if unavailable {
                    Text("Update workspace server to manage Standing Rules & Playbooks here.")
                        .font(.callout).foregroundStyle(.secondary)
                } else if let playbooks, playbooks.isEmpty {
                    Text("No standing rules or playbooks for this bot.")
                        .font(.callout).foregroundStyle(.secondary)
                }
                if let error {
                    Text(error).font(.callout).foregroundStyle(AppColor.failure)
                }

                if !standingRules.isEmpty {
                    VStack(alignment: .leading, spacing: 6) {
                        HStack(spacing: 6) {
                            Label("Standing Rules", systemImage: "pin.fill")
                                .font(.caption.weight(.semibold))
                                .foregroundStyle(.secondary)
                            Spacer(minLength: 4)
                            Text("\(activeStandingRules.count)/\(BotPlaybookDraft.standingRuleMaxCount) · \(standingRulesBudgetText)")
                                .font(.caption2.monospacedDigit())
                                .foregroundStyle(standingRulesOverBudget ? Color.orange : .secondary)
                                .help("Up to \(BotPlaybookDraft.standingRuleMaxCount) active Standing Rules / 3.0 KiB total are always injected on every turn.")
                        }
                        ForEach(standingRules) { playbook in
                            card(for: playbook)
                        }
                    }
                }

                if !conditionalPlaybooks.isEmpty {
                    VStack(alignment: .leading, spacing: 6) {
                        HStack(spacing: 6) {
                            Label("Playbooks", systemImage: "book.closed")
                                .font(.caption.weight(.semibold))
                                .foregroundStyle(.secondary)
                            Spacer(minLength: 4)
                            Text("\(conditionalPlaybooks.count)")
                                .font(.caption2.monospacedDigit())
                                .foregroundStyle(.secondary)
                        }
                        ForEach(conditionalPlaybooks) { playbook in
                            card(for: playbook)
                        }
                    }
                }
            }
        }
        .task(id: load) {
            guard load.panelVisible else { return }
            await reload()
        }
        .onChange(of: panelVisible) { _, isVisible in
            if !isVisible { editor = nil }
        }
        .sheet(item: $editor) { editor in
            PlaybookEditorSheet(playbook: editor.playbook, defaultAlways: editor.defaultAlways) { draft in
                try await save(draft, replacing: editor.playbook)
            }
        }
    }

    private func card(for playbook: BotPlaybook) -> some View {
        PlaybookCard(
            playbook: playbook,
            showingSteps: Binding(
                get: { showingSteps.contains(playbook.id) },
                set: { showing in
                    if showing { showingSteps.insert(playbook.id) }
                    else { showingSteps.remove(playbook.id) }
                }
            ),
            canEdit: canEdit,
            edit: { editor = Editor(playbook: playbook, defaultAlways: playbook.isStandingRule) },
            verify: {
                update { client in
                    try await client.verifyPlaybook(botID: botID, slug: playbook.slug, isFleet: playbook.isFleet)
                }
            },
            toggleEnabled: {
                update { client in
                    try await client.setPlaybookEnabled(
                        botID: botID, slug: playbook.slug, enabled: !playbook.enabled, isFleet: playbook.isFleet
                    )
                }
            }
        )
    }

    private func reload() async {
        guard panelVisible else { return }
        loading = true
        error = nil
        defer { if !Task.isCancelled { loading = false } }
        do {
            let result = try await store.herdrClient(for: server).listPlaybooks(botID: botID)
            try Task.checkCancellation()
            playbooks = result
            unavailable = false
        } catch {
            guard !Task.isCancelled else { return }
            if BotPlaybooksPanel.isUnavailableResponse(error) {
                playbooks = nil
                unavailable = true
            } else {
                unavailable = false
                self.error = error.localizedDescription
            }
        }
    }

    private func save(_ draft: BotPlaybookDraft, replacing original: BotPlaybook?) async throws {
        guard canEdit else { throw CancellationError() }
        saving = true
        error = nil
        defer { saving = false }
        let client = try store.herdrClient(for: server)
        let saved = try await client.upsertPlaybook(botID: botID, draft: draft)
        apply(saved)
        // Some workspace versions re-enable an existing playbook on upsert.
        if original?.enabled == false && saved.enabled {
            do {
                apply(try await client.setPlaybookEnabled(botID: botID, slug: saved.slug, enabled: false, isFleet: saved.isFleet))
            } catch {
                self.error = "Saved the playbook, but couldn’t restore its disabled setting. \(error.localizedDescription)"
            }
        }
    }

    private func update(_ action: @escaping (HerdrClient) async throws -> BotPlaybook) {
        guard canEdit else { return }
        saving = true
        error = nil
        Task { @MainActor in
            defer { saving = false }
            do {
                let client = try store.herdrClient(for: server)
                apply(try await action(client))
            } catch {
                self.error = error.localizedDescription
            }
        }
    }

    private func apply(_ playbook: BotPlaybook) {
        var items = playbooks ?? []
        if let index = items.firstIndex(where: { $0.id == playbook.id }) {
            items[index] = playbook
        } else {
            items.append(playbook)
        }
        playbooks = items
    }
}

private struct PlaybookCard: View {
    let playbook: BotPlaybook
    @Binding var showingSteps: Bool
    let canEdit: Bool
    let edit: () -> Void
    let verify: () -> Void
    let toggleEnabled: () -> Void

    private var statusColor: Color {
        if !playbook.enabled { return .secondary }
        if playbook.isStandingRule { return .accentColor }
        if playbook.isUnverified || playbook.stale { return .orange }
        return .green
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 7) {
            Text(verbatim: playbook.title).font(.subheadline.weight(.semibold))
            Text(verbatim: playbook.slug).font(.caption.monospaced()).foregroundStyle(.secondary)
                .textSelection(.enabled)
            HStack(spacing: 4) {
                pill(playbook.statusLabel, color: statusColor)
                if playbook.isFleet { pill("Fleet", color: .accentColor) }
                if playbook.isStandingRule {
                    pill("\(playbook.bodyByteCount) B", color: .secondary)
                }
            }
            if !playbook.isStandingRule && !playbook.triggers.keywords.isEmpty {
                ScrollView(.horizontal) {
                    HStack(spacing: 4) {
                        ForEach(Array(playbook.triggers.keywords.enumerated()), id: \.offset) { _, keyword in
                            pill(keyword, color: .secondary)
                        }
                    }
                }
                .scrollIndicators(.hidden)
                .help(playbook.triggerSummary)
            } else {
                Text(playbook.triggerSummary).font(.caption).foregroundStyle(.secondary).lineLimit(2)
            }

            DisclosureGroup(playbook.isStandingRule ? "Rule text" : "Steps", isExpanded: $showingSteps) {
                if showingSteps {
                    ProseBlock(text: playbook.bodyMd)
                        .textSelection(.enabled)
                        .padding(.top, 6)
                }
            }
            .font(.callout)

            HStack(spacing: 1) {
                Button("Edit", action: edit)
                if !playbook.isStandingRule {
                    Button("Verify", action: verify)
                        .disabled(!playbook.enabled)
                        .help("Mark this playbook verified today")
                }
                Button(playbook.enabled ? "Disable" : "Enable", action: toggleEnabled)
            }
            .buttonStyle(.appleGhost)
            .controlSize(.small)
            .disabled(!canEdit)
        }
        .inspectorCard()
        .accessibilityElement(children: .contain)
    }

    private func pill(_ text: String, color: Color) -> some View {
        Text(verbatim: text)
            .font(.caption2.weight(.semibold))
            .foregroundStyle(color)
            .padding(.horizontal, 6).padding(.vertical, 2)
            .background(color.opacity(0.12), in: Capsule())
    }
}

private struct PlaybookEditorSheet: View {
    let playbook: BotPlaybook?
    let save: (BotPlaybookDraft) async throws -> Void

    @Environment(\.dismiss) private var dismiss
    @State private var draft: BotPlaybookDraft
    @State private var always: Bool
    @State private var showOptionalTriggers = false
    @State private var slugCustomized = false
    @State private var keywords: String
    @State private var regex: String
    @State private var errorCodes: String
    @State private var saving = false
    @State private var error: String?

    init(
        playbook: BotPlaybook?,
        defaultAlways: Bool = false,
        save: @escaping (BotPlaybookDraft) async throws -> Void
    ) {
        self.playbook = playbook
        self.save = save
        let initial: BotPlaybookDraft
        if let playbook {
            initial = BotPlaybookDraft(
                slug: playbook.slug, title: playbook.title, triggers: playbook.triggers,
                priority: playbook.priority, bodyMd: playbook.bodyMd, staleAfterD: playbook.staleAfterD,
                fleet: playbook.isFleet
            )
        } else {
            initial = BotPlaybookDraft(
                triggers: BotPlaybookTriggers(always: defaultAlways),
                bodyMd: defaultAlways ? "" : BotPlaybookDraft.template
            )
        }
        _draft = State(initialValue: initial)
        _always = State(initialValue: initial.triggers.always)
        _keywords = State(initialValue: initial.triggers.keywords.joined(separator: ", "))
        _regex = State(initialValue: initial.triggers.regex.joined(separator: "\n"))
        _errorCodes = State(initialValue: initial.triggers.errorCodes.joined(separator: "\n"))
    }

    private var editedDraft: BotPlaybookDraft {
        var value = draft
        value.title = value.title.trimmingCharacters(in: .whitespacesAndNewlines)
        value.slug = value.slug.trimmingCharacters(in: .whitespacesAndNewlines)
        value.triggers = BotPlaybookTriggers(
            keywords: BotPlaybookTriggers.parseKeywords(keywords),
            regex: BotPlaybookTriggers.parseRegex(regex),
            errorCodes: BotPlaybookTriggers.parseRegex(errorCodes),
            always: always
        )
        return value
    }

    private var sheetTitle: String {
        if playbook == nil {
            return always ? "Add standing rule" : "Add playbook"
        }
        return always ? "Edit standing rule" : "Edit playbook"
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 12) {
            Text(sheetTitle).font(.title2.weight(.semibold))
            Label("Save logins, account IDs, and Vault secret names here — never plaintext passwords.", systemImage: "lock")
                .font(.callout)
                .foregroundStyle(.secondary)
                .inspectorCard(padding: 9)
            Form {
                TextField("Title", text: $draft.title)
                    .onChange(of: draft.title) { _, title in
                        if playbook == nil && !slugCustomized { draft.slug = BotPlaybookDraft.slugify(title) }
                    }
                if playbook == nil {
                    TextField("Slug", text: Binding(get: { draft.slug }, set: {
                        slugCustomized = true
                        draft.slug = $0
                    }))
                    Toggle("Fleet-wide", isOn: $draft.fleet)
                        .help("Make this rule or playbook available to bots on this workspace server")
                } else {
                    LabeledContent("Slug", value: draft.slug)
                    LabeledContent("Scope", value: draft.fleet ? "Fleet" : "This bot")
                }

                Toggle("Always include on every turn (Standing Rule)", isOn: $always)
                    .onChange(of: always) { _, isAlways in
                        guard playbook == nil else { return }
                        if isAlways && draft.bodyMd == BotPlaybookDraft.template {
                            draft.bodyMd = ""
                        } else if !isAlways && draft.bodyMd.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
                            draft.bodyMd = BotPlaybookDraft.template
                        }
                    }

                if always {
                    DisclosureGroup("Optional trigger filters", isExpanded: $showOptionalTriggers) {
                        triggerFields
                    }
                } else {
                    triggerFields
                }

                Stepper("Priority: \(draft.priority)", value: $draft.priority, in: 0...100)
                if !always {
                    Stepper("Stale after \(draft.staleAfterD) days", value: $draft.staleAfterD, in: 1...365)
                }
            }
            .disabled(saving)

            HStack {
                Text(always ? "Rule instructions (Markdown)" : "Markdown steps")
                    .font(.subheadline.weight(.semibold))
                Spacer()
                let byteCount = draft.bodyMd.utf8.count
                Text("\(byteCount) / \(BotPlaybookDraft.standingRuleBudgetBytes) B")
                    .font(.caption.monospacedDigit())
                    .foregroundStyle(byteCount > BotPlaybookDraft.standingRuleBudgetBytes ? AppColor.failure : .secondary)
            }

            ZStack(alignment: .topLeading) {
                TextEditor(text: $draft.bodyMd)
                    .font(.system(.body, design: .monospaced))
                    .frame(minHeight: 160)
                    .padding(4)
                    .overlay { RoundedRectangle(cornerRadius: 6).strokeBorder(AppColor.separator) }
                    .accessibilityLabel(always ? "Standing rule instructions" : "Markdown steps")
                    .disabled(saving)
                if always && draft.bodyMd.isEmpty {
                    Text(BotPlaybookDraft.standingRulePlaceholder)
                        .font(.system(.callout, design: .monospaced))
                        .foregroundStyle(.tertiary)
                        .padding(10)
                        .allowsHitTesting(false)
                }
            }

            if let error {
                Text(error).font(.callout).foregroundStyle(AppColor.failure)
                    .textSelection(.enabled)
            }
            HStack {
                Spacer()
                if saving { ProgressView().controlSize(.small) }
                Button("Cancel") { dismiss() }
                    .keyboardShortcut(.cancelAction)
                    .disabled(saving)
                Button("Save") { submit() }
                    .keyboardShortcut(.defaultAction)
                    .disabled(
                        saving
                            || editedDraft.title.isEmpty
                            || editedDraft.slug.isEmpty
                            || editedDraft.bodyMd.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
                    )
            }
        }
        .padding(20)
        .frame(minWidth: 520, idealWidth: 560, minHeight: 610, idealHeight: 660)
        .interactiveDismissDisabled(saving)
    }

    @ViewBuilder
    private var triggerFields: some View {
        TextField("Keywords", text: $keywords, prompt: Text("Comma-separated"))
        TextField("Regex patterns", text: $regex, prompt: Text("Optional, one per line"), axis: .vertical)
            .lineLimit(2...4)
        TextField("Error codes", text: $errorCodes, prompt: Text("Optional, one per line"), axis: .vertical)
            .lineLimit(1...3)
    }

    private func submit() {
        let value = editedDraft
        saving = true
        error = nil
        Task { @MainActor in
            defer { saving = false }
            do {
                try await save(value)
                dismiss()
            } catch is CancellationError {
                return
            } catch {
                self.error = error.localizedDescription
            }
        }
    }
}
