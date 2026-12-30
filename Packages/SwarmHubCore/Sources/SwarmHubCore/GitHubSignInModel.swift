import Foundation
import Observation

/// Signing in to GitHub with a code typed there, or with a pasted token. Used by the phone and the Mac.
/// The server talks to GitHub. This only asks the server how far the sign-in has come.
@MainActor
@Observable
public final class GitHubSignInModel {
    public enum Phase: Equatable, Sendable {
        case idle
        case starting
        /// The code is shown and the person has not finished at GitHub yet.
        case waiting(GitHubDeviceAttempt)
        /// Signed in, but the app may not see any repository yet.
        case needsRepositories(GitHubDeviceAttempt)
        case connected
        case failed(String)
    }

    public private(set) var phase: Phase = .idle
    public private(set) var isSavingToken = false
    public private(set) var tokenError: String?

    private let backend: any GitHubIntegrationsBackend
    private let pollDelay: Duration?
    private let onChanged: @MainActor () async -> Void
    /// Answers may be lost while the phone is in GitHub's page. After this many in a row the sign-in stops.
    private static let toleratedFailures = 12
    private(set) var task: Task<Void, Never>?
    private var pendingAttemptID: String?

    /// `onChanged` runs after the server saved an account. `pollDelay` overrides GitHub's own pace in tests.
    public init(
        backend: any GitHubIntegrationsBackend,
        pollDelay: Duration? = nil,
        onChanged: @escaping @MainActor () async -> Void
    ) {
        self.backend = backend
        self.pollDelay = pollDelay
        self.onChanged = onChanged
    }

    /// Starts over with a new code.
    public func start(label: String = "") {
        cancel()
        phase = .starting
        task = Task { [weak self] in await self?.run(label: label) }
    }

    /// Stops waiting. A code nobody used yet is dropped on the server too; a saved account stays.
    public func cancel() {
        task?.cancel()
        task = nil
        if let id = pendingAttemptID {
            let backend = backend
            Task { try? await backend.cancelGitHubDevice(attemptID: id) }
        }
        pendingAttemptID = nil
        phase = .idle
        tokenError = nil
    }

    /// Returns whether the server accepted and saved the token.
    public func connect(token: String, label: String? = nil, accountID: String? = nil) async -> Bool {
        let token = token.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !isSavingToken, !token.isEmpty else { return false }
        isSavingToken = true
        tokenError = nil
        defer { isSavingToken = false }
        do {
            _ = try await backend.connectGitHubPAT(token: token, label: label, accountID: accountID)
        } catch {
            tokenError = IntegrationsViewModel.userFacingError(error)
            return false
        }
        cancel()
        phase = .connected
        await onChanged()
        return true
    }

    private func run(label: String) async {
        do {
            var attempt = try await backend.startGitHubDevice(label: label)
            guard !Task.isCancelled else { return drop(attempt) }
            var failures = 0
            var reportedAccount = false
            while true {
                pendingAttemptID = attempt.state == .pending ? attempt.attemptID : nil
                switch attempt.state {
                case .pending:
                    phase = .waiting(attempt)
                case .needsInstall:
                    phase = .needsRepositories(attempt)
                    if !reportedAccount {
                        reportedAccount = true
                        await onChanged()
                    }
                case .connected:
                    phase = .connected
                    await onChanged()
                    return
                case .denied:
                    phase = .failed(attempt.error ?? SwarmHubL10n.tr("GitHub sign-in was refused. Start again."))
                    return
                case .expired:
                    phase = .failed(attempt.error ?? SwarmHubL10n.tr("The code expired. Start again."))
                    return
                case .failed:
                    phase = .failed(attempt.error ?? SwarmHubL10n.tr("GitHub sign-in did not complete."))
                    return
                }
                try await Task.sleep(for: pollDelay ?? attempt.pollDelay)
                do {
                    attempt = try await backend.pollGitHubDevice(attemptID: attempt.attemptID)
                    failures = 0
                } catch {
                    failures += 1
                    if IntegrationsViewModel.isNotFoundError(error) {
                        pendingAttemptID = nil
                        // The account is saved already when only the repositories were missing.
                        if reportedAccount { return }
                        phase = .failed(SwarmHubL10n.tr("The code expired. Start again."))
                        return
                    }
                    if failures >= Self.toleratedFailures { throw error }
                }
                guard !Task.isCancelled else { return }
            }
        } catch {
            guard !Task.isCancelled else { return }
            phase = .failed(IntegrationsViewModel.userFacingError(error))
        }
    }

    private func drop(_ attempt: GitHubDeviceAttempt) {
        let backend = backend
        Task { try? await backend.cancelGitHubDevice(attemptID: attempt.attemptID) }
    }
}
