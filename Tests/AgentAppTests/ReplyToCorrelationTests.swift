import Foundation
import Testing
@testable import AgentApp

@Suite struct ReplyToCorrelationTests {
    private func snakeCaseDecoder() -> JSONDecoder {
        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase
        return decoder
    }

    @Test func decodesHerdrItemWithReplyToFields() throws {
        let json = """
        {
            "id": 102,
            "kind": "reply",
            "text": "Here is the answer.",
            "reply_to_id": 101,
            "reply_to_excerpt": "What is the status?",
            "reply_to_ids": [100, 101],
            "answer_id": 102
        }
        """
        let item = try snakeCaseDecoder().decode(HerdrClient.Item.self, from: Data(json.utf8))
        #expect(item.id == 102)
        #expect(item.kind == "reply")
        #expect(item.text == "Here is the answer.")
        #expect(item.replyToId == 101)
        #expect(item.replyToExcerpt == "What is the status?")
        #expect(item.replyToIds == [100, 101])
        #expect(item.answerId == 102)
    }

    @Test func decodesHerdrItemWithoutReplyToFieldsForOlderServers() throws {
        let json = """
        {
            "id": 55,
            "kind": "reply",
            "text": "Legacy reply."
        }
        """
        let item = try snakeCaseDecoder().decode(HerdrClient.Item.self, from: Data(json.utf8))
        #expect(item.id == 55)
        #expect(item.text == "Legacy reply.")
        #expect(item.replyToId == nil)
        #expect(item.replyToExcerpt == nil)
        #expect(item.replyToIds == nil)
        #expect(item.answerId == nil)
    }

    @Test func decodesTeamHistoryEntryWithAndWithoutReplyToFields() throws {
        let withFields = """
        {
            "id": 9,
            "bot": "bot-1",
            "kind": "said",
            "text": "Done.",
            "at_ms": 1700000000000,
            "unread": true,
            "notify": false,
            "journal": 44,
            "reply_to_id": 43,
            "reply_to_excerpt": "Please deploy"
        }
        """
        let entry = try snakeCaseDecoder().decode(HerdrClient.TeamPage.Entry.self, from: Data(withFields.utf8))
        #expect(entry.replyToId == 43)
        #expect(entry.replyToExcerpt == "Please deploy")

        let legacy = """
        {
            "id": 10,
            "bot": "bot-1",
            "kind": "said",
            "text": "Legacy.",
            "at_ms": 1700000000001,
            "unread": false,
            "notify": false,
            "journal": 45
        }
        """
        let legacyEntry = try snakeCaseDecoder().decode(HerdrClient.TeamPage.Entry.self, from: Data(legacy.utf8))
        #expect(legacyEntry.replyToId == nil)
        #expect(legacyEntry.replyToExcerpt == nil)
    }

    @Test func deliveryReceiptDecodesWithoutTaskIDForBackwardCompatibility() throws {
        let legacyJSON = """
        {
            "server": "srv-1",
            "core": "c1",
            "address": "a1",
            "createdMs": 1234,
            "after": 10,
            "taskDigest": "AAAA"
        }
        """
        let receipt = try JSONDecoder().decode(HerdrDeliveryReceipt.self, from: Data(legacyJSON.utf8))
        #expect(receipt.server == "srv-1")
        #expect(receipt.taskID == nil)
    }

    @MainActor
    @Test func linksAssistantReplyToUserMessageViaHerdrTaskID() {
        let serverID = "srv-a"
        let question = ChatMessage(
            role: .user,
            content: "Run the migration",
            metadata: [AppStore.herdrTaskIDKey: AppStore.herdrTaskIDValue(serverID: serverID, taskID: 77)]
        )
        let otherQuestion = ChatMessage(
            role: .user,
            content: "Other server task",
            metadata: [AppStore.herdrTaskIDKey: AppStore.herdrTaskIDValue(serverID: "srv-b", taskID: 77)]
        )
        let reply = ChatMessage(
            role: .assistant,
            content: "Migration finished.",
            metadata: [AppStore.herdrReplyToExcerptKey: "stale excerpt"]
        )

        let changed = AppStore.applyHerdrReplyCorrelation(
            to: reply,
            replyToId: 77,
            replyToExcerpt: "Run the migration",
            serverID: serverID,
            in: [otherQuestion, question, reply]
        )

        #expect(changed == true)
        #expect(reply.replyToID == question.id)
        #expect(reply.metadata[AppStore.herdrReplyToExcerptKey] == nil)
    }

    @MainActor
    @Test func storesFallbackExcerptWhenOriginalQuestionIsNotLoaded() {
        let reply = ChatMessage(role: .assistant, content: "Answered from earlier session.")

        let changed = AppStore.applyHerdrReplyCorrelation(
            to: reply,
            replyToId: 999,
            replyToExcerpt: "  Earlier question excerpt  ",
            serverID: "srv-a",
            in: [reply]
        )

        #expect(changed == true)
        #expect(reply.replyToID == nil)
        #expect(reply.metadata[AppStore.herdrReplyToExcerptKey] == "Earlier question excerpt")
    }

    @MainActor
    @Test func buildsAnswerByQuestionIDMappingCleanly() {
        let q1 = ChatMessage(role: .user, content: "Question 1")
        let q2 = ChatMessage(role: .user, content: "Question 2")
        let q3 = ChatMessage(role: .user, content: "Unanswered question")
        let a1First = ChatMessage(role: .assistant, content: "First answer to Q1", replyToID: q1.id)
        let a1Second = ChatMessage(role: .assistant, content: "Follow-up to Q1", replyToID: q1.id)
        let userReplyToBot = ChatMessage(role: .user, content: "Thanks", replyToID: a1First.id)
        let a2 = ChatMessage(role: .assistant, content: "Answer to Q2", replyToID: q2.id)

        let map = ChatView.answerByQuestionID([q1, q2, q3, a1First, a1Second, userReplyToBot, a2])

        #expect(map.count == 2)
        #expect(map[q1.id]?.id == a1First.id)
        #expect(map[q2.id]?.id == a2.id)
        #expect(map[q3.id] == nil)
        #expect(map[a1First.id] == nil)
    }

    @MainActor
    @Test func awaitingAnswerIDsExcludesPreMigrationMessagesBeforeLatestReply() {
        let oldUser = ChatMessage(role: .user, content: "Old pre-migration question")
        let oldReply = ChatMessage(role: .assistant, content: "Old reply without replyToID")
        let tailUser1 = ChatMessage(role: .user, content: "Recent question 1")
        let tailUser2 = ChatMessage(role: .user, content: "Recent question 2")

        let awaiting = ChatView.awaitingAnswerIDs([oldUser, oldReply, tailUser1, tailUser2])
        #expect(!awaiting.contains(oldUser.id))
        #expect(awaiting.contains(tailUser1.id))
        #expect(awaiting.contains(tailUser2.id))
        #expect(ChatView.awaitingAnswerIDs([oldUser, oldReply]).isEmpty)
        #expect(ChatView.awaitingAnswerIDs([tailUser1]) == [tailUser1.id])
    }
}
