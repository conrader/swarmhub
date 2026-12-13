import SwiftUI

struct ChatModelButton: View {
    let store: AppStore
    let bot: Bot
    @Binding var failure: String?

    private var reading: HerdrAgentReading? { store.herdrPolling.botBox(for: bot.id).reading }
    private var templates: [HerdrClient.Template] {
        guard let reading, reading.catalogServer == store.herdrServer(for: bot) else { return [] }
        return reading.templates.filter { bot.canSwitch(to: $0) }
    }

    var body: some View {
        Menu(reading?.headerModel ?? "Model") { choices }
            .disabled(store.checkingHerdrModelChoices.contains(bot.id))
            .accessibilityIdentifier("chat.bot.model.choices")
    }

    @ViewBuilder private var choices: some View {
        let labels = HerdrProgramName.labels(for: templates)
        ForEach(templates, id: \.name) { template in
            let title = labels[template.name] ?? template.pickerLabel
            if template.takesModel {
                Menu(title) {
                    modelChoice("Recommended", template: template, model: HerdrModelChoice.recommended)
                    let models = template.name == reading?.runtime?.name ? reading?.offeredModels ?? [] : template.models ?? []
                    ForEach(models, id: \.id) { model in
                        modelChoice(HerdrAgentReading.name(model), template: template, model: model.id)
                    }
                }
            } else {
                modelChoice(title, template: template, model: HerdrModelChoice.recommended)
            }
        }
        Divider()
        Button("Model settings…") { store.openInfoTab(.model) }
            .accessibilityIdentifier("chat.bot.model")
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
                source: "chat_model_button",
                reason: "check_in_flight",
                botID: bot.id,
                botName: bot.name
            )
            return
        }
        UIClickDiagnostics.shared.recordUIAction(
            action: "choose_model",
            source: "chat_model_button",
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
                        source: "chat_model_button",
                        reason: "bot_or_model_changed_mid_check",
                        botID: bot.id,
                        botName: bot.name
                    )
                    return
                }
                store.setHerdrTemplate(available.name, for: bot)
                store.setHerdrModel(model, for: bot)
                await store.refreshHerdrAgentReading(for: bot)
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
