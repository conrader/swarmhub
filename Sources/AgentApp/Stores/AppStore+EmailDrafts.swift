import Foundation

extension AppStore {
    nonisolated static func emailDraftKey(
        serverID: String,
        session: HerdrEmailDraft.Session,
        message: Int64,
        revision: Int64
    ) -> String {
        "\(serverID)|\(session.keyComponent)|\(message)|\(revision)"
    }

    func markEmailDraftResolved(
        serverID: String,
        session: HerdrEmailDraft.Session,
        message: Int64,
        revision: Int64
    ) {
        let key = Self.emailDraftKey(serverID: serverID, session: session, message: message, revision: revision)
        resolvedEmailDraftKeys.insert(key)
        if var list = pendingEmailDraftsByServer[serverID] {
            let before = list.count
            list.removeAll { $0.session == session && $0.message == message && $0.revision == revision }
            if list.count != before {
                pendingEmailDraftsByServer[serverID] = list
            }
        }
        attentionCache.invalidate()
    }

    func updatePendingEmailDrafts(_ drafts: [HerdrEmailDraft.Pending], for serverID: String) {
        emailDraftCache.seed(pending: drafts, serverID: serverID)
        if pendingEmailDraftsByServer[serverID] != drafts {
            pendingEmailDraftsByServer[serverID] = drafts
        }
    }

    func pendingEmailDrafts(
        on server: HerdrServer,
        readings: [String: WorkspaceAttentionReading]
    ) -> [HerdrEmailDraft.Pending] {
        guard let reading = readings[server.id], reading.server == server else { return [] }
        return reading.emailDrafts.filter { draft in
            guard !draft.state.isResolved else { return false }
            let key = Self.emailDraftKey(serverID: server.id, session: draft.session, message: draft.message, revision: draft.revision)
            guard !resolvedEmailDraftKeys.contains(key) else { return false }
            if let cached = emailDraftCache.entry(serverID: server.id, session: draft.session, message: draft.message),
               cached.suggestion.revision >= draft.revision,
               cached.suggestion.state.isResolved {
                return false
            }
            return !isDismissed(.emailDraft(draft, on: server))
        }
    }

    /// Forgets local resolution records and dismissals for pending drafts the server no longer lists.
    func reconcileEmailDrafts(_ reading: WorkspaceAttentionReading) {
        guard !reading.unavailable else { return }
        let serverPrefix = "\(reading.server.id)|"
        let liveKeys = Set(reading.emailDrafts.map {
            Self.emailDraftKey(serverID: reading.server.id, session: $0.session, message: $0.message, revision: $0.revision)
        })
        let staleResolved = resolvedEmailDraftKeys.filter { $0.hasPrefix(serverPrefix) && !liveKeys.contains($0) }
        if !staleResolved.isEmpty {
            resolvedEmailDraftKeys.subtract(staleResolved)
        }
        let markPrefix = "\(reading.server.id)|\(AttentionMark.Kind.emailDraft.rawValue)|"
        let liveMarks = Set(reading.emailDrafts.map { AttentionMark.emailDraft($0, on: reading.server).key })
        let goneMarks = dismissedAttention.keys.filter { $0.hasPrefix(markPrefix) && !liveMarks.contains($0) }
        guard !goneMarks.isEmpty else { return }
        for key in goneMarks { dismissedAttention[key] = nil }
        save()
    }

    /// Resolves the session owning a journal email draft when a chat row did not carry one directly
    /// (for example, when synced via team history).
    func resolveEmailDraftSession(
        server: HerdrServer,
        message: Int64
    ) async throws -> (session: HerdrEmailDraft.Session, suggestion: HerdrEmailDraft.Suggestion, isFullSuggestion: Bool)? {
        let client = try herdrClient(for: server)
        if let pending = try? await client.pendingEmailDrafts(),
           let match = pending.first(where: { $0.message == message }) {
            if let full = try? await client.emailDraft(session: match.session, message: message) {
                emailDraftCache.store(serverID: server.id, message: message, session: match.session, suggestion: full, isFullSuggestion: true)
                return (match.session, full, true)
            }
            let partial = match.asSuggestion
            emailDraftCache.store(serverID: server.id, message: message, session: match.session, suggestion: partial, isFullSuggestion: false)
            return (match.session, partial, false)
        }
        let workspace = try await client.workspace()
        guard let core = workspace.core else { return nil }
        let candidates = workspace.agents
            .filter { $0.parent == nil }
            .sorted { ($0.isLive ? 1 : 0, $0.createdMs) > ($1.isLive ? 1 : 0, $1.createdMs) }
            .prefix(8)
        for agent in candidates {
            try Task.checkCancellation()
            let session = HerdrEmailDraft.Session(core: core, address: agent.address, createdMs: agent.createdMs)
            do {
                let suggestion = try await client.emailDraft(session: session, message: message)
                emailDraftCache.store(serverID: server.id, message: message, session: session, suggestion: suggestion, isFullSuggestion: true)
                return (session, suggestion, true)
            } catch HerdrClient.Failure.http(404, _) {
                continue
            }
        }
        return nil
    }
}
