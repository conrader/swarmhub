import SwiftUI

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
    @State private var note = ""
    @State private var applying = false

    private var effective: HerdrClient.Template? { templates.first { $0.name == template } ?? templates.first }

    var body: some View {
        let count = store.herdrModelTargets(on: server, templates: templates).count, records = store.herdrModelRecords(by: nil, on: server)
        VStack(alignment: .leading, spacing: 0) {
            if count > 1, !templates.isEmpty {
                SettingBlock(title: "All bots on \(server.name)", detail: "Put every bot on this server on one AI and model at once.") {
                    VStack(alignment: .leading, spacing: 10) {
                        ForEach(records) { record in HerdrModelRecordRow(record: record, title: HerdrModelRecordRow.title(record, by: nil)) }
                        DisclosureGroup("Choose an AI and model", isExpanded: $open) {
                            VStack(alignment: .leading, spacing: 10) {
                                HerdrTemplatePicker(selection: $template, templates: templates, defaultName: nil, defaultNote: "")
                                if let effective, effective.takesModel {
                                    HerdrModelPicker(model: $model, program: effective.modelAgent ?? effective.programName, models: models)
                                }
                                HStack(spacing: 10) {
                                    Button("Set for all \(count) bots") { Task { await apply() } }.buttonStyle(.appleProminent).disabled(effective == nil || applying)
                                    if !note.isEmpty { Text(note).font(.callout).foregroundStyle(.secondary).fixedSize(horizontal: false, vertical: true) }
                                }
                            }.padding(.top, 6)
                        }
                    }
                }
                .padding(.top, AppleMetrics.groupSpacing)
            }
        }
        .task(id: server.id) {
            guard store.launchWorkEnabled else { return }
            templates = (try? await store.herdrTemplates(on: server)) ?? []
            if !templates.contains(where: { $0.name == template }) { template = templates.first?.name ?? "" }
        }
        .task(id: template) {
            model = HerdrModelChoice.recommended; note = ""
            guard let effective, effective.takesModel else { models = []; return }
            models = (try? await store.herdrClient(for: server).models(for: effective)) ?? effective.models ?? []
        }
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
