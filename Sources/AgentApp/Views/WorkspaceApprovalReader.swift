import SwiftUI

/// A workspace may have multiple bots and group sessions. One inbox read covers the visible destinations on that server.
struct WorkspaceApprovalInbox: Equatable, Sendable {
    let server: HerdrServer
    let requests: [String: [HerdrClient.Approval]]
    let unavailable: Bool
}

struct WorkspaceAttentionReading: Equatable, Sendable {
    let server: HerdrServer
    var failures: [HerdrClient.CIFailure] = []
    var completions: [HerdrClient.JobCompletion] = []
    var unavailable = false
    var emailDrafts: [HerdrEmailDraft.Pending] = []
}

enum WorkspaceCoverage: Equatable {
    case complete, checking, unavailable, deferred

    static func status(required: [HerdrServer], hasDeferred: Bool, checking: Set<String>,
                       approvals: [String: WorkspaceApprovalInbox], readings: [String: WorkspaceAttentionReading]) -> Self {
        var pending = false
        for server in required {
            let inbox = approvals[server.id], reading = readings[server.id]
            if inbox?.server == server && inbox?.unavailable == true
                || reading?.server == server && reading?.unavailable == true { return .unavailable }
            if checking.contains(server.id) || inbox?.server != server || reading?.server != server { pending = true }
        }
        if pending { return .checking }
        return hasDeferred ? .deferred : .complete
    }

    var detail: String? {
        switch self {
        case .complete: nil
        case .checking: "Checking workspaces…"
        case .unavailable: "Some workspace checks are unavailable."
        case .deferred: "Open Needs Attention to check saved SSH workspaces."
        }
    }

    func badge(_ count: Int) -> String {
        if self == .complete { return String(count) }
        if count > 0 { return "\(count)+" }
        return self == .unavailable ? "?" : "…"
    }

    func accessibleCount(_ count: Int) -> String {
        guard let detail else { return String(count) }
        return count == 0 ? detail : "\(count) known items. " + detail
    }
}

private struct WorkspaceCoverageKey: EnvironmentKey {
    static let defaultValue = WorkspaceCoverage.complete
}

private struct WorkspaceAttentionKey: EnvironmentKey {
    static let defaultValue: [String: WorkspaceAttentionReading] = [:]
}

private struct WorkspaceApprovalKey: EnvironmentKey {
    static let defaultValue: [String: WorkspaceApprovalInbox] = [:]
}

extension EnvironmentValues {
    var workspaceCoverage: WorkspaceCoverage {
        get { self[WorkspaceCoverageKey.self] }
        set { self[WorkspaceCoverageKey.self] = newValue }
    }

    var workspaceAttention: [String: WorkspaceAttentionReading] {
        get { self[WorkspaceAttentionKey.self] }
        set { self[WorkspaceAttentionKey.self] = newValue }
    }
    var workspaceApprovals: [String: WorkspaceApprovalInbox] {
        get { self[WorkspaceApprovalKey.self] }
        set { self[WorkspaceApprovalKey.self] = newValue }
    }
}

extension AppStore {
    func approvalAgentNames(for bot: Bot, in group: GroupChat?) -> Set<String> {
        guard let group else { return [bot.herdrAgentName] }
        let sessions = [turnSessionID(in: group, bot: bot), group.session(for: bot.id)].compactMap { $0 }
        return Set(sessions.compactMap { HerdrBackend.groupRuntimeName(sessionID: $0, botID: bot.id) })
    }

    func approvals(for bot: Bot, in group: GroupChat?, inboxes: [String: WorkspaceApprovalInbox]) -> [HerdrClient.Approval] {
        guard bot.backend == .herdr else { return [] }
        let server = herdrServer(for: bot)
        guard let inbox = inboxes[server.id], inbox.server == server else { return [] }
        return approvalAgentNames(for: bot, in: group).flatMap { inbox.requests[$0] ?? [] }.sorted { $0.id < $1.id }
    }
}

struct WorkspaceApprovalReader: ViewModifier {
    @EnvironmentObject private var store: AppStore
    @State private var inboxes: [String: WorkspaceApprovalInbox] = [:]

    @State private var attention: [String: WorkspaceAttentionReading] = [:]

    @State private var checkingApprovals = Set<String>()
    @State private var checkingAttention = Set<String>()
    @State private var readNames: [String: Set<String>] = [:]

    private struct Target: Identifiable, Equatable {
        let server: HerdrServer
        var names: Set<String>
        var deferred = false
        let frequent: Bool
        var id: String { server.id }
    }

    private var targets: [Target] {
        guard store.launchWorkEnabled else { return [] }
        let servers = store.herdrServers
        let frequent = store.showOnlyAttention || store.place == .activity || store.anyTurnRunning
        var byServer: [String: Target] = [:]
        func add(_ bot: Bot, _ group: GroupChat? = nil) {
            guard bot.backend == .herdr, !bot.isReadOnlyArchive else { return }
            let server = store.herdrServer(for: bot, in: servers)
            byServer[server.id, default: Target(server: server, names: [], frequent: frequent)].names.formUnion(store.approvalAgentNames(for: bot, in: group))
        }
        for bot in store.bots where !bot.isHidden { add(bot) }
        for group in store.groups where !group.isHidden {
            for member in store.members(of: group) { add(member, group) }
        }
        var foreground = Set<String>()
        if let group = store.selectedGroup {
            for member in store.members(of: group) where member.backend == .herdr {
                add(member, group)
                foreground.insert(store.herdrServer(for: member, in: servers).id)
            }
        } else if let bot = store.selectedBot, bot.backend == .herdr, store.openHerdrHelper == nil {
            add(bot)
            foreground.insert(store.herdrServer(for: bot, in: servers).id)
        }
        return servers.compactMap { server in
            guard var target = byServer[server.id] else { return nil }
            target.deferred = server.kind == .ssh && !store.showOnlyAttention && store.place != .activity
                && !foreground.contains(server.id) && !store.herdrTunnels.isOpen(server.id)
            return target
        }
    }

    func body(content: Content) -> some View {
        let all = targets
        let active = all.filter { !$0.deferred }
        let current = Dictionary(uniqueKeysWithValues: active.compactMap { target -> (String, WorkspaceApprovalInbox)? in
            guard readNames[target.id] == target.names, let inbox = inboxes[target.id], inbox.server == target.server else { return nil }
            return (target.id, inbox)
        })
        let coverage = WorkspaceCoverage.status(required: active.map(\.server), hasDeferred: all.contains(where: \.deferred),
            checking: checkingApprovals.union(checkingAttention), approvals: current, readings: attention)
        content.environment(\.workspaceApprovals, current)
            .environment(\.workspaceCoverage, coverage)
            .environment(\.workspaceAttention, attention)
            .background {
                ForEach(active) { target in
                    Color.clear.task(id: target) { await refresh(target) }
                        .task(id: target) { await refreshAttention(target) }
                        .onDisappear {
                            inboxes[target.id] = nil
                            let configuredIDs = Set(store.herdrServers.map(\.id))
                            if !configuredIDs.contains(target.id) {
                                store.workspaceApprovalInboxes[target.id] = nil
                                store.pendingEmailDraftsByServer[target.id] = nil
                            }
                            attention[target.id] = nil
                            readNames[target.id] = nil
                            checkingApprovals.remove(target.id)
                            checkingAttention.remove(target.id)
                        }
                }
            }
    }

    private func refreshAttention(_ target: Target) async {
        while !Task.isCancelled {
            if attention[target.id]?.server != target.server { checkingAttention.insert(target.id) }
            let reading: WorkspaceAttentionReading
            var emailDraftsFetched = false
            do {
                let client = try store.herdrClient(for: target.server)
                let result: HerdrClient.AttentionInbox = try await client.get("/api/attention")
                let drafts: [HerdrEmailDraft.Pending]
                do {
                    drafts = try await client.pendingEmailDrafts()
                    emailDraftsFetched = true
                } catch HerdrClient.Failure.http(404, _) {
                    drafts = []
                    emailDraftsFetched = true
                } catch {
                    drafts = attention[target.id].flatMap { $0.server == target.server ? $0.emailDrafts : nil } ?? []
                }
                reading = WorkspaceAttentionReading(
                    server: target.server,
                    failures: result.ciFailures ?? [],
                    completions: result.completions ?? [],
                    unavailable: false,
                    emailDrafts: drafts
                )
            } catch {
                var previous = attention[target.id].flatMap { $0.server == target.server ? $0 : nil } ?? WorkspaceAttentionReading(server: target.server)
                previous.unavailable = true
                reading = previous
            }
            guard !Task.isCancelled else { return }
            checkingAttention.remove(target.id)
            store.reconcileCI(reading)
            if emailDraftsFetched {
                store.reconcileEmailDrafts(reading)
                store.updatePendingEmailDrafts(reading.emailDrafts, for: target.id)
            }
            if attention[target.id] != reading { attention[target.id] = reading }
            do { try await AppForeground.shared.pause(.seconds(target.frequent ? 4 : 12), for: .attention) } catch { return }
        }
    }

    private func refresh(_ target: Target) async {
        while !Task.isCancelled {
            if inboxes[target.id]?.server != target.server || readNames[target.id] != target.names { checkingApprovals.insert(target.id) }
            let inbox: WorkspaceApprovalInbox
            do {
                let client = try store.herdrClient(for: target.server)
                let requests = try await client.approvals(for: target.names)
                inbox = WorkspaceApprovalInbox(server: target.server, requests: requests, unavailable: false)
            } catch {
                inbox = WorkspaceApprovalInbox(server: target.server, requests: [:], unavailable: true)
            }
            guard !Task.isCancelled else { return }
            checkingApprovals.remove(target.id)
            readNames[target.id] = target.names
            if !inbox.unavailable {
                let stale = store.completedWorkspaceReviews.filter { review in
                    review.server == inbox.server && !inbox.requests.values.contains { rows in rows.contains { review.refers(to: $0, on: inbox.server) } }
                }
                if !stale.isEmpty { store.completedWorkspaceReviews.removeAll { stale.contains($0) } }
            }
            if inboxes[target.id] != inbox {
                inboxes[target.id] = inbox
            }
            store.updateWorkspaceApprovalInbox(inbox, for: target.id)
            let busy = target.frequent || !inbox.requests.isEmpty
            // Never slower: the server denies an unanswered approval after 45 s (`PollCadence.approvalPause`).
            do { try await Task.sleep(for: PollCadence.approvalPause(busy: busy)) } catch { return }
        }
    }
}
