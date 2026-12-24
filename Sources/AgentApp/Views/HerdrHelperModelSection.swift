import SwiftUI

struct HerdrHelperModelSection: View {
    let bot: Bot
    let server: HerdrServer
    let templates: [HerdrClient.Template]
    var approvalsOnly = false
    var preset: HerdrClient.BotAgentSettings? = nil
    var botModel: HerdrClient.Template.Model? = nil

    struct CommandReviewerOption: Equatable, Identifiable, Sendable {
        let id: String
        let label: String
    }

    nonisolated static func toolReviewDetail(templates: [HerdrClient.Template]) -> String {
        var seen = Set<String>()
        var names: [String] = []
        for template in templates where template.supportsToolReview == true {
            let name = template.label
            if seen.insert(name.lowercased()).inserted {
                names.append(name)
            }
        }
        let scope: String
        switch names.count {
        case 0: scope = ""
        case 1: scope = " (\(names[0]))"
        case 2: scope = " (\(names[0]) and \(names[1]))"
        default: scope = " (\(names.dropLast().joined(separator: ", ")), and \(names.last!))"
        }
        return "New sessions and their helpers\(scope) ask for one decision per tool call in Needs Attention. Unsupported agent programs cannot start while this is on."
    }

    nonisolated static let commandReviewerDetail = "Reviews the command and working directory in the background using the chosen model or bot. A bot uses its own model and standing instructions. You decide whether the command runs."

    nonisolated static func normalizedCommandReviewer(_ reviewer: String) -> String {
        reviewer.isEmpty ? "off" : reviewer
    }

    nonisolated static func commandReviewerOptions(
        saved: HerdrClient.BotAgentSettings,
        templates: [HerdrClient.Template],
        selectedTemplate: HerdrClient.Template? = nil,
        discovered: [String: [HerdrClient.Template.Model]] = [:]
    ) -> [CommandReviewerOption] {
        let isValidId: (String) -> Bool = { id in
            let trimmed = id.trimmingCharacters(in: .whitespacesAndNewlines)
            return !trimmed.isEmpty && id != "off" && !id.hasPrefix("bot:")
        }
        var seen = Set<String>()
        var options: [CommandReviewerOption] = []
        if let offered = saved.commandReviewerModels, !offered.isEmpty {
            let valid = offered.filter { isValidId($0.id) && seen.insert($0.id).inserted }
            let normalized = HerdrAgentReading.normalizedModels(valid, program: selectedTemplate?.modelAgent ?? selectedTemplate?.programName)
            return normalized.map { CommandReviewerOption(id: $0.id, label: HerdrAgentReading.name($0)) }
        }
        let usable = HerdrHelperPolicyDraft.templates(in: templates)
        var ordered: [HerdrClient.Template] = []
        if let selectedTemplate, let match = usable.first(where: { $0.name == selectedTemplate.name }) {
            ordered.append(match)
        }
        for template in usable where !ordered.contains(where: { $0.name == template.name }) {
            ordered.append(template)
        }
        let sources: [(template: HerdrClient.Template, models: [HerdrClient.Template.Model])] = ordered.compactMap { template in
            let raw = (discovered[template.name] ?? template.models ?? []).filter { isValidId($0.id) }
            let models = HerdrAgentReading.normalizedModels(raw, program: template.modelAgent ?? template.programName)
            return models.isEmpty ? nil : (template, models)
        }
        let multipleRuntimes = sources.count > 1
        for source in sources {
            for model in source.models where seen.insert(model.id).inserted {
                let base = HerdrAgentReading.name(model)
                let label: String
                if multipleRuntimes, !base.localizedCaseInsensitiveContains(source.template.label) {
                    label = "\(source.template.label) · \(base)"
                } else {
                    label = base
                }
                options.append(CommandReviewerOption(id: model.id, label: label))
            }
        }
        var labelCounts: [String: Int] = [:]
        for option in options {
            let key = option.label.split(whereSeparator: \.isWhitespace).joined(separator: " ").lowercased()
            labelCounts[key, default: 0] += 1
        }
        return options.map { option in
            let key = option.label.split(whereSeparator: \.isWhitespace).joined(separator: " ").lowercased()
            if (labelCounts[key] ?? 0) > 1, option.label.caseInsensitiveCompare(option.id) != .orderedSame {
                return CommandReviewerOption(id: option.id, label: "\(option.label) · \(option.id)")
            }
            return option
        }
    }

    var body: some View {
        BotStoreAware(bot: bot) { relay in
            HerdrHelperModelSectionBody(store: relay.store, bot: bot, server: server, templates: templates, approvalsOnly: approvalsOnly, preset: preset, botModel: botModel)
        }
    }
}

private struct HerdrHelperModelSectionBody: View {
    let store: AppStore
    let bot: Bot
    let server: HerdrServer
    let templates: [HerdrClient.Template]
    var approvalsOnly = false
    var preset: HerdrClient.BotAgentSettings? = nil
    var botModel: HerdrClient.Template.Model? = nil

    @State private var saved: HerdrClient.BotAgentSettings?
    @State private var program = ""
    @State private var model = ""
    @State private var helperEffort: String?
    @State private var inheritedModels: [HerdrClient.Template.Model]?
    @State private var reviewProgram = ""
    @State private var reviewModel = ""
    @State private var reviewProblem = ""
    @State private var approvalTemplates: [HerdrClient.Template] = []
    @State private var discoveredReviewerModels: [String: [HerdrClient.Template.Model]] = [:]
    @State private var editingControls = false
    @State private var saving = false
    @State private var reviewerError: String?
    @State private var scope: AutonomyScope?
    @State private var autoProblem = ""
    @State private var problem = ""

    private var programs: [HerdrClient.Template] { HerdrHelperPolicyDraft.templates(in: templates) }
    private var draft: HerdrHelperPolicy.Tier? { program.isEmpty ? nil : .init(template: program, model: model) }

    private var reviewDraft: HerdrHelperPolicy.Tier? {
        reviewProgram.isEmpty ? nil : .init(template: reviewProgram, model: reviewModel)
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 14) {
            if approvalsOnly {
                HStack {
                    Text("Control level").font(.caption.weight(.semibold)).foregroundStyle(.secondary)
                        .accessibilityAddTraits(.isHeader)
                    Spacer()
                    if saved != nil {
                        Button(editingControls ? "Done" : "Edit") { editingControls.toggle() }
                            .buttonStyle(.link).accessibilityLabel(editingControls ? "Finish editing approval controls" : "Edit approval controls")
                    }
                }
                if let saved {
                    LibraryFlow(spacing: 5) {
                        InspectorTag(text: saved.reviewEveryTool == true ? "New sessions: Ask every tool" : saved.autoMode ? "New sessions: Auto" : "New sessions: Standard")
                        if saved.commandReviewer != nil {
                            InspectorTag(text: "Command reviewer: " + saved.reviewerLabel)
                        }
                    }
                    if editingControls {
                        approvalSettings
                    } else if store.autoSwitchPending(bot) || store.herdrPolling.botBox(for: bot.id).reading?.autoRestartPending == true {
                        Label("Change pending until the session is idle", systemImage: "clock")
                            .font(.caption).foregroundStyle(.secondary)
                    }
                } else if problem.isEmpty { ProgressView("Loading approval settings…").controlSize(.small) }
                else {
                    Text(problem).font(.callout)
                    Button("Try again") { Task { await load() } }
                }
            } else {
                helperModel
                if let saved, saved.supportsReviewChoice == true || saved.reviewChoice != nil {
                    helperReviewer(saved)
                }
                approvalSettings
            }
        }.task(id: "\(bot.id)-\(server.id)") { await load() }
        .task(id: [program, String(saved?.supportsReasoningEffort == true)] + programs.map(\.name)) {
            await loadInheritedModels()
        }
    }

    private var helperModel: some View {
        SettingBlock(title: "Helper model", detail: "For new helpers started by \(bot.name).") {
            if let saved {
                Picker("AI", selection: Binding(get: { program }, set: { program = $0; model = ""; helperEffort = nil; problem = "" })) {
                    Text("Server settings by difficulty").tag("")
                    if !program.isEmpty && !programs.contains(where: { $0.name == program }) { Text(program).tag(program) }
                    ForEach(programs, id: \.name) { item in
                        Text(HerdrProgramName.labels(for: programs)[item.name] ?? item.label).tag(item.name)
                    }
                }.accessibilityLabel("Helper AI").tint(Color(nsColor: .secondaryLabelColor)).disabled(saving)
                if let template = programs.first(where: { $0.name == program }) {
                    HelperModelPicker(server: server, template: template, model: $model,
                                      preset: preset == nil ? nil : (template.models ?? []),
                                      effort: saved.supportsReasoningEffort == true ? $helperEffort : nil)
                        .id("\(server.id)-\(program)").disabled(saving)
                } else if program.isEmpty, saved.supportsReasoningEffort == true {
                    let models = inheritedModels ?? [botModel].compactMap { $0 }
                    let inheritedOptions = HerdrEffortOptions(models: models)
                    if inheritedOptions.isAvailable {
                        HerdrEffortPicker(options: inheritedOptions, effort: $helperEffort,
                                          accessibilityName: L10n.tr("Helper reasoning effort")).disabled(saving)
                        Text(HerdrEffortOptions.helperOverrideCaption()).font(.caption).foregroundStyle(.secondary)
                    }
                }
                if draft != saved.choice || helperEffort != saved.helperReasoningEffort {
                    Button(saving ? "Saving…" : "Save helper model") { Task { await save() } }
                        .disabled(saving || (!program.isEmpty && model.isEmpty))
                }
            } else if problem.isEmpty {
                Text("Loading…").font(.callout)
            }
            if !problem.isEmpty {
                Text(problem).font(.callout).foregroundStyle(.secondary)
                if saved == nil { Button("Try again") { Task { await load() } } }
            }
        }
    }

    private func helperReviewer(_ saved: HerdrClient.BotAgentSettings) -> some View {
        SettingBlock(title: "Reviewer after helper", detail: "") {
            Picker("AI", selection: Binding(get: { reviewProgram }, set: {
                reviewProgram = $0
                reviewModel = ""
                reviewProblem = ""
            })) {
                Text("Server settings").tag("")
                if !reviewProgram.isEmpty && !programs.contains(where: { $0.name == reviewProgram }) {
                    Text(reviewProgram).tag(reviewProgram)
                }
                ForEach(programs, id: \.name) { item in
                    Text(HerdrProgramName.labels(for: programs)[item.name] ?? item.label).tag(item.name)
                }
            }.accessibilityLabel("Helper reviewer AI").tint(Color(nsColor: .secondaryLabelColor)).disabled(saving)
            if let template = programs.first(where: { $0.name == reviewProgram }) {
                HelperModelPicker(server: server, template: template, model: $reviewModel, preset: preset == nil ? nil : (template.models ?? []), reviewer: true,
                                  accessibilityName: "Helper reviewer model")
                    .id("\(server.id)-\(reviewProgram)").disabled(saving)
            }
            if reviewDraft != saved.reviewChoice {
                Button(saving ? "Saving…" : "Save reviewer model") { Task { await saveHelperReviewer() } }
                    .disabled(saving || (!reviewProgram.isEmpty && reviewModel.isEmpty))
            }
            if !reviewProblem.isEmpty {
                Text(reviewProblem).font(.callout).foregroundStyle(.secondary)
            }
        }
    }

    @ViewBuilder private var approvalSettings: some View {
        if let saved {
            let availableTemplates = approvalsOnly ? approvalTemplates : templates
            let selectedTemplate = HerdrAgentReading.template(own: store.herdrTemplate(for: bot), shared: nil, in: availableTemplates).template
            if let reviewer = saved.commandReviewer {
                let selectedReviewer = HerdrHelperModelSection.normalizedCommandReviewer(reviewer)
                let reviewerOptions = HerdrHelperModelSection.commandReviewerOptions(
                    saved: saved,
                    templates: availableTemplates,
                    selectedTemplate: selectedTemplate,
                    discovered: discoveredReviewerModels
                )
                SettingBlock(title: "Command reviewer", detail: HerdrHelperModelSection.commandReviewerDetail) {
                    Picker("Reviewer", selection: Binding(get: { saved.reviewerBotId.map { "bot:" + $0 } ?? selectedReviewer }, set: { value in Task { await setReviewer(value) } })) {
                        Text("Off").tag("off")
                        if let id = saved.reviewerBotId, saved.reviewerBots?.contains(where: { $0.id == id }) != true {
                            Text("Selected bot unavailable").tag("bot:" + id)
                        }
                        ForEach(saved.reviewerBots ?? []) { candidate in
                            Text(candidate.label).tag("bot:" + candidate.id)
                        }
                        if saved.reviewerBotId == nil, selectedReviewer != "off", !reviewerOptions.contains(where: { $0.id == selectedReviewer }) {
                            Text(saved.reviewerLabel).tag(selectedReviewer)
                        }
                        ForEach(reviewerOptions) { option in
                            Text(option.label).tag(option.id)
                        }
                    }.disabled(saving).accessibilityIdentifier("bot.commandReviewer")
                    if let reviewerError { Text(reviewerError).font(.callout).foregroundStyle(AppColor.caution) }
                }
            }
            let reading = store.herdrPolling.botBox(for: bot.id).reading
            VStack(alignment: .leading, spacing: 7) {
                Text("Autonomy").font(.headline).foregroundStyle(.primary)
                Picker("Autonomy", selection: Binding(get: { saved.effectiveAutonomy }, set: { level in Task { await setAutonomy(level) } })) {
                    Text("Asks first").tag("careful")
                    Text("Asks when it matters").tag("balanced")
                    Text("Does not ask").tag("full")
                }
                .pickerStyle(.menu).labelsHidden().disabled(saving)
                .tint(Color(nsColor: .secondaryLabelColor))
                .accessibilityLabel("Autonomy").accessibilityIdentifier("bot.autonomy")
                Text(Self.autonomyDetail(saved.effectiveAutonomy, bot: bot.name)).foregroundStyle(.secondary)
                Button("Apply this level to multiple bots…") {
                    scope = store.autonomyScope(level: saved.effectiveAutonomy, on: server)
                }
                .buttonStyle(.link).disabled(saving)
                .accessibilityIdentifier("bot.autonomyAll")
                .sheet(item: $scope) { preview in
                    AutonomyConfirmation(scope: preview) { includeHidden in
                        scope = nil
                        Task { await updateAutonomy(AutonomyReceipt(preview, includeHidden: includeHidden), .apply) }
                    }
                }
                if let receipt = store.autonomyReceipts[server] {
                    ForEach(receipt.rows) { row in
                        Text("\(row.target.name) · \(row.outcome.label)").textSelection(.enabled)
                    }
                    if receipt.rows.contains(where: { AutonomyReceipt.Operation.retry.includes($0.outcome) }) {
                        Button("Retry failed bots") { Task { await updateAutonomy(receipt, .retry) } }.disabled(saving)
                    }
                    if receipt.rows.contains(where: { $0.outcome == .unattempted }) {
                        Button("Continue unattempted bots") { Task { await updateAutonomy(receipt, .resume) } }.disabled(saving)
                    }
                    if receipt.rows.contains(where: { AutonomyReceipt.Operation.restore.includes($0.outcome) }) {
                        Button("Undo changed bots") { Task { await updateAutonomy(receipt, .restore) } }.disabled(saving)
                    }
                }
            }
            .disabled(store.changingAutonomy.contains(server))
            .font(.callout)
            .frame(maxWidth: .infinity, alignment: .leading)
            .fixedSize(horizontal: false, vertical: true)
            .inspectorCard()
            VStack(alignment: .leading, spacing: 7) {
                Toggle(isOn: Binding(get: { saved.autoMode }, set: { value in Task { await setAuto(value) } })) {
                    Text("Auto mode").font(.headline).foregroundStyle(.primary)
                }
                .toggleStyle(.switch).accessibilityLabel("Auto mode").accessibilityIdentifier("bot.autoMode")
                .disabled(saving || saved.reviewEveryTool == true)
                Text("On by default. The bot works in its sandbox, and automatic review answers requests for wider access, so it does not stop to ask you. Workspace 0.2.40 or later can apply automatic review to the next Codex turn. Claude and Antigravity use this setting on their next launch.")
                    .foregroundStyle(.secondary)
                if let reviewing = saved.reviewEveryTool {
                    if reviewing || selectedTemplate?.supportsToolReview == true {
                        Toggle("Ask before every tool call", isOn: Binding(get: { reviewing }, set: { value in Task { await setReview(value) } }))
                            .toggleStyle(.switch).accessibilityLabel("Ask before every tool call").accessibilityIdentifier("bot.reviewEveryTool").disabled(saving || bot.reviewedRole != nil)
                        Text(HerdrHelperModelSection.toolReviewDetail(templates: availableTemplates))
                            .foregroundStyle(.secondary)
                    }
                }
                if store.autoSwitchPending(bot) || reading?.autoRestartPending == true {
                    Label("Launch settings are pending. The next message applies them when this session and its helpers are idle. A prompt already on screen still needs a decision.", systemImage: "clock")
                        .foregroundStyle(.primary)
                }
                if let changed = saved.autoChangedMs, let launch = reading?.session?.createdMs, changed > launch {
                    Text("The saved Auto setting changed after this session started.").foregroundStyle(.secondary)
                }
                if !autoProblem.isEmpty { Text(autoProblem).textSelection(.enabled) }
                Text(reading?.reviewDescription ?? "The running session’s effective reviewer has not been reported.")
                    .font(.caption).foregroundStyle(.secondary)
            }
            .font(.callout)
            .fixedSize(horizontal: false, vertical: true)
            .inspectorCard()
        }
    }

    private func load() async {
        problem = ""
        reviewProblem = ""
        do {
            let result: HerdrClient.BotAgentSettings
            if let preset { result = preset }
            else { result = try await store.herdrClient(for: server).botAgentSettings(for: bot.id) }
            let needsFallbackModels = result.commandReviewer != nil && (result.commandReviewerModels ?? []).isEmpty
            var loadedTemplates: [HerdrClient.Template] = []
            if approvalsOnly, preset == nil, result.reviewEveryTool != nil || needsFallbackModels {
                try Task.checkCancellation()
                do {
                    loadedTemplates = try await store.herdrTemplates(on: server)
                } catch is CancellationError {
                    throw CancellationError()
                } catch {
                    loadedTemplates = []
                }
            }
            var discovered: [String: [HerdrClient.Template.Model]] = [:]
            if preset == nil, needsFallbackModels {
                let catalog = approvalsOnly ? loadedTemplates : templates
                if let client = try? store.herdrClient(for: server) {
                    for template in HerdrHelperPolicyDraft.templates(in: catalog)
                    where template.discoverModels == true && (template.models?.isEmpty ?? true) {
                        try Task.checkCancellation()
                        do {
                            let models = try await client.models(for: template)
                            if !models.isEmpty { discovered[template.name] = models }
                        } catch is CancellationError {
                            throw CancellationError()
                        } catch {
                            continue
                        }
                    }
                }
            }
            try Task.checkCancellation()
            approvalTemplates = loadedTemplates
            discoveredReviewerModels = discovered
            saved = result
            program = result.choice?.template ?? ""
            model = result.choice?.model ?? ""
            helperEffort = result.helperReasoningEffort
            reviewProgram = result.reviewChoice?.template ?? ""
            reviewModel = result.reviewChoice?.model ?? ""
        } catch is CancellationError { return } catch HerdrClient.Failure.http(404, _) {
            problem = "Update this server’s SwarmHub workspace to choose a coding model and use Auto mode."
        } catch { problem = error.localizedDescription }
    }

    private func loadInheritedModels() async {
        guard preset == nil, !approvalsOnly, program.isEmpty, saved?.supportsReasoningEffort == true else { return }
        do {
            let client = try store.herdrClient(for: server)
            let policy = try await client.helperSettings().policy
            var selected = [HerdrClient.Template.Model]()
            var loaded = [String: [HerdrClient.Template.Model]]()
            for difficulty in HerdrHelperNote.difficulties {
                guard let tier = policy?.difficulties[difficulty],
                      let template = programs.first(where: { $0.name == tier.template }) else { continue }
                if loaded[tier.template] == nil {
                    loaded[tier.template] = (try? await client.models(for: template)) ?? template.models ?? []
                }
                let match = loaded[tier.template]?.first { $0.id == tier.model }
                selected.append(match ?? .init(id: tier.model, label: nil))
            }
            try Task.checkCancellation()
            inheritedModels = policy == nil ? nil : selected
        } catch is CancellationError { return }
        catch { if !Task.isCancelled { problem = error.localizedDescription } }
    }

    private func save() async {
        guard !saving else { return }
        saving = true
        defer { saving = false }
        do {
            let client = try store.herdrClient(for: server)
            if draft == saved?.choice {
                saved = try await client.setReasoningEffort(helperEffort, for: bot.id, helper: true)
            } else {
                saved = try await client.setHelperModel(draft, for: bot.id, existingAgents: store.herdrExistingAgentNames(for: bot),
                                                        effort: helperEffort, sendEffort: saved?.supportsReasoningEffort == true)
            }
            helperEffort = saved?.helperReasoningEffort
            problem = ""
        } catch { problem = error.localizedDescription }
    }

    private func saveHelperReviewer() async {
        guard !saving else { return }
        saving = true
        defer { saving = false }
        do {
            saved = try await store.herdrClient(for: server).setHelperReviewModel(
                reviewDraft, for: bot.id, existingAgents: store.herdrExistingAgentNames(for: bot)
            )
            reviewProblem = ""
        } catch { reviewProblem = error.localizedDescription }
    }

    private func setReviewer(_ model: String) async {
        guard !saving else { return }
        saving = true
        defer { saving = false }
        do {
            saved = try await store.herdrClient(for: server).setCommandReviewer(model, for: bot.id, existingAgents: store.herdrExistingAgentNames(for: bot))
            reviewerError = nil
        } catch { reviewerError = error.localizedDescription }
    }

    private func setReview(_ enabled: Bool) async {
        guard !saving else { return }
        saving = true
        defer { saving = false }
        do {
            let client = try store.herdrClient(for: server)
            let names = store.herdrExistingAgentNames(for: bot)
            saved = try await client.setToolReview(enabled, for: bot.id, existingAgents: names)
            bot.requiresToolReview = enabled
            store.save()
            await store.approvalSettingsChanged(bot, client: client, names: names)
            autoProblem = ""
        } catch { autoProblem = error.localizedDescription }
    }

    static func autonomyDetail(_ level: String, bot: String) -> String {
        switch level {
        case "careful": "\(bot) asks you before it deletes, sends, spends or deploys, also when the task implies it."
        case "full": "\(bot) does not ask for permission. It does what the task calls for, including deleting, sending, spending and deploying, and tells you afterwards what cannot be undone."
        default: "\(bot) finishes a task without asking about its steps. It asks once before deleting data that cannot be restored, sending to other people, spending money or deploying to production."
        }
    }

    /// The bot is told the new level at once; a session keeps the notes it started with.
    private func setAutonomy(_ level: String) async {
        guard !saving else { return }
        saving = true
        defer { saving = false }
        do {
            saved = try await store.herdrClient(for: server).setAutonomy(level, for: bot.id)
            autoProblem = ""
        } catch { autoProblem = error.localizedDescription }
    }

    private func updateAutonomy(_ receipt: AutonomyReceipt, _ operation: AutonomyReceipt.Operation) async {
        guard !saving else { return }
        saving = true
        defer { saving = false }
        _ = await store.updateAutonomy(receipt, operation: operation) { id, settings in
            if id == bot.id { saved = settings }
        }
    }

    private func setAuto(_ enabled: Bool) async {
        guard !saving else { return }
        saving = true
        defer { saving = false }
        do {
            saved = try await store.applyProjectAutoMode(enabled, for: bot, on: server)
            autoProblem = ""
        } catch { autoProblem = error.localizedDescription }
    }
}

private struct HelperModelPicker: View {
    let server: HerdrServer
    let template: HerdrClient.Template
    @Binding var model: String
    var preset: [HerdrClient.Template.Model]? = nil
    var reviewer = false
    var accessibilityName = "Helper model"
    var effort: Binding<String?>? = nil

    var body: some View {
        StoreAware { relay in
            HelperModelPickerBody(store: relay.store, server: server, template: template, model: $model, preset: preset, reviewer: reviewer, accessibilityName: accessibilityName, effort: effort)
        }
    }
}

private struct HelperModelPickerBody: View {
    let store: AppStore
    let server: HerdrServer
    let template: HerdrClient.Template
    @Binding var model: String
    var preset: [HerdrClient.Template.Model]? = nil
    let reviewer: Bool
    let accessibilityName: String
    let effort: Binding<String?>?
    @State private var listedModels: [HerdrClient.Template.Model] = []
    @State private var problem = ""

    private var models: [HerdrClient.Template.Model] {
        HerdrAgentReading.normalizedModels(listedModels, program: template.modelAgent ?? template.programName)
    }

    private var effortOptions: HerdrEffortOptions {
        guard !model.isEmpty else { return HerdrEffortOptions(models: []) }
        return HerdrEffortOptions(models: models.filter { $0.id == model })
    }

    var body: some View {
        Picker("Model", selection: $model) {
            Text("Choose a model").tag("")
            if !model.isEmpty && !models.contains(where: { $0.id == model }) { Text(model).tag(model) }
            ForEach(models, id: \.id) { Text(HerdrAgentReading.name($0)).tag($0.id) }
        }.accessibilityLabel(accessibilityName).tint(Color(nsColor: .secondaryLabelColor))
        .task(id: "\(server.id)-\(template.name)") { await load() }
        .onChange(of: model) { _, next in
            guard let effort else { return }
            if next.isEmpty {
                effort.wrappedValue = nil
            } else if !models.isEmpty {
                let nextOptions = HerdrEffortOptions(models: models.filter { $0.id == next })
                effort.wrappedValue = nextOptions.resolvedEffort(effort.wrappedValue)
            }
        }
        if let effort, !model.isEmpty, effortOptions.isAvailable {
            HerdrEffortPicker(options: effortOptions, effort: effort,
                              accessibilityName: L10n.tr("Helper reasoning effort"))
        }
        if !problem.isEmpty {
            Text(problem).font(.callout).foregroundStyle(.secondary)
            Button("Reload models") { Task { await load() } }
        }
    }

    private func load() async {
        do {
            if let preset { listedModels = preset }
            else { listedModels = try await store.herdrClient(for: server).models(for: template) }
            problem = models.isEmpty ? (reviewer ? "This AI lists no reviewer models." : "This AI lists no models.") : ""
        } catch {
            listedModels = template.models ?? []
            problem = error.localizedDescription
        }
    }
}
