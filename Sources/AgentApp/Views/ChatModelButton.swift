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

    var body: some View {
        HStack(spacing: 0) {
            Button {
                if let next { choose(next, model: HerdrModelChoice.recommended) }
                else { store.openInfoTab(.model) }
            } label: {
                caption.padding(.horizontal, 7).padding(.vertical, 3).contentShape(Rectangle())
            }
            .buttonStyle(.plain)
            .accessibilityIdentifier("chat.bot.model")
            .help([reading?.headerModel, next.map { "Switch \(bot.name) to \($0.pickerLabel)" } ?? "Open this bot’s model settings"]
                .compactMap { $0 }.joined(separator: "\n"))
            if !templates.isEmpty {
                Divider().frame(height: 13)
                Menu { choices } label: {
                    Image(systemName: "chevron.down").font(.caption2)
                        .frame(width: 23, height: 22).contentShape(Rectangle())
                }
                .menuStyle(.borderlessButton).menuIndicator(.hidden).fixedSize()
                .accessibilityLabel("Choose model for " + bot.name)
                .accessibilityIdentifier("chat.bot.model.choices")
                .help("Choose an AI or model for " + bot.name)
            }
        }
        .background(AppColor.card, in: RoundedRectangle(cornerRadius: 6))
        .overlay { RoundedRectangle(cornerRadius: 6).strokeBorder(AppColor.separator).allowsHitTesting(false) }
        .disabled(store.checkingHerdrModelChoices.contains(bot.id))
        .alert("Couldn’t switch model", isPresented: Binding(get: { failure != nil }, set: { if !$0 { failure = nil } })) {
            Button("OK") { failure = nil }
        } message: { Text(failure ?? "") }
    }

    private var caption: some View {
        ChatModelUsageCaption(reading: reading, usageEntry: store.usageEntry(for: bot))
    }

    private struct ChatModelUsageCaption: View {
        let reading: HerdrAgentReading?
        @ObservedObject var usageEntry: BotUsageEntry

        var body: some View {
            let usage = usageEntry.usage
            VStack(alignment: .leading, spacing: 2) {
                if let reading, let label = reading.confirmedModelLabel {
                    ViewThatFits(in: .horizontal) {
                        Text(reading.headerModel).fixedSize()
                        Text(label.split(separator: "/").last.map(String.init) ?? label)
                    }
                    .accessibilityElement(children: .ignore)
                    .accessibilityLabel(reading.headerModel)
                } else {
                    Text(reading?.headerModel ?? "Model settings")
                }
                if let target = reading?.pendingTarget {
                    Text("Next direct turn · \(target)")
                } else if let percent = usage?.contextPercent {
                    Text("Context \(percent)%").foregroundStyle(.secondary).monospacedDigit()
                } else if let cost = usage?.estimatedCost {
                    Text("Est. \(cost)").foregroundStyle(.secondary).monospacedDigit()
                }
            }.lineLimit(1).font(.caption)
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
        guard store.checkingHerdrModelChoices.insert(bot.id).inserted else { return }
        let server = store.herdrServer(for: bot)
        let previousTemplate = store.herdrTemplate(for: bot), previousModel = store.herdrModel(for: bot)
        Task {
            defer { store.checkingHerdrModelChoices.remove(bot.id) }
            do {
                let catalog = try await store.herdrTemplates(on: server)
                guard let available = catalog.first(where: { $0.name == template.name }), bot.canSwitch(to: available) else {
                    failure = "This AI is no longer available for this bot."
                    await store.refreshHerdrAgentReading(for: bot)
                    return
                }
                if model != HerdrModelChoice.recommended {
                    let offered = try await store.herdrClient(for: server).models(for: available)
                    guard offered.contains(where: { $0.id == model }) else {
                        failure = "This AI no longer offers that model."
                        await store.refreshHerdrAgentReading(for: bot)
                        return
                    }
                }
                guard store.bots.contains(where: { $0 === bot }), !bot.isReadOnlyArchive,
                      store.herdrServer(for: bot) == server, bot.canSwitch(to: available),
                      previousTemplate == store.herdrTemplate(for: bot), previousModel == store.herdrModel(for: bot) else { return }
                store.setHerdrTemplate(available.name, for: bot)
                store.setHerdrModel(model, for: bot)
                await store.refreshHerdrAgentReading(for: bot)
                if store.launchWorkEnabled { await store.herdrChoiceChanged(for: bot); await store.refreshHerdrAgentReading(for: bot) }
            } catch { failure = error.localizedDescription }
        }
    }
}
