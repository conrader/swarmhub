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
    let draft = HerdrEmailDraft.Pending(
        message: 101,
        botId: UUID().uuidString.lowercased(),
        botName: "Boppy",
        session: HerdrEmailDraft.Session(core: "c1", address: "a1", createdMs: 10),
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

    store.markEmailDraftResolved(serverID: server.id, message: 101, revision: 1)
    #expect(store.pendingEmailDrafts(on: server, readings: readings).isEmpty)
    #expect(store.attentionBadgeCount(inboxes: [:], readings: readings) == baseline)
}
