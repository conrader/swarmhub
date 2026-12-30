import Foundation
import SwarmHubCore
import Testing
@testable import AgentApp

@MainActor @Suite struct GitHubIntegrationTests {
    private func listing(status: String) -> [String: Any] {
        [
            "app_configured": true, "install_url": "https://github.com/apps/sample/installations/new",
            "vault_configured": true, "bots": [["id": "b1", "name": "Builder"]],
            "accounts": [[
                "id": "g1", "github_user_id": 7, "login": "sample-user", "label": "Work", "auth_kind": "app",
                "enabled": true, "status": status, "created_ms": 1, "updated_ms": 2,
                "grants": ["Builder": [
                    "access": "comment", "repo_scope": "selected", "repos": [["id": 11, "full_name": "sample/one"]],
                ]],
            ] as [String: Any]],
        ]
    }

    @Test(arguments: ["connected", "needs_install", "needs_reconnect"])
    func loadsAccountsWithTheirRepositories(_ status: String) async throws {
        let reply = try JSONSerialization.data(withJSONObject: listing(status: status))
        let fixture = MockHTTPProtocol.serve { _ in (200, reply) }
        let client = HerdrClient(baseURL: URL(string: "https://\(fixture.host)")!, token: "fixture", session: fixture.session)
        let listing = try await client.integrationAccounts(.github)
        #expect(listing.gitHubAppReady && listing.gitHubInstallURL != nil && listing.bots == ["Builder"])
        let account = try #require(listing.accounts.first)
        #expect(account.name == "@sample-user" && !account.isGoogle)
        #expect(account.isConnected == (status == "connected"))
        #expect((account.connectionIssue == nil) == (status == "connected"))
        #expect(account.access(for: "builder") == .comment)
        #expect(!account.asksForRepositories(bot: "Builder", access: .write))
        #expect(account.asksForRepositories(bot: "Reviewer", access: .read))
        // A bot without repositories cannot be given a tier in bulk.
        #expect(IntegrationBotAccessPlan.grantReadToUngranted(for: ["Reviewer"], in: account).isEmpty)
        #expect(IntegrationProvider.github.accessChoices(for: account, current: .none) == [.none, .read, .comment, .write])
    }

    @Test func disconnectReturnsWhereToRevoke() async throws {
        let fixture = MockHTTPProtocol.serve { request in
            request.httpMethod == "DELETE"
                ? (200, ["deleted": true, "id": "g1", "revoke_url": "https://github.com/settings/apps/authorizations"])
                : (404, [:])
        }
        let client = HerdrClient(baseURL: URL(string: "https://\(fixture.host)")!, token: "fixture", session: fixture.session)
        let url = try await client.disconnectIntegration(.github, id: "g1")
        #expect(url?.absoluteString == "https://github.com/settings/apps/authorizations")
    }

    @Test func detectsGitHubWithoutChangingOtherBrands() {
        #expect(ChannelBrand.detect(channel: "GitHub", from: nil, isEmail: false) == .github)
        #expect(ChannelBrand.detect(channel: "Slack", from: nil, isEmail: false) == .slack)
    }

    @Test func approvalCardsAreNotRepliesInTheChat() async throws {
        let store = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
        let bot = Bot(name: "Builder", backend: .herdr)
        let http = MockHTTPProtocol.serve { request in
            switch request.url?.path {
            case "/api/workspace": return (200, ["core": "c1", "agents": [], "templates": []])
            case "/api/bots": return (200, ["bots": []])
            case let path? where path.hasSuffix("/journal"):
                return (200, [
                    "session": ["core": "c1", "address": "a1", "created_ms": 1],
                    "items": [
                        ["id": 300, "kind": "task", "state": "sent", "text": "Review the change", "at_ms": 1_700_000_001_000,
                         "is_user_message": true],
                        ["id": 301, "kind": "reply", "state": "received", "text": "Comment on sample/one#12",
                         "detail": "github_draft", "at_ms": 1_700_000_002_000],
                        ["id": 302, "kind": "reply", "state": "received", "text": "The comment waits for you.",
                         "at_ms": 1_700_000_003_000],
                    ],
                    "before": NSNull(), "more": false,
                ])
            default: return (404, [:])
            }
        }
        let server = HerdrServer(id: HerdrServer.defaultID, name: "Sample", kind: .address, address: "http://\(http.host)")
        store.saveHerdrServer(server, token: "fixture")
        store.herdrClientSetup = { $0.session = http.session }
        store.bots = [bot]
        #expect(await store.reconcileBotJournal(for: bot, force: true))
        let replies = bot.messages.filter { $0.role == .assistant }.map(\.content)
        #expect(replies == ["The comment waits for you."])
    }
}
