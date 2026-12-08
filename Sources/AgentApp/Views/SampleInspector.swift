import SwiftUI

struct SampleInspector: View {
    let bot: Bot
    let profile: SampleBotProfile
    let tab: AgentInfoTab

    var body: some View {
        BotStoreAware(bot: bot) { relay in
            SampleInspectorBody(store: relay.store, bot: bot, profile: profile, tab: tab)
        }
    }
}

private struct SampleInspectorBody: View {
    let store: AppStore
    let bot: Bot
    let profile: SampleBotProfile
    let tab: AgentInfoTab

    @ViewBuilder var body: some View {
        switch tab {
        case .overview:
            BotInstructions(text: bot.persona == Bot.defaultPersona ? profile.instructions : bot.outboundPersona, collapsedLines: 6)
            Divider()
            VStack(alignment: .leading, spacing: 6) {
                HStack {
                    Text("Context & spend").accessibilityAddTraits(.isHeader)
                    Spacer()
                    Text("\(profile.contextPercent(in: bot))% ctx").monospacedDigit()
                }.font(.caption.weight(.semibold))
                ContextUsageMeter(percent: profile.contextPercent(in: bot))
                HStack {
                    Text(verbatim: profile.spend)
                    Spacer()
                    Text("Sample usage")
                }.font(.caption)
            }.foregroundStyle(.secondary)
            Divider()
            tags("Projects", profile.projects)
        case .model:
            if let model = bot.sampleModelLabel {
                Picker("Model for " + bot.name, selection: Binding(get: { model }, set: { store.selectSampleModel($0, for: bot) })) {
                    ForEach(profile.models, id: \.self) { Text(verbatim: $0).tag($0) }
                }.pickerStyle(.radioGroup)
            }
        case .approvals:
            tags("Control level", [profile.controlLevel, "Reviewer: " + profile.reviewer])
            Divider()
            rows("Scoped rules", profile.rules + (bot.sampleDecision == .allowInProject ? [SampleReview.projectRule] : []))
            if let review = bot.pendingSampleReview {
                Divider()
                SampleReviewCard(bot: bot, review: review)
            }
        case .todos:
            VStack(alignment: .leading, spacing: 6) {
                heading("Routines & triggers")
                Text(verbatim: profile.routine)
                Text(verbatim: profile.schedule).font(.caption).foregroundStyle(.secondary)
            }
            Divider()
            tags("Shared skills", profile.skills)
        default: EmptyView()
        }
    }

    private func heading(_ title: String) -> some View {
        Text(verbatim: title).font(.caption.weight(.semibold)).foregroundStyle(.secondary)
            .accessibilityAddTraits(.isHeader)
    }

    private func tags(_ title: String, _ items: [String]) -> some View {
        VStack(alignment: .leading, spacing: 6) {
            heading(title)
            LibraryFlow(spacing: 5) {
                ForEach(items, id: \.self) { InspectorTag(text: $0) }
            }
        }
    }

    private func rows(_ title: String, _ items: [String]) -> some View {
        VStack(alignment: .leading, spacing: 7) {
            heading(title)
            ForEach(items, id: \.self) { Text(verbatim: $0).font(.callout) }
        }.frame(maxWidth: .infinity, alignment: .leading)
    }
}

struct SampleModelPicker: View {
    let bot: Bot
    let profile: SampleBotProfile
    let selection: String

    var body: some View {
        BotStoreAware(bot: bot) { relay in
            SampleModelPickerBody(store: relay.store, bot: bot, profile: profile, selection: selection)
        }
    }
}

private struct SampleModelPickerBody: View {
    let store: AppStore
    let bot: Bot
    let profile: SampleBotProfile
    let selection: String

    var body: some View {
        HStack(spacing: 6) {
            Text("\(profile.contextPercent(in: bot))% ctx").font(.caption.monospacedDigit()).foregroundStyle(.secondary)
            Menu {
                Picker("Sample model", selection: Binding(get: { selection }, set: { model in
                    store.selectSampleModel(model, for: bot)
                })) {
                    ForEach(profile.models, id: \.self) { Text(verbatim: $0).tag($0) }
                }.pickerStyle(.inline)
            } label: {
                Text(verbatim: selection).font(.caption)
            }
            .controlSize(.small)
            .accessibilityLabel("Choose sample model for " + bot.name)
            .accessibilityValue(selection)
            .accessibilityIdentifier("chat.sample.model")
            .help("Choose sample model for " + bot.name)
        }.fixedSize()
    }
}

struct SampleReviewCard: View {
    let bot: Bot
    let review: SampleReview
    var openChat: (() -> Void)? = nil

    var body: some View {
        BotStoreAware(bot: bot) { relay in
            SampleReviewCardBody(store: relay.store, bot: bot, review: review, openChat: openChat)
        }
    }
}

private struct SampleReviewCardBody: View {
    let store: AppStore
    let bot: Bot
    let review: SampleReview
    var openChat: (() -> Void)?

    var body: some View {
        VStack(alignment: .leading, spacing: 7) {
            if let openChat {
                Button(action: openChat) {
                    HStack {
                        BotAvatar(bot: bot, size: 20)
                        Text(verbatim: bot.name).font(.headline)
                        Spacer()
                        Text(review == .testCommand ? "Scoped permission · Reviewed by Scout" : "New bot proposal · Sensitive role")
                            .font(.caption).foregroundStyle(.secondary)
                        Image(systemName: "chevron.right").font(.caption).foregroundStyle(.secondary)
                    }.contentShape(Rectangle())
                }.buttonStyle(.plain).accessibilityLabel("Open " + bot.name + " chat")
            }
            Group {
                switch review {
                case .testCommand: Text("Run `swift test --filter ImporterTests` in `/srv/shop`")
                case .paymentsBot: Text("Create `Payments` to prepare supplier invoices")
                }
            }.font(.callout.weight(.semibold)).accessibilityLabel(review.title)
            Text(verbatim: review.detail).font(.caption).foregroundStyle(.secondary)
            if let decision = bot.sampleDecision {
                Label(decision.receipt, systemImage: "checkmark.circle.fill")
                    .font(.callout.weight(.medium)).foregroundStyle(.green)
            } else {
                LibraryFlow(spacing: 6) {
                    ForEach(openChat == nil ? review.choices : Array(review.choices.reversed()), id: \.self) { decision in
                        let button = Button(decision.title) { store.resolveSampleReview(decision, for: bot) }.controlSize(.small)
                        if openChat != nil && decision == review.choices.first {
                            button.buttonStyle(.borderedProminent)
                        } else {
                            button
                        }
                    }
                }
            }
        }.frame(maxWidth: .infinity, alignment: .leading)
    }
}

struct SampleChatDecisionCard: View {
    let bot: Bot
    let review: SampleReview

    var body: some View {
        BotStoreAware(bot: bot) { relay in
            SampleChatDecisionCardBody(store: relay.store, bot: bot, review: review)
        }
    }
}

private struct SampleChatDecisionCardBody: View {
    let store: AppStore
    let bot: Bot
    let review: SampleReview

    var body: some View {
        ViewThatFits(in: .horizontal) {
            HStack(spacing: 12) { summary; Spacer(minLength: 8); actions }
            VStack(alignment: .leading, spacing: 8) { summary; actions }
        }.reviewCard(inInbox: true, tint: bot.colours)
            .accessibilityElement(children: .contain).accessibilityIdentifier("chat.sampleReview")
    }

    private var summary: some View {
        VStack(alignment: .leading, spacing: 3) {
            Text(review == .testCommand ? "Permission request · Run command" : "Jarvis proposes Payments")
                .font(.callout.weight(.semibold))
            Text(review == .testCommand ? "swift test --filter ImporterTests · /srv/shop" : "Prepares supplier invoices · Approval required for every action")
                .font(.caption).foregroundStyle(.secondary).fixedSize(horizontal: false, vertical: true)
        }
    }

    @ViewBuilder private var actions: some View {
        if let decision = bot.sampleDecision {
            Label(decision.receipt, systemImage: "checkmark.circle.fill")
                .font(.caption.weight(.medium)).foregroundStyle(.green)
        } else {
            LibraryFlow(spacing: 5) {
                ForEach(Array(review.choices.reversed()), id: \.self) { choice in
                    let button = Button(choice.title) { store.resolveSampleReview(choice, for: bot) }.controlSize(.small)
                    if choice == review.choices.first { button.buttonStyle(.borderedProminent) } else { button }
                }
            }
        }
    }
}
