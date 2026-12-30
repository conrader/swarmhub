import Foundation
import Observation

/// What bots want to post on GitHub, and the person's answers. The server posts; this never guesses a result.
@MainActor
@Observable
public final class GitHubDraftStore {
    public private(set) var drafts: [GitHubDraft] = []
    public private(set) var busyIDs: Set<String> = []
    public private(set) var errors: [String: String] = [:]
    public private(set) var loadError: String?

    private let backend: any GitHubIntegrationsBackend
    private let accountID: String?
    private let botName: String?
    /// Counts answers sent and received. A list asked for before the last one of a draft is too old for that draft.
    private var mutationGeneration: UInt64 = 0
    private var mutatedAt: [String: UInt64] = [:]

    /// Limited to one account or one bot when given.
    public init(backend: any GitHubIntegrationsBackend, accountID: String? = nil, botName: String? = nil) {
        self.backend = backend
        self.accountID = accountID
        self.botName = botName
    }

    /// Waiting for the person's answer.
    public var pending: [GitHubDraft] { drafts.filter { $0.status == .pending } }

    /// Also those on their way, and for a day those with an outcome the person should look at.
    public var open: [GitHubDraft] {
        let dayAgo = Int64(Date.now.timeIntervalSince1970 * 1_000) - 86_400_000
        return drafts.filter { draft in
            switch draft.status {
            case .pending, .approved, .sending: true
            case .failed, .unknown: draft.updatedMs > dayAgo
            case .sent, .rejected: false
            }
        }
    }

    public func load() async {
        let generation = mutationGeneration
        do {
            let loaded = try await backend.listGitHubDrafts(accountID: accountID, botName: botName, status: nil)
            // An answer under way, or given since this list was asked for, is newer than what the list saw.
            drafts = loaded.map { new in
                guard busyIDs.contains(new.id) || mutatedAt[new.id, default: 0] > generation else { return new }
                return drafts.first { $0.id == new.id } ?? new
            }
            loadError = nil
        } catch {
            // The screen went away, which says nothing about the server.
            if Task.isCancelled || error is CancellationError || (error as? URLError)?.code == .cancelled { return }
            // A server without drafts has nothing to show, which is not a problem to report.
            loadError = IntegrationsViewModel.isNotFoundError(error) ? nil : IntegrationsViewModel.userFacingError(error)
        }
    }

    /// What went wrong with a draft. The server's own reason for a post that failed or may have failed comes
    /// before a lost answer, and a posted draft has no problem.
    public func problem(with draft: GitHubDraft) -> String? {
        let reason = draft.error.flatMap { $0.isEmpty ? nil : $0 }
        switch draft.status {
        case .failed, .unknown: return reason ?? errors[draft.id]
        case .sent: return nil
        case .pending, .approved, .sending, .rejected: return errors[draft.id] ?? reason
        }
    }

    /// Approves exactly what was on screen: the digest of that draft, and the text only if it was edited.
    public func approve(_ draft: GitHubDraft, text: String) async {
        guard draft.canApprove, !text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else { return }
        await decide(draft) { backend in
            try await backend.approveGitHubDraft(
                id: draft.id, payloadDigest: draft.payloadDigest, body: draft.editedBody(text)
            )
        }
    }

    /// Refuses a waiting draft, or puts aside one with an unknown outcome after the person looked on GitHub.
    public func reject(_ draft: GitHubDraft, reason: String? = nil) async {
        guard draft.canReject else { return }
        await decide(draft) { try await $0.rejectGitHubDraft(id: draft.id, reason: reason) }
    }

    private func decide(
        _ draft: GitHubDraft,
        _ send: @Sendable (any GitHubIntegrationsBackend) async throws -> GitHubDraft
    ) async {
        guard busyIDs.insert(draft.id).inserted else { return }
        errors[draft.id] = nil
        noteMutation(of: draft.id)
        do {
            let decided = try await send(backend)
            busyIDs.remove(draft.id)
            noteMutation(of: draft.id)
            if let index = drafts.firstIndex(where: { $0.id == decided.id }) { drafts[index] = decided }
        } catch {
            // The answer may be lost after the server accepted it. Never send it again: ask what happened.
            busyIDs.remove(draft.id)
            noteMutation(of: draft.id)
            await load()
            errors[draft.id] = IntegrationsViewModel.userFacingError(error)
        }
    }

    private func noteMutation(of id: String) {
        mutationGeneration &+= 1
        mutatedAt[id] = mutationGeneration
    }
}
