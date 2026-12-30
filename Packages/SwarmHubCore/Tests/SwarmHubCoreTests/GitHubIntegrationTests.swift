import Foundation
import Testing
@testable import SwarmHubCore

// Every name, number and token below is made up.
private final class GitHubServer: SwarmHubHTTPTransport, @unchecked Sendable {
    struct Call { let method: String; let path: String; let body: [String: Any] }
    private let lock = NSLock()
    private var recorded: [Call] = []
    private var replies: [String: [Result<String, Error>]]

    /// Answers `METHOD path` in order; the last answer repeats.
    init(_ replies: [String: [Result<String, Error>]]) { self.replies = replies }

    var calls: [Call] { lock.withLock { recorded } }
    func calls(_ method: String, _ suffix: String) -> [Call] {
        calls.filter { $0.method == method && $0.path.hasSuffix(suffix) }
    }

    func execute(_ endpoint: SwarmHubEndpoint) async throws -> SwarmHubHTTPResponse {
        let body = endpoint.body.flatMap { try? JSONSerialization.jsonObject(with: $0) as? [String: Any] } ?? [:]
        let answer: Result<String, Error> = lock.withLock {
            recorded.append(Call(method: endpoint.method.rawValue, path: endpoint.path, body: body))
            let key = "\(endpoint.method.rawValue) \(endpoint.path)"
            guard let queue = replies[key], let first = queue.first else {
                return .failure(SwarmHubTransportError.httpStatus(404, "Not found"))
            }
            if queue.count > 1 { replies[key] = Array(queue.dropFirst()) }
            return first
        }
        return SwarmHubHTTPResponse(data: Data(try answer.get().utf8), statusCode: 200)
    }
}

/// Keeps the requests named in `held` open until the test answers them, also after they were cancelled, like an
/// answer that was already on its way. Everything else is answered at once.
private actor HeldServer: SwarmHubHTTPTransport {
    private let held: Set<String>
    private var waiting: [String: [CheckedContinuation<String, any Error>]] = [:]

    init(held: Set<String>) { self.held = held }

    func execute(_ endpoint: SwarmHubEndpoint) async throws -> SwarmHubHTTPResponse {
        let key = "\(endpoint.method.rawValue) \(endpoint.path)"
        guard held.contains(key) else { return SwarmHubHTTPResponse(data: Data("{}".utf8), statusCode: 200) }
        let text: String = try await withCheckedThrowingContinuation { waiting[key, default: []].append($0) }
        return SwarmHubHTTPResponse(data: Data(text.utf8), statusCode: 200)
    }

    /// Returns once `key` was requested and is not answered yet.
    func arrival(_ key: String) async throws {
        for _ in 0..<5_000 {
            if waiting[key]?.isEmpty == false { return }
            try await Task.sleep(for: .milliseconds(1))
        }
        throw URLError(.timedOut)
    }

    /// Answers the oldest open request for `key`.
    func answer(_ key: String, _ result: Result<String, any Error>) async throws {
        try await arrival(key)
        waiting[key]?.removeFirst().resume(with: result)
    }
}

@MainActor private final class Counter { var count = 0 }

private let root = "/api/integrations/github"

private func listing(status: String = "connected", auth: String = "app") -> String {
    """
    {"app_configured":true,"install_url":"https://github.com/apps/sample/installations/new","vault_configured":true,
    "bots":[{"id":"b1","name":"Builder"},{"id":"b2","name":"Reviewer"}],
    "accounts":[{"id":"g1","github_user_id":7,"login":"sample-user","label":"Work","auth_kind":"\(auth)","enabled":true,
    "status":"\(status)","last_sync_ms":null,"last_error":null,"created_ms":1,"updated_ms":2,
    "grants":{"Builder":{"access":"comment","repo_scope":"selected","repos":[{"id":11,"full_name":"sample/one"}]},
    "Reviewer":{"access":"none","repo_scope":"selected","repos":[]}}}]}
    """
}

private func attempt(_ state: String, account: String? = nil, error: String? = nil) -> String {
    let quoted = { (text: String?) in text.map { "\"\($0)\"" } ?? "null" }
    return """
    {"attempt_id":"t1","state":"\(state)","user_code":"ABCD-1234","verification_uri":"https://github.com/login/device",
    "expires_at_ms":9000000000000,"interval_ms":5000,"account_id":\(quoted(account)),"error":\(quoted(error))}
    """
}

private func draft(
    status: String = "pending", digest: String = "d1", body: String = "Looks good", action: String = "comment",
    id: String = "dr1", bot: String = "Builder", repo: String = "sample/one", number: Int = 12, error: String? = nil,
    created: Int = 1
) -> String {
    """
    {"id":"\(id)","account_id":"g1","account_login":"sample-user","bot_name":"\(bot)","repo_id":11,
    "repo_full_name":"\(repo)","repo_private":true,"action":"\(action)","number":\(number),"reply_to":null,"title":null,
    "body":"\(body)","base":null,"head":null,"payload_digest":"\(digest)","expected_head_sha":null,"card_id":3,
    "status":"\(status)","provider_id":null,"provider_url":null,"decided_by":null,
    "error":\(error.map { "\"\($0)\"" } ?? "null"),"created_ms":\(created),"updated_ms":2}
    """
}

private func decoded(_ json: String) throws -> GitHubDraft {
    try JSONDecoder().decode(GitHubDraft.self, from: Data(json.utf8))
}

@Suite @MainActor struct GitHubIntegrationTests {
    private func model(_ server: GitHubServer) -> IntegrationsViewModel {
        IntegrationsViewModel(
            backend: SwarmHubIntegrationsClient(transport: server), gitHubPollDelay: .milliseconds(1)
        )
    }

    private func account(_ server: GitHubServer) async throws -> (IntegrationsViewModel, MobileIntegrationAccount) {
        let model = model(server)
        await model.refresh(provider: .github)
        return (model, try #require(model.account(provider: .github, id: "g1")))
    }

    // MARK: Accounts and rights

    @Test func decodesAccountsWithTiersAndRepositories() throws {
        let result = try MobileIntegrationWireDecoder.decodeListing(for: .github, from: Data(listing().utf8))
        #expect(result.ready && result.vaultReady && result.gitHubAppReady)
        #expect(result.bots == ["Builder", "Reviewer"])
        let account = try #require(result.accounts.first)
        #expect(account.name == "@sample-user" && account.label == "Work" && account.gitHubAuth == .app)
        #expect(account.state == .connected)
        let grant = account.grant(for: "builder")
        #expect(grant.access == .comment && grant.repoScope == .selected)
        #expect(grant.repos == [AllowedRepo(id: 11, fullName: "sample/one")])
        #expect(!account.asksForRepositories(botName: "Builder", access: .write))
        #expect(account.asksForRepositories(botName: "Reviewer", access: .read))
        #expect(account.asksForRepositories(botName: "Unknown", access: .read))
        #expect(!account.asksForRepositories(botName: "Unknown", access: .none))
        #expect(MobileIntegrationProvider.github.accessChoices(for: account, current: .none) == [.none, .read, .comment, .write])
    }

    @Test(arguments: [
        ("needs_install", MobileIntegrationAccountState.needsRepositories),
        ("needs_reconnect", .needsReconnect(nil)),
        ("connected", .connected),
    ])
    func showsWhatAnAccountNeeds(_ status: String, _ expected: MobileIntegrationAccountState) throws {
        let result = try MobileIntegrationWireDecoder.decodeListing(for: .github, from: Data(listing(status: status).utf8))
        #expect(result.accounts.first?.state == expected)
    }

    @Test func anUnknownRepositoryScopeIsNeverAll() {
        #expect(MobileIntegrationRepoScope(wireValue: "everything") == .selected)
        #expect(MobileIntegrationRepoScope(wireValue: nil) == .selected)
        #expect(MobileIntegrationRepoScope(wireValue: "all") == .all)
    }

    @Test func changingOnlyTheTierKeepsTheSavedRepositories() async throws {
        let server = GitHubServer([
            "GET \(root)/accounts": [.success(listing())], "PUT \(root)/accounts/g1/grants": [.success("{}")],
        ])
        let (model, account) = try await account(server)
        await model.setBotAccess(account: account, botName: "Builder", access: .write)
        await model.applyBulkBotAccess(
            account: account, updates: MobileBotAccessPlan.setAccess(.none, for: ["Builder"], in: account)
        )
        let bodies = server.calls("PUT", "/grants").compactMap { ($0.body["grants"] as? [String: [String: Any]])?["Builder"] }
        #expect(bodies.map { $0["access"] as? String } == ["write", "none"])
        #expect(bodies.allSatisfy { $0["repos"] == nil })
    }

    @Test func aBulkTierSkipsBotsWithoutRepositories() async throws {
        let server = GitHubServer(["GET \(root)/accounts": [.success(listing())]])
        let (_, account) = try await account(server)
        let bots = ["Builder", "Reviewer", "Unknown"]
        #expect(MobileBotAccessPlan.setAccess(.read, for: bots, in: account).map(\.bot) == ["Builder"])
        #expect(MobileBotAccessPlan.setAccess(.write, for: ["Reviewer"], in: account).isEmpty)
        #expect(MobileBotAccessPlan.setAccess(.none, for: bots, in: account).map(\.bot) == ["Builder"])
        // Other services have no repositories to ask for.
        let gmail = MobileIntegrationAccount(
            id: "a1", provider: .gmail, name: "person@example.com", enabled: true, updatedMs: 1, elevatedAccess: false
        )
        #expect(MobileBotAccessPlan.setAccess(.read, for: bots, in: gmail).map(\.bot) == bots)
    }

    @Test func savesChosenRepositoriesWithTheTier() async throws {
        let server = GitHubServer([
            "GET \(root)/accounts": [.success(listing())], "PUT \(root)/accounts/g1/grants": [.success("{}")],
        ])
        let (model, account) = try await account(server)
        #expect(await model.setGitHubAccess(account: account, botName: "Reviewer", access: .read, repos: .selected(["sample/one"])) == nil)
        #expect(await model.setGitHubAccess(account: account, botName: "Reviewer", access: .read, repos: .all) == nil)
        let repos = server.calls("PUT", "/grants").compactMap {
            ($0.body["grants"] as? [String: [String: Any]])?["Reviewer"]?["repos"] as? [String]
        }
        #expect(repos == [["sample/one"], ["*"]])
    }

    @Test func thePickerKeepsSavedRepositoriesGitHubDoesNotList() {
        let grant = MobileIntegrationBotGrant(
            botName: "Builder", access: .read, repos: [AllowedRepo(id: 11, fullName: "sample/old"), AllowedRepo(id: 99, fullName: "sample/gone")]
        )
        let listed = [
            GitHubRepository(id: 11, fullName: "sample/renamed", isPrivate: true),
            GitHubRepository(id: 12, fullName: "sample/two", isPrivate: false),
        ]
        var selection = GitHubRepoSelection(grant: grant)
        #expect(selection.rows(in: listed).map(\.fullName) == ["sample/gone", "sample/renamed", "sample/two"])
        #expect(selection.rows(in: listed, query: "TWO").map(\.id) == [12])
        #expect(selection.choice(in: listed) == .selected(["sample/gone", "sample/renamed"]))
        selection.toggle(11)
        selection.toggle(99)
        #expect(selection.choice(in: listed) == nil)
        selection.scope = .all
        #expect(selection.choice(in: listed) == .all)
    }

    @Test func disconnectingShowsWhereToRevoke() async throws {
        let server = GitHubServer([
            "GET \(root)/accounts": [.success(listing())],
            "DELETE \(root)/accounts/g1": [.success(#"{"deleted":true,"id":"g1","revoke_url":"https://github.com/settings/apps/authorizations"}"#)],
        ])
        let (model, account) = try await account(server)
        #expect(await model.disconnectAccount(account))
        #expect(model.gitHubRevokeURL?.absoluteString == "https://github.com/settings/apps/authorizations")
        #expect(server.calls("POST", "/disconnect").isEmpty)
    }

    @Test func opensOnlyGitHubsOwnSecurePages() {
        #expect(GitHubLink.validated("https://github.com/login/device") != nil)
        for bad in ["http://github.com/x", "https://github.com.example.com/x", "https://a@github.com/x", "javascript:x", nil] {
            #expect(GitHubLink.validated(bad) == nil)
        }
    }

    // MARK: Sign-in

    private func signIn(
        _ states: [Result<String, Error>], checks: [Result<String, Error>] = []
    ) async throws -> (GitHubSignInModel, GitHubServer) {
        let server = GitHubServer([
            "GET \(root)/accounts": [.success(listing())],
            "POST \(root)/device/start": [.success(attempt("pending"))],
            "GET \(root)/device/t1": states,
            "DELETE \(root)/device/t1": [.success(#"{"cancelled":true}"#)],
            "POST \(root)/accounts/g1/test": checks,
        ])
        let model = model(server)
        let signIn = try #require(model.gitHubSignIn)
        signIn.start()
        await signIn.task?.value
        // The model owns the listing the sign-in refreshes, so it has to outlive the wait.
        withExtendedLifetime(model) {}
        return (signIn, server)
    }

    @Test func signsInAfterRepositoriesWereChosen() async throws {
        let (signIn, server) = try await signIn([
            .success(attempt("pending")), .failure(URLError(.networkConnectionLost)),
            .success(attempt("needs_install", account: "g1")), .success(attempt("connected", account: "g1")),
        ])
        #expect(signIn.phase == .connected)
        #expect(server.calls("GET", "/accounts").count == 2)
        #expect(server.calls("DELETE", "/device/t1").isEmpty)
    }

    @Test(arguments: ["denied", "expired", "failed", "something_new"])
    func saysWhyTheSignInEnded(_ state: String) async throws {
        let (signIn, _) = try await signIn([.success(attempt(state, error: "Reason"))])
        #expect(signIn.phase == .failed("Reason"))
    }

    @Test func aForgottenAttemptEnds() async throws {
        let (signIn, _) = try await signIn([.failure(SwarmHubTransportError.httpStatus(404, nil))])
        guard case .failed = signIn.phase else { Issue.record("Expected a failure"); return }
    }

    @Test func aForgottenAttemptWithASavedAccountCanBeCheckedAgain() async throws {
        let (signIn, server) = try await signIn(
            [.success(attempt("needs_install", account: "g1")), .failure(SwarmHubTransportError.httpStatus(404, nil))],
            checks: [
                .success(#"{"id":"g1","status":"needs_install","ok":true}"#),
                .success(#"{"id":"g1","status":"needs_install","last_error":"GitHub is busy","ok":false}"#),
                .success(#"{"id":"g1","status":"connected","ok":true}"#),
            ]
        )
        #expect(signIn.phase == .repositoriesPending(accountID: "g1"))
        await signIn.checkRepositories()
        #expect(signIn.phase == .repositoriesPending(accountID: "g1") && signIn.repositoriesProblem != nil)
        await signIn.checkRepositories()
        #expect(signIn.repositoriesProblem == "GitHub is busy" && !signIn.isCheckingRepositories)
        await signIn.checkRepositories()
        #expect(signIn.phase == .connected && signIn.repositoriesProblem == nil)
        // Finished: another tap asks nothing.
        await signIn.checkRepositories()
        #expect(server.calls("POST", "/accounts/g1/test").count == 3)
    }

    @Test(arguments: ["denied", "connected"])
    func aFinishedSignInOpensCleanAgain(_ state: String) async throws {
        let (signIn, server) = try await signIn([.success(attempt(state, account: "g1"))])
        #expect(signIn.phase != .idle)
        signIn.resetForPresentation()
        #expect(signIn.phase == .idle)
        signIn.start()
        // One under way is not started over when the view appears again.
        signIn.resetForPresentation()
        #expect(signIn.phase == .starting)
        await signIn.task?.value
        #expect(server.calls("POST", "/device/start").count == 2)
    }

    @Test(arguments: [404, 500])
    func aLateSignInAnswerChangesNothingAfterCancelling(_ status: Int) async throws {
        let start = "POST \(root)/device/start", poll = "GET \(root)/device/t1"
        let server = HeldServer(held: [start, poll])
        let signIn = GitHubSignInModel(
            backend: SwarmHubIntegrationsClient(transport: server), pollDelay: .milliseconds(1)
        ) {}
        signIn.start()
        try await server.answer(start, .success(attempt("pending")))
        try await server.arrival(poll)
        let old = try #require(signIn.task)
        signIn.cancel()
        #expect(signIn.phase == .idle)
        // The next sign-in is waiting for its code when the first one's answer arrives.
        signIn.start()
        try await server.arrival(start)
        try await server.answer(poll, .failure(SwarmHubTransportError.httpStatus(status, nil)))
        await old.value
        #expect(signIn.phase == .starting)
        let current = try #require(signIn.task)
        signIn.cancel()
        try await server.answer(start, .success(attempt("pending")))
        await current.value
        #expect(signIn.phase == .idle)
    }

    @Test func aLateTokenAnswerChangesNothingAfterCancelling() async throws {
        let save = "POST \(root)/accounts/pat"
        let server = HeldServer(held: [save])
        let refreshes = Counter()
        let signIn = GitHubSignInModel(backend: SwarmHubIntegrationsClient(transport: server)) { refreshes.count += 1 }
        let answers: [Result<String, any Error>] = [
            .failure(SwarmHubTransportError.httpStatus(400, "Refused")), .success(#"{"id":"g1","login":"sample-user"}"#),
        ]
        for answer in answers {
            let saving = Task { await signIn.connect(token: "sample-token") }
            try await server.arrival(save)
            #expect(signIn.isSavingToken)
            signIn.cancel()
            #expect(!signIn.isSavingToken)
            try await server.answer(save, answer)
            #expect(await !saving.value)
            #expect(signIn.phase == .idle && signIn.tokenError == nil && !signIn.isSavingToken)
        }
        // The account that was saved after all still appears in the list.
        #expect(refreshes.count == 1)
    }

    @Test func aTokenReplacesOneAccountAndIsNotKept() async throws {
        let server = GitHubServer([
            "GET \(root)/accounts": [.success(listing(auth: "pat"))],
            "POST \(root)/accounts/pat": [.failure(SwarmHubTransportError.httpStatus(400, "Refused")), .success(#"{"id":"g1","login":"sample-user"}"#)],
        ])
        let signIn = try #require(model(server).gitHubSignIn)
        #expect(await !signIn.connect(token: "sample-token", accountID: "g1"))
        #expect(signIn.tokenError == "Refused")
        #expect(await signIn.connect(token: " sample-token ", label: " ", accountID: "g1"))
        #expect(signIn.phase == .connected && signIn.tokenError == nil)
        let body = try #require(server.calls("POST", "/pat").last?.body)
        #expect(body["token"] as? String == "sample-token" && body["account_id"] as? String == "g1")
        #expect(body["label"] == nil)
    }

    // MARK: Drafts

    private func drafts(_ replies: [String: [Result<String, Error>]]) async throws -> (GitHubDraftStore, GitHubServer, GitHubDraft) {
        let server = GitHubServer(replies)
        let store = GitHubDraftStore(backend: SwarmHubIntegrationsClient(transport: server))
        await store.load()
        return (store, server, try #require(store.drafts.first))
    }

    @Test func approvesTheTextThatWasShown() async throws {
        let (store, server, shown) = try await drafts([
            "GET \(root)/drafts": [.success(#"{"drafts":[\#(draft())]}"#)],
            "POST \(root)/drafts/dr1/approve": [.success(draft(status: "sent"))],
        ])
        #expect(shown.target == "sample/one#12" && shown.repoPrivate && shown.cardID == 3)
        await store.approve(shown, text: shown.body)
        #expect(store.drafts.first?.status == .sent && store.pending.isEmpty)
        // Answered already: a second tap sends nothing.
        await store.approve(try #require(store.drafts.first), text: "Again")
        let calls = server.calls("POST", "/approve")
        #expect(calls.count == 1 && calls.first?.body["payload_digest"] as? String == "d1")
        #expect(calls.first?.body["body"] == nil)
    }

    @Test func sendsOnlyAnEditedBodyAndNeverRetries() async throws {
        let (store, server, shown) = try await drafts([
            "GET \(root)/drafts": [.success(#"{"drafts":[\#(draft())]}"#), .success(#"{"drafts":[\#(draft(status: "unknown"))]}"#)],
            "POST \(root)/drafts/dr1/approve": [.failure(URLError(.timedOut))],
        ])
        await store.approve(shown, text: "Edited")
        let calls = server.calls("POST", "/approve")
        #expect(calls.count == 1 && calls.first?.body["body"] as? String == "Edited")
        #expect(Set(calls.first?.body.keys.map { $0 } ?? []) == ["payload_digest", "body"])
        #expect(store.drafts.first?.status == .unknown && store.errors["dr1"] != nil && store.busyIDs.isEmpty)
    }

    @Test func rejectsAndCannotApproveWhatItDoesNotKnow() async throws {
        let (store, server, shown) = try await drafts([
            "GET \(root)/drafts": [.success(#"{"drafts":[\#(draft(action: "merge"))]}"#)],
            "POST \(root)/drafts/dr1/reject": [.success(draft(status: "rejected"))],
        ])
        #expect(shown.action == .unsupported && !shown.canApprove)
        await store.approve(shown, text: shown.body)
        await store.reject(shown, reason: "Not now")
        #expect(server.calls("POST", "/approve").isEmpty)
        #expect(server.calls("POST", "/reject").first?.body["reason"] as? String == "Not now")
        #expect(store.open.isEmpty)
    }

    @Test func anOldListNeverTakesBackAnAnswer() async throws {
        let list = "GET \(root)/drafts", approve = "POST \(root)/drafts/dr1/approve"
        let server = HeldServer(held: [list, approve])
        let store = GitHubDraftStore(backend: SwarmHubIntegrationsClient(transport: server))
        let before = #"{"drafts":[\#(draft()),\#(draft(id: "dr2"))]}"#
        let first = Task { await store.load() }
        try await server.answer(list, .success(before))
        await first.value
        let shown = try #require(store.drafts.first)

        let stale = Task { await store.load() }
        try await server.arrival(list)
        let approving = Task { await store.approve(shown, text: shown.body) }
        try await server.answer(approve, .success(draft(status: "sent")))
        await approving.value
        let after = #"{"drafts":[\#(draft()),\#(draft(status: "rejected", id: "dr2"))]}"#
        try await server.answer(list, .success(after))
        await stale.value
        // Only the draft answered meanwhile is newer than that list.
        #expect(store.drafts.map(\.status) == [.sent, .rejected])

        let fresh = Task { await store.load() }
        try await server.answer(list, .success(#"{"drafts":[\#(draft(status: "unknown"))]}"#))
        await fresh.value
        #expect(store.drafts.map(\.status) == [.unknown])
    }

    @Test func leavingTheScreenIsNotAnError() async throws {
        let list = "GET \(root)/drafts"
        let server = HeldServer(held: [list])
        let store = GitHubDraftStore(backend: SwarmHubIntegrationsClient(transport: server))
        let errors: [any Error] = [CancellationError(), URLError(.cancelled)]
        for error in errors {
            let load = Task { await store.load() }
            try await server.answer(list, .failure(error))
            await load.value
            #expect(store.loadError == nil)
        }
        let load = Task { await store.load() }
        try await server.answer(list, .failure(URLError(.notConnectedToInternet)))
        await load.value
        #expect(store.loadError != nil)
    }

    @Test(arguments: ["failed", "unknown"])
    func saysWhyAnApprovedDraftWasNotPosted(_ status: String) async throws {
        let (store, server, shown) = try await drafts([
            "GET \(root)/drafts": [.success(#"{"drafts":[\#(draft())]}"#)],
            "POST \(root)/drafts/dr1/approve": [.success(draft(status: status, error: "Reason"))],
            "POST \(root)/drafts/dr1/reject": [.success(draft(status: "rejected"))],
        ])
        await store.approve(shown, text: shown.body)
        let ended = try #require(store.drafts.first)
        #expect(store.errors.isEmpty && store.problem(with: ended) == "Reason")
        #expect(!ended.canApprove && ended.canReject == (status == "unknown"))
        await store.reject(ended)
        #expect(server.calls("POST", "/reject").count == (status == "unknown" ? 1 : 0))
    }

    @Test func aMissingVisibilityIsNotCalledPrivate() throws {
        #expect(try decoded(draft()).repoPrivate)
        #expect(try !decoded(draft().replacingOccurrences(of: #""repo_private":true,"#, with: "")).repoPrivate)
    }

    // MARK: Cards in a chat

    private func card(
        bot: String? = "builder", from: String? = "Posts as @sample-user",
        to: String? = #"sample/one (private), comment on #12 "Sample title", head 0123456"#
    ) -> GitHubDraftCardText {
        GitHubDraftCardText(botName: bot, from: from, to: to, body: "Looks good\n")
    }

    @Test func aCardFindsOnlyItsOwnDraft() throws {
        let own = try decoded(draft(id: "own"))
        let others = try [
            draft(body: "Something else", id: "text", created: 9), draft(id: "bot", bot: "Reviewer", created: 9),
            draft(id: "repo", repo: "sample/two", created: 9), draft(id: "number", number: 123, created: 9),
            draft(action: "review_comment", id: "action", created: 9),
        ].map(decoded)
        #expect(card().match(in: others + [own])?.id == "own")
        #expect(card().match(in: others) == nil)
        #expect(card(from: "Posts as @someone-else").match(in: [own]) == nil)
        // What the card does not say excludes nothing.
        #expect(card(bot: nil, from: nil, to: nil).match(in: [own])?.id == "own")
        #expect(card(from: "Builder", to: "sample/one#12").match(in: [own])?.id == "own")
    }

    @Test func aCardPrefersTheNewestOpenDraft() throws {
        func found(_ drafts: [String]) throws -> String? { try card().match(in: drafts.map(decoded))?.id }
        let finished = ["sent", "rejected", "failed"].map { draft(status: $0, id: $0, created: 9) }
        #expect(try found(finished + [draft(id: "old", created: 1), draft(id: "new", created: 2)]) == "new")
        #expect(try found(finished + [draft(status: "unknown", id: "unknown", created: 1)]) == "unknown")
        #expect(try found([draft(status: "sent", id: "old", created: 1), draft(status: "sent", id: "new", created: 2)]) == "new")
    }

    @Test func filtersDraftsOnTheServer() async throws {
        let server = GitHubServer(["GET \(root)/drafts?account_id=g1&bot_name=My%20Bot&status=pending": [.success(#"{"drafts":[]}"#)]])
        let found = try await SwarmHubIntegrationsClient(transport: server)
            .listGitHubDrafts(accountID: "g1", botName: "My Bot", status: "pending")
        #expect(found.isEmpty)
    }
}
