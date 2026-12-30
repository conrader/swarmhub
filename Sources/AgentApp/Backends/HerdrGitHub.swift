import Foundation
import SwarmHubCore

extension HerdrClient {
    /// GitHub sign-in, repositories, rights and drafts through the client shared with the iPhone app.
    var github: SwarmHubIntegrationsClient<HerdrClient> {
        SwarmHubIntegrationsClient(transport: self)
    }
}

extension IntegrationAccess {
    /// The same tier in the client shared with the iPhone app.
    var shared: MobileIntegrationAccess { MobileIntegrationAccess(wireValue: rawValue) }
}

extension IntegrationAccount {
    init(github account: MobileIntegrationAccount) {
        self.init(
            id: account.id,
            name: account.name,
            enabled: account.enabled,
            updatedMs: account.updatedMs,
            elevatedAccess: false,
            grants: account.grants.reduce(into: [:]) { grants, grant in
                grants[grant.botName] = IntegrationAccess(rawValue: grant.access.rawValue) ?? IntegrationAccess.none
            },
            github: account,
            lastError: account.lastError,
            scopeBadge: account.gitHubAuth.map { SwarmHubL10n.tr($0.labelKey) },
            lastSyncMs: account.lastSyncMs,
            label: account.label
        )
    }

    /// A GitHub bot without repositories: its first tier has to be saved together with them.
    func asksForRepositories(bot: String, access: IntegrationAccess) -> Bool {
        github?.asksForRepositories(botName: bot, access: access.shared) ?? false
    }
}

extension IntegrationListing {
    init(github listing: MobileIntegrationListing) {
        self.init(
            ready: listing.ready,
            vaultReady: listing.vaultReady,
            bots: listing.bots,
            accounts: listing.accounts.map(IntegrationAccount.init(github:)),
            gitHubAppReady: listing.gitHubAppReady,
            gitHubInstallURL: GitHubLink.validated(listing.installURL)
        )
    }
}
