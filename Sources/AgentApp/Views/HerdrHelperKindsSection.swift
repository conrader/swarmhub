import SwiftUI

/// Settings → Servers → Helpers, "By kind of task": which model runs each kind of helper task. A bot says what kind
/// a task is; here the person puts the models in order and turns them on or off. A server without this shows nothing.
struct HerdrHelperKindsSection: View {
    enum Phase: Equatable { case idle, reading, ready, unsupported, unavailable(String) }

    @EnvironmentObject private var store: AppStore
    let server: HerdrServer
    @State private var phase: Phase
    @State private var draft: HerdrHelperMatrix?
    @State private var saved: HerdrHelperKindSettings?
    @State private var note = ""
    @State private var saving = false
    /// Someone else saved first. The person's changes stay on screen until they load the saved ones.
    @State private var stale = false

    /// `preset` (renders and tests) shows a read without making one.
    init(server: HerdrServer, preset: HerdrHelperKindSettings? = nil) {
        self.server = server
        _phase = State(initialValue: preset == nil ? .idle : .ready)
        _draft = State(initialValue: preset?.matrix)
        _saved = State(initialValue: preset)
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 22) {
            if phase != .unsupported {
                GroupHeading(title: "By kind of task",
                             detail: "A bot can say what kind of task a helper gets. The first model in the list that is on and has quota runs it. Of models marked Equal, the one that will have used less of its quota by the reset runs it.")
                switch phase {
                case .idle, .unsupported: Button("Show models by kind of task") { Task { await load() } }
                case .reading: StatusCard(kind: .working, title: "Checking…")
                case .unavailable(let why):
                    StatusCard(kind: .warning, title: "The models by kind of task could not be loaded", detail: why) { Button("Try again") { Task { await load() } }.padding(.top, 4) }
                case .ready: if let draft { form(draft) }
                }
            }
        }
        // Only the real app reads on its own; a preview or test store stays offline until asked.
        .task(id: server.id) { if phase == .idle, store.launchWorkEnabled { await load() } }
    }

    @ViewBuilder private func form(_ matrix: HerdrHelperMatrix) -> some View {
        if let problem = saved?.problem { StatusCard(kind: .warning, title: problem) }
        SettingSwitch(title: "Pick the model by kind of task",
                      detail: "While this is off, the difficulty picks the model, and the server only records what the kind would have picked.",
                      isOn: Binding(get: { matrix.enabled }, set: { on in edit { $0.enabled = on } }))
        SettingBlock(title: "Models", detail: "A model that is off is skipped in every list.") {
            ForEach(matrix.modelNames, id: \.self) { modelRow($0, in: matrix) }
        }
        ForEach(matrix.lists) { list in
            SettingBlock(title: list.title, detail: matrix == saved?.matrix ? startsOn(list) : nil) {
                ForEach(Array(matrix[list].enumerated()), id: \.offset) { index, entry in
                    orderRow(entry.model, at: index, of: list, in: matrix)
                }
                let listed = matrix[list].map { $0.model }
                let others = matrix.modelNames.filter { !listed.contains($0) }
                if !others.isEmpty {
                    Menu("Add a model") {
                        ForEach(others, id: \.self) { model in Button(name(model, in: matrix)) { edit { $0[list].append(.init(model: model)) } } }
                    }.fixedSize().accessibilityLabel("Add a model to \(list.title)")
                }
            }
        }
        HStack(spacing: 10) {
            Button("Save models by kind") { save() }.buttonStyle(.appleProminent).disabled(saving || matrix == saved?.matrix || matrix.problem != nil)
            if matrix != saved?.matrix { Button("Revert") { draft = saved?.matrix; note = "" }.disabled(saving) }
            if stale { Button("Load again") { Task { await load() } }.disabled(saving) }
            if saving { ProgressView().controlSize(.small) }
            Text(matrix.problem ?? note).font(.callout).foregroundStyle(.secondary).textSelection(.enabled).fixedSize(horizontal: false, vertical: true)
        }.controlSize(.large)
    }

    private func modelRow(_ model: String, in matrix: HerdrHelperMatrix) -> some View {
        let title = name(model, in: matrix)
        let quota = saved?.pool(of: model)?.summary ?? "No recent quota reading"
        let detail = [quota, matrix.models[model]?.note ?? ""].filter { !$0.isEmpty }.joined(separator: " · ")
        return SettingSwitch(title: title, detail: detail,
                             isOn: Binding(get: { matrix.models[model]?.enabled == true }, set: { on in edit { $0.models[model]?.enabled = on } }))
    }

    private func orderRow(_ model: String, at index: Int, of list: HerdrHelperMatrix.List, in matrix: HerdrHelperMatrix) -> some View {
        let title = name(model, in: matrix), last = matrix[list].count - 1
        return HStack(spacing: 8) {
            Text("\(index + 1).").foregroundStyle(.secondary).monospacedDigit()
            Text(title)
            if matrix.hasEqual(at: index, in: list) { FactChip(text: "Equal") }
            if matrix.models[model]?.enabled != true { FactChip(text: "Off") }
            Spacer(minLength: 8)
            Button { edit { $0.move(at: index, by: -1, in: list) } } label: { Image(systemName: "chevron.up") }
                .disabled(index == 0).accessibilityLabel("Move \(title) up in \(list.title)")
            Button { edit { $0.move(at: index, by: 1, in: list) } } label: { Image(systemName: "chevron.down") }
                .disabled(index == last).accessibilityLabel("Move \(title) down in \(list.title)")
            Button { edit { $0[list].remove(at: index) } } label: { Image(systemName: "minus.circle") }
                .disabled(last == 0).accessibilityLabel("Remove \(title) from \(list.title)")
        }.buttonStyle(.borderless)
    }

    private func name(_ model: String, in matrix: HerdrHelperMatrix) -> String {
        HerdrModelNames.label(matrix.models[model]?.model).flatMap { $0.isEmpty ? nil : $0 } ?? model
    }

    /// What the saved list starts on now. The server says it for the kind's own difficulty only.
    private func startsOn(_ list: HerdrHelperMatrix.List) -> String? {
        guard let kind = saved?.matrix.kinds[list.kind], kind.difficulty == (list.level?.rawValue ?? kind.difficulty),
              let pick = saved?.now?.picks?[list.kind] else { return nil }
        if let problem = pick.problem { return problem }
        guard let model = pick.model, let matrix = saved?.matrix else { return nil }
        return "Starts on \(name(model, in: matrix)) now" + (pick.reason.map { " (\($0))." } ?? ".")
    }

    private func edit(_ change: (inout HerdrHelperMatrix) -> Void) {
        guard var matrix = draft else { return }
        change(&matrix)
        draft = matrix; note = ""
    }

    private func load() async {
        phase = .reading; note = ""; stale = false
        do {
            guard let settings = try await store.herdrClient(for: server).helperKinds() else { phase = .unsupported; return }
            show(settings)
            phase = .ready
        } catch { phase = .unavailable(HerdrHelperPolicySection.reason(error)) }
    }

    private func show(_ settings: HerdrHelperKindSettings) {
        saved = settings; draft = settings.matrix
    }

    private func save() {
        guard let sending = draft, sending.problem == nil, !saving else { return }
        saving = true; note = ""; stale = false
        Task {
            do {
                show(try await store.herdrClient(for: server).saveHelperKinds(sending))
                note = "Saved. It applies to the next helper a bot starts."
            } catch HerdrClient.Failure.http(409, let why) {
                stale = true; note = why
            } catch { note = HerdrHelperPolicySection.reason(error) }
            saving = false
        }
    }
}
