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
}
