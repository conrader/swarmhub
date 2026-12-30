import Foundation
import Observation

public enum GoogleOAuthPresentationResult: Sendable {
    /// Browser session completed (e.g. via custom-scheme redirect after local callback).
    case completed
    /// User cancelled the browser authentication sheet.
    case cancelled
    /// Browser session failed to start or encountered an error.
    case failed(String)
}

/// Coordinates all Integrations screen state, server-confirmed actions (never optimistic),
/// and Google OAuth sign-in via an ephemeral loopback listener + authenticated server handover.
@MainActor
@Observable
public final class IntegrationsViewModel {
    public enum LoadState: Equatable, Sendable {
        case idle
        case loading
        case loaded
        case offline(String)
        case olderServer
    }

    public private(set) var loadState: LoadState = .idle
    public private(set) var listings: [MobileIntegrationProvider: MobileIntegrationListing] = [:]
    public private(set) var isRefreshing = false
    public private(set) var isBusy = false
    public private(set) var activeOAuthProvider: MobileIntegrationProvider?
    public private(set) var pendingBotNames: Set<String> = []
    public private(set) var bannerMessage: String?
    public private(set) var bannerIsError = false
    public private(set) var accountFeedback: [String: String] = [:]
    public private(set) var accountFeedbackIsError: [String: Bool] = [:]
    public var extraBotNames: [String] = []

    private let backend: any IntegrationsBackendProtocol
    private let listenerFactory: () throws -> GoogleOAuthLoopbackListener
    private let brokerOrigin: String
    private let oauthTimeout: Duration
    private var activeListener: GoogleOAuthLoopbackListener?
    /// GitHub sign-in on this screen. Nil for a backend without it.
    public private(set) var gitHubSignIn: GitHubSignInModel?
    /// GitHub's page for revoking a sign-in, after its account was disconnected here.
    public private(set) var gitHubRevokeURL: URL?

    public init(
        backend: any IntegrationsBackendProtocol,
        extraBotNames: [String] = [],
        brokerOrigin: String = GoogleOAuthValidator.defaultBrokerOrigin,
        oauthTimeout: Duration = .seconds(300),
        gitHubPollDelay: Duration? = nil,
        listenerFactory: @escaping () throws -> GoogleOAuthLoopbackListener = { try GoogleOAuthLoopbackListener() }
    ) {
        self.backend = backend
        self.extraBotNames = extraBotNames
        self.brokerOrigin = brokerOrigin
        self.oauthTimeout = oauthTimeout
        self.listenerFactory = listenerFactory
        if let github = backend as? any GitHubIntegrationsBackend {
            gitHubSignIn = GitHubSignInModel(backend: github, pollDelay: gitHubPollDelay) { [weak self] in
                await self?.refresh(provider: .github)
            }
        }
    }

    public var allAccounts: [MobileIntegrationAccount] {
        MobileIntegrationProvider.allCases.flatMap { provider in
            listings[provider]?.accounts ?? []
        }
    }

    public func accounts(for provider: MobileIntegrationProvider) -> [MobileIntegrationAccount] {
        listings[provider]?.accounts ?? []
    }

    public func account(provider: MobileIntegrationProvider, id: String) -> MobileIntegrationAccount? {
        listings[provider]?.accounts.first(where: { $0.id == id })
    }

    public func botNames(for provider: MobileIntegrationProvider, account: MobileIntegrationAccount) -> [String] {
        let listed = listings[provider]?.bots ?? []
        let granted = account.grants.map(\.botName)
        return MobileBotAccessPlan.mergedBotNames(listed: listed, extra: extraBotNames, granted: granted)
    }

    public func clearBanner() {
        bannerMessage = nil
        bannerIsError = false
        gitHubRevokeURL = nil
    }

    // MARK: - Loading

    public func loadAll() async {
        guard !isRefreshing else { return }
        if loadState == .idle {
            loadState = .loading
        }
        isRefreshing = true
        defer { isRefreshing = false }

        var results: [MobileIntegrationProvider: Result<MobileIntegrationListing, Error>] = [:]
        await withTaskGroup(of: (MobileIntegrationProvider, Result<MobileIntegrationListing, Error>).self) { group in
            for provider in MobileIntegrationProvider.allCases {
                let api = backend
                group.addTask {
                    do {
                        return (provider, .success(try await api.listAccounts(provider: provider)))
                    } catch {
                        return (provider, .failure(error))
                    }
                }
            }
            for await (provider, result) in group {
                results[provider] = result
            }
        }

        var succeeded = 0
        var olderServerCount = 0
        var firstOfflineMessage: String?

        for provider in MobileIntegrationProvider.allCases {
            guard let result = results[provider] else { continue }
            switch result {
            case .success(let listing):
                listings[provider] = listing
                succeeded += 1
            case .failure(let error):
                if Self.isNotFoundError(error) {
                    olderServerCount += 1
                    listings[provider] = MobileIntegrationListing(
                        provider: provider,
                        ready: false,
                        unsupportedByServer: true
                    )
                } else {
                    let message = Self.userFacingError(error)
                    if firstOfflineMessage == nil, Self.isConnectivityError(error) {
                        firstOfflineMessage = message
                    }
                    listings[provider] = .failed(provider, keeping: listings[provider], error: message)
                }
            }
        }

        if succeeded > 0 {
            loadState = .loaded
        } else if olderServerCount == MobileIntegrationProvider.allCases.count {
            loadState = .olderServer
        } else if let offline = firstOfflineMessage {
            loadState = .offline(offline)
        } else {
            let fallback = results.values.compactMap { result -> String? in
                if case .failure(let err) = result { return Self.userFacingError(err) }
                return nil
            }.first ?? SwarmHubL10n.tr("Could not load integrations.")
            loadState = .offline(fallback)
        }
    }

    public func refresh(provider: MobileIntegrationProvider) async {
        do {
            let listing = try await backend.listAccounts(provider: provider)
            listings[provider] = listing
            if loadState != .loaded {
                loadState = .loaded
            }
        } catch {
            if Self.isNotFoundError(error) {
                listings[provider] = MobileIntegrationListing(
                    provider: provider,
                    ready: false,
                    unsupportedByServer: true
                )
            } else {
                listings[provider] = .failed(
                    provider, keeping: listings[provider], error: Self.userFacingError(error)
                )
            }
        }
    }

    // MARK: - Server-Confirmed Account Actions (Never Optimistic)

    public func testAccount(_ account: MobileIntegrationAccount) async {
        guard !isBusy else { return }
        isBusy = true
        defer { isBusy = false }
        accountFeedback[account.id] = nil
        do {
            let message = try await backend.testAccount(provider: account.provider, accountID: account.id)
            accountFeedback[account.id] = message
            accountFeedbackIsError[account.id] = false
            await refresh(provider: account.provider)
        } catch {
            await refresh(provider: account.provider)
            accountFeedback[account.id] = Self.userFacingError(error)
            accountFeedbackIsError[account.id] = true
        }
    }

    public func setEnabled(_ account: MobileIntegrationAccount, enabled: Bool) async {
        guard !isBusy else { return }
        isBusy = true
        defer { isBusy = false }
        accountFeedback[account.id] = nil
        do {
            try await backend.setEnabled(provider: account.provider, accountID: account.id, enabled: enabled)
            await refresh(provider: account.provider)
            accountFeedback[account.id] = SwarmHubL10n.tr(enabled ? "Account turned on." : "Account turned off.")
            accountFeedbackIsError[account.id] = false
        } catch {
            accountFeedback[account.id] = Self.userFacingError(error)
            accountFeedbackIsError[account.id] = true
        }
    }

    /// Disconnects a Google account (removes it) or pauses/disconnects a messaging account.
    /// Returns `true` if the server confirmed the action.
    @discardableResult
    public func disconnectAccount(_ account: MobileIntegrationAccount) async -> Bool {
        guard !isBusy else { return false }
        isBusy = true
        defer { isBusy = false }
        accountFeedback[account.id] = nil
        do {
            var revokeURL: URL?
            if account.provider == .github, let gitHubBackend {
                let reply = try await gitHubBackend.disconnectGitHub(accountID: account.id)
                revokeURL = GitHubLink.validated(reply.revokeURL) ?? account.gitHubAuth?.revokeURL
            } else {
                try await backend.disconnectAccount(provider: account.provider, accountID: account.id)
            }
            await refresh(provider: account.provider)
            let isRemoved = account.isGoogle || account.provider == .github
            bannerMessage = SwarmHubL10n.tr(isRemoved ? "Account disconnected." : "Account paused.")
            bannerIsError = false
            gitHubRevokeURL = revokeURL
            return true
        } catch {
            accountFeedback[account.id] = Self.userFacingError(error)
            accountFeedbackIsError[account.id] = true
            return false
        }
    }

    /// Permanently removes a non-Google account (Telegram, LINE, WeChat, Messenger, or unlinked WhatsApp).
    @discardableResult
    public func removeAccount(_ account: MobileIntegrationAccount) async -> Bool {
        guard !isBusy else { return false }
        isBusy = true
        defer { isBusy = false }
        accountFeedback[account.id] = nil
        do {
            try await backend.removeAccount(provider: account.provider, accountID: account.id)
            await refresh(provider: account.provider)
            bannerMessage = SwarmHubL10n.tr("Account removed.")
            bannerIsError = false
            return true
        } catch {
            accountFeedback[account.id] = Self.userFacingError(error)
            accountFeedbackIsError[account.id] = true
            return false
        }
    }

    @discardableResult
    public func logoutWhatsApp(_ account: MobileIntegrationAccount) async -> Bool {
        guard !isBusy else { return false }
        isBusy = true
        defer { isBusy = false }
        accountFeedback[account.id] = nil
        do {
            let warning = try await backend.logoutWhatsApp(accountID: account.id)
            await refresh(provider: .whatsapp)
            if let warning {
                bannerMessage = warning
                bannerIsError = true
            } else {
                bannerMessage = SwarmHubL10n.tr("WhatsApp session logged out.")
                bannerIsError = false
            }
            return true
        } catch {
            await refresh(provider: .whatsapp)
            accountFeedback[account.id] = Self.userFacingError(error)
            accountFeedbackIsError[account.id] = true
            return false
        }
    }

    public func connectMessagingAccount(_ account: MobileIntegrationAccount) async {
        guard !isBusy else { return }
        isBusy = true
        defer { isBusy = false }
        accountFeedback[account.id] = nil
        do {
            let msg = try await backend.connectMessagingAccount(provider: account.provider, accountID: account.id)
            await refresh(provider: account.provider)
            if let msg {
                accountFeedback[account.id] = msg
                accountFeedbackIsError[account.id] = false
            }
        } catch {
            accountFeedback[account.id] = Self.userFacingError(error)
            accountFeedbackIsError[account.id] = true
        }
    }

    public func syncMessagingAccount(_ account: MobileIntegrationAccount) async {
        guard !isBusy else { return }
        isBusy = true
        defer { isBusy = false }
        accountFeedback[account.id] = nil
        do {
            let msg = try await backend.syncMessagingAccount(provider: account.provider, accountID: account.id)
            await refresh(provider: account.provider)
            accountFeedback[account.id] = msg
            accountFeedbackIsError[account.id] = false
        } catch {
            accountFeedback[account.id] = Self.userFacingError(error)
            accountFeedbackIsError[account.id] = true
        }
    }

    public func setIngestGroups(_ account: MobileIntegrationAccount, enabled: Bool) async {
        guard !isBusy else { return }
        isBusy = true
        defer { isBusy = false }
        do {
            try await backend.setIngestGroups(provider: account.provider, accountID: account.id, enabled: enabled)
            await refresh(provider: account.provider)
        } catch {
            accountFeedback[account.id] = Self.userFacingError(error)
            accountFeedbackIsError[account.id] = true
        }
    }

    public func setWhatsAppSelfChatDrafts(_ account: MobileIntegrationAccount, enabled: Bool) async {
        guard !isBusy else { return }
        isBusy = true
        defer { isBusy = false }
        do {
            try await backend.setWhatsAppSelfChatDrafts(accountID: account.id, enabled: enabled)
            await refresh(provider: .whatsapp)
        } catch {
            accountFeedback[account.id] = Self.userFacingError(error)
            accountFeedbackIsError[account.id] = true
        }
    }

    /// Adding, linking and the contacts of WhatsApp numbers. Nil for a backend without them.
    public var whatsAppBackend: (any WhatsAppIntegrationsBackend)? {
        backend as? any WhatsAppIntegrationsBackend
    }

    /// Changes who owns a WhatsApp number, who may write to it, or whether messages wake its bot.
    @discardableResult
    public func updateWhatsApp(_ account: MobileIntegrationAccount, _ change: WhatsAppAccountUpdate) async -> Bool {
        guard !isBusy, let whatsAppBackend else { return false }
        isBusy = true
        defer { isBusy = false }
        accountFeedback[account.id] = nil
        do {
            _ = try await whatsAppBackend.updateWhatsAppAccount(id: account.id, change)
            await refresh(provider: .whatsapp)
            return true
        } catch {
            await refresh(provider: .whatsapp)
            accountFeedback[account.id] = Self.whatsAppError(error)
            accountFeedbackIsError[account.id] = true
            return false
        }
    }

    @discardableResult
    public func setDefaults(_ account: MobileIntegrationAccount, defaults: MobileIntegrationDefaults) async -> Bool {
        guard !isBusy else { return false }
        isBusy = true
        defer { isBusy = false }
        do {
            try await backend.setDefaults(provider: account.provider, accountID: account.id, defaults: defaults)
            await refresh(provider: account.provider)
            accountFeedback[account.id] = SwarmHubL10n.tr("Defaults saved.")
            accountFeedbackIsError[account.id] = false
            return true
        } catch {
            accountFeedback[account.id] = Self.userFacingError(error)
            accountFeedbackIsError[account.id] = true
            return false
        }
    }

    public func setBotAccess(
        account: MobileIntegrationAccount,
        botName: String,
        access: MobileIntegrationAccess,
        allowGroups: Bool? = nil
    ) async {
        guard !isBusy, !pendingBotNames.contains(botName) else { return }
        pendingBotNames.insert(botName)
        defer { pendingBotNames.remove(botName) }
        accountFeedback[account.id] = nil
        do {
            try await backend.setBotGrant(
                provider: account.provider,
                accountID: account.id,
                botName: botName,
                access: access,
                allowGroups: allowGroups ?? account.allowGroups(for: botName),
                chatAllowlist: account.chatAllowlist(for: botName)
            )
            await refresh(provider: account.provider)
        } catch {
            accountFeedback[account.id] = Self.userFacingError(error)
            accountFeedbackIsError[account.id] = true
        }
    }

    public func applyBulkBotAccess(
        account: MobileIntegrationAccount,
        updates: [MobileBulkGrantUpdate]
    ) async {
        guard !isBusy, !updates.isEmpty else { return }
        isBusy = true
        defer { isBusy = false }
        accountFeedback[account.id] = nil
        do {
            let count = try await backend.setBulkBotGrants(
                provider: account.provider,
                accountID: account.id,
                updates: updates
            )
            await refresh(provider: account.provider)
            accountFeedback[account.id] = SwarmHubL10n.tr("Access updated for %lld bots.", Int64(count))
            accountFeedbackIsError[account.id] = false
        } catch {
            await refresh(provider: account.provider)
            accountFeedback[account.id] = Self.userFacingError(error)
            accountFeedbackIsError[account.id] = true
        }
    }

    // MARK: - GitHub

    /// Repositories, rights and drafts of GitHub accounts. Nil for a backend without them.
    public var gitHubBackend: (any GitHubIntegrationsBackend)? {
        backend as? any GitHubIntegrationsBackend
    }

    /// GitHub's page for choosing which repositories the app may see.
    public var gitHubInstallURL: URL? { GitHubLink.validated(listings[.github]?.installURL) }

    /// Saves a bot's tier together with its repositories. Returns what went wrong, or nil.
    /// Use `setBotAccess` to change the tier alone: that keeps the saved repositories.
    public func setGitHubAccess(
        account: MobileIntegrationAccount,
        botName: String,
        access: MobileIntegrationAccess,
        repos: GitHubRepoChoice
    ) async -> String? {
        guard let gitHubBackend, !isBusy, !pendingBotNames.contains(botName) else {
            return SwarmHubL10n.tr("Another change is being saved. Try again.")
        }
        pendingBotNames.insert(botName)
        defer { pendingBotNames.remove(botName) }
        accountFeedback[account.id] = nil
        do {
            try await gitHubBackend.setGitHubGrant(
                accountID: account.id, botName: botName, access: access, repos: repos
            )
            await refresh(provider: .github)
            return nil
        } catch {
            return Self.userFacingError(error)
        }
    }

    // MARK: - Google OAuth (ASWebAuthenticationSession + Local Loopback Listener + Server Handover)

    public func cancelActiveOAuth() {
        activeListener?.stop()
        activeListener = nil
    }

    /// Runs the full Google sign-in / reconnect / scope-upgrade flow on iPhone:
    /// 1. Binds an ephemeral loopback listener on `127.0.0.1:<random_port>`.
    /// 2. Calls `/api/integrations/{gmail|gdrive|gcal}/oauth/start?callback_port=<port>`.
    /// 3. Strictly validates the start URL and extracts the expected `state`.
    /// 4. Opens `ASWebAuthenticationSession` via `presentAuthSession` while listening for exactly one callback.
    /// 5. Hands `(state, code, error, callback_port)` over the authenticated connection to `POST /api/integrations/google/oauth/complete`.
    /// 6. Stops listening on success, cancel, error, or timeout, then refreshes the provider from the server.
    @discardableResult
    public func runGoogleOAuth(
        provider: MobileIntegrationProvider,
        account: MobileIntegrationAccount? = nil,
        elevated: Bool = true,
        dismissAuthSession: @escaping @MainActor () -> Void = {},
        presentAuthSession: @escaping @MainActor (URL) async -> GoogleOAuthPresentationResult
    ) async -> Bool {
        guard provider.isGoogle, !isBusy, activeOAuthProvider == nil else { return false }
        isBusy = true
        activeOAuthProvider = provider
        clearBanner()
        if let account { accountFeedback[account.id] = nil }

        var handingOver = false
        var listener: GoogleOAuthLoopbackListener?
        defer {
            listener?.stop()
            activeListener = nil
            activeOAuthProvider = nil
            isBusy = false
        }

        do {
            let localListener = try listenerFactory()
            listener = localListener
            activeListener = localListener
            let localPort = localListener.port

            var driveFolderID: String?
            if case .drive(let folder) = account?.defaults {
                driveFolderID = folder
            }
            let reply = try await backend.startGoogleOAuth(
                provider: provider,
                elevated: elevated,
                callbackPort: localPort,
                accountID: account?.id,
                loginHint: account?.name,
                driveFolderID: driveFolderID
            )

            let service: GoogleOAuthService = switch provider {
            case .gmail: .gmail(send: elevated)
            case .drive: .drive(write: elevated)
            case .calendar: .calendar(write: elevated)
            default: .gmail(send: elevated)
            }
            let validated = try GoogleOAuthValidator.validateStart(
                reply,
                service: service,
                localPort: Int(localPort),
                brokerOrigin: brokerOrigin
            )

            let timeout = oauthTimeout
            let listenerTask = Task {
                try await localListener.waitForCallback(expectedState: validated.state, timeout: timeout)
            }

            // The browser sheet closes as soon as the callback arrived or the wait ended,
            // so a timeout never leaves Google's page open with nobody listening.
            let closer = Task {
                _ = await listenerTask.result
                dismissAuthSession()
            }
            defer { closer.cancel() }

            let sessionResult = await presentAuthSession(validated.url)
            // The sheet is gone. A callback that already arrived is kept; nothing else can come,
            // except the one the browser is delivering while it returns to the app.
            if case .completed = sessionResult {
                Task {
                    try? await Task.sleep(for: .seconds(3))
                    localListener.stop()
                }
            } else {
                localListener.stop()
            }

            let callbackPayload: GoogleOAuthCallbackPayload
            do {
                callbackPayload = try await listenerTask.value
            } catch GoogleOAuthListenerError.cancelled {
                switch sessionResult {
                case .completed:
                    setFeedback(SwarmHubL10n.tr("Google sign-in did not complete."), isError: true, for: account)
                case .cancelled:
                    setFeedback(SwarmHubL10n.tr("Sign-in cancelled."), isError: false, for: account)
                case .failed(let reason):
                    setFeedback(reason, isError: true, for: account)
                }
                return false
            }
            handingOver = true

            let completion = try await backend.completeGoogleOAuth(
                state: callbackPayload.state,
                code: callbackPayload.code,
                error: callbackPayload.error,
                callbackPort: localPort
            )
            handingOver = false
            await refresh(provider: provider)

            if completion.ok {
                let connectedEmail = completion.email ?? account?.name ?? provider.displayName
                setFeedback(SwarmHubL10n.tr("%@ is connected.", connectedEmail), isError: false, for: account)
                return true
            } else {
                setFeedback(completion.error ?? SwarmHubL10n.tr("Google sign-in did not complete."), isError: true, for: account)
                return false
            }
        } catch let error as GoogleOAuthValidationError {
            let msg: String = switch error {
            case .invalidLink:
                SwarmHubL10n.tr("The server returned an invalid Google sign-in link. Update the workspace server and try again.")
            case .callbackPort:
                SwarmHubL10n.tr("The server prepared this sign-in for another device. Update the workspace server and try again.")
            }
            setFeedback(msg, isError: true, for: account)
            return false
        } catch let error as GoogleOAuthListenerError {
            let msg: String = switch error {
            case .timedOut: SwarmHubL10n.tr("Google sign-in timed out. Try again.")
            case .cancelled: SwarmHubL10n.tr("Sign-in cancelled.")
            case .bindFailed, .alreadyConsumed: SwarmHubL10n.tr("Sign-in could not start on this iPhone. Try again.")
            }
            setFeedback(msg, isError: error != .cancelled, for: account)
            return false
        } catch {
            // The answer to the hand-over may be lost after the server stored the account: ask it.
            if handingOver { await refresh(provider: provider) }
            if handingOver, Self.isNotFoundError(error) {
                setFeedback(
                    SwarmHubL10n.tr("This workspace server cannot finish Google sign-in from an iPhone yet. Update the workspace server, or connect the account in SwarmHub for Mac."),
                    isError: true,
                    for: account
                )
            } else {
                setFeedback(Self.userFacingError(error), isError: true, for: account)
            }
            return false
        }
    }

    private func setFeedback(_ message: String, isError: Bool, for account: MobileIntegrationAccount?) {
        if let account {
            accountFeedback[account.id] = message
            accountFeedbackIsError[account.id] = isError
        } else {
            bannerMessage = message
            bannerIsError = isError
        }
    }

    // MARK: - Error Classification

    static func isNotFoundError(_ error: Error) -> Bool {
        if case IntegrationsAPIError.olderServer = error { return true }
        if case SwarmHubTransportError.httpStatus(404, _) = error { return true }
        let desc = String(describing: error)
        return desc.contains("http(404,")
    }

    static func isConnectivityError(_ error: Error) -> Bool {
        if case IntegrationsAPIError.offline = error { return true }
        if error is URLError { return true }
        let desc = String(describing: error)
        return desc.contains("unreachable") || desc.contains("timedOut") || desc.contains("connectionLost")
    }

    static func userFacingError(_ error: Error) -> String {
        if let apiError = error as? IntegrationsAPIError, let msg = apiError.errorDescription {
            return msg
        }
        if let transport = error as? SwarmHubTransportError, let msg = transport.errorDescription {
            return msg
        }
        return error.localizedDescription
    }
}
