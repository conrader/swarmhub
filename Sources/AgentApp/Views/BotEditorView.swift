import SwiftUI

/// An agent's settings: avatar, name, instructions and one notification switch, then everything else
/// folded under Advanced (`BotEditorAdvancedSection`). Saving without opening Advanced keeps every Advanced field as stored.
struct BotEditorView: View {
    @Environment(\.dismiss) private var dismiss; @EnvironmentObject private var store: AppStore; let bot: Bot?
    @State private var fields = BotEditorFields()
    @State private var saving = false
    @State private var receipt: [BotSaveOperation: String] = [:]
    @State private var remaining: [BotSaveOperation] = []
    @State private var programs: [HerdrProgram] = []
    @State private var template = ""
    @State private var model = HerdrModelChoice.recommended
    @State private var effort: String?
    @State private var mission = ""
    @State private var avatarTouched = false
    @State private var newAvatarSeed = UUID().uuidString.lowercased()
    @State private var showAdvanced: Bool
    init(bot: Bot?, startExpanded: Bool = false) { self.bot = bot; _showAdvanced = State(initialValue: startExpanded) }
    @State private var pickingAvatar = false
    @FocusState private var nameFocused: Bool
    private var closeTitle: String { receipt.isEmpty ? SimpleCopy.cancel : "Close" }
    private var seed: String { bot?.avatarSeed ?? newAvatarSeed }

    /// Made the way a contact is: a large avatar with the name typed directly under it, then what the agent should
    /// know, each setting with its heading and sentence. Return saves; Escape closes.
    var body: some View {
        VStack(spacing: 0) {
            ZStack {
                Text(bot == nil ? SimpleCopy.newAgent : SimpleCopy.agentSettings).font(.headline)
                HStack { Spacer(); Button { dismiss() } label: { Image(systemName: "xmark.circle.fill").foregroundStyle(.tertiary).font(.title3) }.buttonStyle(.plain).accessibilityLabel(closeTitle) }
            }.padding(.horizontal, 16).padding(.vertical, 12)
            Divider()
            ScrollView {
                VStack(alignment: .leading, spacing: AppleMetrics.groupSpacing) {
                    Text("Saved with Save").font(.headline).accessibilityAddTraits(.isHeader)
                    identity
                    SettingBlock(title: SimpleCopy.instructions, detail: SimpleCopy.herdrInstructionsCaption) {
                        TextEditor(text: $fields.persona).font(.body).scrollContentBackground(.hidden).padding(8).frame(height: 110)
                            .background(AppColor.raised, in: RoundedRectangle(cornerRadius: 10, style: .continuous)).accessibilityLabel(SimpleCopy.instructions)
                    }
                    if bot == nil, fields.backend == .herdr, store.herdrServers.first.map({ store.missionServers.contains($0.id) }) == true {
                        SettingBlock(title: "Mission", detail: "The lasting direction this bot works on around the clock, also while SwarmHub is closed. You can change it later; so can the bot, and you are told.") {
                            TextEditor(text: $mission).font(.body).scrollContentBackground(.hidden).padding(8).frame(height: 64)
                                .background(AppColor.raised, in: RoundedRectangle(cornerRadius: 10, style: .continuous))
                                .accessibilityLabel("Mission").accessibilityIdentifier("botEditor.mission")
                            if mission.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
                                Text(MissionCopy.prompt).font(.caption).foregroundStyle(.secondary)
                            }
                        }
                    }
                    if bot == nil, !programs.isEmpty {
                        Picker("Agent", selection: $template) {
                            ForEach(programs) { Text($0.name).tag($0.template) }
                        }
                        .onChange(of: template) { _, nextTemplate in
                            model = HerdrModelChoice.recommended
                            let nextProgram = programs.first(where: { $0.template == nextTemplate })
                            let nextOptions = nextProgram.map { program in
                                let normalized = HerdrAgentReading.normalizedModels(program.models, program: program.modelAgent ?? program.name)
                                let selected = HerdrEffortOptions.selected(program: program.modelAgent ?? program.name, model: HerdrModelChoice.recommended, offered: normalized)
                                return HerdrEffortOptions(models: [selected].compactMap { $0 })
                            } ?? HerdrEffortOptions(models: [])
                            effort = nextOptions.resolvedEffort(effort)
                        }
                        .onChange(of: model) { _, nextModel in
                            let currentProgram = programs.first(where: { $0.template == template })
                            let nextOptions = currentProgram.map { program in
                                let normalized = HerdrAgentReading.normalizedModels(program.models, program: program.modelAgent ?? program.name)
                                let selected = HerdrEffortOptions.selected(program: program.modelAgent ?? program.name, model: nextModel, offered: normalized)
                                return HerdrEffortOptions(models: [selected].compactMap { $0 })
                            } ?? HerdrEffortOptions(models: [])
                            effort = nextOptions.resolvedEffort(effort)
                        }
                        HerdrProgramNote(note: programs.first(where: { $0.template == template })?.note)
                        if let program = programs.first(where: { $0.template == template }), program.takesModel {
                            SettingBlock(title: "Model") {
                                HerdrModelPicker(model: $model, program: program.modelAgent ?? program.name, models: program.models)
                                let normalized = HerdrAgentReading.normalizedModels(program.models, program: program.modelAgent ?? program.name)
                                let selected = HerdrEffortOptions.selected(program: program.modelAgent ?? program.name, model: model, offered: normalized)
                                let effortOptions = HerdrEffortOptions(models: [selected].compactMap { $0 })
                                if effortOptions.isAvailable {
                                    HerdrEffortPicker(options: effortOptions, effort: $effort)
                                }
                            }
                        }
                    }
                    SettingSwitch(title: SimpleCopy.notifyAgent, symbol: "bell.badge.fill", colour: AppColor.clay, isOn: $fields.notifications)
                    QuietFold(title: SimpleCopy.editorAdvanced, isOpen: $showAdvanced) { BotEditorAdvancedSection(bot: bot, fields: $fields) }
                    if !showAdvanced { Text(SimpleCopy.herdrEditorAdvancedCaption).font(.caption).foregroundStyle(.secondary).padding(.top, -18).padding(.leading, 16) }
                }.disabled(saving || !receipt.isEmpty).padding(.horizontal, 32).padding(.vertical, 24)
            }
            Divider()
            if !receipt.isEmpty {
                VStack(alignment: .leading, spacing: 4) {
                    ForEach(BotSaveOperation.allCases, id: \.self) { operation in
                        if let status = receipt[operation] { Text(operation.rawValue + " · " + status) }
                    }
                }.font(.callout).padding(.horizontal)
            }
            HStack {
                Spacer()
                Button(closeTitle) { dismiss() }.keyboardShortcut(.cancelAction)
                Button(remaining.isEmpty ? SimpleCopy.save : "Retry failed changes") { save() }.buttonStyle(.appleProminent).keyboardShortcut(.defaultAction).disabled(fields.name.trimmingCharacters(in: .whitespaces).isEmpty)
            }.controlSize(.large).padding(16)
        }.disabled(saving).interactiveDismissDisabled(saving).frame(width: 560, height: 720).background(AppColor.panel).onAppear {
            fields = bot.map { BotEditorFields(bot: $0, store: store) } ?? .newAgent(mark: store.unusedAvatar(seed: newAvatarSeed))
            if bot == nil { nameFocused = true }
        }
        .task {
            guard bot == nil, store.herdrConfigured, let server = store.herdrServers.first,
                  let offer = try? await store.herdrClient(for: server).offer() else { return }
            let preferred = store.herdrMainBot(on: server).flatMap { store.herdrTemplate(for: $0) }
            template = offer.programs.first { $0.template == preferred }?.template ?? offer.programs.first?.template ?? ""
            programs = offer.programs
        }
    }

    /// The avatar as it looks (a click opens the picker), the main bot's star, and the name typed beneath.
    private var identity: some View {
        VStack(spacing: 10) {
            Button { pickingAvatar = true } label: {
                Group {
                    if case .classic(let name) = fields.avatar { AvatarImage(name: name).frame(width: 84, height: 84) }
                    else {
                        let mark = fields.avatar.previewMark(seed: seed)
                        AvatarMarkView(shape: mark.shape, colour: AvatarColour(rawValue: mark.colour) ?? .gray, size: 84, mode: .still, seed: seed)
                    }
                }
                .frame(width: 96, height: 92)
                .overlay(alignment: .bottomTrailing) {
                    Image(systemName: "pencil.circle.fill").font(.system(size: 22)).symbolRenderingMode(.palette).foregroundStyle(.white, Color.secondary)
                        .background(Circle().fill(AppColor.panel).padding(1)).accessibilityHidden(true)
                }
                .contentShape(Rectangle())
            }
            .buttonStyle(.plain).help(SimpleCopy.avatar).accessibilityLabel(SimpleCopy.avatar)
            .popover(isPresented: $pickingAvatar, arrowEdge: .trailing) {
                AvatarPickerView(choice: Binding(get: { fields.avatar }, set: { fields.avatar = $0; avatarTouched = true }), seed: seed).padding(16).frame(width: 440)
            }
            HStack(spacing: 8) {
                TextField(SimpleCopy.name, text: $fields.name, prompt: Text(SimpleCopy.name))
                    .textFieldStyle(.plain).font(.system(size: 24, weight: .bold)).multilineTextAlignment(.center)
                    .padding(.vertical, 6).padding(.horizontal, 14).frame(width: 300)
                    .background(AppColor.raised, in: RoundedRectangle(cornerRadius: 10, style: .continuous))
                    .focused($nameFocused).accessibilityLabel(SimpleCopy.name)
            }
            if let bot, let main = store.herdrMainBotLabel(bot) {
                HStack(spacing: 5) { HerdrMainBotStar(label: main, size: 11); Text(main).font(.subheadline).foregroundStyle(.secondary) }
            }
        }.frame(maxWidth: .infinity)
    }

    private func save() {
        guard !saving else { return }
        guard let bot else {
            let created = store.addBot(name: fields.name, persona: fields.persona, backend: fields.backend, avatarName: nil, avatar: fields.avatar,
                         template: template.isEmpty ? nil : template, model: model, mission: mission, title: fields.title,
                         notificationsEnabled: fields.notifications, main: fields.canManage)
            if let created, created.backend == .herdr, let effort {
                let server = store.herdrServer(for: created)
                saving = true
                Task {
                    do { try await store.saveCodexEffort(effort, for: created, on: server) }
                    catch { store.errorMessage = "The bot was created, but its effort could not be saved. " + error.localizedDescription }
                    saving = false
                    dismiss()
                }
                return
            }
            dismiss()
            return
        }
        let operations = receipt.isEmpty ? fields.operations : remaining
        saving = true
        Task {
            remaining = []
            for operation in operations {
                if remaining.contains(.profile) {
                    remaining.append(operation)
                    receipt[operation] = "Waiting for the local save"
                    continue
                }
                do { receipt[operation] = try await fields.save(operation, bot: bot, store: store, avatarTouched: avatarTouched) }
                catch {
                    remaining.append(operation)
                    receipt[operation] = error.localizedDescription
                }
            }
            saving = false
            if remaining.isEmpty { dismiss() }
        }
    }
}

/// The editor's values, read from a bot and written back in one place, so a Save that never opened Advanced
/// writes every Advanced field exactly as it was read.
struct BotEditorFields {
    var name = "", title = "", details = "", persona = "You are a thoughtful, capable assistant."
    var backend = BackendKind.herdr
    var avatar = AvatarChoice.unpicked
    var notifications = true
    struct Permissions {
        var asksFirst = false, helpers = true, messages = true, initiative = true, sleeping = false
        var projects: [HerdrBotProject] = []
        /// The bot works on the fleet's fallback model when its provider is out of quota; nil on a server without it.
        var fallback: Bool? = nil
    }
    var permissions = Permissions()
    private var original = Permissions()
    private var server: HerdrServer?
    var operations: [BotSaveOperation] {
        var changed: [BotSaveOperation] = [.profile]
        if permissions.projects != original.projects { changed.append(.projects) }
        if permissions.sleeping != original.sleeping { changed.append(.sleep) }
        if permissions.fallback != original.fallback { changed.append(.fallback) }
        return changed
    }

    var canManage = false
    private var originalCanManage = false

    init() {}
    /// A new agent runs on Herdr. `mark` is the avatar it starts with, one no other bot has (`AppStore.unusedAvatar`).
    static func newAgent(mark: AvatarMark) -> BotEditorFields {
        var fields = BotEditorFields()
        fields.avatar = .mark(shape: mark.shape, colour: mark.colour)
        return fields
    }
    @MainActor init(bot: Bot, store: AppStore) {
        name = bot.name; title = Bot.cleanedTitle(bot.title); details = bot.botDescription; persona = bot.persona; backend = bot.backend
        avatar = AvatarChoice(bot: bot); notifications = bot.notificationsEnabled
        canManage = store.createsHerdrBots(bot)
        originalCanManage = canManage
        server = store.herdrServer(for: bot)
        permissions = Permissions(asksFirst: store.herdrAsksFirst(bot), helpers: store.startsHerdrHelpers(bot),
                                  messages: store.herdrTakesMessages(bot), initiative: store.takesInitiative(bot),
                                  sleeping: store.isSleeping(bot), projects: store.herdrProjects(for: bot))
        permissions.fallback = store.usesQuotaFallback(bot)
        original = permissions
    }

    @MainActor func save(_ operation: BotSaveOperation, bot: Bot, store: AppStore, avatarTouched: Bool) async throws -> String {
        guard store.bots.contains(where: { $0 === bot }), server == store.herdrServer(for: bot) else {
            throw BackendError.unavailable("The bot or server changed. Reopen its settings.")
        }
        switch operation {
        case .profile:
            try apply(to: bot, store: store, avatarTouched: avatarTouched)
            return "Saved on this Mac"
        case .sleep:
            guard store.supportsSleep(bot), !store.sleepChanges.contains(bot.id) else {
                throw BackendError.unavailable("Sleep is unavailable or another change is in progress.")
            }
            if store.isSleeping(bot) != permissions.sleeping {
                guard let change = store.startSleepChange(permissions.sleeping, for: bot) else {
                    throw BackendError.unavailable("Couldn’t start the sleep change.")
                }
                try await change.value
            }
            return "Confirmed by server"
        case .fallback:
            guard let enabled = permissions.fallback else { return "Unchanged" }
            try await store.setQuotaFallback(enabled, for: bot)
            return "Confirmed by server"
        case .projects:
            let current = store.herdrProjects(for: bot)
            guard current == original.projects || current == permissions.projects else {
                throw BackendError.unavailable("The grants changed. Reopen settings to review them.")
            }
            store.setHerdrProjects(permissions.projects, for: bot)
            do { return try await store.applyPendingProjects(for: bot) }
            catch { throw BackendError.unavailable(HerdrProjectsCopy.botNotApplied(HerdrProjectsCopy.reason(error))) }
        }
    }

    @MainActor func apply(to bot: Bot, store: AppStore, avatarTouched: Bool) throws {
        guard store.persistenceEnabled else { throw BackendError.unavailable("Local storage is read-only.") }
        let profile = (bot.name, bot.title, bot.botDescription, bot.persona, bot.notificationsEnabled)
        let priorAvatar = (bot.avatarName, bot.avatarMark, bot.avatarMarkMigrated)
        let manages = canManage && bot.backend == .herdr
        let roleChanged = originalCanManage != manages
        let priorRoles = roleChanged ? store.bots.map { ($0, $0.canManageBots) } : []
        bot.name = name; bot.title = title; bot.botDescription = details; bot.persona = persona
        if avatarTouched { avatar.apply(to: bot) }
        bot.notificationsEnabled = notifications
        if roleChanged { store.updateMainRole(of: bot, enabled: manages) }
        do {
            try store.writeStore()
        } catch {
            (bot.name, bot.title, bot.botDescription, bot.persona, bot.notificationsEnabled) = profile
            if avatarTouched { (bot.avatarName, bot.avatarMark, bot.avatarMarkMigrated) = priorAvatar }
            for (other, prior) in priorRoles where other.canManageBots != prior { other.canManageBots = prior }
            throw error
        }
        // Defaults can become effective as soon as they are written. Apply them only after the file commits.
        if originalCanManage && canManage && store.createsHerdrBots(bot), original.asksFirst != permissions.asksFirst {
            store.setHerdrAsksFirst(permissions.asksFirst, for: bot)
        }
        if original.helpers != permissions.helpers { store.setStartsHerdrHelpers(permissions.helpers, for: bot) }
        if original.messages != permissions.messages { store.setHerdrTakesMessages(permissions.messages, for: bot) }
        if original.initiative != permissions.initiative { store.setInitiative(permissions.initiative, for: bot) }
        store.objectWillChange.send()
    }
}

enum BotSaveOperation: String, CaseIterable {
    case profile = "Profile and permissions"
    case projects = "Project grants"
    case sleep = "Sleep setting"
    case fallback = "Quota fallback setting"
}
