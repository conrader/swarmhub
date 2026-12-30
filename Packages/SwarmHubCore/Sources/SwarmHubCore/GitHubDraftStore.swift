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
        do {
            let loaded = try await backend.listGitHubDrafts(accountID: accountID, botName: botName, status: nil)
            // An answer under way is newer than what this list saw.
            drafts = loaded.map { new in
                busyIDs.contains(new.id) ? drafts.first { $0.id == new.id } ?? new : new
            }
            loadError = nil
        } catch {
            // A server without drafts has nothing to show, which is not a problem to report.
            loadError = IntegrationsViewModel.isNotFoundError(error) ? nil : IntegrationsViewModel.userFacingError(error)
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
        do {
            let decided = try await send(backend)
            busyIDs.remove(draft.id)
            if let index = drafts.firstIndex(where: { $0.id == decided.id }) { drafts[index] = decided }
        } catch {
            // The answer may be lost after the server accepted it. Never send it again: ask what happened.
            busyIDs.remove(draft.id)
            await load()
            errors[draft.id] = IntegrationsViewModel.userFacingError(error)
        }
    }
}
