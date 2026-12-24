import SwiftUI

struct ChatModelButton: View {
    let store: AppStore
    let bot: Bot
    @Binding var failure: String?

    private var reading: HerdrAgentReading? { store.herdrPolling.botBox(for: bot.id).reading }

    var body: some View {
        Menu(reading?.headerModel ?? "Model") {
            ChatModelChoicesContent(store: store, bot: bot, failure: $failure, source: "chat_model_button")
        }
        .disabled(store.checkingHerdrModelChoices.contains(bot.id))
        .accessibilityIdentifier("chat.bot.model.choices")
    }
}

/// Shared dynamic model switcher menu items used by both the header actions menu and the composer bottom bar.
/// All templates and models come dynamically from the server's catalog (`HerdrAgentReading`); no model names are hardcoded.
struct ChatModelChoicesContent: View {
    let store: AppStore
    let bot: Bot
    @Binding var failure: String?
    var source: String = "chat_model_button"
    var settingsAccessibilityID: String? = "chat.bot.model"

    private var reading: HerdrAgentReading? { store.herdrPolling.botBox(for: bot.id).reading }
    private var templates: [HerdrClient.Template] {
        guard let reading, reading.catalogServer == store.herdrServer(for: bot) else { return [] }
        return reading.templates.filter { bot.canSwitch(to: $0) }
    }

    var body: some View {
        let labels = HerdrProgramName.labels(for: templates)
        ForEach(templates, id: \.name) { template in
            let title = labels[template.name] ?? template.pickerLabel
            if template.takesModel {
                Menu(title) {
                    modelChoice("Recommended", template: template, model: HerdrModelChoice.recommended)
                    let rawModels = template.name == reading?.runtime?.name ? reading?.offeredModels ?? [] : template.models ?? []
                    let models = HerdrAgentReading.normalizedModels(rawModels, program: template.modelAgent ?? template.programName)
                    ForEach(models, id: \.id) { model in
                        modelChoice(HerdrAgentReading.name(model), template: template, model: model.id)
                    }
                }
            } else {
                modelChoice(title, template: template, model: HerdrModelChoice.recommended)
            }
        }
        if let reading, reading.catalogServer == store.herdrServer(for: bot),
           let model = reading.model {
            let effortOptions = HerdrEffortOptions(models: [model])
            if effortOptions.isAvailable {
                let box = store.herdrPolling.botBox(for: bot.id)
                Menu(L10n.tr("Effort for new sessions")) {
                    effortChoice(effortOptions.defaultChoiceLabel(), value: nil, box: box)
                    ForEach(effortOptions.levels, id: \.self) { level in
                        effortChoice(level, value: level, box: box)
                    }
                }.disabled(box.savingCodexEffort)
            }
        }
        Divider()
        if let settingsAccessibilityID {
            Button("Model settings…") { store.openInfoTab(.model) }
                .accessibilityIdentifier(settingsAccessibilityID)
        } else {
            Button("Model settings…") { store.openInfoTab(.model) }
        }
    }

    private func effortChoice(_ title: String, value: String?, box: HerdrPollingState.BotBox) -> some View {
        let server = store.herdrServer(for: bot)
        return Button {
            Task {
                do { try await store.saveCodexEffort(value, for: bot, on: server) }
                catch { failure = error.localizedDescription }
            }
        } label: {
            if box.selectsCodexEffort(value, on: server) {
                Label(title, systemImage: "checkmark")
            } else { Text(title) }
        }
    }

    private func modelChoice(_ title: String, template: HerdrClient.Template, model: String) -> some View {
        let selected = reading?.runtime?.name == template.name && (template.takesModel ? store.herdrModel(for: bot) == model : true)
        return Button { choose(template, model: model) } label: {
            if selected { Label(title, systemImage: "checkmark") } else { Text(title) }
        }
    }

    private func choose(_ template: HerdrClient.Template, model: String) {
        guard store.checkingHerdrModelChoices.insert(bot.id).inserted else {
            UIClickDiagnostics.shared.recordActionDropped(
                action: "choose_model",
                source: source,
                reason: "check_in_flight",
                botID: bot.id,
                botName: bot.name
            )
            return
        }
        UIClickDiagnostics.shared.recordUIAction(
            action: "choose_model",
            source: source,
            botID: bot.id,
            botName: bot.name,
            target: "\(template.name):\(model)"
        )
        let server = store.herdrServer(for: bot)
        let previousTemplate = store.herdrTemplate(for: bot), previousModel = store.herdrModel(for: bot)
        Task {
            defer { store.checkingHerdrModelChoices.remove(bot.id) }
            do {
                let catalog = try await store.herdrTemplates(on: server)
                guard let available = catalog.first(where: { $0.name == template.name }), bot.canSwitch(to: available) else {
                    failure = "This AI is no longer available for this bot."
                    UIClickDiagnostics.shared.recordUIError(
                        domain: "model_switch",
                        error: failure ?? "",
                        action: "choose_model",
                        botID: bot.id,
                        botName: bot.name,
                        userVisible: true
                    )
                    await store.refreshHerdrAgentReading(for: bot)
                    return
                }
                if model != HerdrModelChoice.recommended {
                    let offered = try await store.herdrClient(for: server).models(for: available)
                    guard offered.contains(where: { $0.id == model }) else {
                        failure = "This AI no longer offers that model."
                        UIClickDiagnostics.shared.recordUIError(
                            domain: "model_switch",
                            error: failure ?? "",
                            action: "choose_model",
                            botID: bot.id,
                            botName: bot.name,
                            userVisible: true
                        )
                        await store.refreshHerdrAgentReading(for: bot)
                        return
                    }
                }
                guard store.bots.contains(where: { $0 === bot }), !bot.isReadOnlyArchive,
                      store.herdrServer(for: bot) == server, bot.canSwitch(to: available),
                      previousTemplate == store.herdrTemplate(for: bot), previousModel == store.herdrModel(for: bot) else {
                    UIClickDiagnostics.shared.recordActionDropped(
                        action: "choose_model",
                        source: source,
                        reason: "bot_or_model_changed_mid_check",
                        botID: bot.id,
                        botName: bot.name
                    )
                    return
                }
                store.setHerdrTemplate(available.name, for: bot)
                store.setHerdrModel(model, for: bot)
                if let refreshed = await store.refreshHerdrAgentReading(for: bot) {
                    let nextOptions = HerdrEffortOptions(models: [refreshed.model].compactMap { $0 })
                    await store.resetUnsupportedEffortIfNeeded(for: bot, on: server, options: nextOptions)
                }
                if store.launchWorkEnabled { await store.herdrChoiceChanged(for: bot); await store.refreshHerdrAgentReading(for: bot) }
            } catch {
                failure = error.localizedDescription
                UIClickDiagnostics.shared.recordUIError(
                    domain: "model_switch",
                    error: error.localizedDescription,
                    action: "choose_model",
                    botID: bot.id,
                    botName: bot.name,
                    userVisible: true
                )
            }
        }
    }
}
