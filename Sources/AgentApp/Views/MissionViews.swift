import SwiftUI

struct SleepingMissionWarning: View {
    let bot: Bot

    var body: some View {
        BotStoreAware(bot: bot) { relay in
            SleepingMissionWarningBody(store: relay.store, bot: bot)
        }
    }
}

private struct SleepingMissionWarningBody: View {
    let store: AppStore
    let bot: Bot

    var body: some View {
        HStack {
            Label("This bot is sleeping while its mission is active.", systemImage: "moon.zzz.fill")
                .foregroundStyle(AppColor.caution)
            Spacer(minLength: 4)
            Button("Wake") { store.setSleeping(false, for: bot) }
                .disabled(store.sleepChanges.contains(bot.id))
        }.font(.callout).controlSize(.small)
    }
}

/// The bot’s mission summary in the Details overview.
struct MissionStatusView: View {
    let bot: Bot
    let mission: HerdrClient.ServerMission

    var body: some View {
        BotStoreAware(bot: bot) { relay in
            MissionStatusViewBody(store: relay.store, bot: bot, mission: mission)
        }
    }
}

private struct MissionStatusViewBody: View {
    @Environment(\.pooledHostActive) private var envHostActive
    @Environment(\.pooledHostActiveBox) private var activeBox
    let store: AppStore
    let bot: Bot
    let mission: HerdrClient.ServerMission
    @State private var busy = false

    var body: some View {
        let hostActive = activeBox?.isActive ?? envHostActive
        TimelineView(.periodic(from: .now, by: hostActive ? 30 : 86_400)) { context in
            VStack(alignment: .leading, spacing: 8) {
                VStack(alignment: .leading, spacing: 4) {
                    Text("Mission · \(MissionCopy.status(mission, now: context.date))").font(.caption.weight(.semibold))
                    if let summary = MissionCopy.cadenceSummary(mission, now: context.date) {
                        Text(summary).font(.caption).foregroundStyle(mission.isBackedOff(now: context.date) ? AppColor.caution : AppColor.secondaryText)
                    }
                    Text(mission.objective).font(.callout).lineLimit(3).help(mission.objective)
                    if let metrics = mission.metrics, !metrics.isEmpty {
                        Text(metrics.prefix(3).map(MissionCopy.metric).joined(separator: " · "))
                            .font(.caption).foregroundStyle(AppColor.secondaryText)
                    } else if !mission.detail.isEmpty {
                        Text(mission.detail).font(.caption).foregroundStyle(AppColor.secondaryText).lineLimit(2).help(mission.detail)
                    }
                }.accessibilityElement(children: .combine)
                HStack {
                    if mission.isPaused && mission.pause != "budget" {
                        Button("Resume") {
                            busy = true
                            Task { _ = await store.changeMission(.resume, in: bot); busy = false }
                        }.disabled(busy).accessibilityLabel("Resume mission")
                    }
                    Button("Details") { store.missionEditor = MissionEditorRequest(bot: bot.id) }
                        .accessibilityLabel("Mission details").accessibilityIdentifier("chat.mission.details")
                }.controlSize(.small)
            }.inspectorCard()
        }
        .accessibilityElement(children: .contain)
        .accessibilityIdentifier("chat.mission")
    }
}

/// An absent edit follows the last server read. An explicitly empty budget is a request to remove it.
struct MissionForm {
    var baseline: HerdrClient.ServerMission?
    var isMainBot = false
    var editedObjective: String?
    var editedRhythm: Int?
    var editedBudget: String?
    var editedWakeMode: String?
    var defaultWakeMode: String { isMainBot ? "self_timer" : "main_directed" }
    var objective: String {
        get { editedObjective ?? baseline?.objective ?? "" }
        set { editedObjective = newValue }
    }
    var rhythm: Int {
        get { editedRhythm ?? baseline?.intervalSeconds ?? MissionCopy.defaultRhythm }
        set { editedRhythm = newValue }
    }
    var budget: String {
        get { editedBudget ?? baseline?.dailyBudgetUsd.map(MissionCopy.number) ?? "" }
        set { editedBudget = newValue }
    }
    var wakeMode: String {
        get { editedWakeMode ?? baseline?.effectiveWakeMode ?? defaultWakeMode }
        set { editedWakeMode = newValue }
    }

    func conflicts(with latest: HerdrClient.ServerMission?) -> Bool {
        baseline?.id != latest?.id
            || (editedObjective != nil && baseline?.objective != latest?.objective)
            || (editedRhythm != nil && baseline?.intervalSeconds != latest?.intervalSeconds)
            || (editedBudget != nil && baseline?.dailyBudgetUsd != latest?.dailyBudgetUsd)
            || (editedWakeMode != nil && baseline?.effectiveWakeMode != latest?.effectiveWakeMode)
    }
}

/// A bot's mission: its direction, rhythm and daily budget, its numbers, and the journal every cycle reads.
struct MissionSheet: View {
    @Environment(\.dismiss) private var dismiss
    @EnvironmentObject private var store: AppStore
    let bot: Bot
    let draft: String
    @State private var form: MissionForm
    @State private var journal: [HerdrClient.MissionEntry] = []
    @State private var note = ""
    @State private var problem: String?
    @State private var busy = false
    private enum JournalState { case loading, available, unavailable }
    @State private var journalState = JournalState.loading
    @FocusState private var directionFocused: Bool
    @State private var confirmsStop = false

    init(bot: Bot, draft: String) {
        self.bot = bot
        self.draft = draft
        _form = State(initialValue: MissionForm(isMainBot: bot.canManageBots))
    }

    private var mission: HerdrClient.ServerMission? { store.liveMission(for: bot) }
    private var rhythms: [Int] { (MissionCopy.rhythms + [form.rhythm]).sorted().reduce(into: []) { if $0.last != $1 { $0.append($1) } } }
    private var trimmed: String { form.objective.trimmingCharacters(in: .whitespacesAndNewlines) }
    private var budgetValue: Double?? { MissionCopy.budget(form.budget) }
    private var canSave: Bool { !trimmed.isEmpty && trimmed.count <= MissionCopy.objectiveLimit && budgetValue != nil && !busy && journalState == .available }

    var body: some View {
        VStack(spacing: 0) {
            HStack(spacing: 12) {
                VStack(alignment: .leading, spacing: 3) {
                    Text("\(bot.name)’s mission").font(.title2.weight(.semibold))
                        .lineLimit(2).help("\(bot.name)’s mission").accessibilityAddTraits(.isHeader)
                    if let mission {
                        TimelineView(.periodic(from: .now, by: 30)) { context in
                            VStack(alignment: .leading, spacing: 2) {
                                Text(MissionCopy.status(mission, now: context.date))
                                    .font(.subheadline).foregroundStyle(AppColor.secondaryText)
                                if let summary = MissionCopy.cadenceSummary(mission, now: context.date) {
                                    Text(summary)
                                        .font(.caption)
                                        .foregroundStyle(mission.isBackedOff(now: context.date) ? AppColor.caution : AppColor.secondaryText)
                                }
                            }
                        }
                    }
                }
                Spacer(minLength: 0)
                Button { dismiss() } label: {
                    Image(systemName: "xmark.circle.fill").font(.title3).foregroundStyle(AppColor.secondaryText)
                        .frame(width: 28, height: 28).contentShape(Rectangle())
                }.buttonStyle(.plain).accessibilityLabel(SimpleCopy.cancel)
            }.padding(.horizontal, 24).padding(.vertical, 16)
            Divider()
            ScrollView {
                VStack(alignment: .leading, spacing: AppleMetrics.groupSpacing) {
                    SettingBlock(title: "Direction", detail: MissionCopy.explanation) {
                        TextEditor(text: $form.objective).focused($directionFocused).font(.body).scrollContentBackground(.hidden).padding(8).frame(height: 96)
                            .background(AppColor.raised, in: RoundedRectangle(cornerRadius: 10, style: .continuous))
                            .editorOutline(focused: directionFocused, corner: 10)
                            .accessibilityLabel("Mission direction").accessibilityHint(MissionCopy.prompt).accessibilityIdentifier("mission.objective")
                        if trimmed.isEmpty { Text(MissionCopy.prompt).font(.caption).foregroundStyle(AppColor.secondaryText) }
                        if trimmed.count > MissionCopy.objectiveLimit {
                            Text("Use at most \(MissionCopy.objectiveLimit) characters.").font(.caption).foregroundStyle(AppColor.caution)
                        }
                    }
                    HStack(alignment: .top, spacing: 24) {
                        SettingBlock(title: "Wake mode") {
                            Picker("Wake mode", selection: $form.wakeMode) {
                                ForEach(MissionCopy.wakeModes, id: \.self) { Text(MissionCopy.wakeMode($0)).tag($0) }
                            }.labelsHidden().fixedSize()
                            Text(form.wakeMode == "main_directed"
                                ? "Woken by the chief of staff when work is ready."
                                : "Runs on its own periodic heartbeat timer.")
                                .font(.callout).foregroundStyle(AppColor.secondaryText)
                        }
                        SettingBlock(title: "Rhythm") {
                            Picker("Rhythm", selection: $form.rhythm) {
                                ForEach(rhythms, id: \.self) { Text(MissionCopy.rhythm($0)).tag($0) }
                            }.labelsHidden().fixedSize()
                            Text("How often a self-timer mission comes back to it.").font(.callout).foregroundStyle(AppColor.secondaryText)
                        }
                        SettingBlock(title: "Daily budget") {
                            TextField("None", text: $form.budget).textFieldStyle(.roundedBorder).frame(width: 110)
                                .accessibilityLabel("Daily budget in US dollars")
                            if budgetValue == nil { Text("Enter an amount such as 5 or 2.50.").font(.caption).foregroundStyle(AppColor.caution) }
                            Text("In USD, for agents that report their cost. Empty means none.").font(.callout).foregroundStyle(AppColor.secondaryText)
                        }
                    }
                    if let metrics = mission?.metrics, !metrics.isEmpty {
                        SettingBlock(title: "Numbers") {
                            VStack(alignment: .leading, spacing: 4) {
                                ForEach(metrics) { Text(MissionCopy.metric($0)).font(.callout) }
                            }
                        }
                    }
                    if mission != nil {
                        SettingBlock(title: "Journal", detail: "What each cycle did and what the bot learned. Every cycle reads it again, so a restarted agent does not forget.") {
                            HStack {
                                TextField("Add a fact or decision for the bot to keep", text: $note).textFieldStyle(.roundedBorder)
                                    .onSubmit(keep)
                                Button("Keep", action: keep).disabled(note.trimmingCharacters(in: .whitespaces).isEmpty || busy || journalState == .loading)
                            }
                            if journalState == .loading {
                                ProgressView("Loading…").controlSize(.small)
                            } else if journalState == .unavailable {
                                HStack {
                                    Label(journal.isEmpty ? "Couldn’t load the journal." : "Couldn’t refresh the journal. Showing the last loaded entries.", systemImage: "exclamationmark.triangle")
                                        .foregroundStyle(AppColor.caution)
                                    Button("Retry") { Task { await readJournal() } }
                                        .disabled(busy).accessibilityLabel("Retry loading the mission journal")
                                }.font(.callout)
                            } else if journal.isEmpty {
                                Text("Nothing yet. The first cycle writes here.").font(.callout).foregroundStyle(AppColor.secondaryText)
                            }
                            if !journal.isEmpty {
                                VStack(alignment: .leading, spacing: 6) {
                                    ForEach(journal.reversed()) { entry in
                                        VStack(alignment: .leading, spacing: 1) {
                                            Text("\(MissionCopy.kind(entry.kind)) · cycle \(entry.cycle) · \(Date(timeIntervalSince1970: Double(entry.atMs) / 1000).formatted(date: .abbreviated, time: .shortened))")
                                                .font(.caption).foregroundStyle(AppColor.secondaryText)
                                            Text(entry.text).font(.callout).textSelection(.enabled).fixedSize(horizontal: false, vertical: true)
                                        }
                                    }
                                }
                            }
                        }
                    }
                    if journalState == .unavailable && mission == nil {
                        Label("Couldn’t load the mission.", systemImage: "exclamationmark.triangle")
                        Button("Retry") { Task { await readJournal() } }
                    }
                    if let problem { Text(problem).font(.callout).foregroundStyle(AppColor.caution).fixedSize(horizontal: false, vertical: true) }
                }.padding(24).disabled(busy)
            }
            Divider()
            HStack {
                if let mission {
                    Button("Stop mission", role: .destructive) { confirmsStop = true }.disabled(busy)
                    if mission.isPaused {
                        if mission.pause != "budget" { Button("Resume") { act(.resume) }.disabled(busy) }
                    } else {
                        Button("Pause") { act(.pause) }.disabled(busy)
                        Button("Run a cycle now") { act(.run) }.disabled(busy || mission.running)
                    }
                }
                Spacer()
                Button(SimpleCopy.cancel) { dismiss() }.keyboardShortcut(.cancelAction)
                Button(mission == nil ? "Start mission" : SimpleCopy.save, action: save)
                    .buttonStyle(.appleProminent).keyboardShortcut(.defaultAction).disabled(!canSave)
                    .accessibilityIdentifier("mission.save")
            }.controlSize(.large).padding(16)
        }
        .frame(width: 600, height: 720).background(AppColor.panel)
        .confirmationDialog("Stop \(bot.name)’s mission?", isPresented: $confirmsStop) {
            Button("Stop mission", role: .destructive) { act(.stop, closes: true) }
        } message: { Text("The bot no longer comes back to it. Its journal and numbers stay on the server.") }
        .task {
            form.isMainBot = store.createsHerdrBots(bot)
            form.baseline = mission
            if !draft.isEmpty { form.editedObjective = draft }
            await readJournal()
        }
    }

    private func readJournal() async {
        journalState = .loading
        if let page = await store.loadMission(in: bot) {
            form.baseline = page.mission.flatMap { $0.isLive ? $0 : nil }
            journal = page.journal ?? []
            journalState = .available
        } else {
            journalState = .unavailable
        }
    }

    private func save() {
        guard canSave else { return }
        busy = true
        Task {
            let result = await store.saveMission(in: bot, form: form)
            problem = result
            if result != nil { await readJournal() }
            busy = false
            if problem == nil { dismiss() }
        }
    }

    private func act(_ action: HerdrClient.MissionAction, closes: Bool = false) {
        busy = true
        Task {
            problem = await store.changeMission(action, in: bot)
            busy = false
            if problem == nil, closes { dismiss() }
        }
    }

    private func keep() {
        let text = note.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !text.isEmpty, !busy, journalState != .loading else { return }
        busy = true
        Task {
            problem = await store.noteMission(text, in: bot)
            if problem == nil {
                note = ""
                await readJournal()
            }
            busy = false
        }
    }
}
