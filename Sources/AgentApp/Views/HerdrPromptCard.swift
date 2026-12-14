import SwiftUI

/// Above the message box of a bot whose agent waits at a question in its terminal: who waits and since when, what
/// its terminal shows, and one button that opens that terminal (`AppStore+HerdrPrompt.swift`). The reply's own line
/// ("Codex is waiting for you in its terminal") only said that it waits; this says for what, and gets the person
/// there. The card goes when the agent moves again. A sign-in runs on the server where it can (`AISignInSheet`), and
/// the message that waited is sent once it is done; an older server shows the agent's own terminal instead.
struct HerdrPromptCard: View {
    let bot: Bot
    var group: GroupChat? = nil
    var refreshesPrompt = true

    var body: some View {
        BotStoreAware(bot: bot) { relay in
            HerdrPromptCardBody(relay: relay, bot: bot, group: group, refreshesPrompt: refreshesPrompt)
        }
    }
}

private struct HerdrPromptCardBody: View {
    @ObservedObject var relay: StoreRelay
    private var store: AppStore { relay.store }
    let bot: Bot
    var group: GroupChat? = nil
    let refreshesPrompt: Bool
    @State private var terminal = false
    @State private var signIn: HerdrClient.SignInStart?
    @State private var starting = false
    @State private var cursor = ChatChoiceCursor()
    @Environment(\.chatChoiceKeys) private var keys
    @Environment(\.accessibilityReduceMotion) private var reduceMotion

    var body: some View {
        let prompt = store.herdrPrompt(for: bot, in: group)
        Group {
            if let prompt {
                card(prompt)
                    .transition(.opacity.combined(with: .move(edge: .bottom)))
                    // Follow a second question while the card is on screen.
                    .task(id: prompt.since) {
                        guard refreshesPrompt, store.launchWorkEnabled else { return }
                        while !Task.isCancelled {
                            await store.refreshHerdrPrompt(for: bot, in: group)
                            do { try await Task.sleep(for: .seconds(4)) } catch { return }
                        }
                    }
            }
        }
        .animation(reduceMotion ? nil : .easeOut(duration: 0.2), value: prompt != nil)
    }

    private func open(_ prompt: HerdrPrompt) {
        cursor.index = nil
        UIClickDiagnostics.shared.recordUIAction(
            action: "prompt_card_action",
            source: "herdr_prompt_card",
            botID: bot.id,
            botName: bot.name,
            target: prompt.needsSignIn ? "sign_in" : "terminal"
        )
        guard prompt.needsSignIn else { terminal = true; return }
        starting = true
        Task {
            defer { starting = false }
            if let start = await store.serverSignIn(for: bot) { signIn = start } else { terminal = true }
        }
    }

    private func card(_ prompt: HerdrPrompt) -> some View {
        return VStack(alignment: .leading, spacing: 10) {
            HStack(alignment: .center, spacing: 10) {
                Image(systemName: "hand.raised.fill").font(.system(size: 15, weight: .semibold)).foregroundStyle(AppColor.caution)
                    .frame(width: 30, height: 30).background(Circle().fill(AppColor.caution.opacity(0.16))).accessibilityHidden(true)
                VStack(alignment: .leading, spacing: 1) {
                    Text(group == nil ? prompt.title : "\(bot.name) · \(prompt.title)").font(.callout.weight(.semibold)).fixedSize(horizontal: false, vertical: true)
                    HStack(spacing: 4) {
                        Text(prompt.detailText)
                        Text("Since") + Text(" ") + Text(prompt.since, style: .time) + Text(".")
                    }.font(.caption).foregroundStyle(.secondary).fixedSize(horizontal: false, vertical: true)
                }
                Spacer(minLength: 8)
                if let agent = prompt.agent {
                    Button { open(prompt) } label: {
                        HStack(spacing: 5) {
                            if keys != nil, !starting { ChatChoiceKeycap(index: 0, highlighted: cursor.index == 0) }
                            Text(prompt.actionTitle)
                        }
                    }
                    .chatChoiceKeys(keys, count: starting || terminal || signIn != nil ? 0 : 1) { key in
                        switch key {
                        case .option: open(prompt)
                        case .toggleHighlighted: return false
                        case .move(let step): cursor.move(step, count: 1)
                        case .submit:
                            guard cursor.index != nil else { return false }
                            open(prompt)
                        case .clear: return cursor.clear()
                        }
                        return true
                    }
                        .buttonStyle(.appleProminent).accessibilityIdentifier("chat.prompt.answer").disabled(starting)
                        .sheet(isPresented: $terminal) {
                            HerdrTerminalSheet(bot: bot, agent: agent, group: group)
                        }
                        .sheet(item: $signIn) { start in
                            AISignInSheet(server: store.herdrServer(for: bot), start: start) {
                                Task { await store.resumeAfterSignIn(for: bot, in: group, agent: agent) }
                            }
                        }
                }
            }
            if let origin = prompt.origin { Text(origin).font(.caption).textSelection(.enabled) }
            if let review = prompt.reviewDescription { Text(review).font(.caption) }
            if !prompt.question.isEmpty {
                ScrollView(.vertical) {
                    Text(prompt.question).font(.system(size: 11.5, design: .monospaced)).foregroundStyle(.primary).textSelection(.enabled)
                        .fixedSize(horizontal: false, vertical: true).frame(maxWidth: .infinity, alignment: .leading).padding(10)
                }
                .frame(maxHeight: 190).fixedSize(horizontal: false, vertical: true)
                .background(Color.primary.opacity(0.06), in: RoundedRectangle(cornerRadius: 8, style: .continuous))
                .accessibilityLabel("What its terminal shows: \(prompt.question)")
            } else if prompt.agent != nil && !prompt.needsSignIn {
                Text(HerdrPrompt.unread).font(.caption).foregroundStyle(.secondary)
            }
        }
        .chatCard(tint: bot.colours)
        .accessibilityElement(children: .contain).accessibilityLabel(prompt.title)
    }
}
