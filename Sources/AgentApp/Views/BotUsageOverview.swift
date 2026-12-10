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
    @State private var note = ""

    var body: some View {
        let server = store.herdrServer(for: bot)
        let _ = (store.herdrPolling.botBox(for: bot.id).presenceRevision, store.herdrPolling.rosters.rostersByServer[server.id])
        let presence = store.herdrPresence(for: bot)
        let usage = usageEntry.usage ?? presence?.usage
        VStack(alignment: .leading, spacing: 6) {
            HStack {
                Text("Context & spend").accessibilityAddTraits(.isHeader)
                Spacer()
                if let percent = usage?.contextPercent { Text("\(percent)% ctx").monospacedDigit() }
            }.font(.caption.weight(.semibold)).foregroundStyle(.secondary)
            if let percent = usage?.contextPercent {
                ContextUsageMeter(percent: percent)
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
                    HStack { cost(usage); Spacer(minLength: 6); total(usage) }
                    VStack(alignment: .leading, spacing: 3) { cost(usage); total(usage) }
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
            SummarizeBotButton(bot: bot) { note = $0 }
            if !note.isEmpty { Text(note).font(.caption).textSelection(.enabled) }
        }
        .frame(maxWidth: .infinity, alignment: .leading)
        .accessibilityElement(children: .contain)
        .accessibilityIdentifier("overview.sessionUsage")
    }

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
                try await store.herdrClient(for: server).startSignIn(template: template)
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
    let notice: (String) -> Void

    var body: some View {
        BotStoreAware(bot: bot) { relay in
            SummarizeBotButtonBody(store: relay.store, bot: bot, disabled: disabled, notice: notice)
        }
    }
}

enum ChatSummaryActionState: Equatable {
    case ready, unavailable, busy, preparing

    init(available: Bool, busy: Bool, preparing: Bool) {
        if preparing { self = .preparing }
        else if !available { self = .unavailable }
        else if busy { self = .busy }
        else { self = .ready }
    }
}

struct SummarizeBotButtonBody: View {
    let store: AppStore
    let bot: Bot
    var disabled = false
    var compact = false
    let notice: (String) -> Void

    private var hasCompletedReply: Bool {
        bot.messages.reversed().contains { $0.role == .assistant && !$0.isStreaming && $0.presentation == .text }
    }

    private var state: ChatSummaryActionState {
        ChatSummaryActionState(
            available: !disabled && bot.backend == .herdr && !bot.isDemo && !bot.isReadOnlyArchive
                && store.helperRosters[store.herdrServer(for: bot).id] != .unavailable
                && hasCompletedReply,
            busy: store.herdrBotIsBusy(bot),
            preparing: store.summarizingChats.contains(bot.id)
        )
    }

    var body: some View {
        let state = state
        if compact || hasCompletedReply {
            Button(state == .preparing ? "Preparing chat summary…" : compact ? "Summarize / Compact chat" : "Summarize & start fresh") {
                guard self.state == .ready else { return }
                notice("")
                Task {
                    do {
                        try await store.summarizeAndStartFresh(bot)
                        notice("Summary ready. Your next message continues in a fresh session.")
                        await store.refreshHerdrAgentReading(for: bot)
                    } catch { notice(error.localizedDescription) }
                }
            }
            .disabled(state != .ready)
            .help("Keep your messages and give the new session a summary of this chat.")
        }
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
