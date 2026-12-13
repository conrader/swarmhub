import Foundation

extension Bot {
    var showsVaultSession: Bool {
        backend == .herdr && !isDemo && !isReadOnlyArchive && sampleProfile == nil
    }
}

enum VaultSessionStatus: Equatable {
    case checking, unavailable, missingCore, noSession, unidentified, unreported, notStale
    case insecure, idleUnknown, busy, recovering, recovered, failed
    case stale(core: String, target: HerdrClient.AgentRef)

    var detail: String {
        switch self {
        case .checking: "Checking the workspace…"
        case .unavailable: "Couldn’t read session status. Check the workspace connection and retry."
        case .missingCore: "The workspace didn’t report its Core identity. Refresh to check again."
        case .noSession: "No live session found for this bot. Refresh after its next turn."
        case .unidentified: "Couldn’t verify this bot’s session. Refresh before recovering."
        case .unreported: "This workspace didn’t report Vault session status. Check for workspace updates."
        case .notStale: "The workspace reports no stale session. Vault access is separate."
        case .insecure: "Recovery requires HTTPS or a local connection."
        case .idleUnknown: "Session is stale. The workspace hasn’t confirmed it’s idle. Refresh to check again."
        case .busy: "Session is stale. Wait for the bot and its helpers to finish, then refresh."
        case .recovering: "Recovering the session…"
        case .recovered: "Conversation kept. Request Vault access separately in the new session."
        case .failed: "Couldn’t confirm recovery. Refresh to check the current session before retrying."
        case .stale: "Session is stale. Recovery ends this session and keeps the conversation. Request Vault access separately."
        }
    }

    var canRecover: Bool {
        if case .stale = self { return true }
        return false
    }
}

struct VaultSessionRoster: Decodable, Sendable {
    let core: String?
    let agents: [HerdrClient.Agent]

    func status(bot: UUID, name: String, busy: Bool, secure: Bool) -> VaultSessionStatus {
        guard let core, !core.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else { return .missingCore }
        let candidates = agents.filter {
            $0.isLive && $0.parent == nil && HerdrClient.suffix(of: $0.name) == HerdrClient.suffix(of: name)
        }
        guard let agent = candidates.first else { return .noSession }
        // Never accept a suffix alone as evidence of ownership after a rename.
        guard candidates.count == 1, !agent.address.isEmpty, agent.createdMs > 0,
              agent.bot.map({ UUID(uuidString: $0) == bot }) ?? (agent.name == name) else { return .unidentified }
        guard let stale = agent.vaultSessionStale else { return .unreported }
        guard stale else { return .notStale }
        guard secure else { return .insecure }
        // The Vault endpoint requires an explicit idle/done status even for a warm session.
        guard !busy, !agents.contains(where: { $0.isLive && $0.parent == agent.ref }) else { return .busy }
        guard let state = agent.status?.state else { return .idleUnknown }
        guard agent.isIdleForRollover, ["idle", "done"].contains(state) else { return .busy }
        return .stale(core: core, target: agent.ref)
    }
}
