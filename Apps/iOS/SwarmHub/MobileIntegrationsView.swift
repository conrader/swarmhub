import AuthenticationServices
import SwarmHubCore
import SwarmHubUI
import SwiftUI
import UIKit

/// Settings → Integrations: the accounts the workspace server holds, and Google sign-in on the phone.
struct MobileIntegrationsView: View {
    let connection: UUID

    @Environment(MobileStore.self) private var store
    @State private var model: IntegrationsViewModel?
    @State private var modelConnection: UUID?
    @State private var browser = GoogleSignInBrowser()
    @State private var selected: IntegrationRoute?

    var body: some View {
        Group {
            if let model {
                MobileIntegrationsListContent(
                    viewModel: model,
                    onSelectAccount: { selected = IntegrationRoute(provider: $0.provider, accountID: $0.id) },
                    onConnectGoogle: { provider, elevated in
                        signIn(model, provider: provider, account: nil, elevated: elevated)
                    }
                )
                .refreshable { await model.loadAll() }
                .navigationDestination(item: $selected) { route in
                    MobileIntegrationAccountView(model: model, route: route) { account, elevated in
                        signIn(model, provider: account.provider, account: account, elevated: elevated)
                    }
                }
            } else {
                ProgressView()
            }
        }
        .navigationTitle(L10n.tr("Integrations"))
        .navigationBarTitleDisplayMode(.inline)
        .task(id: connection) {
            if modelConnection != connection {
                model = store.integrationsModel(for: connection)
                modelConnection = connection
            }
            await model?.loadAll()
        }
        .onChange(of: store.connectionID) {
            // The phone was paired with another server: this sign-in no longer has anywhere to go.
            model?.cancelActiveOAuth()
            browser.dismiss()
        }
    }

    private func signIn(
        _ model: IntegrationsViewModel,
        provider: MobileIntegrationProvider,
        account: MobileIntegrationAccount?,
        elevated: Bool
    ) {
        let browser = browser
        Task {
            await model.runGoogleOAuth(
                provider: provider,
                account: account,
                elevated: elevated,
                dismissAuthSession: { browser.dismiss() },
                presentAuthSession: { await browser.present($0) }
            )
        }
    }
}

private struct IntegrationRoute: Hashable {
    let provider: MobileIntegrationProvider
    let accountID: String
}

private struct MobileIntegrationAccountView: View {
    let model: IntegrationsViewModel
    let route: IntegrationRoute
    let onReconnect: (MobileIntegrationAccount, Bool) -> Void

    @Environment(\.dismiss) private var dismiss
    @State private var showsBotAccess = false

    var body: some View {
        MobileIntegrationDetailContent(
            viewModel: model,
            provider: route.provider,
            accountID: route.accountID,
            onReconnectGoogle: onReconnect,
            onManageBotAccess: { _ in showsBotAccess = true },
            onAccountRemoved: { dismiss() }
        )
        .refreshable { await model.refresh(provider: route.provider) }
        .navigationTitle(route.provider.displayName)
        .navigationBarTitleDisplayMode(.inline)
        .navigationDestination(isPresented: $showsBotAccess) {
            MobileBotAccessContent(viewModel: model, provider: route.provider, accountID: route.accountID)
                .navigationTitle(SwarmHubL10n.tr("Bot Access"))
                .navigationBarTitleDisplayMode(.inline)
        }
    }
}

/// Shows Google's own page in the system's sign-in sheet. The app never sees what is typed there.
@MainActor
private final class GoogleSignInBrowser: NSObject, ASWebAuthenticationPresentationContextProviding {
    private var session: ASWebAuthenticationSession?
    private var pending: CheckedContinuation<GoogleOAuthPresentationResult, Never>?
    private var background: UIBackgroundTaskIdentifier = .invalid

    func present(_ url: URL) async -> GoogleOAuthPresentationResult {
        finish(.cancelled)
        return await withCheckedContinuation { continuation in
            pending = continuation
            // Opening an authenticator app for a moment must not cut off the local listener.
            background = UIApplication.shared.beginBackgroundTask { [weak self] in
                MainActor.assumeIsolated { self?.endBackground() }
            }
            let session = ASWebAuthenticationSession(url: url, callbackURLScheme: "swarmhub") { @Sendable [weak self] _, error in
                let code = (error as? ASWebAuthenticationSessionError)?.code
                let failed = error != nil
                Task { @MainActor in
                    if !failed {
                        self?.finish(.completed)
                    } else if code == .canceledLogin {
                        self?.finish(.cancelled)
                    } else {
                        self?.finish(.failed(SwarmHubL10n.tr("Sign-in could not start on this iPhone. Try again.")))
                    }
                }
            }
            session.presentationContextProvider = self
            self.session = session
            if !session.start() {
                finish(.failed(SwarmHubL10n.tr("Sign-in could not start on this iPhone. Try again.")))
            }
        }
    }

    /// Closes the sheet. The system does not promise to report a cancel it did not start, so this does.
    func dismiss() {
        session?.cancel()
        finish(.cancelled)
    }

    private func finish(_ result: GoogleOAuthPresentationResult) {
        session = nil
        endBackground()
        let waiting = pending
        pending = nil
        waiting?.resume(returning: result)
    }

    private func endBackground() {
        guard background != .invalid else { return }
        UIApplication.shared.endBackgroundTask(background)
        background = .invalid
    }

    func presentationAnchor(for session: ASWebAuthenticationSession) -> ASPresentationAnchor {
        let scenes = UIApplication.shared.connectedScenes.compactMap { $0 as? UIWindowScene }
        let scene = scenes.first { $0.activationState == .foregroundActive } ?? scenes.first
        return scene?.keyWindow ?? scene.map(ASPresentationAnchor.init(windowScene:)) ?? ASPresentationAnchor()
    }
}
