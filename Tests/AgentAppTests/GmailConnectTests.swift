import AppKit
import Foundation
import Testing
@testable import AgentApp

struct GmailConnectTests {
    fileprivate static let callback = "http://127.0.0.1:8787/api/integrations/google/oauth/callback"

    fileprivate static func address(send: Bool) -> String {
        let prefix = "https%3A%2F%2Fwww.googleapis.com%2Fauth%2F"
        return "https://accounts.google.com/o/oauth2/v2/auth?client_id=fixture"
            + "&redirect_uri=http%3A%2F%2F127.0.0.1%3A8787%2Fapi%2Fintegrations%2Fgoogle%2Foauth%2Fcallback"
            + "&response_type=code&access_type=offline&prompt=consent&state=fixture"
            + "&code_challenge=fixture&code_challenge_method=S256"
            + "&scope=\(prefix)gmail.readonly+\(prefix)userinfo.email" + (send ? "+\(prefix)gmail.send" : "")
    }

    @Test(arguments: [true, false])
    func startAlwaysRequestsReadOnly(_ elevated: Bool) async throws {
        let address = Self.address(send: false)
        let fixture = MockHTTPProtocol.serve { _ in
            (200, ["url": address, "redirect_uri": Self.callback])
        }
        let client = HerdrClient(baseURL: URL(string: "https://\(fixture.host):8787")!, token: "fixture", session: fixture.session)
        let url = try await client.integrationOAuthURL(.gmail, elevated: elevated, driveFolderID: nil)
        #expect(url.absoluteString == address)
        let requests = MockHTTPProtocol.recorded(fixture.host)
        #expect(requests.count == 1)
        #expect(requests.first?.url?.path == "/api/integrations/gmail/oauth/start")
        #expect(requests.first?.url?.query == "label=&send=0")
        #expect(requests.first?.timeoutInterval == 10)
    }

    @Test(arguments: ["http", "https"])
    func implicitPortRejectsUnrelatedCallback(_ scheme: String) async {
        let fixture = MockHTTPProtocol.serve { _ in
            (200, ["url": Self.address(send: false), "redirect_uri": Self.callback])
        }
        let client = HerdrClient(baseURL: URL(string: "\(scheme)://\(fixture.host)")!, token: "fixture", session: fixture.session)
        await #expect(throws: HerdrGmail.AuthorizationError.callbackPort) {
            try await client.gmailOAuthStart(label: "")
        }
    }

    @Test func rejectsInvalidBrowserDestinationsAndUnexpectedGrants() {
        let valid = Self.address(send: false)
        for address in [
            valid.replacingOccurrences(of: "https://", with: "http://"),
            valid.replacingOccurrences(of: "accounts.google.com", with: "accounts.google.com.example.test"),
            valid.replacingOccurrences(of: "accounts.google.com", with: "user@accounts.google.com"),
            valid.replacingOccurrences(of: "/v2/auth", with: "/v2/other"),
            valid.replacingOccurrences(of: "127.0.0.1", with: "example.test"),
            valid + "&state=duplicate", valid + "#other", Self.address(send: true),
        ] {
            let reply = HerdrGmail.OAuthStart(url: address, redirectUri: Self.callback, scopes: nil)
            #expect(throws: HerdrGmail.AuthorizationError.invalidLink) {
                try HerdrGmail.authorizationURL(reply, localPort: 8787)
            }
        }
        let reply = HerdrGmail.OAuthStart(url: valid, redirectUri: Self.callback, scopes: nil)
        #expect(throws: HerdrGmail.AuthorizationError.callbackPort) {
            try HerdrGmail.authorizationURL(reply, localPort: 49152)
        }
    }

    @Test func brokerRequiresTrustedHTTPSOriginAndMatchingCallback() throws {
        let origin = "https://oauth.example.test:9443"
        let address = Self.address(send: false).replacingOccurrences(
            of: "https://accounts.google.com/o/oauth2/v2/auth?client_id=fixture&",
            with: origin + "/v1/google/oauth/start?")
        let reply = HerdrGmail.OAuthStart(url: address, redirectUri: Self.callback, scopes: nil)
        #expect(try HerdrGmail.authorizationURL(reply, localPort: 8787, brokerOrigin: origin).absoluteString == address)
        for other in ["https://oauth.example.test", "https://other.example.test:9443", "http://oauth.example.test:9443", "off"] {
            #expect(throws: HerdrGmail.AuthorizationError.invalidLink) {
                try HerdrGmail.authorizationURL(reply, localPort: 8787, brokerOrigin: other)
            }
        }
        #expect(throws: HerdrGmail.AuthorizationError.callbackPort) {
            try HerdrGmail.authorizationURL(reply, localPort: 8788, brokerOrigin: origin)
        }
    }

    @Test func googleModesOverrideLegacyReadiness() {
        #expect(IntegrationListing.googleReady(mode: "broker", legacy: false))
        #expect(IntegrationListing.googleReady(mode: "custom", legacy: false))
        #expect(!IntegrationListing.googleReady(mode: "unconfigured", legacy: true))
        #expect(IntegrationListing.googleReady(mode: nil, legacy: true))
    }

    @Test func setupAndRetryGuidance() {
        var listing = IntegrationListing(ready: false, vaultReady: false, accounts: [])
        #expect(GmailConnect.setupNotice(listing)?.contains("Vault") == true)
        listing.vaultReady = true
        #expect(GmailConnect.setupNotice(listing)?.contains("Use custom Google OAuth") == true)
        #expect(GmailConnect.setupNotice(IntegrationListing(ready: true, accounts: [])) == nil)
        #expect(GmailConnect.failureNotice(URLError(.timedOut)).contains("try Connect again"))
        #expect(!GmailConnect.failureNotice(HerdrClient.Failure.http(409, "private")).contains("private"))
    }

    @Test(arguments: [IntegrationProvider.gmail, .drive])
    func repairedAccountKeepsItsIDAndHealthyAccountsDoNotFinishAnotherConnection(_ provider: IntegrationProvider) {
        let healthy = IntegrationAccount(id: "first", name: "First", enabled: true, updatedMs: 1,
                                         elevatedAccess: false, grants: ["Bot": .read])
        var expired = IntegrationAccount(id: "second", name: "Second", enabled: true, updatedMs: 1,
                                         elevatedAccess: false, grants: [:], lastError: "Expired")
        let goal = IntegrationOAuthGoal.connect(provider, listing: IntegrationListing(ready: true, accounts: [healthy, expired]))
        #expect(!goal.isComplete(in: [healthy, expired]))
        #expect(!goal.isComplete(in: [healthy]))
        let upgrade = IntegrationOAuthGoal.elevatedAccess(accountID: expired.id)
        expired.lastError = nil
        #expect(!upgrade.isComplete(in: [healthy, expired]))
        #expect(goal.isComplete(in: [healthy, expired]))
        #expect(!IntegrationOAuthGoal.connect(provider, listing: IntegrationListing(ready: true, accounts: [healthy])).isComplete(in: [healthy]))
    }
}

@Suite(.serialized) @MainActor
struct GmailMountedTests {
    enum Scenario: CaseIterable, Sendable {
        case missingVault, missingOAuth, cancel, timeout, rejected, unexpectedSend, cancelBrowser, repair
    }

    @Test(arguments: Scenario.allCases)
    func connectWhileDriveIsPending(_ scenario: Scenario) async throws {
        let gmail = "/api/integrations/gmail/accounts"
        let drive = "/api/integrations/gdrive/accounts"
        let start = "/api/integrations/gmail/oauth/start"
        let address = GmailConnectTests.address(send: scenario == .unexpectedSend).replacingOccurrences(of: "8787", with: "80")
        let callback = GmailConnectTests.callback.replacingOccurrences(of: "8787", with: "80")
        let fixture = ServerFixture { request in
            guard let url = request.url, let host = url.host else { return (404, [:]) }
            switch url.path {
            case drive:
                return (200, MockHTTPProtocol.PendingResponse())
            case gmail:
                let reads = MockHTTPProtocol.recorded(host).filter { $0.url?.path == gmail }.count
                if reads == 2, scenario == .cancel { return (200, MockHTTPProtocol.PendingResponse()) }
                let account = IntegrationsHubTests.googleAccount(id: "same", lastError: reads < 3 ? "Expired" : "")
                var listing = IntegrationsHubTests.integrationResponse(accounts: scenario == .repair ? [account] : [])
                listing["vault_configured"] = scenario != .missingVault
                listing["oauth_configured"] = scenario != .missingOAuth
                return (200, listing)
            case start:
                if scenario == .timeout { return (0, URLError(.timedOut)) }
                return (200, ["url": address, "redirect_uri": callback, "scopes": "readonly"])
            case "/api/integrations/gcal/accounts", "/api/integrations/whatsapp/accounts":
                return (200, IntegrationsHubTests.integrationResponse(accounts: []))
            default:
                return (404, [:])
            }
        }
        var opened: [URL] = []
        let hub = IntegrationsHubView(openBrowser: { url in
            opened.append(url)
            return scenario == .repair || scenario == .cancelBrowser
        })
        try await withAccessibleBlock(hub, fixture: fixture, size: .init(width: 700, height: 560)) { host in
            @MainActor func connect() -> AnyObject? { element("integrations.connect.gmail", role: .button, in: host) }
            try await waitUntil(timeout: .seconds(5)) {
                fixture.paths.contains(drive) && connect()?.isAccessibilityEnabled?() == true
            }
            if scenario == .repair {
                let initial = try await mountedText(host)
                #expect(initial.contains("Needs attention"))
            }
            let button = try #require(connect())
            #expect(button.accessibilityIdentifier?() == "integrations.connect.gmail")
            #expect(element("integrations.connect.drive", in: host)?.isAccessibilityEnabled?() == false)
            try #require(button.accessibilityPerformPress?() == true)
            try await waitUntil(timeout: .seconds(5)) { fixture.paths.filter { $0 == gmail }.count >= 2 }

            let message: String
            switch scenario {
            case .cancel, .cancelBrowser:
                if scenario == .cancelBrowser {
                    try await waitUntil(timeout: .seconds(5)) { fixture.paths.filter { $0 == gmail }.count >= 3 }
                }
                let progress = try await mountedText(host)
                if scenario == .cancel {
                    #expect(progress.contains("Starting Gmail connection"))
                    #expect(connect()?.isAccessibilityEnabled?() == false)
                } else {
                    #expect(progress.contains("Finish Gmail authorization"))
                }
                let cancel = try #require(element("Cancel", role: .button, in: host))
                try #require(cancel.accessibilityPerformPress?() == true)
                message = "Checking connections"
            case .unexpectedSend: message = "invalid Gmail authorization"
            case .missingVault: message = "configure Vault"
            case .missingOAuth: message = "Use custom Google OAuth"
            case .timeout: message = "try Connect again"
            case .rejected: message = "open your browser"
            case .repair:
                try await waitUntil(timeout: .seconds(5)) { fixture.store.integrationStatusServer == fixture.server }
                message = "same@example.test"
            }
            if scenario != .repair {
                try await waitUntil(timeout: .seconds(5)) { connect()?.isAccessibilityEnabled?() == true }
            }
            let text = try await mountedText(host)
            #expect(text.contains(message))
            #expect(!text.contains("Starting Gmail") && !text.contains("Finish Gmail"))
            if scenario == .repair {
                #expect(connect() == nil)
                #expect(!text.contains("Needs attention"))
            }
            let starts = MockHTTPProtocol.recorded(fixture.host).filter { $0.url?.path == start }
            let opensBrowser = scenario == .repair || scenario == .rejected || scenario == .cancelBrowser
            let startsOAuth = opensBrowser || scenario == .timeout || scenario == .unexpectedSend
            #expect(starts.count == (startsOAuth ? 1 : 0))
            for request in starts {
                #expect(request.url?.query == "label=&send=0")
            }
            #expect(opened.map(\.absoluteString) == (opensBrowser ? [address] : []))
            #expect(opened.allSatisfy { !$0.absoluteString.contains("gmail.send") })
        }
    }
}

struct HerdrGmailOAuthTests {
    @Test func rejectsCallbackAfterTunnelReplacement() async throws {
        let fixture = MockHTTPProtocol.serve { _ in
            (200, ["url": GmailConnectTests.address(send: false), "redirect_uri": GmailConnectTests.callback])
        }
        let log = MockHTTPProtocol.log(fixture.host)
        let client = HerdrClient(baseURL: URL(string: "http://\(fixture.host):8787")!, token: "fixture",
                                 session: fixture.session, prepare: { log.all.isEmpty ? 8787 : 54321 })
        await #expect(throws: HerdrGmail.AuthorizationError.callbackPort) {
            try await client.gmailOAuthStart(label: "")
        }
    }

    @Test func googleStartsUseConnectedTunnelPortAndRejectMismatches() async throws {
        for host in ["127.0.0.1", "localhost"] {
            let fixture = MockHTTPProtocol.serve(host: host) { request in
                let query = request.url.flatMap { URLComponents(url: $0, resolvingAgainstBaseURL: false) }?.queryItems
                let label = query?.first { $0.name == "label" }?.value
                let port = label == "legacy" ? "8787" : "54321"
                return (200, [
                    "url": GmailConnectTests.address(send: false).replacingOccurrences(of: "8787", with: port),
                    "redirect_uri": GmailConnectTests.callback.replacingOccurrences(of: "8787", with: port),
                    "scopes": "read",
                ])
            }
            let client = HerdrClient(baseURL: URL(string: "http://\(host):8787")!, token: "fixture",
                                     session: fixture.session, prepare: { 54321 })
            _ = try await client.gmailOAuthStart(label: "")
            _ = try await client.gdriveOAuthStart(label: "", write: true, rootFolderId: "folder")
            _ = try await client.gcalStartOAuth(label: "", write: false)
            await #expect(throws: HerdrGmail.AuthorizationError.callbackPort) {
                try await client.gmailOAuthStart(label: "legacy")
            }
            await #expect(throws: HerdrGmail.AuthorizationError.callbackPort) {
                try await client.gdriveOAuthStart(label: "legacy", write: false, rootFolderId: nil)
            }
            await #expect(throws: HerdrGmail.AuthorizationError.callbackPort) {
                try await client.gcalStartOAuth(label: "legacy", write: false)
            }
            let requests = MockHTTPProtocol.recorded(host)
            #expect(requests.count == 6)
            for request in requests {
                let url = try #require(request.url)
                #expect(url.port == 54321)
                let items = URLComponents(url: url, resolvingAgainstBaseURL: false)?.queryItems
                #expect(items?.filter { $0.name == "callback_port" }.compactMap(\.value) == ["54321"])
            }
        }
    }
}
