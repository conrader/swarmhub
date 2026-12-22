import SwiftUI

enum HerdrFleetBulkSetting: String, CaseIterable, Identifiable, Sendable {
    case sleep
    case notifications
    case peerMessages
    case initiative
    case helpers
    case quotaFallback

    var id: String { rawValue }

    var title: String {
        switch self {
        case .sleep: "Sleep state"
        case .notifications: "Notifications"
        case .peerMessages: "Other bots can message"
        case .initiative: "Takes initiative"
        case .helpers: "Can use helpers"
        case .quotaFallback: "Quota fallback"
        }
    }

    var enableLabel: String {
        switch self {
        case .sleep: "Sleep all"
        case .notifications: "Enable all"
        case .peerMessages: "Allow all"
        case .initiative: "Enable all"
        case .helpers: "Allow all"
        case .quotaFallback: "Enable all"
        }
    }

    var disableLabel: String {
        switch self {
        case .sleep: "Wake all"
        case .notifications: "Mute all"
        case .peerMessages: "Disallow all"
        case .initiative: "Disable all"
        case .helpers: "Disallow all"
        case .quotaFallback: "Disable all"
        }
    }
}

struct HerdrFleetBulkResult: Equatable, Sendable {
    let updated: Int
    let total: Int
    let failed: Int
    let inProgress: Int
    let firstError: String?

    init(updated: Int, total: Int, failed: Int, inProgress: Int = 0, firstError: String? = nil) {
        self.updated = updated
        self.total = total
        self.failed = failed
        self.inProgress = inProgress
        self.firstError = firstError
    }

    var summary: String {
        if updated == 0 && failed == 0 {
            if inProgress > 0 {
                return inProgress == 1
                    ? "Sleep change already in progress for 1 bot."
                    : "Sleep changes already in progress for \(inProgress) bots."
            }
            return "All \(total) bots already matched."
        }
        let skippedDetail = inProgress > 0 ? " (\(inProgress) already in progress)" : ""
        if failed > 0 {
            let detail = firstError.map { " (\($0))" } ?? ""
            return "Updated \(updated) of \(updated + failed) bots; \(failed) failed\(detail)\(skippedDetail)."
        }
        return "Updated \(updated) of \(total) bots\(skippedDetail)."
    }
}

extension AppStore {
    func herdrBulkTargetBots(on server: HerdrServer) -> [Bot] {
        herdrBots(on: server).filter { !$0.isReadOnlyArchive && !$0.isDemo }
    }

    func herdrFleetBulkCounts(for setting: HerdrFleetBulkSetting, on server: HerdrServer) -> (enabled: Int, supported: Int) {
        let bots = herdrBulkTargetBots(on: server)
        switch setting {
        case .sleep:
            let eligible = bots.filter { supportsSleep($0) }
            return (eligible.filter { isSleeping($0) }.count, eligible.count)
        case .notifications:
            return (bots.filter(\.notificationsEnabled).count, bots.count)
        case .peerMessages:
            return (bots.filter { herdrTakesMessages($0) }.count, bots.count)
        case .initiative:
            return (bots.filter { takesInitiative($0) }.count, bots.count)
        case .helpers:
            return (bots.filter { startsHerdrHelpers($0) }.count, bots.count)
        case .quotaFallback:
            let eligible = bots.filter { usesQuotaFallback($0) != nil }
            return (eligible.filter { usesQuotaFallback($0) == true }.count, eligible.count)
        }
    }

    @discardableResult
    func applyHerdrFleetBulkSetting(
        _ setting: HerdrFleetBulkSetting,
        enabled: Bool,
        on server: HerdrServer
    ) async -> HerdrFleetBulkResult {
        let bots = herdrBulkTargetBots(on: server)
        switch setting {
        case .notifications:
            let changed = bots.filter { $0.notificationsEnabled != enabled }
            guard !changed.isEmpty else { return HerdrFleetBulkResult(updated: 0, total: bots.count, failed: 0, firstError: nil) }
            for bot in changed { bot.notificationsEnabled = enabled }
            save()
            return HerdrFleetBulkResult(updated: changed.count, total: bots.count, failed: 0, firstError: nil)
        case .peerMessages:
            let changed = bots.filter { herdrTakesMessages($0) != enabled }
            for bot in changed { setHerdrTakesMessages(enabled, for: bot) }
            return HerdrFleetBulkResult(updated: changed.count, total: bots.count, failed: 0, firstError: nil)
        case .initiative:
            let changed = bots.filter { takesInitiative($0) != enabled }
            for bot in changed { setInitiative(enabled, for: bot) }
            return HerdrFleetBulkResult(updated: changed.count, total: bots.count, failed: 0, firstError: nil)
        case .helpers:
            let changed = bots.filter { startsHerdrHelpers($0) != enabled }
            for bot in changed { setStartsHerdrHelpers(enabled, for: bot) }
            return HerdrFleetBulkResult(updated: changed.count, total: bots.count, failed: 0, firstError: nil)
        case .sleep:
            let eligible = bots.filter { supportsSleep($0) }
            var inProgress = eligible.filter { sleepChanges.contains($0.id) }.count
            let changed = eligible.filter { !sleepChanges.contains($0.id) && isSleeping($0) != enabled }
            guard !changed.isEmpty else {
                return HerdrFleetBulkResult(updated: 0, total: eligible.count, failed: 0, inProgress: inProgress, firstError: nil)
            }
            var updated = 0
            var failed = 0
            var firstError: String?
            for bot in changed {
                if sleepChanges.contains(bot.id) {
                    inProgress += 1
                    continue
                }
                guard let task = startSleepChange(enabled, for: bot) else {
                    if isSleeping(bot) != enabled {
                        failed += 1
                        firstError = firstError ?? "Sleep change already in progress."
                    }
                    continue
                }
                do {
                    try await task.value
                    updated += 1
                } catch {
                    failed += 1
                    firstError = firstError ?? error.localizedDescription
                }
            }
            return HerdrFleetBulkResult(updated: updated, total: eligible.count, failed: failed, inProgress: inProgress, firstError: firstError)
        case .quotaFallback:
            let eligible = bots.filter { usesQuotaFallback($0) != nil }
            let changed = eligible.filter { usesQuotaFallback($0) != enabled }
            guard !changed.isEmpty else { return HerdrFleetBulkResult(updated: 0, total: eligible.count, failed: 0, firstError: nil) }
            var updated = 0
            var failed = 0
            var firstError: String?
            for bot in changed {
                do {
                    try await setQuotaFallback(enabled, for: bot)
                    updated += 1
                } catch {
                    failed += 1
                    firstError = firstError ?? error.localizedDescription
                }
            }
            return HerdrFleetBulkResult(updated: updated, total: eligible.count, failed: failed, firstError: firstError)
        }
    }
}

/// Settings → Servers: one agent program and model for every bot on the chosen server at once, which a bot's own
/// Details otherwise sets one bot at a time. What was changed stays here with Undo
/// (`HerdrModelRecordRow`), as it does in the main bot's chat when the main bot was asked for the same.
struct HerdrAllBotsModelBlock: View {
    @EnvironmentObject private var store: AppStore
    let server: HerdrServer
    @State private var templates: [HerdrClient.Template] = []
    @State private var template = ""
    @State private var model = HerdrModelChoice.recommended
    @State private var models: [HerdrClient.Template.Model] = []
    @State private var open = false
    @State private var bulkSettingsOpen = false
    @State private var note = ""
    @State private var bulkNote = ""
    @State private var applying = false
    @State private var applyingBulkSetting: HerdrFleetBulkSetting?

    private var effective: HerdrClient.Template? { templates.first { $0.name == template } ?? templates.first }

    var body: some View {
        let count = store.herdrModelTargets(on: server, templates: templates).count
        let records = store.herdrModelRecords(by: nil, on: server)
        let bulkBots = store.herdrBulkTargetBots(on: server)
        VStack(alignment: .leading, spacing: 0) {
            if bulkBots.count > 1 || (count > 1 && !templates.isEmpty) {
                SettingsSectionCard(
                    title: "All bots on \(server.name)",
                    subtitle: "Apply one AI, model, or permission setting across all \(bulkBots.count) bots at once."
                ) {
                    VStack(alignment: .leading, spacing: 10) {
                        if count > 1, !templates.isEmpty {
                            ForEach(records) { record in HerdrModelRecordRow(record: record, title: HerdrModelRecordRow.title(record, by: nil)) }
                            DisclosureGroup("Choose an AI and model", isExpanded: $open) {
                                VStack(alignment: .leading, spacing: 10) {
                                    HerdrTemplatePicker(selection: $template, templates: templates, defaultName: nil, defaultNote: "")
                                    if let effective, effective.takesModel {
                                        HerdrModelPicker(model: $model, program: effective.modelAgent ?? effective.programName, models: models)
                                    }
                                    HStack(spacing: 10) {
                                        Button("Set for all \(count) bots") { Task { await apply() } }
                                            .buttonStyle(.appleProminent)
                                            .controlSize(.small)
                                            .disabled(effective == nil || applying)
                                        if !note.isEmpty { Text(note).font(.callout).foregroundStyle(AppColor.secondaryText).fixedSize(horizontal: false, vertical: true) }
                                    }
                                }.padding(.top, 8)
                            }
                        }
                        if count > 1, !templates.isEmpty, bulkBots.count > 1 {
                            SettingsRowDivider()
                        }
                        if bulkBots.count > 1 {
                            DisclosureGroup("Bulk permissions & settings (\(bulkBots.count) bots)", isExpanded: $bulkSettingsOpen) {
                                VStack(alignment: .leading, spacing: 8) {
                                    ForEach(HerdrFleetBulkSetting.allCases) { setting in
                                        let counts = store.herdrFleetBulkCounts(for: setting, on: server)
                                        if counts.supported > 0 {
                                            HStack(spacing: 8) {
                                                VStack(alignment: .leading, spacing: 1) {
                                                    Text(setting.title).font(.callout.weight(.medium))
                                                    Text("\(counts.enabled) of \(counts.supported) on")
                                                        .font(.caption.monospacedDigit())
                                                        .foregroundStyle(AppColor.secondaryText)
                                                }
                                                Spacer()
                                                if applyingBulkSetting == setting {
                                                    ProgressView().controlSize(.mini)
                                                }
                                                Button(setting.enableLabel) {
                                                    Task { await applyBulk(setting, enabled: true) }
                                                }
                                                .buttonStyle(.appleSecondary)
                                                .controlSize(.small)
                                                .disabled(applyingBulkSetting != nil || counts.enabled == counts.supported)
                                                Button(setting.disableLabel) {
                                                    Task { await applyBulk(setting, enabled: false) }
                                                }
                                                .buttonStyle(.appleSecondary)
                                                .controlSize(.small)
                                                .disabled(applyingBulkSetting != nil || counts.enabled == 0)
                                            }
                                            .padding(.vertical, 2)
                                        }
                                    }
                                    if !bulkNote.isEmpty {
                                        Text(bulkNote)
                                            .font(.caption)
                                            .foregroundStyle(AppColor.secondaryText)
                                            .fixedSize(horizontal: false, vertical: true)
                                    }
                                }
                                .padding(.top, 8)
                            }
                        }
                    }
                }
                .padding(.top, SettingsMetrics.sectionSpacing)
            }
        }
        .task(id: server.id) {
            bulkNote = ""
            guard store.launchWorkEnabled else { return }
            templates = (try? await store.herdrTemplates(on: server)) ?? []
            if !templates.contains(where: { $0.name == template }) { template = templates.first?.name ?? "" }
        }
        .onChange(of: server) { _, _ in bulkNote = "" }
        .task(id: template) {
            model = HerdrModelChoice.recommended; note = ""
            guard let effective, effective.takesModel else { models = []; return }
            models = (try? await store.herdrClient(for: server).models(for: effective)) ?? effective.models ?? []
        }
    }

    private func applyBulk(_ setting: HerdrFleetBulkSetting, enabled: Bool) async {
        guard applyingBulkSetting == nil else { return }
        let targetServer = server
        applyingBulkSetting = setting
        bulkNote = ""
        defer {
            if applyingBulkSetting == setting { applyingBulkSetting = nil }
        }
        let result = await store.applyHerdrFleetBulkSetting(setting, enabled: enabled, on: targetServer)
        guard !Task.isCancelled,
              store.herdrServer(id: targetServer.id) == targetServer,
              store.theHerdrServer == targetServer else { return }
        bulkNote = "\(setting.title): \(result.summary)"
    }

    private func apply() async {
        guard let effective, !applying else { return }
        applying = true
        defer { applying = false }
        let chosen = effective.takesModel ? model : HerdrModelChoice.recommended
        let named = chosen == HerdrModelChoice.recommended ? HerdrModelPlan.recommendedLabel : models.first(where: { $0.id == chosen }).map { HerdrAgentReading.name($0) } ?? chosen
        let label = "\(effective.label) · \(named)"
        if await store.setHerdrModelForAll(on: server, template: effective, model: chosen, label: label, templates: templates) == nil {
            note = "Every bot here already runs on \(label)."
        } else { note = ""; open = false }
    }
}

struct AutonomyConfirmation: View {
    @Environment(\.dismiss) private var dismiss
    let scope: AutonomyScope
    let apply: (Bool) -> Void
    @State private var includeHidden = false

    var body: some View {
        VStack(alignment: .leading, spacing: 12) {
            Text(scope.confirmation(includeHidden: includeHidden)).font(.headline)
            if scope.targets.contains(where: \.hidden) {
                Toggle("Include hidden bots", isOn: $includeHidden)
            }
            ScrollView {
                VStack(alignment: .leading) {
                    ForEach(scope.targets) { target in
                        Text(target.hidden ? "\(target.name) (hidden)" : target.name)
                            .foregroundStyle(target.hidden && !includeHidden ? .secondary : .primary)
                    }
                }.frame(maxWidth: .infinity, alignment: .leading)
            }
            HStack {
                Spacer()
                Button("Cancel") { dismiss() }.keyboardShortcut(.cancelAction)
                Button("Apply") { apply(includeHidden) }.disabled(scope.selected(includeHidden: includeHidden).isEmpty)
            }
        }.padding().frame(width: 420, height: 300)
    }
}
