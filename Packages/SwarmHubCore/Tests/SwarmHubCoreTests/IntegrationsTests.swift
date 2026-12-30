import Darwin
import Foundation
import Testing
@testable import SwarmHubCore

// Values below are made up. Secrets are compared as Bool so a failure never prints them.
private let sampleState = OAuthSecretToken("sample-state-1")
private let callback = GoogleOAuthLoopbackListener.callbackPath

private func httpGet(_ port: UInt16, _ target: String, method: String = "GET", headers: [String: String] = [:]) async -> Int? {
    var request = URLRequest(url: URL(string: "http://127.0.0.1:\(port)\(target)")!)
    request.httpMethod = method
    request.timeoutInterval = 5
    for (name, value) in headers { request.setValue(value, forHTTPHeaderField: name) }
    let config = URLSessionConfiguration.ephemeral
    config.connectionProxyDictionary = [:]
    let session = URLSession(configuration: config)
    defer { session.invalidateAndCancel() }
    return ((try? await session.data(for: request))?.1 as? HTTPURLResponse)?.statusCode
}

private func canConnect(host: String, port: UInt16) -> Bool {
    let fd = socket(AF_INET, SOCK_STREAM, 0)
    defer { close(fd) }
    var address = sockaddr_in()
    address.sin_len = UInt8(MemoryLayout<sockaddr_in>.size)
    address.sin_family = sa_family_t(AF_INET)
    address.sin_port = port.bigEndian
    inet_pton(AF_INET, host, &address.sin_addr)
    return withUnsafePointer(to: &address) {
        $0.withMemoryRebound(to: sockaddr.self, capacity: 1) { connect(fd, $0, socklen_t(MemoryLayout<sockaddr_in>.size)) }
    } == 0
}

private func localNetworkAddress() -> String? {
    var list: UnsafeMutablePointer<ifaddrs>?
    guard getifaddrs(&list) == 0 else { return nil }
    defer { freeifaddrs(list) }
    var item = list
    while let current = item {
        defer { item = current.pointee.ifa_next }
        guard let address = current.pointee.ifa_addr, address.pointee.sa_family == UInt8(AF_INET) else { continue }
        var name = [CChar](repeating: 0, count: Int(NI_MAXHOST))
        getnameinfo(address, socklen_t(address.pointee.sa_len), &name, socklen_t(name.count), nil, 0, NI_NUMERICHOST)
        let text = name.withUnsafeBufferPointer { String(cString: $0.baseAddress!) }
        if !text.hasPrefix("127.") { return text }
    }
    return nil
}

@Suite(.serialized) struct GoogleOAuthLoopbackListenerTests {
    private func waiting(
        _ listener: GoogleOAuthLoopbackListener, timeout: Duration = .seconds(10)
    ) -> Task<GoogleOAuthCallbackPayload, Error> {
        Task { try await listener.waitForCallback(expectedState: sampleState, timeout: timeout) }
    }

    @Test func refusesEverythingButTheExpectedCallbackThenStops() async throws {
        let listener = try GoogleOAuthLoopbackListener(completionRedirectURL: nil)
        let port = listener.port
        let wait = waiting(listener)
        #expect(await httpGet(port, "/?state=sample-state-1&code=c") == 404)
        #expect(await httpGet(port, callback + "/more?state=sample-state-1&code=c") == 404)
        #expect(await httpGet(port, callback + "?state=other-state-22&code=c") == 400)
        #expect(await httpGet(port, callback + "?code=c") == 400)
        #expect(await httpGet(port, callback + "?state=sample-state-1&state=sample-state-1&code=c") == 400)
        #expect(await httpGet(port, callback + "?state=sample-state-1&code=c", method: "POST") == 405)
        #expect(await httpGet(port, callback + "?state=sample-state-1&code=c", headers: ["Origin": "https://example.com"]) == 403)
        #expect(await httpGet(port, callback + "?state=sample-state-1&code=sample-code") == 200)

        let payload = try await wait.value
        #expect(payload.state == sampleState)
        #expect(payload.code?.rawValue == "sample-code")
        #expect(!canConnect(host: "127.0.0.1", port: port))
        await #expect(throws: GoogleOAuthListenerError.alreadyConsumed) {
            _ = try await listener.waitForCallback(expectedState: sampleState)
        }
    }

    @Test func listensOnThisDeviceOnly() throws {
        let listener = try GoogleOAuthLoopbackListener()
        defer { listener.stop() }
        #expect(canConnect(host: "127.0.0.1", port: listener.port))
        if let address = localNetworkAddress() {
            #expect(!canConnect(host: address, port: listener.port))
        }
    }

    @Test func timeoutCancelAndStopAllCloseThePort() async throws {
        let timed = try GoogleOAuthLoopbackListener()
        await #expect(throws: GoogleOAuthListenerError.timedOut) {
            _ = try await timed.waitForCallback(expectedState: sampleState, timeout: .milliseconds(200))
        }
        #expect(!canConnect(host: "127.0.0.1", port: timed.port))

        let cancelled = try GoogleOAuthLoopbackListener()
        let wait = waiting(cancelled)
        try await Task.sleep(for: .milliseconds(100))
        wait.cancel()
        await #expect(throws: GoogleOAuthListenerError.cancelled) { _ = try await wait.value }
        #expect(!canConnect(host: "127.0.0.1", port: cancelled.port))

        let unused = try GoogleOAuthLoopbackListener()
        unused.stop()
        #expect(!canConnect(host: "127.0.0.1", port: unused.port))
        await #expect(throws: GoogleOAuthListenerError.cancelled) {
            _ = try await unused.waitForCallback(expectedState: sampleState)
        }
    }

    @Test func secretsNeverPrint() {
        let payload = GoogleOAuthCallbackPayload(state: sampleState, code: OAuthSecretToken("sample-code"), error: nil)
        for text in [String(describing: payload), String(reflecting: payload), "\(sampleState)"] {
            #expect(!text.contains("sample-state-1") && !text.contains("sample-code"))
        }
        var dumped = ""
        dump(payload, to: &dumped)
        #expect(!dumped.contains("sample-state-1") && !dumped.contains("sample-code"))
    }
}

private func startReply(
    port: Int, scopes: [String] = ["gmail.readonly", "gmail.send", "gmail.compose", "userinfo.email"],
    host: String = "accounts.google.com", path: String = "/o/oauth2/v2/auth", challenge: String = "S256",
    redirectHost: String = "127.0.0.1"
) -> GoogleOAuthStartReply {
    var parts = URLComponents()
    parts.scheme = "https"
    parts.host = host
    parts.path = path
    let redirect = "http://\(redirectHost):\(port)\(callback)"
    parts.queryItems = [
        .init(name: "client_id", value: "sample-client"),
        .init(name: "scope", value: scopes.map { "https://www.googleapis.com/auth/" + $0 }.joined(separator: " ")),
        .init(name: "response_type", value: "code"),
        .init(name: "code_challenge_method", value: challenge),
        .init(name: "code_challenge", value: "sample-challenge"),
        .init(name: "state", value: sampleState.rawValue),
        .init(name: "redirect_uri", value: redirect),
    ]
    return GoogleOAuthStartReply(url: parts.string!, redirectUri: redirect)
}

struct GoogleOAuthValidatorTests {
    @Test func acceptsTheExpectedLinkOnly() throws {
        let good = try GoogleOAuthValidator.validateStart(startReply(port: 5001), service: .gmail(send: true), localPort: 5001)
        #expect(good.state == sampleState)
        #expect(throws: GoogleOAuthValidationError.callbackPort) {
            try GoogleOAuthValidator.validateStart(startReply(port: 5001), service: .gmail(send: true), localPort: 5002)
        }
        for bad in [
            startReply(port: 5001, host: "accounts.example.com"),
            startReply(port: 5001, path: "/other"),
            startReply(port: 5001, challenge: "plain"),
            startReply(port: 5001, redirectHost: "localhost"),
            startReply(port: 5001, scopes: ["gmail.readonly", "userinfo.email", "drive"]),
            GoogleOAuthStartReply(url: "http://accounts.google.com/o/oauth2/v2/auth", redirectUri: nil),
        ] {
            #expect(throws: GoogleOAuthValidationError.invalidLink) {
                try GoogleOAuthValidator.validateStart(bad, service: .gmail(send: true), localPort: 5001)
            }
        }
    }
}

private final class MockTransport: SwarmHubHTTPTransport, @unchecked Sendable {
    struct Call { let method: String; let path: String; let body: [String: Any] }
    private let lock = NSLock()
    private var recorded: [Call] = []
    private let reply: @Sendable (SwarmHubEndpoint) throws -> String

    init(_ reply: @escaping @Sendable (SwarmHubEndpoint) throws -> String) { self.reply = reply }
    var calls: [Call] { lock.withLock { recorded } }

    func execute(_ endpoint: SwarmHubEndpoint) async throws -> SwarmHubHTTPResponse {
        let body = endpoint.body.flatMap { try? JSONSerialization.jsonObject(with: $0) as? [String: Any] } ?? [:]
        lock.withLock { recorded.append(Call(method: endpoint.method.rawValue, path: endpoint.path, body: body)) }
        return SwarmHubHTTPResponse(data: Data(try reply(endpoint).utf8), statusCode: 200)
    }
}

private let gmailListing = """
{"oauth_mode":"broker","vault_configured":true,"accounts":[{"id":"a1","email":"person@example.com","enabled":true,
"can_send":false,"last_error":"Sign in again","grants":[{"bot_name":"Builder","access":"read"}]}]}
"""
private let emptyListing = #"{"oauth_mode":"broker","vault_configured":true,"bots":[],"accounts":[]}"#

private func notFound() -> Error { SwarmHubTransportError.httpStatus(404, "Not found") }

@MainActor private func gmailAccount(_ model: IntegrationsViewModel) async throws -> MobileIntegrationAccount {
    await model.loadAll()
    return try #require(model.account(provider: .gmail, id: "a1"))
}

@Suite(.serialized) @MainActor struct IntegrationsViewModelTests {
    private func model(
        timeout: Duration = .seconds(5), _ transport: MockTransport
    ) -> IntegrationsViewModel {
        IntegrationsViewModel(backend: SwarmHubIntegrationsClient(transport: transport), oauthTimeout: timeout)
    }

    private nonisolated static func listing(_ endpoint: SwarmHubEndpoint) -> String {
        endpoint.path.contains("/gmail/") ? gmailListing : emptyListing
    }

    /// Answers the start request with a valid Google link for the port the phone asked for.
    private nonisolated static func start(_ endpoint: SwarmHubEndpoint) throws -> String {
        let items = URLComponents(string: endpoint.path)?.queryItems ?? []
        let port = Int(items.first { $0.name == "callback_port" }?.value ?? "") ?? 0
        let reply = startReply(port: port)
        return String(decoding: try JSONSerialization.data(withJSONObject: ["url": reply.url, "redirect_uri": reply.redirectUri!]), as: UTF8.self)
    }

    private static func port(in url: URL) -> UInt16 {
        let redirect = URLComponents(url: url, resolvingAgainstBaseURL: false)?.queryItems?.first { $0.name == "redirect_uri" }?.value
        return UInt16(URLComponents(string: redirect ?? "")?.port ?? 0)
    }

    @Test func listsAccountsWithTheirRealState() async throws {
        let model = model(MockTransport { Self.listing($0) })
        let account = try await gmailAccount(model)
        #expect(model.loadState == .loaded)
        #expect(account.state == .needsReconnect("Sign in again"))
        #expect(account.access(for: "builder") == .read)
    }

    @Test func offlineAndOlderServerAreDifferentStates() async {
        let older = model(MockTransport { _ in throw notFound() })
        await older.loadAll()
        #expect(older.loadState == .olderServer)
        let offline = model(MockTransport { _ in throw URLError(.notConnectedToInternet) })
        await offline.loadAll()
        guard case .offline = offline.loadState else { Issue.record("expected offline"); return }
    }

    @Test func failedTestIsAnErrorNotASuccess() async throws {
        let model = model(MockTransport {
            $0.path.hasSuffix("/test") ? #"{"ok":false,"error":"Google refused"}"# : Self.listing($0)
        })
        let account = try await gmailAccount(model)
        await model.testAccount(account)
        #expect(model.accountFeedback["a1"] == "Google refused")
        #expect(model.accountFeedbackIsError["a1"] == true)
    }

    @Test func refusedChangesLeaveTheAccountAsTheServerHasIt() async throws {
        let transport = MockTransport {
            if $0.method != .get { throw SwarmHubTransportError.httpStatus(409, "Not now") }
            return Self.listing($0)
        }
        let model = model(transport)
        let account = try await gmailAccount(model)
        await model.setEnabled(account, enabled: false)
        #expect(model.account(provider: .gmail, id: "a1")?.enabled == true)
        #expect(model.accountFeedbackIsError["a1"] == true)
        await model.setBotAccess(account: account, botName: "Builder", access: .none)
        #expect(model.account(provider: .gmail, id: "a1")?.access(for: "Builder") == .read)
        #expect(await model.disconnectAccount(account) == false)
        #expect(model.account(provider: .gmail, id: "a1") != nil)
        #expect(model.bannerMessage == nil)
        #expect(transport.calls.contains { $0.method == "DELETE" && $0.path == "/api/integrations/gmail/accounts/a1" })
    }

    @Test func signInHandsTheCallbackToTheServerAndStopsListening() async throws {
        let transport = MockTransport {
            if $0.path.contains("/oauth/start") { return try Self.start($0) }
            if $0.path.hasSuffix("/oauth/complete") { return #"{"ok":true,"provider":"gmail","account_id":"a1","email":"person@example.com"}"# }
            return Self.listing($0)
        }
        let model = model(transport)
        let account = try await gmailAccount(model)
        var port: UInt16 = 0
        let done = await model.runGoogleOAuth(provider: .gmail, account: account) { url in
            port = Self.port(in: url)
            _ = await httpGet(port, callback + "?state=\(sampleState.rawValue)&code=sample-code")
            return .cancelled // the sheet was closed after the callback had arrived
        }
        #expect(done)
        #expect(model.accountFeedbackIsError["a1"] == false)
        let start = try #require(transport.calls.first { $0.path.contains("/oauth/start") })
        #expect(start.path.contains("send=1") && start.path.contains("account_id=a1"))
        let complete = try #require(transport.calls.first { $0.path == "/api/integrations/google/oauth/complete" })
        #expect(complete.method == "POST" && complete.body["callback_port"] as? Int == Int(port))
        #expect(complete.body["state"] as? String == sampleState.rawValue && complete.body["code"] as? String == "sample-code")
        #expect(!canConnect(host: "127.0.0.1", port: port))
        #expect(!model.isBusy && model.activeOAuthProvider == nil)
    }

    @Test func olderServerWithoutTheHandOverSaysSo() async throws {
        let model = model(MockTransport {
            if $0.path.contains("/oauth/start") { return try Self.start($0) }
            if $0.path.hasSuffix("/oauth/complete") { throw notFound() }
            return Self.listing($0)
        })
        let account = try await gmailAccount(model)
        let done = await model.runGoogleOAuth(provider: .gmail, account: account) { url in
            _ = await httpGet(Self.port(in: url), callback + "?state=\(sampleState.rawValue)&code=sample-code")
            return .completed
        }
        #expect(!done)
        #expect(model.accountFeedbackIsError["a1"] == true)
        #expect(model.accountFeedback["a1"]?.contains("SwarmHub") == true)
    }

    @Test func cancelAndTimeoutNeverReachTheServerAndClosePort() async throws {
        let transport = MockTransport { $0.path.contains("/oauth/start") ? try Self.start($0) : Self.listing($0) }
        let model = model(timeout: .milliseconds(300), transport)
        let account = try await gmailAccount(model)
        var port: UInt16 = 0
        #expect(await model.runGoogleOAuth(provider: .gmail, account: account) { port = Self.port(in: $0); return .cancelled } == false)
        #expect(model.accountFeedbackIsError["a1"] == false)
        #expect(!canConnect(host: "127.0.0.1", port: port))

        // The browser stays open until the model closes it, which it does when the wait ends.
        let (closed, close) = AsyncStream<Void>.makeStream()
        let done = await model.runGoogleOAuth(
            provider: .gmail, account: account, dismissAuthSession: { close.finish() }
        ) { url in
            port = Self.port(in: url)
            for await _ in closed {}
            return .cancelled
        }
        #expect(!done)
        #expect(model.accountFeedbackIsError["a1"] == true)
        #expect(!canConnect(host: "127.0.0.1", port: port))
        #expect(!transport.calls.contains { $0.path.hasSuffix("/oauth/complete") })
    }
}

struct IntegrationsTextTests {
    /// Every fixed text of the screens and the model has an entry in the shared table.
    @Test func everyTextIsInTheTable() throws {
        let packages = URL(fileURLWithPath: #filePath)
            .deletingLastPathComponent().deletingLastPathComponent().deletingLastPathComponent().deletingLastPathComponent()
        let english = try #require(SwarmHubL10n.bundle(forLocale: "en"))
        var keys: Set<String> = []
        for file in ["SwarmHubUI/Sources/SwarmHubUI/SharedIntegrationsViews.swift",
                     "SwarmHubUI/Sources/SwarmHubUI/SharedGitHubViews.swift",
                     "SwarmHubUI/Sources/SwarmHubUI/SharedGitHubDraftViews.swift",
                     "SwarmHubCore/Sources/SwarmHubCore/GitHubSignInModel.swift",
                     "SwarmHubCore/Sources/SwarmHubCore/IntegrationsViewModel.swift",
                     "SwarmHubCore/Sources/SwarmHubCore/IntegrationsAPIClient.swift"] {
            let source = try String(contentsOf: packages.appendingPathComponent(file), encoding: .utf8)
            for match in source.matches(of: /\.tr(?:Count|PairCount|String)?\("([^"\\]+)"/) { keys.insert(String(match.1)) }
        }
        for provider in MobileIntegrationProvider.allCases {
            keys.insert(provider.summaryKey)
            if let key = provider.macOnlyConnectReasonKey { keys.insert(key) }
            for access in MobileIntegrationAccess.allCases { keys.insert(access.labelKey(for: provider)) }
        }
        keys.formUnion([GitHubAuthKind.app, .pat].map(\.labelKey))
        keys.formUnion(["comment", "review_reply", "review_comment", "issue_create", "pr_create", "unsupported"]
            .compactMap(GitHubDraftAction.init(rawValue:)).flatMap { [$0.labelKey, $0.approveKey] })
        keys.formUnion([GitHubDraftStatus.pending, .approved, .sending, .sent, .rejected, .failed, .unknown].map(\.labelKey))
        keys.formUnion(["Copied", "Copy code", "Private", "Public", "Replace token", "Reconnect", "Choose repositories",
                          "Reject", "Dismiss"])
        #expect(keys.count > 100)
        for key in keys {
            #expect(english.localizedString(forKey: key, value: "\u{1}", table: nil) != "\u{1}", "Missing text: \(key)")
        }
    }
}
