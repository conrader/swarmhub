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
        /// Signed in, and the server stopped watching for repositories. The person asks again when they chose some.
        case repositoriesPending(accountID: String?)
        case connected
        case failed(String)
    }

    public private(set) var phase: Phase = .idle
    public private(set) var isSavingToken = false
    public private(set) var tokenError: String?
    public private(set) var isCheckingRepositories = false
    public private(set) var repositoriesProblem: String?

    private let backend: any GitHubIntegrationsBackend
    private let pollDelay: Duration?
    private let onChanged: @MainActor () async -> Void
    /// Answers may be lost while the phone is in GitHub's page. After this many in a row the sign-in stops.
    private static let toleratedFailures = 12
    private(set) var task: Task<Void, Never>?
    private var pendingAttemptID: String?
    /// Changes with every cancel and start. An answer that belongs to an earlier number changes nothing here.
    private var runID: UInt64 = 0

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
        let runID = runID
        task = Task { [weak self] in await self?.run(label: label, runID: runID) }
    }

    /// Called when the sign-in opens. What an earlier one ended with is dropped; one under way goes on.
    public func resetForPresentation() {
        switch phase {
        case .starting, .waiting, .needsRepositories: break
        case .idle, .repositoriesPending, .connected, .failed: cancel()
        }
    }

    /// Stops waiting, also for a token or a check under way. A code nobody used yet is dropped on the server too;
    /// a saved account stays.
    public func cancel() {
        runID &+= 1
        task?.cancel()
        task = nil
        if let id = pendingAttemptID {
            let backend = backend
            Task { try? await backend.cancelGitHubDevice(attemptID: id) }
        }
        pendingAttemptID = nil
        phase = .idle
        isSavingToken = false
        tokenError = nil
        isCheckingRepositories = false
        repositoriesProblem = nil
    }

    /// Returns whether the server saved the token, and false when `cancel()` ran meanwhile.
    public func connect(token: String, label: String? = nil, accountID: String? = nil) async -> Bool {
        let token = token.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !isSavingToken, !token.isEmpty else { return false }
        let runID = runID
        isSavingToken = true
        tokenError = nil
        do {
            _ = try await backend.connectGitHubPAT(token: token, label: label, accountID: accountID)
        } catch {
            guard self.runID == runID else { return false }
            isSavingToken = false
            tokenError = IntegrationsViewModel.userFacingError(error)
            return false
        }
        guard self.runID == runID else {
            // Nobody waits for it here, but the account is saved and belongs in the list.
            await onChanged()
            return false
        }
        cancel()
        phase = .connected
        await onChanged()
        return true
    }

    /// Asks once whether repositories were chosen, after the server stopped watching for it.
    public func checkRepositories() async {
        guard case .repositoriesPending(let accountID?) = phase, !isCheckingRepositories else { return }
        let runID = runID
        isCheckingRepositories = true
        repositoriesProblem = nil
        let ready: Bool
        do {
            ready = try await backend.checkGitHubRepositories(accountID: accountID)
        } catch {
            guard self.runID == runID else { return }
            isCheckingRepositories = false
            repositoriesProblem = IntegrationsViewModel.userFacingError(error)
            return
        }
        guard self.runID == runID else { return }
        isCheckingRepositories = false
        if ready {
            phase = .connected
            await onChanged()
        } else {
            repositoriesProblem = SwarmHubL10n.tr("SwarmHub cannot see any repository yet. Choose them on GitHub, then check again.")
        }
    }

    private func isCurrent(_ runID: UInt64) -> Bool { !Task.isCancelled && self.runID == runID }

    private func run(label: String, runID: UInt64) async {
        do {
            var attempt = try await backend.startGitHubDevice(label: label)
            guard isCurrent(runID) else { return drop(attempt) }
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
                guard isCurrent(runID) else { return }
                do {
                    let polled = try await backend.pollGitHubDevice(attemptID: attempt.attemptID)
                    guard isCurrent(runID) else { return }
                    attempt = polled
                    failures = 0
                } catch {
                    guard isCurrent(runID) else { return }
                    failures += 1
                    if IntegrationsViewModel.isNotFoundError(error) {
                        pendingAttemptID = nil
                        // The account is saved already when only the repositories were missing.
                        phase = reportedAccount
                            ? .repositoriesPending(accountID: attempt.accountID)
                            : .failed(SwarmHubL10n.tr("The code expired. Start again."))
                        return
                    }
                    if failures >= Self.toleratedFailures { throw error }
                }
            }
        } catch {
            guard isCurrent(runID) else { return }
            phase = .failed(IntegrationsViewModel.userFacingError(error))
        }
    }

    private func drop(_ attempt: GitHubDeviceAttempt) {
        let backend = backend
        Task { try? await backend.cancelGitHubDevice(attemptID: attempt.attemptID) }
    }
}
