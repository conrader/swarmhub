import Foundation
import Testing
@testable import AgentApp

@Test func emailDraftSuggestionDecodesAllSixStates() throws {
    let cases: [(raw: String, expected: HerdrEmailDraft.State, badge: String, hasDraft: Bool, sentAccount: String?)] = [
        ("suggested", .suggested, "Suggested", true, nil),
        ("reviewed", .reviewed, "Suggested", true, nil),
        ("sending", .sending, "Sending…", true, nil),
        ("sent", .sent, "Sent via work@example.com", true, "work@example.com"),
        ("uncertain", .uncertain, "Unconfirmed — check Gmail Sent", true, nil),
        ("dismissed", .dismissed, "Dismissed", false, nil),
    ]

    for (index, item) in cases.enumerated() {
        let draftJSON = item.hasDraft
            ? #"{"to":"alice@example.com, bob@example.com","subject":"Status update","body":"Hello team,\nAll set."}"#
            : "null"
        let sentFields = item.sentAccount.map { account in
            #","sent_account":"\#(account)","sent_at_ms":1760000001234,"sent_message_id":"msg-99""#
        } ?? ""
        let json = """
        {
          "state": "\(item.raw)",
          "revision": \(index + 1),
          "draft": \(draftJSON),
          "can_stage": true,
          "staged": {"draft_id": "d-1", "version": 2, "state": "staged"},
          "comms": false,
          "verified_from": "work@example.com"\(sentFields),
          "gmail_accounts": [
            {"id": "acct-1", "email": "personal@example.com", "label": "Personal"},
            {"id": "acct-2", "email": "work@example.com", "label": "Work"}
          ]
        }
        """

        // Verify decoding with both HerdrClient's snake-case decoder and a plain JSONDecoder.
        let snakeDecoder = JSONDecoder()
        snakeDecoder.keyDecodingStrategy = .convertFromSnakeCase
        for decoder in [snakeDecoder, JSONDecoder()] {
            let suggestion = try decoder.decode(HerdrEmailDraft.Suggestion.self, from: Data(json.utf8))
            #expect(suggestion.state == item.expected)
            #expect(suggestion.revision == Int64(index + 1))
            #expect(suggestion.statusBadgeText == item.badge)
            #expect(suggestion.canStage == true)
            #expect(suggestion.staged?.draftId == "d-1")
            #expect(suggestion.staged?.version == 2)
            #expect(suggestion.comms == false)
            #expect(suggestion.verifiedFrom == "work@example.com")
            #expect(suggestion.preferredAccountID == "acct-2")
            #expect(suggestion.gmailAccounts.count == 2)
            if item.hasDraft {
                #expect(suggestion.draft?.to == "alice@example.com, bob@example.com")
                #expect(suggestion.draft?.recipients == ["alice@example.com", "bob@example.com"])
                #expect(suggestion.draft?.subject == "Status update")
                #expect(suggestion.draft?.body == "Hello team,\nAll set.")
            } else {
                #expect(suggestion.draft == nil)
            }
            if let expectedSent = item.sentAccount {
                #expect(suggestion.sentAccount == expectedSent)
                #expect(suggestion.sentAtMs == 1_760_000_001_234)
                #expect(suggestion.sentMessageId == "msg-99")
            }
        }
    }
}

@Test func emailDraftSendAndDismissRequestEncodingMatchesContract() throws {
    let oneClick = HerdrEmailDraft.SendRequest(revision: 3, accountId: "acct-2")
    let oneClickObj = try #require(
        JSONSerialization.jsonObject(with: try JSONEncoder().encode(oneClick)) as? [String: Any]
    )
    #expect((oneClickObj["revision"] as? NSNumber)?.int64Value == 3)
    #expect(oneClickObj["account_id"] as? String == "acct-2")
    #expect(oneClickObj["to"] == nil)
    #expect(oneClickObj["subject"] == nil)
    #expect(oneClickObj["body"] == nil)
    #expect(Set(oneClickObj.keys) == ["revision", "account_id"])

    let edited = HerdrEmailDraft.SendRequest(
        revision: 4,
        accountId: "acct-1",
        to: ["alice@example.com", "bob@example.com"],
        subject: "Revised subject",
        body: "Updated plain-text body."
    )
    let editedObj = try #require(
        JSONSerialization.jsonObject(with: try JSONEncoder().encode(edited)) as? [String: Any]
    )
    #expect((editedObj["revision"] as? NSNumber)?.int64Value == 4)
    #expect(editedObj["account_id"] as? String == "acct-1")
    #expect(editedObj["to"] as? [String] == ["alice@example.com", "bob@example.com"])
    #expect(editedObj["subject"] as? String == "Revised subject")
    #expect(editedObj["body"] as? String == "Updated plain-text body.")
    #expect(Set(editedObj.keys) == ["revision", "account_id", "to", "subject", "body"])

    let dismiss = HerdrEmailDraft.DismissRequest(revision: 5)
    let dismissObj = try #require(
        JSONSerialization.jsonObject(with: try JSONEncoder().encode(dismiss)) as? [String: Any]
    )
    #expect((dismissObj["revision"] as? NSNumber)?.int64Value == 5)
    #expect(Set(dismissObj.keys) == ["revision"])
}

@Test func pendingEmailDraftsResponseDecodesAllFields() throws {
    let json = """
    {
      "drafts": [
        {
          "message": 412,
          "bot_id": "11111111-2222-3333-4444-555555555555",
          "bot_name": "Boppy",
          "session": {
            "core": "core-a",
            "address": "sess-9",
            "created_ms": 1760000000000
          },
          "state": "suggested",
          "revision": 1,
          "created_ms": 1760000005000,
          "to": ["alice@example.com", "bob@example.com"],
          "subject": "Quarterly recap",
          "body_preview": "Hi team, here is the recap…",
          "body": "Hi team, here is the recap with full details.",
          "gmail_accounts": [
            {"id": "acct-1", "email": "work@example.com", "label": "Work"}
          ]
        }
      ]
    }
    """

    let snakeDecoder = JSONDecoder()
    snakeDecoder.keyDecodingStrategy = .convertFromSnakeCase
    for decoder in [snakeDecoder, JSONDecoder()] {
        let decoded = try decoder.decode(HerdrEmailDraft.PendingResponse.self, from: Data(json.utf8))
        #expect(decoded.drafts.count == 1)
        let first = try #require(decoded.drafts.first)
        #expect(first.message == 412)
        #expect(first.botId == "11111111-2222-3333-4444-555555555555")
        #expect(first.botName == "Boppy")
        #expect(first.session == HerdrEmailDraft.Session(core: "core-a", address: "sess-9", createdMs: 1_760_000_000_000))
        #expect(first.state == .suggested)
        #expect(first.revision == 1)
        #expect(first.createdMs == 1_760_000_005_000)
        #expect(first.to == ["alice@example.com", "bob@example.com"])
        #expect(first.toCSV == "alice@example.com, bob@example.com")
        #expect(first.subject == "Quarterly recap")
        #expect(first.bodyPreview == "Hi team, here is the recap…")
        #expect(first.body == "Hi team, here is the recap with full details.")
        #expect(first.gmailAccounts == [HerdrEmailDraft.Account(id: "acct-1", email: "work@example.com", label: "Work")])
    }
}

@Test func historyItemEmailDraftPublishesCardWithoutPrematurelyEndingTurn() throws {
    let decoder = JSONDecoder()
    decoder.keyDecodingStrategy = .convertFromSnakeCase
    let initial = try decoder.decode(
        [HerdrClient.Item].self,
        from: Data(#"[{"id":31,"kind":"task","state":"sent"},{"id":32,"kind":"reply","text":"An email draft was suggested.","detail":"Email draft","email_draft":"suggested"}]"#.utf8)
    )
    #expect(initial[1].emailDraft == "suggested")
    #expect(initial[1].isEmailDraft)

    let session = HerdrEmailDraft.Session(core: "core-1", address: "t1", createdMs: 99)
    var follower = HerdrTurnFollower(after: 30)
    follower.session = session
    follower.take(rows: initial)
    let cards = follower.drain().compactMap { if case .published(let item) = $0 { return item }; return nil }
    #expect(cards.count == 1)
    #expect(cards[0].id == 32)
    #expect(cards[0].kind == .emailDraft)
    #expect(cards[0].emailSession == session)
    #expect(cards[0].emailState == "suggested")

    let now = ContinuousClock.now
    if case .waiting = follower.judgeSaved(now: now) {
        // Expected: email draft placeholder does not prematurely finish the turn.
    } else {
        Issue.record("Email draft placeholder prematurely completed the turn")
    }

    let reply = try decoder.decode(
        [HerdrClient.Item].self,
        from: Data(#"[{"id":33,"kind":"reply","text":"I drafted an email to Alice for your review."}]"#.utf8)
    )
    follower.take(rows: reply)
    if case .reply(let text) = follower.judgeSaved(now: now) {
        #expect(text == "I drafted an email to Alice for your review.")
    } else {
        Issue.record("Expected final assistant reply after email draft placeholder")
    }
    #expect(follower.replyIDs == [32, 33])
}

@Test func emailDraftClientEndpointsReadSendDismissAndPending() async throws {
    let session = HerdrEmailDraft.Session(core: "c1", address: "a1", createdMs: 55)
    let http = MockHTTPProtocol.serve { request in
        switch (request.httpMethod, request.url?.path, request.url?.query) {
        case ("GET", "/api/history/c1/a1/55/email-drafts/77", nil):
            return (200, [
                "state": "suggested",
                "revision": 1,
                "draft": ["to": "alice@example.com", "subject": "Hello", "body": "Body"],
                "comms": false,
                "gmail_accounts": [["id": "g1", "email": "me@example.com", "label": "Work"]],
            ])
        case ("POST", "/api/history/c1/a1/55/email-drafts/77/send", nil):
            guard let body = request.bodyData,
                  let obj = try? JSONSerialization.jsonObject(with: body) as? [String: Any],
                  (obj["revision"] as? NSNumber)?.int64Value == 1 else {
                return (409, ["error": "This email draft changed."])
            }
            return (200, [
                "state": "sent",
                "revision": 3,
                "draft": ["to": "alice@example.com", "subject": "Hello", "body": "Body"],
                "comms": false,
                "sent_account": "me@example.com",
                "sent_at_ms": 1_760_000_010_000,
                "sent_message_id": "gmail-id-1",
                "gmail_accounts": [["id": "g1", "email": "me@example.com", "label": "Work"]],
            ])
        case ("POST", "/api/history/c1/a1/55/email-drafts/78/dismiss", nil):
            return (200, ["dismissed": true])
        case ("GET", "/api/history/c1/a1/55/email-drafts/78", nil):
            return (200, [
                "state": "dismissed",
                "revision": 2,
                "draft": NSNull(),
                "comms": false,
                "gmail_accounts": [],
            ])
        case ("GET", "/api/email-drafts/pending", "bot=bot-42"):
            return (200, [
                "drafts": [[
                    "message": 77,
                    "bot_id": "bot-42",
                    "bot_name": "Helper",
                    "session": ["core": "c1", "address": "a1", "created_ms": 55],
                    "state": "suggested",
                    "revision": 1,
                    "created_ms": 1_760_000_000_000,
                    "to": ["alice@example.com"],
                    "subject": "Hello",
                    "body_preview": "Body",
                    "body": "Body",
                    "gmail_accounts": [["id": "g1", "email": "me@example.com", "label": "Work"]],
                ]],
            ])
        default:
            return (404, ["error": "unexpected \(request.httpMethod ?? "") \(request.url?.absoluteString ?? "")"])
        }
    }

    let client = HerdrClient(baseURL: URL(string: "http://\(http.host)")!, token: "fixture", session: http.session)
    let loaded = try await client.emailDraft(session: session, message: 77)
    #expect(loaded.state == .suggested && loaded.revision == 1)

    let sent = try await client.sendEmailDraft(session: session, message: 77, revision: 1, accountId: "g1")
    #expect(sent.state == .sent && sent.sentAccount == "me@example.com" && sent.revision == 3)

    await #expect(throws: HerdrClient.Failure.http(409, "This email draft changed.")) {
        _ = try await client.sendEmailDraft(session: session, message: 77, revision: 99)
    }

    let dismissed = try await client.dismissEmailDraft(session: session, message: 78, revision: 1)
    #expect(dismissed.state == .dismissed && dismissed.revision == 2)

    let pending = try await client.pendingEmailDrafts(bot: "bot-42")
    #expect(pending.count == 1 && pending[0].message == 77 && pending[0].botName == "Helper")
}

@MainActor
@Test func pendingEmailDraftsCountInAttentionBadgeAndClearOnResolve() throws {
    let store = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
    let server = try #require(store.herdrServers.first)
    let session = HerdrEmailDraft.Session(core: "c1", address: "a1", createdMs: 10)
    let draft = HerdrEmailDraft.Pending(
        message: 101,
        botId: UUID().uuidString.lowercased(),
        botName: "Boppy",
        session: session,
        state: .suggested,
        revision: 1,
        createdMs: 1_760_000_000_000,
        to: ["alice@example.com"],
        subject: "Follow up",
        bodyPreview: "Quick follow up",
        body: "Quick follow up",
        gmailAccounts: [HerdrEmailDraft.Account(id: "g1", email: "me@example.com", label: "Work")]
    )
    let readings = [server.id: WorkspaceAttentionReading(server: server, emailDrafts: [draft])]
    let baseline = store.attentionBadgeCount(inboxes: [:], readings: [:])
    #expect(store.pendingEmailDrafts(on: server, readings: readings).count == 1)
    #expect(store.attentionBadgeCount(inboxes: [:], readings: readings) == baseline + 1)

    store.markEmailDraftResolved(serverID: server.id, session: session, message: 101, revision: 1)
    #expect(store.pendingEmailDrafts(on: server, readings: readings).isEmpty)
    #expect(store.attentionBadgeCount(inboxes: [:], readings: readings) == baseline)
}

@MainActor
@Test func emailDraftCacheAndResolutionKeysAreScopedBySession() throws {
    let store = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
    let server = try #require(store.herdrServers.first)
    let sessionA = HerdrEmailDraft.Session(core: "c1", address: "a1", createdMs: 10)
    let sessionB = HerdrEmailDraft.Session(core: "c1", address: "a2", createdMs: 20)
    let accounts = [HerdrEmailDraft.Account(id: "g1", email: "me@example.com", label: "Work")]

    let suggestionA = HerdrEmailDraft.Suggestion(
        state: .suggested,
        revision: 1,
        draft: HerdrEmailDraft.Draft(to: "a@example.com", subject: "Session A", body: "Body A"),
        gmailAccounts: accounts
    )
    let suggestionB = HerdrEmailDraft.Suggestion(
        state: .suggested,
        revision: 1,
        draft: HerdrEmailDraft.Draft(to: "b@example.com", subject: "Session B", body: "Body B"),
        gmailAccounts: accounts
    )

    store.emailDraftCache.store(serverID: server.id, message: 55, session: sessionA, suggestion: suggestionA)
    store.emailDraftCache.store(serverID: server.id, message: 55, session: sessionB, suggestion: suggestionB)

    let cachedA = try #require(store.emailDraftCache.entry(serverID: server.id, session: sessionA, message: 55))
    let cachedB = try #require(store.emailDraftCache.entry(serverID: server.id, session: sessionB, message: 55))
    #expect(cachedA.session == sessionA && cachedA.suggestion.draft?.subject == "Session A")
    #expect(cachedB.session == sessionB && cachedB.suggestion.draft?.subject == "Session B")

    let draftA = HerdrEmailDraft.Pending(
        message: 55,
        botId: UUID().uuidString.lowercased(),
        botName: "Bot A",
        session: sessionA,
        state: .suggested,
        revision: 1,
        createdMs: 1_760_000_000_000,
        to: ["a@example.com"],
        subject: "Session A",
        bodyPreview: "Body A",
        body: "Body A",
        gmailAccounts: accounts
    )
    let draftB = HerdrEmailDraft.Pending(
        message: 55,
        botId: UUID().uuidString.lowercased(),
        botName: "Bot B",
        session: sessionB,
        state: .suggested,
        revision: 1,
        createdMs: 1_760_000_000_000,
        to: ["b@example.com"],
        subject: "Session B",
        bodyPreview: "Body B",
        body: "Body B",
        gmailAccounts: accounts
    )

    #expect(AppStore.emailDraftKey(serverID: server.id, session: sessionA, message: 55, revision: 1)
        != AppStore.emailDraftKey(serverID: server.id, session: sessionB, message: 55, revision: 1))
    #expect(AttentionMark.emailDraft(draftA, on: server) != AttentionMark.emailDraft(draftB, on: server))

    let readings = [server.id: WorkspaceAttentionReading(server: server, emailDrafts: [draftA, draftB])]
    #expect(store.pendingEmailDrafts(on: server, readings: readings).count == 2)

    store.markEmailDraftResolved(serverID: server.id, session: sessionA, message: 55, revision: 1)
    let remaining = store.pendingEmailDrafts(on: server, readings: readings)
    #expect(remaining.count == 1)
    #expect(remaining.first?.session == sessionB)

    // Dismissing sessionA's attention mark must not hide sessionB.
    store.dismiss(.emailDraft(draftA, on: server))
    #expect(!store.isDismissed(.emailDraft(draftB, on: server)))
}

@MainActor
@Test func partialPendingDoesNotClobberFullSuggestionWithVerifiedFrom() throws {
    let cache = HerdrEmailDraftCache()
    let session = HerdrEmailDraft.Session(core: "c1", address: "a1", createdMs: 100)
    let accounts = [
        HerdrEmailDraft.Account(id: "acct-1", email: "personal@example.com", label: "Personal"),
        HerdrEmailDraft.Account(id: "acct-2", email: "work@example.com", label: "Work"),
    ]
    let pendingRev2 = HerdrEmailDraft.Pending(
        message: 77,
        botId: "bot-1",
        botName: "Boppy",
        session: session,
        state: .suggested,
        revision: 2,
        createdMs: 1_760_000_000_000,
        to: ["alice@example.com"],
        subject: "Update",
        bodyPreview: "Preview…",
        body: "Full body text",
        gmailAccounts: accounts
    )

    // Seed partial first: stored with isFullSuggestion == false.
    cache.seed(pending: [pendingRev2], serverID: "srv-1")
    let seeded = try #require(cache.entry(serverID: "srv-1", session: session, message: 77))
    #expect(seeded.isFullSuggestion == false)
    #expect(seeded.suggestion.verifiedFrom == nil)

    // Upgrade to full suggestion at the same revision.
    let fullRev2 = HerdrEmailDraft.Suggestion(
        state: .suggested,
        revision: 2,
        draft: HerdrEmailDraft.Draft(to: "alice@example.com", subject: "Update", body: "Full body text"),
        canStage: true,
        staged: HerdrEmailDraft.Staged(draftId: "stg-1", version: 1, state: "staged"),
        comms: true,
        verifiedFrom: "work@example.com",
        gmailAccounts: accounts
    )
    cache.store(serverID: "srv-1", message: 77, session: session, suggestion: fullRev2, isFullSuggestion: true)

    var publishCount = 0
    let cancellable = cache.objectWillChange.sink { _ in publishCount += 1 }
    defer { cancellable.cancel() }

    // Background polling re-seeding the partial Pending at the same revision must NOT overwrite or publish.
    cache.seed(pending: [pendingRev2], serverID: "srv-1")
    // Storing an identical full entry must also skip publishing.
    cache.store(serverID: "srv-1", message: 77, session: session, suggestion: fullRev2, isFullSuggestion: true)
    #expect(publishCount == 0)

    let kept = try #require(cache.entry(serverID: "srv-1", session: session, message: 77))
    #expect(kept.isFullSuggestion == true)
    #expect(kept.suggestion.verifiedFrom == "work@example.com")
    #expect(kept.suggestion.preferredAccountID == "acct-2")
    #expect(kept.suggestion.canStage == true)
    #expect(kept.suggestion.staged?.draftId == "stg-1")
    #expect(kept.suggestion.comms == true)

    // A newer revision from Pending advances revision and marks isFullSuggestion == false so full metadata re-fetches.
    let pendingRev3 = HerdrEmailDraft.Pending(
        message: 77,
        botId: "bot-1",
        botName: "Boppy",
        session: session,
        state: .suggested,
        revision: 3,
        createdMs: 1_760_000_000_000,
        to: ["alice@example.com"],
        subject: "Update v3",
        bodyPreview: "Preview v3…",
        body: "Full body text v3",
        gmailAccounts: accounts
    )
    cache.seed(pending: [pendingRev3], serverID: "srv-1")
    #expect(publishCount == 1)
    let updated = try #require(cache.entry(serverID: "srv-1", session: session, message: 77))
    #expect(updated.suggestion.revision == 3)
    #expect(updated.isFullSuggestion == false)
}

@MainActor
@Test func uncertainAndSendingStatesAreNotTreatedAsResolved() throws {
    #expect(HerdrEmailDraft.State.sent.isResolved)
    #expect(HerdrEmailDraft.State.dismissed.isResolved)
    #expect(!HerdrEmailDraft.State.suggested.isResolved)
    #expect(!HerdrEmailDraft.State.reviewed.isResolved)
    #expect(!HerdrEmailDraft.State.sending.isResolved)
    #expect(!HerdrEmailDraft.State.uncertain.isResolved)

    let store = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
    let server = try #require(store.herdrServers.first)
    let session = HerdrEmailDraft.Session(core: "c1", address: "a1", createdMs: 42)
    let draft = HerdrEmailDraft.Pending(
        message: 202,
        botId: UUID().uuidString.lowercased(),
        botName: "Boppy",
        session: session,
        state: .suggested,
        revision: 1,
        createdMs: 1_760_000_000_000,
        to: ["alice@example.com"],
        subject: "Important",
        bodyPreview: "Preview…",
        body: "Full important email body",
        gmailAccounts: [HerdrEmailDraft.Account(id: "g1", email: "me@example.com", label: "Work")]
    )
    let readings = [server.id: WorkspaceAttentionReading(server: server, emailDrafts: [draft])]

    // Caching `.uncertain` must keep the draft visible in Needs Attention.
    store.emailDraftCache.store(
        serverID: server.id,
        message: 202,
        session: session,
        suggestion: HerdrEmailDraft.Suggestion(state: .uncertain, revision: 2)
    )
    #expect(store.pendingEmailDrafts(on: server, readings: readings).count == 1)

    // Caching `.sending` must also keep the draft visible in Needs Attention.
    store.emailDraftCache.store(
        serverID: server.id,
        message: 202,
        session: session,
        suggestion: HerdrEmailDraft.Suggestion(state: .sending, revision: 3)
    )
    #expect(store.pendingEmailDrafts(on: server, readings: readings).count == 1)

    // Caching `.sent` resolves the draft out of Needs Attention.
    store.emailDraftCache.store(
        serverID: server.id,
        message: 202,
        session: session,
        suggestion: HerdrEmailDraft.Suggestion(state: .sent, revision: 4, sentAccount: "me@example.com")
    )
    #expect(store.pendingEmailDrafts(on: server, readings: readings).isEmpty)
}

@Test func emailDraftPathComponentRejectsEmptyAndDotSegments() throws {
    #expect(throws: HerdrClient.Failure.invalidURL) {
        _ = try HerdrEmailDraft.pathComponent("")
    }
    #expect(throws: HerdrClient.Failure.invalidURL) {
        _ = try HerdrEmailDraft.pathComponent(".")
    }
    #expect(throws: HerdrClient.Failure.invalidURL) {
        _ = try HerdrEmailDraft.pathComponent("..")
    }
    #expect(throws: HerdrClient.Failure.invalidURL) {
        _ = try HerdrEmailDraft.draftPath(
            session: HerdrEmailDraft.Session(core: "..", address: "a1", createdMs: 1),
            message: 10
        )
    }
    #expect(throws: HerdrClient.Failure.invalidURL) {
        _ = try HerdrEmailDraft.draftPath(
            session: HerdrEmailDraft.Session(core: "c1", address: ".", createdMs: 1),
            message: 10
        )
    }
    #expect(try HerdrEmailDraft.pathComponent("core-1.v2") == "core-1.v2")
    #expect(try HerdrEmailDraft.pathComponent("a/b") == "a%2Fb")
}

@Test func truncatedPreviewCanAlwaysExpandAndAccountValidationFallsBackCleanly() {
    #expect(EmailDraftFieldsView.canExpandBody(bodyText: "Short full body message", previewText: "Short full…"))
    #expect(!EmailDraftFieldsView.canExpandBody(bodyText: "Short body", previewText: "Short body"))
    #expect(!EmailDraftFieldsView.canExpandBody(bodyText: "Short body", previewText: nil))
    #expect(EmailDraftFieldsView.canExpandBody(bodyText: String(repeating: "a", count: 281), previewText: nil))

    let suggestion = HerdrEmailDraft.Suggestion(
        state: .suggested,
        revision: 2,
        verifiedFrom: "work@example.com",
        gmailAccounts: [
            HerdrEmailDraft.Account(id: "acct-1", email: "personal@example.com", label: "Personal"),
            HerdrEmailDraft.Account(id: "acct-2", email: "work@example.com", label: "Work"),
        ]
    )
    #expect(suggestion.validatedAccountID("acct-1") == "acct-1")
    #expect(suggestion.validatedAccountID("removed-acct") == "acct-2")
    #expect(suggestion.validatedAccountID("") == "acct-2")
    #expect(suggestion.validatedAccountID(nil) == "acct-2")
}

@Test func emailDraftPreselectsExplicitFromAndBotGrantDefaultAcrossSuggestionAndPending() throws {
    let suggestionJSON = """
    {
      "state": "suggested",
      "revision": 1,
      "draft": {
        "to": "client@example.com",
        "subject": "Studio Proposal",
        "body": "Hello from Example Studio.",
        "from": "studio@example.com"
      },
      "comms": false,
      "preferred_from": "studio@example.com",
      "preferred_account_id": "acc_studio",
      "gmail_accounts": [
        {"id": "acc_primary", "email": "primary@example.com", "label": "Primary"},
        {"id": "acc_studio", "email": "studio@example.com", "label": "Example Studio"}
      ]
    }
    """
    let snakeDecoder = JSONDecoder()
    snakeDecoder.keyDecodingStrategy = .convertFromSnakeCase
    for decoder in [snakeDecoder, JSONDecoder()] {
        let suggestion = try decoder.decode(HerdrEmailDraft.Suggestion.self, from: Data(suggestionJSON.utf8))
        #expect(suggestion.draft?.from == "studio@example.com")
        #expect(suggestion.preferredFrom == "studio@example.com")
        #expect(suggestion.preferredAccountId == "acc_studio")
        #expect(suggestion.preferredAccountID == "acc_studio")
        #expect(suggestion.validatedAccountID(nil) == "acc_studio")
    }

    // Bot-grant default (no explicit draft.from, preferred_from set by backend) on PendingEmailDraft.
    let pendingJSON = """
    {
      "drafts": [
        {
          "message": 888,
          "bot_id": "bot-studio",
          "bot_name": "Studio",
          "session": {"core": "local", "address": "t-studio", "created_ms": 1760000000000},
          "state": "suggested",
          "revision": 1,
          "created_ms": 1760000005000,
          "preferred_from": "studio@example.com",
          "preferred_account_id": "acc_studio",
          "to": ["lead@example.com"],
          "subject": "Intro",
          "body_preview": "Hi there",
          "body": "Hi there",
          "gmail_accounts": [
            {"id": "acc_primary", "email": "primary@example.com", "label": "Primary"},
            {"id": "acc_studio", "email": "studio@example.com", "label": "Example Studio"}
          ]
        }
      ]
    }
    """
    for decoder in [snakeDecoder, JSONDecoder()] {
        let decoded = try decoder.decode(HerdrEmailDraft.PendingResponse.self, from: Data(pendingJSON.utf8))
        let pending = try #require(decoded.drafts.first)
        #expect(pending.from == nil)
        #expect(pending.preferredFrom == "studio@example.com")
        #expect(pending.preferredAccountId == "acc_studio")
        #expect(pending.preferredAccountID == "acc_studio")
        #expect(pending.asSuggestion.preferredAccountID == "acc_studio")
    }
}

/// A saved card is settled, and Cc, Bcc and the thread reach the card (#todo-7808).
@Test func savedDraftStateAndReplyFieldsDecode() throws {
    let decoder = SwarmHubWire.makeSnakeCaseDecoder()
    let saved = try decoder.decode(HerdrEmailDraft.Suggestion.self, from: Data(#"""
    {"state":"saved_draft","revision":3,"comms":false,"saved_account":"ops@example.com","saved_at_ms":5,
     "draft":{"to":"a@example.com","subject":"S","body":"B","cc":"c@example.com","thread_id":"t9","in_reply_to":"<m@example.com>"},
     "gmail_accounts":[{"id":"a","email":"ops@example.com","label":"Ops","can_send":false,"can_draft":true}]}
    """#.utf8))
    #expect(saved.state == .savedDraft && saved.state.isResolved && !saved.state.isActionable)
    #expect(saved.statusBadgeText == "Saved in Gmail · ops@example.com")
    #expect(saved.savedAtMs == 5 && saved.draft?.isReply == true)
    #expect(saved.draft?.shownCopies?.cc == ["c@example.com"] && saved.draft?.shownCopies?.bcc == [])
    #expect(HerdrEmailDraft.State.saving.badgeLabel == "Saving…" && !HerdrEmailDraft.State.saving.isActionable)

    let pending = try decoder.decode(HerdrEmailDraft.Pending.self, from: Data(#"""
    {"message":7,"bot_id":"b","bot_name":"Bot","session":{"core":"local","address":"t1","created_ms":1},"state":"suggested",
     "revision":1,"created_ms":1,"to":["a@example.com"],"bcc":["x@example.com"],"thread_id":"t9","subject":"S",
     "body_preview":"B","body":"B","gmail_accounts":[]}
    """#.utf8))
    let shown = try #require(pending.asSuggestion.draft)
    #expect(shown.bcc == "x@example.com" && shown.cc == nil && shown.threadId == "t9" && shown.isReply)
}

/// Each button follows the account, and an older server keeps Send without offering a save it cannot do.
@Test func gmailButtonsFollowTheAccountAndOlderServers() throws {
    func account(_ flags: String) throws -> EmailDraftAccount {
        try SwarmHubWire.makeSnakeCaseDecoder().decode(
            EmailDraftAccount.self, from: Data("{\"id\":\"a\",\"email\":\"o@example.com\",\"label\":\"\"\(flags)}".utf8))
    }
    let both = try account(",\"can_send\":true,\"can_draft\":true")
    #expect(both.allows(.send) && both.allows(.saveDraft) && both.blockedReason == nil)
    let draftOnly = try account(",\"can_send\":false,\"can_draft\":true")
    #expect(!draftOnly.allows(.send) && draftOnly.allows(.saveDraft))
    #expect(draftOnly.blockedReason?.contains("only save drafts") == true)
    let sendOnly = try account(",\"can_send\":true,\"can_draft\":false")
    #expect(sendOnly.allows(.send) && !sendOnly.allows(.saveDraft))
    let older = try account("")
    #expect(older.allows(.send) && !older.allows(.saveDraft))
    #expect(older.blockedReason(for: .saveDraft)?.contains("Update this workspace server") == true)

    let session = WorkspaceSessionRef(core: "local", address: "t1", createdMs: 1)
    let request = EmailDraftSendRequest(revision: 1, cc: ["c@example.com"], bcc: [])
    let save = try SwarmHubEndpoint.sendEmailDraft(session: session, message: 7, request: request, action: .saveDraft)
    #expect(save.path == "/api/history/local/t1/1/email-drafts/7/save-draft")
    let send = try SwarmHubEndpoint.sendEmailDraft(session: session, message: 7, request: .init(revision: 1))
    #expect(send.path.hasSuffix("/7/send"))
    #expect(send.body.map { !String(decoding: $0, as: UTF8.self).contains("cc") } == true)
}
