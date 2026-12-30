import SwiftUI

/// The star that identifies a Herdr server's main bot on its avatar and in settings.
/// `label` says whose main bot it is ("Main bot of This Mac"), as the tooltip and for VoiceOver.
struct HerdrMainBotStar: View {
    let label: String; var size: CGFloat = 10
    var body: some View {
        Image(systemName: "star.fill").font(.system(size: size, weight: .semibold)).foregroundStyle(.tint)
            .help(label).accessibilityLabel(label)
    }
}

/// Above the composer of a server's main bot. First the bots it created on its own decision, each with Remove and
/// Keep, so nothing it adds goes unseen. Then each bot its replies ask the person about, with Create and Dismiss:
/// nothing of those is created until Create is pressed, and a name already on the server can only be dismissed.
struct HerdrBotRequestCard: View {
    let manager: Bot
    var showsCreatedBots = true
    var inInbox = false
    var proposals: [HerdrCreationProposal]? = nil

    var body: some View {
        BotStoreAware(bot: manager) { relay in
            HerdrBotRequestCardBody(relay: relay, manager: manager, showsCreatedBots: showsCreatedBots, inInbox: inInbox, proposals: proposals)
        }
    }
}

private struct HerdrBotRequestCardBody: View {
    @ObservedObject var relay: StoreRelay
    private var store: AppStore { relay.store }
    let manager: Bot
    let showsCreatedBots: Bool
    let inInbox: Bool
    let proposals: [HerdrCreationProposal]?
    @State private var creating: Set<String> = []
    private enum ReviewAvailability {
        case checking
        case loaded(HerdrServer, [HerdrReviewedRuntime])
        case blocked(HerdrServer, String)
    }

    private struct Lookup: Equatable { let server: HerdrServer?; let retry: Int }

    @State private var review: ReviewAvailability = .checking
    @State private var retry = 0

    @Environment(\.accessibilityReduceMotion) private var reduceMotion

    var body: some View {
        let pending = proposals ?? store.pendingHerdrBots(for: manager)
        let unasked = showsCreatedBots ? store.herdrUnaskedBots(of: manager) : []
        let server = pending.contains { $0.request.reviewReason != nil && !$0.taken } ? store.herdrServer(for: manager) : nil
        // A card that arrives or leaves does so gently, so the message box does not jump.
        Group { card(pending, unasked) }.animation(reduceMotion ? nil : .easeOut(duration: 0.2), value: pending.count + unasked.count)
            .task(id: Lookup(server: server, retry: retry)) { await loadReview(on: server) }
    }

    @ViewBuilder private func card(_ pending: [AppStore.PendingHerdrBot], _ unasked: [Bot]) -> some View {
        if !pending.isEmpty || !unasked.isEmpty {
            VStack(alignment: .leading, spacing: 8) {
                if !unasked.isEmpty {
                    Text("\(manager.name) created \(unasked.count == 1 ? "a bot" : "\(unasked.count) bots") for you").font(.caption.weight(.semibold)).foregroundStyle(manager.tintInk)
                    ForEach(unasked) { bot in
                        HStack(alignment: .top, spacing: 10) {
                            BotAvatar(bot: bot, size: 30)
                            VStack(alignment: .leading, spacing: 2) {
                                Text(bot.name).font(.callout.weight(.medium))
                                if bot.documentReadOnly { Text("Read-only documents").font(.caption) }
                                if let cap = bot.sessionCapCents { Text(HerdrBotRequest.capLabel(cap)).font(.caption) }
                                FoldedWords(text: bot.persona == Bot.defaultPersona ? "No special instructions." : bot.persona, name: "instructions")
                            }
                            Spacer()
                            Button("Remove", role: .destructive) { store.removeHerdrBot(bot, createdBy: manager) }
                                .buttonStyle(.appleDestructive).controlSize(.small)
                                .help("Deletes \(bot.name) and its chat, and ends its agent")
                            Button("Keep") { store.keepHerdrBot(bot) }
                                .buttonStyle(.appleSecondary).controlSize(.small)
                        }
                    }
                }
                if !pending.isEmpty {
                    Text("\(manager.name) suggests \(pending.count == 1 ? "a new bot" : "\(pending.count) new bots")").font(.caption.weight(.semibold)).foregroundStyle(manager.tintInk)
                    ForEach(pending) { item in
                        let runtime = selectedRuntime(for: item)
                        let sensitive = item.request.reviewReason != nil
                        HStack(alignment: .top, spacing: 10) {
                            // The requested look when the app can draw it; otherwise the new bot gets its own, like any new bot.
                            if let shape = item.request.shape, AvatarShape.isValid(shape), let colour = item.request.colour.flatMap(AvatarColour.init(rawValue:)) {
                                AvatarMarkView(shape: shape, colour: colour, size: 30, mode: .still, seed: item.id)
                            } else {
                                Image(systemName: "person.crop.circle.badge.plus").font(.title2).foregroundStyle(.secondary).frame(width: 30, height: 30)
                            }
                            VStack(alignment: .leading, spacing: 2) {
                                HStack(spacing: 6) {
                                    Text(item.request.name).font(.callout.weight(.medium))
                                    if let runtime {
                                        Text([runtime.label, runtime.model ?? "Recommended model"].joined(separator: " · ")).font(.caption).foregroundStyle(.secondary)
                                    } else if !sensitive {
                                        Text([item.request.runtime, item.request.model ?? "Recommended model"].compactMap { $0 }.joined(separator: " · ")).font(.caption).foregroundStyle(.secondary)
                                    }
                                    if let asker = item.askerID.flatMap({ id in store.bots.first { $0.id == id }?.name }) { Text("asked for by \(asker)").font(.caption).foregroundStyle(.secondary) }
                                }
                                if item.request.documentReadOnly == true { Text("Read-only documents").font(.caption) }
                                if let cap = item.request.sessionCapCents { Text(HerdrBotRequest.capLabel(cap)).font(.caption) }
                                if let reason = item.request.reviewReason {
                                    Label("Sensitive role", systemImage: "hand.raised").font(.caption.weight(.semibold)).foregroundStyle(AppColor.caution)
                                    Text(verbatim: reason).font(.callout).fixedSize(horizontal: false, vertical: true)
                                    if !item.taken {
                                        Text(runtime == nil ? blocker(for: item) : "Each tool call requires your approval.")
                                            .font(.caption).foregroundStyle(.secondary).fixedSize(horizontal: false, vertical: true)
                                    }
                                }
                                if item.taken { Text("You already have a bot with this name. Ask \(manager.name) for another name.").font(.caption).foregroundStyle(AppColor.caution).fixedSize(horizontal: false, vertical: true) }
                                else { FoldedWords(text: item.request.instructions.isEmpty ? "No special instructions." : item.request.instructions, name: "instructions") }
                                if !item.taken, let brief = item.request.initialBrief { FoldedWords(text: "First task: " + brief, name: "first task") }
                            }
                            Spacer()
                            if creating.contains(item.id) { ProgressView().controlSize(.small) }
                            else {
                                Button("Dismiss") { store.refuseHerdrBot(item, manager: manager) }
                                    .buttonStyle(.appleSecondary).controlSize(.small)
                                    .accessibilityLabel(inInbox ? "Dismiss proposal for " + item.request.name : "Dismiss")
                                if !item.taken {
                                    Button(runtime.map { "Create with " + $0.label } ?? "Create") { create(item, runtime: runtime) }
                                        .buttonStyle(.appleProminent).controlSize(.small)
                                        .disabled(item.request.sessionCapCents == 0 || (sensitive && runtime == nil))
                                        .accessibilityLabel("Create " + item.request.name + (runtime.map { " with " + $0.label } ?? ""))
                                    if sensitive, runtime == nil, item.request.documentReadOnly != true, item.request.sessionCapCents == nil {
                                        if case .checking = review { ProgressView().controlSize(.small) }
                                        else { Button("Check again") { review = .checking; retry += 1 }.buttonStyle(.appleSecondary).controlSize(.small) }
                                    }
                                }
                            }
                        }
                    }
                }
            }.reviewCard(inInbox: inInbox, tint: manager.colours).transition(.opacity.combined(with: .move(edge: .bottom)))
        }
    }

    private func selectedRuntime(for item: AppStore.PendingHerdrBot) -> HerdrReviewedRuntime? {
        guard case .loaded(let server, let offers) = review, server == store.herdrServer(for: manager) else { return nil }
        return store.reviewedRuntime(for: item.request, manager: manager, in: offers)
    }

    private func blocker(for item: AppStore.PendingHerdrBot) -> String {
        if item.request.documentReadOnly == true || item.request.sessionCapCents != nil {
            return "This workspace cannot confirm per-tool approval together with the other restrictions in this proposal."
        }
        let current = store.herdrServer(for: manager)
        switch review {
        case .loaded(let server, _) where server == current:
            return "No enabled runtime on \(server.name) can enforce per-tool approval for this proposal."
        case .blocked(let server, let message) where server == current:
            return message
        default:
            return "Checking per-tool approval on \(current.name)…"
        }
    }

    private func loadReview(on server: HerdrServer?) async {
        review = .checking
        guard let server else { return }
        do {
            let offers = try await store.reviewedRuntimes(on: server)
            if !Task.isCancelled { review = .loaded(server, offers) }
        } catch {
            if !Task.isCancelled {
                review = .blocked(server, "Couldn’t verify per-tool approval on \(server.name). \(error.localizedDescription)")
                UIClickDiagnostics.shared.recordUIError(
                    domain: "bot_proposal_review",
                    error: error.localizedDescription,
                    action: "load_review",
                    botID: manager.id,
                    botName: manager.name,
                    userVisible: true
                )
            }
        }
    }

    private func create(_ item: AppStore.PendingHerdrBot, runtime: HerdrReviewedRuntime?) {
        guard creating.insert(item.id).inserted else {
            UIClickDiagnostics.shared.recordActionDropped(
                action: "create_proposed_bot",
                source: "bot_request_card",
                reason: "already_creating",
                botID: manager.id,
                botName: manager.name
            )
            return
        }
        UIClickDiagnostics.shared.recordUIAction(
            action: "create_proposed_bot",
            source: "bot_request_card",
            botID: manager.id,
            botName: manager.name
        )
        Task {
            let bot = await store.acceptHerdrBot(item, manager: manager, reviewedRuntime: runtime)
            if bot == nil {
                UIClickDiagnostics.shared.recordUIError(
                    domain: "bot_proposal",
                    error: "acceptHerdrBot returned nil",
                    action: "create_proposed_bot",
                    botID: manager.id,
                    botName: manager.name,
                    userVisible: runtime != nil
                )
            }
            if bot == nil, let runtime {
                review = .blocked(runtime.server, "Creation paused. The workspace could not confirm the reviewed launch. Check availability again.")
            }
            creating.remove(item.id)
        }
    }
}
