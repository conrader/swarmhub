import SwiftUI

struct BotUsageOverview: View {
    let bot: Bot

    var body: some View {
        BotStoreAware(bot: bot) { relay in
            BotUsageOverviewContent(store: relay.store, bot: bot, usageEntry: relay.store.usageEntry(for: bot))
        }
    }
}

private struct BotUsageOverviewContent: View {
    let store: AppStore
    let bot: Bot
    @ObservedObject var usageEntry: BotUsageEntry

    var body: some View {
        let server = store.herdrServer(for: bot)
        let _ = (store.herdrPolling.botBox(for: bot.id).presenceRevision, store.herdrPolling.rosters.rostersByServer[server.id])
        let presence = store.herdrPresence(for: bot)
        let usage = usageEntry.usage ?? presence?.usage
        VStack(alignment: .leading, spacing: 6) {
            HStack {
                Text("Context & spend").accessibilityAddTraits(.isHeader)
                Spacer()
                if let percent = usage?.contextPercent {
                    Text("\(percent)% ctx").monospacedDigit().help(contextHelp(usage, percent: percent))
                }
            }.font(.caption.weight(.semibold)).foregroundStyle(.secondary)
            if let percent = usage?.contextPercent {
                ContextUsageMeter(percent: percent).help(contextHelp(usage, percent: percent))
            }
            if let presence, !bot.isReadOnlyArchive, store.helperRosters[server.id] != .unavailable {
                let template = presence.session == nil ? store.herdrTemplate(for: bot) : presence.template
                if presence.session == nil || template != nil {
                    RuntimeAccountRow(server: server, template: template)
                        .id([bot.id.uuidString, server.id, server.address, server.sshHost, server.sshUser, template ?? ""])
                }
            }
            if let usage {
                ViewThatFits(in: .horizontal) {
                    HStack { costLabel(usage); Spacer(minLength: 6); totalLabel(usage) }
                    VStack(alignment: .leading, spacing: 3) { costLabel(usage); totalLabel(usage) }
                }.font(.caption.monospacedDigit()).foregroundStyle(.secondary)
            }
            if bot.documentReadOnly { Label("Read-only documents", systemImage: "doc.text.magnifyingglass").font(.caption) }
            if let cap = bot.sessionCapCents { Text(HerdrBotRequest.capLabel(cap)).font(.caption.monospacedDigit()) }
            if let budget = bot.goal?.spendProgress {
                Text(verbatim: budget).font(.caption.monospacedDigit()).foregroundStyle(.secondary)
            }
            if store.helperRosters[server.id] == .unavailable {
                Text(usage == nil ? "Workspace unavailable" : "Last reported before the workspace disconnected")
                    .font(.caption).foregroundStyle(.secondary)
            } else if usage == nil {
                Text(presence == nil ? "Waiting for session usage" :
                    presence?.session == nil ? "No active session" : "Usage has not been reported for this session")
                    .font(.caption).foregroundStyle(.secondary)
            }
            SummarizeBotButton(bot: bot)
        }
        .frame(maxWidth: .infinity, alignment: .leading)
        .accessibilityElement(children: .contain)
        .accessibilityIdentifier("overview.sessionUsage")
    }

    private func contextHelp(_ usage: HerdrClient.SessionUsage?, percent: Int) -> String {
        HoverHelp.contextWindow(percent: percent, used: usage?.contextTokens, window: usage?.windowTokens)
    }

    @ViewBuilder private func costLabel(_ usage: HerdrClient.SessionUsage) -> some View {
        if usage.estimatedCost == nil { cost(usage) } else { cost(usage).help(HoverHelp.estimatedCost) }
    }

    private func totalLabel(_ usage: HerdrClient.SessionUsage) -> some View { total(usage).help(HoverHelp.totalTokens) }

    private func cost(_ usage: HerdrClient.SessionUsage) -> Text {
        if let amount = usage.estimatedCost { return Text("Est. \(amount)") }
        return Text("No priced usage reported")
    }

    private func total(_ usage: HerdrClient.SessionUsage) -> Text {
        Text("\(usage.totalTokens.formatted()) tokens total")
    }
}

@MainActor
final class RuntimeSignInState: ObservableObject {
    @Published var sheet: HerdrClient.SignInStart?
    @Published private(set) var errorMessage: String?

    func begin(start: () async throws -> HerdrClient.SignInStart, announce: (String) -> Void) async {
        errorMessage = nil
        do {
            let result = try await start()
            guard !Task.isCancelled else { return }
            sheet = result
        } catch {
            guard !Task.isCancelled else { return }
            let message = "Sign-in failed. " + error.localizedDescription
            errorMessage = message
            announce(message)
        }
    }
}

struct RuntimeAccountRow: View {
    let server: HerdrServer
    let template: String?

    /// "Sign in…" is for a program that is signed out or whose status cannot be read; an account the server does
    /// not report (Antigravity before the server checks its sign-in file) is not a reason to ask for a sign-in.
    nonisolated static func showsSignIn(state: HerdrClient.RuntimeAccount.State?, hasAccount: Bool, unavailable: Bool, legacyStatus: Bool) -> Bool {
        if hasAccount { return state == .signedOut }
        return unavailable || legacyStatus
    }

    var body: some View {
        StoreAware { relay in
            RuntimeAccountRowBody(store: relay.store, server: server, template: template)
        }
    }
}

private struct RuntimeAccountRowBody: View {
    let store: AppStore
    let server: HerdrServer
    let template: String?
    @State private var account: HerdrClient.RuntimeAccount?
    @State private var unavailable = false
    @StateObject private var signIn = RuntimeSignInState()
    @State private var startRequested = false
    @State private var legacyStatus = false
    @State private var checks = 0

    /// What the account reading is of: a row shown again for another server or AI reads afresh instead of keeping the
    /// last one's state.
    private struct AccountCheck: Hashable { let server: String; let template: String?; let checks: Int }

    var body: some View {
        VStack(alignment: .leading, spacing: 4) {
            HStack(spacing: 6) {
                if let account {
                    if let billing = account.billing { Text(billing); Spacer(minLength: 2) }
                    switch account.state {
                    case .signedIn: Text("CLI signed in")
                    case .signedOut: Text("CLI signed out").foregroundStyle(AppColor.caution)
                    case .unreported: Text("CLI account unreported")
                    }
                } else if unavailable { Text("CLI status unavailable") }
                if RuntimeAccountRow.showsSignIn(state: account?.state, hasAccount: account != nil, unavailable: unavailable, legacyStatus: legacyStatus) {
                    Spacer(minLength: 2)
                    Button("Sign in…") { startRequested = true }.buttonStyle(.link)
                        .disabled(startRequested)
                }
            }
            .foregroundStyle(.secondary)
            if let message = signIn.errorMessage {
                Label(message, systemImage: "exclamationmark.triangle")
                    .foregroundStyle(.primary)
                    .fixedSize(horizontal: false, vertical: true)
                    .accessibilityElement(children: .ignore)
                    .accessibilityLabel(Text(verbatim: message))
                    .accessibilityIdentifier("overview.signInError")
            }
        }
        .font(.caption)
        .contextMenu { Button("Sign in again…") { startRequested = true }.disabled(startRequested) }
        .task(id: startRequested) {
            guard startRequested else { return }
            await signIn.begin {
                try await store.herdrClient(for: server).startSignIn(template: template, localBrowser: server.kind == .local)
            } announce: { message in
                AccessibilityNotification.Announcement(message).post()
            }
            startRequested = false
        }
        .sheet(item: $signIn.sheet) { start in
            AISignInSheet(server: server, start: start) { checks += 1 }
        }
        .task(id: AccountCheck(server: server.id, template: template, checks: checks)) {
            legacyStatus = false
            while !Task.isCancelled {
                do {
                    let next = try await store.herdrClient(for: server).runtimeAccount(template: template)
                    try Task.checkCancellation()
                    account = next
                    unavailable = false
                } catch HerdrClient.Failure.http(404, _) {
                    guard !Task.isCancelled else { return }
                    account = nil
                    unavailable = false
                    legacyStatus = true
                    return
                } catch {
                    guard !Task.isCancelled else { return }
                    account = nil
                    unavailable = true
                }
                do { try await Task.sleep(for: .seconds(60)) } catch { return }
            }
        }
    }
}

struct SummarizeBotButton: View {
    let bot: Bot
    var disabled = false

    var body: some View {
        BotStoreAware(bot: bot) { relay in
            SummarizeBotButtonBody(relay: relay, bot: bot, disabled: disabled)
        }
    }
}

enum ChatSummaryActionState: Equatable {
    case ready, unavailable, busy, preparing

    @MainActor init(available: Bool, busy: Bool, box: HerdrPollingState.BotBox) {
        self.init(available: available, busy: box.chatSummarySessionBlock != nil || busy,
                  preparing: box.chatSummary == .preparing)
    }

    init(available: Bool, busy: Bool, preparing: Bool) {
        if preparing { self = .preparing }
        else if !available { self = .unavailable }
        else if busy { self = .busy }
        else { self = .ready }
    }
}

struct SummarizeBotButtonBody: View {
    @ObservedObject var relay: StoreRelay
    private var store: AppStore { relay.store }
    let bot: Bot
    var disabled = false
    var compact = false

    private var hasCompletedReply: Bool {
        bot.messages.reversed().contains { $0.role == .assistant && !$0.isStreaming && $0.presentation == .text }
    }

    var body: some View {
        let box = store.herdrPolling.botBox(for: bot.id)
        // Busy checks also read snapshots that don't publish through the relay.
        let _ = (box.presenceRevision, box.readiness, box.helpersRevision)
        let completed = hasCompletedReply
        let state = ChatSummaryActionState(
            available: !disabled && bot.backend == .herdr && !bot.isDemo && !bot.isReadOnlyArchive
                && store.helperRosters[store.herdrServer(for: bot).id] != .unavailable && completed,
            busy: store.herdrBotIsBusy(bot), box: box
        )
        if compact || completed || state == .preparing {
            Button {
                store.startChatSummary(bot)
            } label: {
                if state == .preparing {
                    ChatSummaryProgress()
                } else {
                    Text(compact ? "Summarize / Compact chat" : "Summarize & start fresh")
                }
            }
            .disabled(state != .ready)
            .help(state == .busy ? "Wait until the chat is idle to summarize it." :
                "Keep your messages and give the new session a summary of this chat.")
        }
        if state != .preparing {
            ChatSummaryFeedback(box: box)
        }
    }
}

private struct ChatSummaryProgress: View {
    var body: some View {
        HStack(spacing: 6) {
            ProgressView().controlSize(.small).accessibilityHidden(true)
            Text("Preparing chat summary…")
        }
    }
}

struct ChatSummaryFeedback: View {
    let box: HerdrPollingState.BotBox

    var body: some View {
        switch box.chatSummary {
        case .idle:
            EmptyView()
        case .preparing:
            ChatSummaryProgress().font(.callout).padding(.vertical, 6)
        case .ready:
            result("Summary ready. Your next message continues in a fresh session.", failed: false)
        case .failed(let reason):
            result("Couldn’t finish preparing the chat summary. " + reason, failed: true)
        }
    }

    private func result(_ message: String, failed: Bool) -> some View {
        HStack(alignment: .firstTextBaseline, spacing: 6) {
            Label(message, systemImage: failed ? "exclamationmark.triangle" : "checkmark.circle")
                .foregroundStyle(failed ? AppColor.failure : AppColor.secondaryText)
                .textSelection(.enabled)
                .fixedSize(horizontal: false, vertical: true)
            Button("Dismiss") {
                if box.chatSummary != .preparing { box.chatSummary = .idle }
            }.buttonStyle(.link)
        }
        .font(.caption)
        .padding(.vertical, 4)
    }
}

struct ContextUsageMeter: View {
    let percent: Int
    @AppStorage("accent") private var accent = AppTheme.defaultAccent

    var body: some View {
        GeometryReader { geometry in
            ZStack(alignment: .leading) {
                Capsule().fill(AppColor.selection)
                Capsule().fill(AppTheme.accentColor(for: accent))
                    .frame(width: geometry.size.width * CGFloat(percent) / 100)
            }
        }
        .frame(height: 4)
        .accessibilityElement(children: .ignore)
        .accessibilityLabel("Context used").accessibilityValue("\(percent)%")
    }
}
