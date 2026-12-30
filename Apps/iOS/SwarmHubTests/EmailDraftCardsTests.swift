import Foundation
import Testing
@testable import SwarmHub

struct EmailDraftCardsTests {
    @Test func decodesAllSixSuggestionStates() throws {
        let cases: [(raw: String, expected: EmailDraftState, badge: String, actionable: Bool)] = [
            ("suggested", .suggested, "Suggested", true),
            ("reviewed", .reviewed, "Suggested", true),
            ("sending", .sending, "Sending…", false),
            ("sent", .sent, "Sent", false),
            ("uncertain", .uncertain, "Check Gmail Sent", false),
            ("dismissed", .dismissed, "Dismissed", false),
        ]

        for entry in cases {
            let draftJSON: String = entry.expected == .dismissed
                ? "null"
                : #"{"to":"alice@example.com, bob@example.com","subject":"Release update","body":"Ready to ship."}"#
            let sentFields: String = entry.expected == .sent
                ? #","sent_account":"konrad@gmail.com","sent_at_ms":1796644800000,"sent_message_id":"msg-42""#
                : ""
            let json = """
            {
              "state": "\(entry.raw)",
              "revision": 3,
              "draft": \(draftJSON),
              "can_stage": false,
              "comms": true,
              "verified_from": "konrad@gmail.com"\(sentFields),
              "gmail_accounts": [
                {"id": "acct-1", "email": "konrad@gmail.com", "label": "Personal"},
                {"id": "acct-2", "email": "ops@swarmhub.dev", "label": "Ops"}
              ]
            }
            """
            let suggestion = try WorkspaceAPI.decoder.decode(EmailDraftSuggestion.self, from: Data(json.utf8))
            #expect(suggestion.state == entry.raw)
            #expect(suggestion.draftState == entry.expected)
            #expect(suggestion.badgeLabel == entry.badge)
            #expect(suggestion.isActionable == entry.actionable)
            #expect(suggestion.revision == 3)
            #expect(suggestion.gmailAccounts.count == 2)
            #expect(suggestion.gmailAccounts[0].displayName == "Personal (konrad@gmail.com)")
            if entry.expected == .sent {
                #expect(suggestion.sentAccount == "konrad@gmail.com")
                #expect(suggestion.sentAtMs == 1796644800000)
                #expect(suggestion.sentMessageId == "msg-42")
            } else if entry.expected == .dismissed {
                #expect(suggestion.draft == nil)
            } else {
                #expect(suggestion.draft?.to == "alice@example.com, bob@example.com")
                #expect(suggestion.draft?.subject == "Release update")
                #expect(suggestion.draft?.body == "Ready to ship.")
            }
        }
    }

    @Test func encodesSendAndDismissPayloadsWithoutUnknownFields() throws {
        let minimalSend = EmailDraftSendRequest(revision: 2, accountId: "acct-1")
        let minimalData = try JSONEncoder().encode(minimalSend)
        let minimalObj = try #require(JSONSerialization.jsonObject(with: minimalData) as? [String: Any])
        #expect(minimalObj["revision"] as? Int == 2)
        #expect(minimalObj["account_id"] as? String == "acct-1")
        #expect(minimalObj["to"] == nil)
        #expect(minimalObj["subject"] == nil)
        #expect(minimalObj["body"] == nil)
        #expect(Set(minimalObj.keys) == Set(["revision", "account_id"]))

        let editedSend = EmailDraftSendRequest(
            revision: 5,
            accountId: "acct-2",
            to: ["alice@example.com", "bob@example.com"],
            subject: "Updated subject",
            body: "Updated body"
        )
        let editedData = try JSONEncoder().encode(editedSend)
        let editedObj = try #require(JSONSerialization.jsonObject(with: editedData) as? [String: Any])
        #expect(editedObj["revision"] as? Int == 5)
        #expect(editedObj["account_id"] as? String == "acct-2")
        #expect(editedObj["to"] as? [String] == ["alice@example.com", "bob@example.com"])
        #expect(editedObj["subject"] as? String == "Updated subject")
        #expect(editedObj["body"] as? String == "Updated body")
        #expect(Set(editedObj.keys) == Set(["revision", "account_id", "to", "subject", "body"]))

        let dismiss = EmailDraftDismissRequest(revision: 7)
        let dismissData = try JSONEncoder().encode(dismiss)
        let dismissObj = try #require(JSONSerialization.jsonObject(with: dismissData) as? [String: Any])
        #expect(dismissObj["revision"] as? Int == 7)
        #expect(Set(dismissObj.keys) == Set(["revision"]))
    }

    @Test func decodesPendingEmailDraftsAndParsesRecipients() throws {
        let json = """
        {
          "drafts": [
            {
              "message": 412,
              "bot_id": "bot-1",
              "bot_name": "Executive Assistant",
              "session": {"core": "core-a", "address": "t7", "created_ms": 1700000000000},
              "state": "suggested",
              "revision": 1,
              "created_ms": 1700000005000,
              "to": ["alice@example.com", "bob@example.com"],
              "subject": "Follow-up",
              "body_preview": "Hi Alice...",
              "body": "Hi Alice and Bob,\\n\\nThanks for meeting today.",
              "gmail_accounts": [{"id": "g1", "email": "konrad@gmail.com", "label": "konrad@gmail.com"}]
            }
          ]
        }
        """
        struct Envelope: Decodable { let drafts: [PendingEmailDraft] }
        let decoded = try WorkspaceAPI.decoder.decode(Envelope.self, from: Data(json.utf8))
        let draft = try #require(decoded.drafts.first)
        #expect(draft.message == 412)
        #expect(draft.botId == "bot-1")
        #expect(draft.botName == "Executive Assistant")
        #expect(draft.session == SessionRef(core: "core-a", address: "t7", createdMs: 1700000000000))
        #expect(draft.state == "suggested")
        #expect(draft.draftState == .suggested)
        #expect(draft.revision == 1)
        #expect(draft.toDisplay == "alice@example.com, bob@example.com")
        #expect(draft.gmailAccounts.first?.displayName == "konrad@gmail.com")

        #expect(
            EmailDraftPayload.parseRecipients(" alice@example.com, bob@example.com;\n carol@example.com ")
                == ["alice@example.com", "bob@example.com", "carol@example.com"]
        )
    }

    @Test func preselectsExplicitFromAndBotGrantDefaultAcrossSuggestionAndPending() throws {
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
        let suggestion = try WorkspaceAPI.decoder.decode(EmailDraftSuggestion.self, from: Data(suggestionJSON.utf8))
        #expect(suggestion.draft?.from == "studio@example.com")
        #expect(suggestion.preferredFrom == "studio@example.com")
        #expect(suggestion.preferredAccountId == "acc_studio")
        #expect(suggestion.preferredAccountID == "acc_studio")

        let pendingJSON = """
        {
          "drafts": [
            {
              "message": 901,
              "bot_id": "bot-studio",
              "bot_name": "Studio",
              "session": {"core": "local", "address": "t-studio", "created_ms": 1700000000000},
              "state": "suggested",
              "revision": 1,
              "created_ms": 1700000005000,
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
        struct Envelope: Decodable { let drafts: [PendingEmailDraft] }
        let pending = try #require(
            WorkspaceAPI.decoder.decode(Envelope.self, from: Data(pendingJSON.utf8)).drafts.first
        )
        #expect(pending.from == nil)
        #expect(pending.preferredFrom == "studio@example.com")
        #expect(pending.preferredAccountId == "acc_studio")
        #expect(pending.preferredAccountID == "acc_studio")
    }

    @Test func mapsHistoryEmailDraftItemsIntoTranscriptLines() throws {
        let json = """
        {
          "items": [
            {
              "id": 91,
              "kind": "reply",
              "state": "received",
              "text": "An email draft was suggested.",
              "detail": "Email draft",
              "at_ms": 1700000001000,
              "email_draft": "suggested"
            },
            {
              "id": 92,
              "kind": "reply",
              "state": "received",
              "text": "Regular reply text.",
              "at_ms": 1700000002000
            }
          ],
          "before": null
        }
        """
        let page = try WorkspaceAPI.decoder.decode(HistoryPage.self, from: Data(json.utf8))
        #expect(page.items.count == 2)
        #expect(page.items[0].emailDraft == "suggested")
        #expect(page.items[1].emailDraft == nil)

        let lines = Transcript.lines(from: page.items)
        #expect(lines.count == 2)

        let draftLine = lines[0]
        #expect(draftLine.role == .bot)
        #expect(draftLine.text.isEmpty)
        #expect(draftLine.emailDraftState == "suggested")
        #expect(draftLine.messageID == 91)
        #expect(draftLine.journalID == 91)

        let regularLine = lines[1]
        #expect(regularLine.role == .bot)
        #expect(regularLine.text == "Regular reply text.")
        #expect(regularLine.emailDraftState == nil)
        #expect(regularLine.messageID == nil)
    }

    @Test func chatUpdatesEmailDraftStateInPlace() {
        let item = HistoryPage.Item(
            id: 55,
            kind: "reply",
            state: "received",
            text: "An email draft was suggested.",
            atMs: 1000,
            detail: "Email draft",
            emailDraft: "suggested"
        )
        var chat = MobileStore.Chat()
        chat.apply(HistoryPage(items: [item], before: nil))
        #expect(chat.lines.first?.emailDraftState == "suggested")
        #expect(chat.lines.first?.messageID == 55)

        chat.updateEmailDraftState(messageID: 55, state: "sent")
        #expect(chat.lines.first?.emailDraftState == "sent")
        #expect(chat.lines.first?.messageID == 55)
    }

    @Test func failsClosedOnUnknownStatesAndMalformedStagedPayloads() throws {
        let unknownStateJSON = """
        {
          "state": "pending_compliance",
          "revision": 4,
          "draft": {"to": "alice@example.com", "subject": "Check", "body": "Body"},
          "gmail_accounts": [{"id": "g1", "email": "konrad@gmail.com", "label": "Personal"}]
        }
        """
        let unknownSuggestion = try WorkspaceAPI.decoder.decode(EmailDraftSuggestion.self, from: Data(unknownStateJSON.utf8))
        #expect(unknownSuggestion.draftState == nil)
        #expect(unknownSuggestion.isActionable == false)
        #expect(unknownSuggestion.badgeLabel == "Pending Compliance")
        #expect(EmailDraftState.parse("pending_compliance") == nil)
        #expect(EmailDraftState.displayLabel(for: "   ") == "Unknown")

        let unknownPendingJSON = """
        {
          "message": 10,
          "bot_id": "bot-1",
          "bot_name": "EA",
          "session": {"core": "core-a", "address": "t1", "created_ms": 1},
          "state": "archived",
          "revision": 2,
          "created_ms": 2,
          "to": ["alice@example.com"],
          "subject": "S",
          "body_preview": "P",
          "body": "B"
        }
        """
        let unknownPending = try WorkspaceAPI.decoder.decode(PendingEmailDraft.self, from: Data(unknownPendingJSON.utf8))
        #expect(unknownPending.draftState == nil)

        let nullStagedJSON = """
        {
          "state": "suggested",
          "revision": 1,
          "draft": {"to": "alice@example.com", "subject": "S", "body": "B"},
          "staged": null
        }
        """
        let nullStaged = try WorkspaceAPI.decoder.decode(EmailDraftSuggestion.self, from: Data(nullStagedJSON.utf8))
        #expect(nullStaged.staged == nil)
        #expect(nullStaged.hasStaged == false)
        #expect(nullStaged.isActionable == true)

        let malformedSubfieldsJSON = """
        {
          "state": "suggested",
          "revision": 1,
          "draft": {"to": "alice@example.com", "subject": "S", "body": "B"},
          "staged": {"version": "not-an-int", "state": 123}
        }
        """
        let malformedSubfields = try WorkspaceAPI.decoder.decode(EmailDraftSuggestion.self, from: Data(malformedSubfieldsJSON.utf8))
        #expect(malformedSubfields.staged != nil)
        #expect(malformedSubfields.hasStaged == true)
        #expect(malformedSubfields.isActionable == false)

        for malformedLiteral in [#""legacy-staged""#, "true", "42", "[]"] {
            let json = """
            {
              "state": "reviewed",
              "revision": 2,
              "draft": {"to": "alice@example.com", "subject": "S", "body": "B"},
              "staged": \(malformedLiteral)
            }
            """
            let decoded = try WorkspaceAPI.decoder.decode(EmailDraftSuggestion.self, from: Data(json.utf8))
            #expect(decoded.staged == .unknownPlaceholder)
            #expect(decoded.hasStaged == true)
            #expect(decoded.isActionable == false)
        }
    }

    @MainActor @Test func tracksDistinctSendingAndDismissingActionKinds() async throws {
        let fixture = EmailDraftFixture()
        let session = SessionRef(core: "core-a", address: "t1", createdMs: 100)
        let dismissKey = MobileStore.EmailDraftKey(session: session, message: 11)
        let sendKey = MobileStore.EmailDraftKey(session: session, message: 12)

        let dismissTask = Task {
            await fixture.store.dismissEmailDraft(session: session, message: 11, revision: 1, in: fixture.connection)
        }
        let dismissReq = try await fixture.next("/api/history/core-a/t1/100/email-drafts/11/dismiss", method: "POST")
        #expect(fixture.store.emailDraftActing[dismissKey] == .dismissing)

        // Concurrent send on the same draft must be rejected without mutating the active action kind.
        let duplicate = await fixture.store.sendEmailDraft(session: session, message: 11, revision: 1, in: fixture.connection)
        if case .success = duplicate {
            Issue.record("Expected concurrent send while dismissing to fail")
        }
        #expect(fixture.store.emailDraftActing[dismissKey] == .dismissing)

        dismissReq.finish(#"{"state":"dismissed","revision":2}"#)
        _ = await dismissTask.value
        #expect(fixture.store.emailDraftActing[dismissKey] == nil)

        let sendTask = Task {
            await fixture.store.sendEmailDraft(session: session, message: 12, revision: 1, accountID: "g1", in: fixture.connection)
        }
        let sendReq = try await fixture.next("/api/history/core-a/t1/100/email-drafts/12/send", method: "POST")
        #expect(fixture.store.emailDraftActing[sendKey] == .sending)

        sendReq.finish(#"{"state":"sent","revision":2,"sent_account":"konrad@gmail.com"}"#)
        _ = await sendTask.value
        #expect(fixture.store.emailDraftActing[sendKey] == nil)
    }

    @MainActor @Test func keepsUncertainDraftVisibleInApprovalsOn502AndAcrossPolls() async throws {
        let fixture = EmailDraftFixture()
        let session = SessionRef(core: "core-a", address: "t7", createdMs: 1_700_000_000_000)
        let key = MobileStore.EmailDraftKey(session: session, message: 412)
        fixture.store.pendingEmailDrafts = [
            PendingEmailDraft(
                message: 412,
                botId: "bot-1",
                botName: "EA",
                session: session,
                state: "suggested",
                revision: 1,
                createdMs: 1_700_000_005_000,
                to: ["alice@example.com"],
                subject: "Follow-up",
                bodyPreview: "Hi Alice",
                body: "Hi Alice",
                gmailAccounts: [EmailDraftAccount(id: "g1", email: "konrad@gmail.com", label: "Personal")]
            )
        ]

        let sendTask = Task {
            await fixture.store.sendEmailDraft(session: session, message: 412, revision: 1, accountID: "g1", in: fixture.connection)
        }
        let sendReq = try await fixture.next("/api/history/core-a/t7/1700000000000/email-drafts/412/send", method: "POST")
        sendReq.finish(#"{"error":"Upstream Gmail timeout"}"#, status: 502)

        let refreshReq = try await fixture.next("/api/history/core-a/t7/1700000000000/email-drafts/412", method: "GET")
        refreshReq.finish("""
        {
          "state": "uncertain",
          "revision": 2,
          "draft": {"to": "alice@example.com", "subject": "Follow-up", "body": "Hi Alice"}
        }
        """)

        let result = await sendTask.value
        if case .success = result {
            Issue.record("Expected 502 send to return failure")
        }
        #expect(fixture.store.pendingEmailDrafts.count == 1)
        #expect(fixture.store.pendingEmailDrafts.first?.state == "uncertain")
        #expect(fixture.store.pendingEmailDrafts.first?.revision == 2)
        #expect(fixture.store.emailDraftSuggestions[key]?.draftState == .uncertain)

        // Subsequent Approvals polls that omit the uncertain draft must not silently wipe the warning.
        let pollTask = Task { await fixture.store.refreshApprovals(in: fixture.connection) }
        try await fixture.next("/api/approvals", method: "GET").finish(#"{"pending":[]}"#)
        try await fixture.next("/api/email-drafts/pending", method: "GET").finish(#"{"drafts":[]}"#)
        await pollTask.value

        #expect(fixture.store.pendingEmailDrafts.count == 1)
        #expect(fixture.store.pendingEmailDrafts.first?.draftState == .uncertain)

        fixture.store.clearUncertainPendingEmailDraft(session: session, message: 412)
        #expect(fixture.store.pendingEmailDrafts.isEmpty)
    }

    @MainActor @Test func keepsReviewedDraftInPendingAndUpdatesInPlaceOn409() async throws {
        let fixture = EmailDraftFixture()
        let session = SessionRef(core: "core-a", address: "t7", createdMs: 1_700_000_000_000)
        fixture.store.pendingEmailDrafts = [
            PendingEmailDraft(
                message: 501,
                botId: "bot-1",
                botName: "EA",
                session: session,
                state: "suggested",
                revision: 1,
                createdMs: 1_700_000_005_000,
                to: ["alice@example.com"],
                subject: "Old subject",
                bodyPreview: "Old body",
                body: "Old body"
            )
        ]

        // 409 on send -> refreshed as still-actionable "reviewed" updates in place.
        let sendTask = Task {
            await fixture.store.sendEmailDraft(session: session, message: 501, revision: 1, accountID: "g1", in: fixture.connection)
        }
        try await fixture.next("/api/history/core-a/t7/1700000000000/email-drafts/501/send", method: "POST")
            .finish(#"{"error":"Revision conflict"}"#, status: 409)
        try await fixture.next("/api/history/core-a/t7/1700000000000/email-drafts/501", method: "GET")
            .finish("""
            {
              "state": "reviewed",
              "revision": 2,
              "draft": {"to": "carol@example.com, dave@example.com", "subject": "Edited subject", "body": "Edited body"}
            }
            """)
        _ = await sendTask.value

        #expect(fixture.store.pendingEmailDrafts.count == 1)
        let updated = try #require(fixture.store.pendingEmailDrafts.first)
        #expect(updated.state == "reviewed")
        #expect(updated.revision == 2)
        #expect(updated.to == ["carol@example.com", "dave@example.com"])
        #expect(updated.subject == "Edited subject")
        #expect(updated.body == "Edited body")

        // 409 on dismiss -> refreshed as still-actionable "reviewed" also keeps and updates in place.
        let dismissTask = Task {
            await fixture.store.dismissEmailDraft(session: session, message: 501, revision: 2, in: fixture.connection)
        }
        try await fixture.next("/api/history/core-a/t7/1700000000000/email-drafts/501/dismiss", method: "POST")
            .finish(#"{"error":"Revision conflict"}"#, status: 409)
        try await fixture.next("/api/history/core-a/t7/1700000000000/email-drafts/501", method: "GET")
            .finish("""
            {
              "state": "reviewed",
              "revision": 3,
              "draft": {"to": "carol@example.com", "subject": "Latest subject", "body": "Latest body"}
            }
            """)
        _ = await dismissTask.value

        #expect(fixture.store.pendingEmailDrafts.count == 1)
        #expect(fixture.store.pendingEmailDrafts.first?.revision == 3)
        #expect(fixture.store.pendingEmailDrafts.first?.subject == "Latest subject")

        // 409 on dismiss -> refreshed as non-actionable "sent" removes from pendingEmailDrafts.
        let dismissSentTask = Task {
            await fixture.store.dismissEmailDraft(session: session, message: 501, revision: 3, in: fixture.connection)
        }
        try await fixture.next("/api/history/core-a/t7/1700000000000/email-drafts/501/dismiss", method: "POST")
            .finish(#"{"error":"Already sent"}"#, status: 409)
        try await fixture.next("/api/history/core-a/t7/1700000000000/email-drafts/501", method: "GET")
            .finish(#"{"state":"sent","revision":4,"sent_account":"konrad@gmail.com"}"#)
        _ = await dismissSentTask.value

        #expect(fixture.store.pendingEmailDrafts.isEmpty)
    }

    @MainActor @Test func overlappingForcedLoadsIgnoreStaleCompletionAndPreserveLoadingState() async throws {
        let fixture = EmailDraftFixture()
        let session = SessionRef(core: "core-a", address: "t2", createdMs: 200)
        let key = MobileStore.EmailDraftKey(session: session, message: 77)
        let path = "/api/history/core-a/t2/200/email-drafts/77"

        // Case A: older load completes first -> must be ignored and must NOT clear emailDraftLoading.
        let load1 = Task { await fixture.store.loadEmailDraft(session: session, message: 77, in: fixture.connection, force: true) }
        let req1 = try await fixture.next(path, method: "GET")
        #expect(fixture.store.emailDraftLoading.contains(key))

        let load2 = Task { await fixture.store.loadEmailDraft(session: session, message: 77, in: fixture.connection, force: true) }
        let req2 = try await fixture.next(path, method: "GET")

        req1.finish(#"{"state":"suggested","revision":1,"draft":{"to":"a@b.com","subject":"Stale","body":"Old"}}"#)
        await load1.value

        #expect(fixture.store.emailDraftSuggestions[key] == nil)
        #expect(fixture.store.emailDraftLoading.contains(key))

        req2.finish(#"{"state":"reviewed","revision":2,"draft":{"to":"a@b.com","subject":"Fresh","body":"New"}}"#)
        await load2.value

        #expect(fixture.store.emailDraftSuggestions[key]?.revision == 2)
        #expect(fixture.store.emailDraftSuggestions[key]?.draft?.subject == "Fresh")
        #expect(!fixture.store.emailDraftLoading.contains(key))

        // Case B: newer load completes first, then older load fails -> stale error must be ignored.
        let load3 = Task { await fixture.store.loadEmailDraft(session: session, message: 77, in: fixture.connection, force: true) }
        let req3 = try await fixture.next(path, method: "GET")

        let load4 = Task { await fixture.store.loadEmailDraft(session: session, message: 77, in: fixture.connection, force: true) }
        let req4 = try await fixture.next(path, method: "GET")

        req4.finish(#"{"state":"reviewed","revision":4,"draft":{"to":"a@b.com","subject":"Newest","body":"Latest"}}"#)
        await load4.value
        #expect(fixture.store.emailDraftSuggestions[key]?.revision == 4)
        #expect(!fixture.store.emailDraftLoading.contains(key))

        req3.finish(#"{"error":"Stale server error"}"#, status: 500)
        await load3.value

        #expect(fixture.store.emailDraftSuggestions[key]?.revision == 4)
        #expect(fixture.store.emailDraftErrors[key] == nil)
        #expect(!fixture.store.emailDraftLoading.contains(key))
    }

    @MainActor @Test func refreshApprovalsSurfacesNon404DraftErrorsWhilePreservingApprovals() async throws {
        let fixture = EmailDraftFixture()
        let approvalsJSON = #"{"pending":[{"id":"9","agent":"alpha","tool":"Bash"}]}"#

        let failingPoll = Task { await fixture.store.refreshApprovals(in: fixture.connection) }
        try await fixture.next("/api/approvals", method: "GET").finish(approvalsJSON)
        try await fixture.next("/api/email-drafts/pending", method: "GET")
            .finish(#"{"error":"Draft store unavailable"}"#, status: 500)
        try await fixture.next("/api/vault/requests", method: "GET").finish("[]")
        await failingPoll.value

        #expect(fixture.store.approvals.count == 1)
        #expect(fixture.store.approvals.first?.id == "9")
        #expect(fixture.store.approvalsProblem == "Draft store unavailable")

        // A 404 from an older server without the pending drafts and Vault routes clears the problem cleanly.
        let legacyPoll = Task { await fixture.store.refreshApprovals(in: fixture.connection) }
        try await fixture.next("/api/approvals", method: "GET").finish(approvalsJSON)
        try await fixture.next("/api/email-drafts/pending", method: "GET")
            .finish(#"{"error":"Not found"}"#, status: 404)
        try await fixture.next("/api/vault/requests", method: "GET")
            .finish(#"{"error":"Not found"}"#, status: 404)
        await legacyPoll.value

        #expect(fixture.store.approvals.count == 1)
        #expect(fixture.store.pendingEmailDrafts.isEmpty)
        #expect(fixture.store.approvalsProblem == nil)
    }
}

private final class EmailDraftRequests: URLProtocol, @unchecked Sendable {
    private static let lock = NSLock()
    nonisolated(unsafe) private static var pending: [EmailDraftRequests] = []

    override class func canInit(with request: URLRequest) -> Bool { true }
    override class func canonicalRequest(for request: URLRequest) -> URLRequest { request }
    override func startLoading() {
        Self.lock.withLock { Self.pending.append(self) }
    }
    override func stopLoading() {
        Self.lock.withLock { Self.pending.removeAll { $0 === self } }
    }

    static func next(_ path: String, method: String? = nil, host: String) async throws -> EmailDraftRequests {
        for _ in 0..<500 {
            if let found = lock.withLock({
                pending.firstIndex {
                    $0.request.url?.path == path
                        && $0.request.url?.host == host
                        && (method == nil || $0.request.httpMethod == method)
                }.map { pending.remove(at: $0) }
            }) {
                return found
            }
            try await Task.sleep(for: .milliseconds(10))
        }
        throw NSError(domain: "Expected EmailDraftRequests fixture for \(method ?? "ANY") \(path)", code: 1)
    }

    func finish(_ json: String, status: Int = 200) {
        let response = HTTPURLResponse(url: request.url!, statusCode: status, httpVersion: nil, headerFields: nil)!
        client?.urlProtocol(self, didReceive: response, cacheStoragePolicy: .notAllowed)
        client?.urlProtocol(self, didLoad: Data(json.utf8))
        client?.urlProtocolDidFinishLoading(self)
    }
}

@MainActor private struct EmailDraftFixture {
    let host = UUID().uuidString.lowercased() + ".emaildraft.test"
    let store: MobileStore
    let connection: UUID
    let directory = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)

    init() {
        let config = URLSessionConfiguration.ephemeral
        config.protocolClasses = [EmailDraftRequests.self]
        var api = WorkspaceAPI(base: URL(string: "https://" + host)!, token: "fixture")
        api.session = URLSession(configuration: config)
        store = MobileStore(api: api, journalDirectory: directory)
        connection = store.connectionID
    }

    func next(_ path: String, method: String? = nil) async throws -> EmailDraftRequests {
        try await EmailDraftRequests.next(path, method: method, host: host)
    }
}

/// A saved card is settled, and Cc, Bcc and the thread reach the card (#todo-7808).
@Test func savedDraftStateAndReplyFieldsDecode() throws {
    let decoder = SwarmHubWire.makeSnakeCaseDecoder()
    let saved = try decoder.decode(EmailDraftSuggestion.self, from: Data(#"""
    {"state":"saved_draft","revision":3,"comms":false,"saved_account":"ops@example.com","saved_at_ms":5,
     "draft":{"to":"a@example.com","subject":"S","body":"B","cc":"c@example.com","thread_id":"t9","in_reply_to":"<m@example.com>"},
     "gmail_accounts":[{"id":"a","email":"ops@example.com","label":"Ops","can_send":false,"can_draft":true}]}
    """#.utf8))
    #expect(saved.draftState == .savedDraft && !saved.isActionable && saved.badgeLabel == "Saved in Gmail")
    #expect(saved.savedAccount == "ops@example.com")
    #expect(saved.savedAtMs == 5 && saved.draft?.isReply == true)
    #expect(saved.draft?.shownCopies?.cc == ["c@example.com"] && saved.draft?.shownCopies?.bcc == [])
    #expect(EmailDraftState.saving.badgeLabel == "Saving…" && !EmailDraftState.saving.isActionable)

    let pending = try decoder.decode(PendingEmailDraft.self, from: Data(#"""
    {"message":7,"bot_id":"b","bot_name":"Bot","session":{"core":"local","address":"t1","created_ms":1},"state":"suggested",
     "revision":1,"created_ms":1,"to":["a@example.com"],"bcc":["x@example.com"],"thread_id":"t9","subject":"S",
     "body_preview":"B","body":"B","gmail_accounts":[]}
    """#.utf8))
    let shown = try #require(Optional(pending.payload))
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
