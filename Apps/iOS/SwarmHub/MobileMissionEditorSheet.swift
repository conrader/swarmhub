import SwiftUI
import SwarmHubCore

// MARK: - Goal DTOs (Server-Managed Goals: /api/bots/{id}/goal)

struct ServerGoalSubtask: Decodable, Sendable, Equatable, Identifiable {
    let id: Int
    let goalId: Int
    let assigneeName: String
    let assigneeProvider: String
    let objective: String
    let verificationMode: String
    let mutating: Bool
    var reviewerName: String? = nil
    var reviewProvider: String = ""
    let state: String
    var reportSummary: String = ""
    var reviewVerdict: String? = nil
    var reviewNotes: String = ""
}

struct ServerGoal: Decodable, Sendable, Equatable, Identifiable {
    let id: Int
    let bot: String
    let objective: String
    /// `queued`, `running`, `waiting`, `completed`, or `stopped`.
    let state: String
    var pause: String? = nil
    let iteration: Int
    let stepLimit: Int
    let detail: String
    var waitingSinceMs: Int64? = nil
    var updatedMs: Int64? = nil
    var budgetUsd: Double? = nil
    var perGoalBudget: Bool? = nil
    var spentUsd: Double? = nil
    var planApproval: String? = nil
    var subtasks: [ServerGoalSubtask]? = nil

    var isActive: Bool {
        state == "queued" || state == "running" || state == "waiting"
    }

    var isWaiting: Bool {
        state == "waiting"
    }

    var needsPlanApproval: Bool {
        planApproval == "pending"
    }

    var statusLabel: String {
        if needsPlanApproval { return "Awaiting Plan Approval" }
        switch state {
        case "queued": return "Queued"
        case "running": return "Running"
        case "waiting":
            if let pause, !pause.isEmpty {
                return "Paused (\(pause))"
            }
            return "Paused"
        case "completed": return "Completed"
        case "stopped": return "Stopped"
        default: return state.capitalized
        }
    }

    var stepProgressText: String {
        "Step \(iteration) of \(stepLimit)"
    }

    var budgetProgressText: String? {
        guard let budgetUsd else { return nil }
        let spent = spentUsd ?? 0
        let scope = perGoalBudget == false ? "session" : "goal"
        return String(format: "$%.2f / $%.2f USD (%@)", locale: Locale(identifier: "en_US_POSIX"), spent, budgetUsd, scope)
    }
}

struct ServerGoalResponse: Decodable, Sendable, Equatable {
    let goal: ServerGoal?
}

// MARK: - Mission Form (Mirrors macOS MissionForm & MissionPresentation)

struct MobileMissionForm: Equatable, Sendable {
    var baseline: Mission?
    var isMainBot: Bool
    var objective: String
    var wakeMode: String
    var rhythm: Int
    var dailyBudget: String

    init(baseline: Mission? = nil, isMainBot: Bool = false) {
        self.baseline = baseline
        self.isMainBot = isMainBot
        self.objective = baseline?.objective ?? ""
        self.wakeMode = baseline?.effectiveWakeMode ?? (isMainBot ? "self_timer" : "main_directed")
        self.rhythm = baseline?.intervalSeconds ?? MissionPresentation.defaultRhythm
        self.dailyBudget = baseline?.dailyBudgetUsd.map { MissionPresentation.number($0) } ?? ""
    }

    var trimmedObjective: String {
        objective.trimmingCharacters(in: .whitespacesAndNewlines)
    }

    var willClearMission: Bool {
        baseline?.isLive == true && trimmedObjective.isEmpty
    }

    /// `nil` means invalid input; `.some(nil)` means empty (no budget); `.some(value)` means valid USD limit.
    var parsedBudget: Double?? {
        MissionPresentation.budget(dailyBudget)
    }

    var availableRhythms: [Int] {
        Array(Set(MissionPresentation.rhythms + [rhythm])).sorted()
    }

    func canSave(busy: Bool) -> Bool {
        guard !busy else { return false }
        if willClearMission { return true }
        return !trimmedObjective.isEmpty
            && trimmedObjective.count <= MissionPresentation.objectiveLimit
            && parsedBudget != nil
    }
}

// MARK: - WorkspaceAPI Extensions (Mission Editing & Goals)

extension WorkspaceAPI {
    /// `objective: nil` changes only the settings and keeps the mission's direction.
    func saveMission(
        bot: String,
        objective: String?,
        intervalSeconds: Int?,
        dailyBudgetUSD: Double?,
        noBudget: Bool = false,
        wakeMode: String? = nil
    ) async throws -> Mission? {
        try await coreAPI.setMission(
            botID: bot,
            objective: objective,
            intervalSeconds: intervalSeconds,
            dailyBudgetUSD: dailyBudgetUSD,
            noBudget: noBudget,
            wakeMode: wakeMode
        )
    }

    func noteMission(bot: String, text: String) async throws {
        try await coreAPI.noteMission(botID: bot, text: text)
    }

    func goal(bot: String) async throws -> ServerGoal? {
        let answer: ServerGoalResponse = try await get("/api/bots/\(Self.segment(bot.lowercased()))/goal", timeout: 15)
        return answer.goal
    }

    func startGoal(
        bot: String,
        objective: String,
        stepLimit: Int? = nil,
        budgetUSD: Double? = nil,
        perGoalBudget: Bool = true
    ) async throws -> ServerGoal? {
        var payload: [String: Any] = ["objective": objective]
        if let stepLimit { payload["step_limit"] = stepLimit }
        if let budgetUSD {
            payload["budget_usd"] = budgetUSD
            payload["per_goal_budget"] = perGoalBudget
        }
        let answer: ServerGoalResponse = try await post(
            "/api/bots/\(Self.segment(bot.lowercased()))/goal",
            json: payload,
            timeout: 20
        )
        return answer.goal
    }

    func approveGoal(bot: String) async throws -> ServerGoal? {
        let answer: ServerGoalResponse = try await post(
            "/api/bots/\(Self.segment(bot.lowercased()))/goal/approve",
            json: [String: String](),
            timeout: 20
        )
        return answer.goal
    }

    func resumeGoal(bot: String) async throws -> ServerGoal? {
        let answer: ServerGoalResponse = try await post(
            "/api/bots/\(Self.segment(bot.lowercased()))/goal/resume",
            json: [String: String](),
            timeout: 20
        )
        return answer.goal
    }

    func stopGoal(bot: String) async throws -> ServerGoal? {
        let answer: ServerGoalResponse = try await post(
            "/api/bots/\(Self.segment(bot.lowercased()))/goal/stop",
            json: [String: String](),
            timeout: 20
        )
        return answer.goal
    }
}

// MARK: - MobileStore Extensions (Mission Editing & Goals)

extension MobileStore {
    func saveMission(_ form: MobileMissionForm, for bot: Bot, in connection: UUID) async -> String? {
        guard connection == connectionID, let api else { return "Not connected to server." }
        do {
            if form.willClearMission {
                _ = try await api.saveMission(
                    bot: bot.id,
                    objective: "",
                    intervalSeconds: nil,
                    dailyBudgetUSD: nil,
                    noBudget: false,
                    wakeMode: nil
                )
                missions.removeValue(forKey: bot.id)
                rebuildListSnapshot()
                return nil
            }
            guard let parsedBudget = form.parsedBudget else {
                return "Enter a valid daily budget in USD."
            }
            let updated = try await api.saveMission(
                bot: bot.id,
                objective: form.trimmedObjective,
                intervalSeconds: form.rhythm,
                dailyBudgetUSD: parsedBudget,
                noBudget: parsedBudget == nil && form.baseline?.dailyBudgetUsd != nil,
                wakeMode: form.wakeMode
            )
            if let updated, connection == connectionID {
                missions[bot.id] = updated
                rebuildListSnapshot()
            }
            return nil
        } catch {
            return error.localizedDescription
        }
    }

    /// Changes only when the bot wakes itself: its mission's direction stays.
    func saveHeartbeat(on: Bool, intervalSeconds: Int, for bot: Bot, in connection: UUID) async -> String? {
        guard connection == connectionID, let api else { return "Not connected to server." }
        do {
            let updated = try await api.saveMission(
                bot: bot.id,
                objective: nil,
                intervalSeconds: on ? intervalSeconds : nil,
                dailyBudgetUSD: nil,
                wakeMode: on ? "self_timer" : "main_directed"
            )
            if let updated, connection == connectionID {
                missions[bot.id] = updated
                rebuildListSnapshot()
            }
            return nil
        } catch {
            return error.localizedDescription
        }
    }

    func noteMission(_ text: String, for bot: Bot, in connection: UUID) async -> String? {
        guard connection == connectionID, let api else { return "Not connected to server." }
        let trimmed = text.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else { return nil }
        do {
            try await api.noteMission(bot: bot.id, text: trimmed)
            return nil
        } catch {
            return error.localizedDescription
        }
    }

    func loadGoal(for bot: Bot, in connection: UUID) async -> ServerGoal? {
        guard connection == connectionID, let api else { return nil }
        return try? await api.goal(bot: bot.id)
    }

    func startGoal(
        objective: String,
        stepLimit: Int?,
        budgetUSD: Double?,
        perGoalBudget: Bool,
        for bot: Bot,
        in connection: UUID
    ) async -> Result<ServerGoal?, Error> {
        guard connection == connectionID, let api else {
            return .failure(WorkspaceAPI.Failure.unreachable("Not connected to server."))
        }
        do {
            let goal = try await api.startGoal(
                bot: bot.id,
                objective: objective,
                stepLimit: stepLimit,
                budgetUSD: budgetUSD,
                perGoalBudget: perGoalBudget
            )
            return .success(goal)
        } catch {
            return .failure(error)
        }
    }

    func approveGoal(for bot: Bot, in connection: UUID) async -> String? {
        guard connection == connectionID, let api else { return "Not connected to server." }
        do {
            _ = try await api.approveGoal(bot: bot.id)
            return nil
        } catch {
            return error.localizedDescription
        }
    }

    func resumeGoal(for bot: Bot, in connection: UUID) async -> String? {
        guard connection == connectionID, let api else { return "Not connected to server." }
        do {
            _ = try await api.resumeGoal(bot: bot.id)
            return nil
        } catch {
            return error.localizedDescription
        }
    }

    func stopGoal(for bot: Bot, in connection: UUID) async -> String? {
        guard connection == connectionID, let api else { return "Not connected to server." }
        do {
            _ = try await api.stopGoal(bot: bot.id)
            return nil
        } catch {
            return error.localizedDescription
        }
    }
}

// MARK: - Edit / Create Mission Sheet

struct MobileMissionEditorSheet: View {
    @Environment(MobileStore.self) private var store
    @Environment(\.dismiss) private var dismiss

    let bot: Bot
    let connection: UUID
    let baseline: Mission?
    let onSaved: () -> Void

    @State private var form: MobileMissionForm
    @State private var saving = false
    @State private var problem: String?

    init(bot: Bot, connection: UUID, baseline: Mission?, onSaved: @escaping () -> Void) {
        self.bot = bot
        self.connection = connection
        self.baseline = baseline
        self.onSaved = onSaved
        _form = State(initialValue: MobileMissionForm(baseline: baseline, isMainBot: bot.main))
    }

    var body: some View {
        NavigationStack {
            Form {
                Section {
                    TextEditor(text: $form.objective)
                        .frame(minHeight: 100)
                        .accessibilityLabel("Mission direction")
                        .accessibilityIdentifier("missionEditor.objective")
                    if form.willClearMission {
                        Text("Clearing the direction stops and removes this mission when saved.")
                            .font(.caption)
                            .foregroundStyle(.orange)
                    } else if form.trimmedObjective.count > MissionPresentation.objectiveLimit {
                        Text("Use at most \(MissionPresentation.objectiveLimit) characters.")
                            .font(.caption)
                            .foregroundStyle(.orange)
                    }
                } header: {
                    Text("Direction")
                } footer: {
                    Text("The lasting direction this bot works on in cycles, around the clock.")
                }

                Section {
                    Picker("Wake Mode", selection: $form.wakeMode) {
                        ForEach(MissionPresentation.wakeModes, id: \.self) { mode in
                            Text(MissionPresentation.wakeMode(mode)).tag(mode)
                        }
                    }
                    .accessibilityIdentifier("missionEditor.wakeMode")

                    Picker("Rhythm", selection: $form.rhythm) {
                        ForEach(form.availableRhythms, id: \.self) { seconds in
                            Text(MissionPresentation.rhythm(seconds)).tag(seconds)
                        }
                    }
                    .accessibilityIdentifier("missionEditor.rhythm")
                } header: {
                    Text("Schedule")
                } footer: {
                    Text(form.wakeMode == "main_directed"
                        ? "Woken by the chief of staff when work is ready."
                        : "Runs automatically on its own periodic heartbeat timer.")
                }

                Section {
                    TextField("None", text: $form.dailyBudget)
                        .keyboardType(.decimalPad)
                        .accessibilityLabel("Daily budget in USD")
                        .accessibilityIdentifier("missionEditor.budget")
                    if form.parsedBudget == nil {
                        Text("Enter an amount such as 5 or 2.50.")
                            .font(.caption)
                            .foregroundStyle(.orange)
                    }
                } header: {
                    Text("Daily Budget (USD)")
                } footer: {
                    Text("Optional daily spend limit for agents that report cost. Leave empty for no limit.")
                }

                if let problem {
                    Section {
                        Label(problem, systemImage: "exclamationmark.triangle")
                            .font(.footnote)
                            .foregroundStyle(.orange)
                    }
                }
            }
            .navigationTitle(baseline?.isLive == true ? "Edit Mission" : "Start Mission")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button("Cancel") { dismiss() }
                }
                ToolbarItem(placement: .confirmationAction) {
                    Button(saveTitle) {
                        Task { await save() }
                    }
                    .disabled(!form.canSave(busy: saving))
                    .accessibilityIdentifier("missionEditor.save")
                }
            }
        }
    }

    private var saveTitle: String {
        if saving { return "Saving…" }
        if form.willClearMission { return "Clear" }
        return baseline?.isLive == true ? "Save" : "Start"
    }

    private func save() async {
        saving = true
        problem = nil
        defer { saving = false }
        let error = await store.saveMission(form, for: bot, in: connection)
        if let error {
            problem = error
        } else {
            onSaved()
            dismiss()
        }
    }
}

// MARK: - Goal Controls Section & Budget Sheet

struct MobileGoalSection: View {
    @Environment(MobileStore.self) private var store

    let bot: Bot
    let connection: UUID
    let goal: ServerGoal?
    let onChanged: () -> Void

    @State private var busy = false
    @State private var problem: String?
    @State private var confirmingStop = false
    @State private var showsGoalEditor = false

    var body: some View {
        Section {
            if let goal {
                Text(goal.objective)
                    .font(.body)
                LabeledContent("Status", value: goal.statusLabel)
                LabeledContent("Progress", value: goal.stepProgressText)
                if let budget = goal.budgetProgressText {
                    LabeledContent("Budget", value: budget)
                }
                if !goal.detail.isEmpty {
                    Text(goal.detail)
                        .font(.footnote)
                        .foregroundStyle(.secondary)
                }
                if let subtasks = goal.subtasks, !subtasks.isEmpty {
                    VStack(alignment: .leading, spacing: 6) {
                        Text("Subtasks (\(subtasks.count))")
                            .font(.caption.weight(.semibold))
                            .foregroundStyle(.secondary)
                        ForEach(subtasks) { task in
                            HStack(alignment: .top, spacing: 6) {
                                Text(task.assigneeName)
                                    .font(.caption.weight(.semibold))
                                Text("· \(task.state)")
                                    .font(.caption)
                                    .foregroundStyle(.secondary)
                                Spacer()
                            }
                            Text(task.objective)
                                .font(.caption)
                                .foregroundStyle(.secondary)
                                .lineLimit(2)
                        }
                    }
                    .padding(.vertical, 2)
                }

                if goal.needsPlanApproval {
                    Button {
                        Task { await runGoalAction { await store.approveGoal(for: bot, in: connection) } }
                    } label: {
                        Label("Approve Goal Plan", systemImage: "checkmark.seal.fill")
                    }
                    .disabled(busy)
                    .accessibilityIdentifier("goal.approve")
                }

                if goal.isWaiting {
                    Button {
                        Task { await runGoalAction { await store.resumeGoal(for: bot, in: connection) } }
                    } label: {
                        Label("Resume Goal", systemImage: "play.fill")
                    }
                    .disabled(busy)
                    .accessibilityIdentifier("goal.resume")
                }

                Button {
                    showsGoalEditor = true
                } label: {
                    Label(goal.isActive ? "Adjust Goal / Budget…" : "Start New Goal…", systemImage: "dollarsign.circle")
                }
                .disabled(busy)
                .accessibilityIdentifier("goal.budget")

                if goal.isActive {
                    Button(role: .destructive) {
                        confirmingStop = true
                    } label: {
                        Label("Stop Goal", systemImage: "stop.circle")
                    }
                    .disabled(busy)
                    .accessibilityIdentifier("goal.stop")
                }
            } else {
                Text("No active goal.")
                    .font(.footnote)
                    .foregroundStyle(.secondary)
                Button {
                    showsGoalEditor = true
                } label: {
                    Label("Start Goal…", systemImage: "target")
                }
                .disabled(busy)
                .accessibilityIdentifier("goal.start")
            }

            if let problem {
                Label(problem, systemImage: "exclamationmark.triangle")
                    .font(.footnote)
                    .foregroundStyle(.orange)
            }
        } header: {
            Text("Goal")
        }
        .confirmationDialog(
            "Stop Goal?",
            isPresented: $confirmingStop,
            titleVisibility: .visible
        ) {
            Button("Stop Goal", role: .destructive) {
                Task { await runGoalAction { await store.stopGoal(for: bot, in: connection) } }
            }
            Button("Cancel", role: .cancel) {}
        } message: {
            Text("Stops autonomous goal execution for \(bot.name).")
        }
        .sheet(isPresented: $showsGoalEditor) {
            MobileGoalBudgetSheet(bot: bot, connection: connection, existingGoal: goal, onSaved: onChanged)
        }
    }

    private func runGoalAction(_ operation: () async -> String?) async {
        busy = true
        problem = nil
        defer { busy = false }
        problem = await operation()
        onChanged()
    }
}

struct MobileGoalBudgetSheet: View {
    @Environment(MobileStore.self) private var store
    @Environment(\.dismiss) private var dismiss

    let bot: Bot
    let connection: UUID
    let existingGoal: ServerGoal?
    let onSaved: () -> Void

    @State private var objective: String
    @State private var stepLimitText: String
    @State private var budgetText: String
    @State private var perGoalBudget: Bool
    @State private var saving = false
    @State private var problem: String?

    init(bot: Bot, connection: UUID, existingGoal: ServerGoal?, onSaved: @escaping () -> Void) {
        self.bot = bot
        self.connection = connection
        self.existingGoal = existingGoal
        self.onSaved = onSaved
        _objective = State(initialValue: existingGoal?.objective ?? "")
        _stepLimitText = State(initialValue: existingGoal.map { String($0.stepLimit) } ?? "40")
        _budgetText = State(initialValue: existingGoal?.budgetUsd.map { MissionPresentation.number($0) } ?? "")
        _perGoalBudget = State(initialValue: existingGoal?.perGoalBudget ?? true)
    }

    private var trimmedObjective: String {
        objective.trimmingCharacters(in: .whitespacesAndNewlines)
    }

    private var parsedSteps: Int? {
        let trimmed = stepLimitText.trimmingCharacters(in: .whitespacesAndNewlines)
        if trimmed.isEmpty { return nil }
        guard let value = Int(trimmed), (1...500).contains(value) else { return nil }
        return value
    }

    private var stepsInvalid: Bool {
        !stepLimitText.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty && parsedSteps == nil
    }

    private var parsedBudget: Double?? {
        MissionPresentation.budget(budgetText)
    }

    private var canSubmit: Bool {
        !saving && !trimmedObjective.isEmpty && !stepsInvalid && parsedBudget != nil
    }

    var body: some View {
        NavigationStack {
            Form {
                Section("Goal Objective") {
                    TextEditor(text: $objective)
                        .frame(minHeight: 88)
                        .accessibilityIdentifier("goalEditor.objective")
                }

                Section {
                    HStack {
                        Text("Step Limit")
                        Spacer()
                        TextField("40", text: $stepLimitText)
                            .keyboardType(.numberPad)
                            .multilineTextAlignment(.trailing)
                            .frame(width: 90)
                            .accessibilityIdentifier("goalEditor.stepLimit")
                    }
                    if stepsInvalid {
                        Text("Enter a step limit between 1 and 500.")
                            .font(.caption)
                            .foregroundStyle(.orange)
                    }

                    HStack {
                        Text("Spending Limit (USD)")
                        Spacer()
                        TextField("None", text: $budgetText)
                            .keyboardType(.decimalPad)
                            .multilineTextAlignment(.trailing)
                            .frame(width: 90)
                            .accessibilityIdentifier("goalEditor.budget")
                    }
                    if parsedBudget == nil {
                        Text("Enter a valid dollar amount such as 2.50.")
                            .font(.caption)
                            .foregroundStyle(.orange)
                    }

                    Picker("Count Spending From", selection: $perGoalBudget) {
                        Text("This goal’s steps").tag(true)
                        Text("Entire session").tag(false)
                    }
                } header: {
                    Text("Limits & Budget")
                }

                if let problem {
                    Section {
                        Label(problem, systemImage: "exclamationmark.triangle")
                            .font(.footnote)
                            .foregroundStyle(.orange)
                    }
                }
            }
            .navigationTitle(existingGoal?.isActive == true ? "Update Goal & Budget" : "Start Goal")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button("Cancel") { dismiss() }
                }
                ToolbarItem(placement: .confirmationAction) {
                    Button(saving ? "Starting…" : "Start") {
                        Task { await submit() }
                    }
                    .disabled(!canSubmit)
                    .accessibilityIdentifier("goalEditor.submit")
                }
            }
        }
    }

    private func submit() async {
        guard let budget = parsedBudget else { return }
        saving = true
        problem = nil
        defer { saving = false }
        let result = await store.startGoal(
            objective: trimmedObjective,
            stepLimit: parsedSteps,
            budgetUSD: budget,
            perGoalBudget: perGoalBudget,
            for: bot,
            in: connection
        )
        switch result {
        case .success:
            onSaved()
            dismiss()
        case .failure(let error):
            problem = error.localizedDescription
        }
    }
}
