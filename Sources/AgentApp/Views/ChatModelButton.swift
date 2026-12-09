import SwiftUI

struct ChatModelButton: View {
    let bot: Bot
    var body: some View {
        BotStoreAware(bot: bot) { relay in
            ChatModelButtonBody(store: relay.store, bot: bot)
        }
    }
}

private struct ChatModelButtonBody: View {
    let store: AppStore
    let bot: Bot
    @State private var failure: String?

    private var reading: HerdrAgentReading? { store.herdrPolling.botBox(for: bot.id).reading }
    private var templates: [HerdrClient.Template] {
        guard let reading, reading.catalogServer == store.herdrServer(for: bot) else { return [] }
        return reading.templates.filter { bot.canSwitch(to: $0) }
    }

    private var next: HerdrClient.Template? {
        let choices = templates
        guard choices.count > 1 else { return nil }
        let name = store.herdrTemplate(for: bot) ?? reading?.runtime?.name
        guard let index = choices.firstIndex(where: { $0.name == name }) else { return choices.first }
        return choices[(index + 1) % choices.count]
    }

    @State private var primaryHovered = false
    @State private var menuHovered = false

    private var anyHovered: Bool { primaryHovered || menuHovered }

    var body: some View {
        let shape = RoundedRectangle(cornerRadius: 7, style: .continuous)
        let usageEntry = store.usageEntry(for: bot)
        HStack(spacing: 0) {
            Button {
                if let next { choose(next, model: HerdrModelChoice.recommended) }
                else { store.openInfoTab(.model) }
            } label: {
                ChatModelUsageCaption(reading: reading, usageEntry: usageEntry)
                    .padding(.leading, 9)
                    .padding(.trailing, templates.isEmpty ? 9 : 7)
                    .frame(height: 28)
                    .background(primaryHovered ? Color.primary.opacity(0.055) : Color.clear)
                    .contentShape(Rectangle())
            }
            .buttonStyle(.plain)
            .onHover { primaryHovered = $0 }
            .accessibilityIdentifier("chat.bot.model")
            .help(tooltipText(usage: usageEntry.usage))
            if !templates.isEmpty {
                Rectangle()
                    .fill(AppColor.outline.opacity(0.55))
                    .frame(width: 1, height: 14)
                Menu { choices } label: {
                    Image(systemName: "chevron.down")
                        .font(.system(size: 9.5, weight: .semibold))
                        .foregroundStyle(menuHovered ? .primary : .secondary)
                        .frame(width: 24, height: 28)
                        .background(menuHovered ? Color.primary.opacity(0.055) : Color.clear)
                        .contentShape(Rectangle())
                }
                .menuStyle(.borderlessButton).menuIndicator(.hidden).fixedSize()
                .onHover { menuHovered = $0 }
                .accessibilityLabel("Choose model for " + bot.name)
                .accessibilityIdentifier("chat.bot.model.choices")
                .help("Choose an AI or model for " + bot.name)
            }
        }
        .frame(height: 28)
        .background(AppColor.raised, in: shape)
        .clipShape(shape)
        .overlay {
            shape.strokeBorder(anyHovered ? AppColor.outline : AppColor.outline.opacity(0.65), lineWidth: 1)
                .allowsHitTesting(false)
        }
        .chromeProbe("chat_model")
        .disabled(store.checkingHerdrModelChoices.contains(bot.id))
        .alert("Couldn’t switch model", isPresented: Binding(get: { failure != nil }, set: { if !$0 { failure = nil } })) {
            Button("OK") { failure = nil }
        } message: { Text(failure ?? "") }
    }

    private func tooltipText(usage: HerdrClient.SessionUsage?) -> String {
        var lines: [String] = []
        if let model = reading?.headerModel { lines.append(model) }
        if let target = reading?.pendingTarget {
            lines.append("Next direct turn · \(target)")
        } else {
            if let percent = usage?.contextPercent { lines.append("Context \(percent)%") }
            if let cost = usage?.estimatedCost { lines.append("Est. \(cost)") }
        }
        lines.append(next.map { "Switch \(bot.name) to \($0.pickerLabel)" } ?? "Open this bot’s model settings")
        return lines.joined(separator: "\n")
    }

    private struct ChatModelUsageCaption: View {
        let reading: HerdrAgentReading?
        @ObservedObject var usageEntry: BotUsageEntry

        var body: some View {
            let usage = usageEntry.usage
            HStack(spacing: 5) {
                if let reading, let label = reading.confirmedModelLabel {
                    ViewThatFits(in: .horizontal) {
                        Text(reading.headerModel).fixedSize()
                        Text(label.split(separator: "/").last.map(String.init) ?? label).fixedSize()
                    }
                    .accessibilityElement(children: .ignore)
                    .accessibilityLabel(reading.headerModel)
                } else {
                    Text(reading?.headerModel ?? "Model settings")
                }
                if reading?.pendingTarget != nil {
                    Circle()
                        .fill(Color.accentColor)
                        .frame(width: 5, height: 5)
                        .accessibilityHidden(true)
                } else if let percent = usage?.contextPercent {
                    Text("\(percent)%")
                        .font(.system(size: 10.5, weight: .medium).monospacedDigit())
                        .foregroundStyle(.secondary)
                        .fixedSize()
                }
            }
            .font(.system(size: 12.5, weight: .medium))
            .foregroundStyle(.primary)
            .lineLimit(1)
        }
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
