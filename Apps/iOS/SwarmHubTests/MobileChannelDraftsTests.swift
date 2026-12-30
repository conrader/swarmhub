import Foundation
import Testing
@testable import SwarmHub

struct MobileChannelDraftsTests {
    @Test func decodesPendingDraftsAcrossAllFiveChannels() throws {
        let payloads: [(channel: MessagingChannel, json: String, expectedAccount: String, expectedChat: String, expectedRecipient: String)] = [
            (
                .whatsapp,
                """
                {
                  "accounts": [
                    {
                      "id": "wa-1",
                      "label": "Work Phone",
                      "phone_number": "+48500111222",
                      "pending_drafts": [
                        {
                          "id": "draft-wa-1",
                          "account_id": "wa-1",
                          "bot_name": "Jarvis",
                          "chat_jid": "48500123456@s.whatsapp.net",
                          "recipient_name": "Maya",
                          "body": "See you at 3pm!",
                          "status": "pending",
                          "created_ms": 1700000001000,
                          "updated_ms": 1700000001000
                        }
                      ]
                    }
                  ]
                }
                """,
                "Work Phone",
                "48500123456@s.whatsapp.net",
                "Maya"
            ),
            (
                .telegram,
                """
                {
                  "accounts": [
                    {
                      "id": "tg-1",
                      "label": "",
                      "username": "jarvis_ops_bot",
                      "pending_drafts": [
                        {
                          "id": "draft-tg-1",
                          "account_id": "tg-1",
                          "bot_name": "OpsBot",
                          "chat_id": "99887766",
                          "recipient_name": "Alex",
                          "body": "Deployment finished.",
                          "status": "pending",
                          "created_ms": 1700000002000,
                          "updated_ms": 1700000002000
                        }
                      ]
                    }
                  ]
                }
                """,
                "@jarvis_ops_bot",
                "99887766",
                "Alex"
            ),
            (
                .line,
                """
                {
                  "accounts": [
                    {
                      "id": "line-1",
                      "label": "Tokyo Office",
                      "display_name": "LINE Official",
                      "pending_drafts": [
                        {
                          "id": "draft-line-1",
                          "account_id": "line-1",
                          "bot_name": "Concierge",
                          "chat_id": "U1234567890",
                          "recipient_name": "Kenji",
                          "body": "Reservation confirmed.",
                          "status": "pending",
                          "created_ms": 1700000003000,
                          "updated_ms": 1700000003000
                        }
                      ]
                    }
                  ]
                }
                """,
                "Tokyo Office",
                "U1234567890",
                "Kenji"
            ),
            (
                .messenger,
                """
                {
                  "accounts": [
                    {
                      "id": "fb-1",
                      "label": "",
                      "account_handle": "alex.example",
                      "pending_drafts": [
                        {
                          "id": "draft-fb-1",
                          "account_id": "fb-1",
                          "bot_name": "Assistant",
                          "chat_id": "thread-42",
                          "recipient_name": "Chris",
                          "body": "On my way!",
                          "status": "approved",
                          "error": "Delivery in flight",
                          "created_ms": 1700000004000,
                          "updated_ms": 1700000004000
                        }
                      ]
                    }
                  ]
                }
                """,
                "alex.example",
                "thread-42",
                "Chris"
            ),
            (
                .wechat,
                """
                {
                  "accounts": [
                    {
                      "id": "wx-1",
                      "label": "WeCom Sales",
                      "pending_drafts": [
                        {
                          "id": "draft-wx-1",
                          "account_id": "wx-1",
                          "bot_name": "SalesBot",
                          "chat_id": "wxid_abc",
                          "recipient_name": "Lin",
                          "body": "Quote attached.",
                          "status": "approved",
                          "error": "Bridge timed out",
                          "created_ms": 1700000005000,
                          "updated_ms": 1700000005000
                        }
                      ]
                    }
                  ]
                }
                """,
                "WeCom Sales",
                "wxid_abc",
                "Lin"
            ),
        ]

        for entry in payloads {
            let decoded = try WorkspaceAPI.decoder.decode(ChannelAccountsResponse.self, from: Data(entry.json.utf8))
            let account = try #require(decoded.accounts.first)
            let wire = try #require(account.pendingDrafts.first)
            let draft = wire.toPendingDraft(channel: entry.channel, accountLabel: account.resolvedLabel(for: entry.channel))

            #expect(draft.channel == entry.channel)
            #expect(draft.accountLabel == entry.expectedAccount)
            #expect(draft.chatID == entry.expectedChat)
            #expect(draft.recipientTitle == entry.expectedRecipient)
            if entry.channel == .messenger {
                #expect(!draft.canApprove)
                #expect(draft.isInFlight)
                #expect(!draft.canDismiss)
            } else if entry.channel == .wechat {
                #expect(!draft.canApprove)
                #expect(!draft.isInFlight)
                #expect(draft.canDismiss)
            } else {
                #expect(draft.canApprove)
                #expect(!draft.isInFlight)
            }
        }
    }

    @MainActor @Test func fetchesAllFiveChannelsGracefullyIgnoring404AndEmpty() async throws {
        let fixture = ChannelDraftFixture { request in
            switch request.url?.path {
            case "/api/integrations/whatsapp/accounts":
                return (200, """
                {"accounts":[{"id":"wa-1","label":"Personal WA","pending_drafts":[
                  {"id":"d1","account_id":"wa-1","bot_name":"Jarvis","chat_jid":"123@s.whatsapp.net","recipient_name":"Maya","body":"Hello from WA","status":"pending","created_ms":1000,"updated_ms":1000}
                ]}]}
                """)
            case "/api/integrations/telegram/accounts":
                return (404, #"{"error":"Not found"}"#)
            case "/api/integrations/line/accounts":
                return (200, #"{"accounts":[]}"#)
            case "/api/integrations/messenger/accounts":
                return (500, #"{"error":"Temporary bridge error"}"#)
            case "/api/integrations/wechat/accounts":
                return (200, """
                {"accounts":[{"id":"wx-1","label":"WeCom","pending_drafts":[
                  {"id":"d2","account_id":"wx-1","bot_name":"Ops","chat_id":"wx-9","recipient_name":"Wei","body":"Hello from WeChat","status":"pending","created_ms":2000,"updated_ms":2000}
                ]}]}
                """)
            default:
                return (404, #"{}"#)
            }
        }

        await fixture.store.refreshChannelDrafts(in: fixture.connection)

        #expect(fixture.store.approvalsProblem == nil)
        #expect(fixture.store.pendingChannelDrafts.count == 2)
        // Newest created_ms first.
        #expect(fixture.store.pendingChannelDrafts[0].channel == .wechat)
        #expect(fixture.store.pendingChannelDrafts[0].draftID == "d2")
        #expect(fixture.store.pendingChannelDrafts[1].channel == .whatsapp)
        #expect(fixture.store.pendingChannelDrafts[1].draftID == "d1")
        #expect(fixture.store.pendingApprovalsBadgeCount == 2)
    }

    @MainActor @Test func approvesAndRejectsDraftsWithExpectedPathsPayloadsAndBadgeUpdates() async throws {
        let recorder = RequestRecorder()
        let fixture = ChannelDraftFixture { request in
            recorder.record(request)
            switch (request.httpMethod, request.url?.path) {
            case ("POST", "/api/integrations/whatsapp/drafts/wa-draft-1/approve"):
                return (200, """
                {"id":"wa-draft-1","account_id":"wa-1","bot_name":"Jarvis","chat_jid":"123@s.whatsapp.net","recipient_name":"Maya","body":"Hi Maya","status":"sent","created_ms":1000,"updated_ms":1001}
                """)
            case ("POST", "/api/integrations/messenger/drafts/fb-draft-1/approve"):
                return (200, """
                {"draft":{"id":"fb-draft-1","account_id":"fb-1","bot_name":"Jarvis","chat_id":"t-1","recipient_name":"Sam","body":"Hi Sam","status":"sent","created_ms":1002,"updated_ms":1003}}
                """)
            case ("POST", "/api/integrations/telegram/drafts/tg-draft-1/reject"):
                return (200, """
                {"id":"tg-draft-1","account_id":"tg-1","bot_name":"Jarvis","chat_id":"99","recipient_name":"Alex","body":"No thanks","status":"rejected","created_ms":1004,"updated_ms":1005}
                """)
            case ("POST", "/api/integrations/messenger/drafts/fb-draft-2/dismiss"):
                return (200, """
                {"draft":{"id":"fb-draft-2","account_id":"fb-1","bot_name":"Jarvis","chat_id":"t-2","recipient_name":"Pat","body":"Stuck","status":"rejected","created_ms":1006,"updated_ms":1007}}
                """)
            default:
                return (404, #"{"error":"Unexpected route"}"#)
            }
        }

        let waDraft = PendingChannelDraft(
            channel: .whatsapp, draftID: "wa-draft-1", accountID: "wa-1", accountLabel: "Work WA",
            botName: "Jarvis", chatID: "123@s.whatsapp.net", recipientName: "Maya",
            body: "Hi Maya", replyTo: nil, status: "pending", cardID: nil, providerMsgID: nil,
            error: nil, createdMs: 1000, updatedMs: 1000
        )
        let fbDraft = PendingChannelDraft(
            channel: .messenger, draftID: "fb-draft-1", accountID: "fb-1", accountLabel: "FB Personal",
            botName: "Jarvis", chatID: "t-1", recipientName: "Sam",
            body: "Hi Sam", replyTo: nil, status: "pending", cardID: nil, providerMsgID: nil,
            error: nil, createdMs: 1002, updatedMs: 1002
        )
        let tgDraft = PendingChannelDraft(
            channel: .telegram, draftID: "tg-draft-1", accountID: "tg-1", accountLabel: "@jarvis",
            botName: "Jarvis", chatID: "99", recipientName: "Alex",
            body: "No thanks", replyTo: nil, status: "approved", cardID: nil, providerMsgID: nil,
            error: "Timed out", createdMs: 1004, updatedMs: 1004
        )
        let fbDismissDraft = PendingChannelDraft(
            channel: .messenger, draftID: "fb-draft-2", accountID: "fb-1", accountLabel: "FB Personal",
            botName: "Jarvis", chatID: "t-2", recipientName: "Pat",
            body: "Stuck", replyTo: nil, status: "approved", cardID: nil, providerMsgID: nil,
            error: "Failed after approval", createdMs: 1006, updatedMs: 1006
        )

        fixture.store.approvals = [Approvals.Pending(id: "tool-1", agent: "jarvis", tool: "Bash")]
        fixture.store.pendingChannelDrafts = [waDraft, fbDraft, tgDraft, fbDismissDraft]
        #expect(fixture.store.pendingApprovalsBadgeCount == 5)

        // 1. Approve WhatsApp draft (direct JSON response)
        let waResult = await fixture.store.approveChannelDraft(waDraft, in: fixture.connection)
        #expect((try? waResult.get().status) == "sent")
        #expect(fixture.store.pendingApprovalsBadgeCount == 4)

        // 2. Approve Messenger draft (wrapped {"draft": ...} envelope)
        let fbResult = await fixture.store.approveChannelDraft(fbDraft, in: fixture.connection)
        #expect((try? fbResult.get().status) == "sent")
        #expect(fixture.store.pendingApprovalsBadgeCount == 3)

        // 3. Dismiss approved Telegram draft -> POST /reject with dismiss_approved: true + reason
        let tgResult = await fixture.store.rejectChannelDraft(
            tgDraft,
            reason: "Already sent manually",
            dismissApproved: true,
            in: fixture.connection
        )
        #expect((try? tgResult.get().status) == "rejected")
        #expect(fixture.store.pendingApprovalsBadgeCount == 2)

        // 4. Dismiss approved Messenger draft -> POST /dismiss without dismiss_approved key
        let fbDismissResult = await fixture.store.rejectChannelDraft(
            fbDismissDraft,
            reason: "Cancel",
            dismissApproved: true,
            in: fixture.connection
        )
        #expect((try? fbDismissResult.get().status) == "rejected")
        #expect(fixture.store.pendingChannelDrafts.isEmpty)
        #expect(fixture.store.pendingApprovalsBadgeCount == 1)

        let recorded = recorder.all()
        #expect(recorded.count == 4)
        #expect(recorded[0].path == "/api/integrations/whatsapp/drafts/wa-draft-1/approve")
        #expect(recorded[1].path == "/api/integrations/messenger/drafts/fb-draft-1/approve")
        #expect(recorded[2].path == "/api/integrations/telegram/drafts/tg-draft-1/reject")
        #expect(recorded[2].json?["dismiss_approved"] as? Bool == true)
        #expect(recorded[2].json?["reason"] as? String == "Already sent manually")
        #expect(recorded[3].path == "/api/integrations/messenger/drafts/fb-draft-2/dismiss")
        #expect(recorded[3].json?["dismiss_approved"] == nil)
        #expect(recorded[3].json?["reason"] as? String == "Cancel")
    }

    @MainActor @Test func failedApproveKeepsDraftAndRecordsError() async {
        let fixture = ChannelDraftFixture { _ in
            (500, #"{"error":"WhatsApp session disconnected"}"#)
        }
        let draft = PendingChannelDraft(
            channel: .whatsapp, draftID: "d-err", accountID: "wa-1", accountLabel: "Work WA",
            botName: "Jarvis", chatID: "123@s.whatsapp.net", recipientName: "Maya",
            body: "Ping", replyTo: nil, status: "pending", cardID: nil, providerMsgID: nil,
            error: nil, createdMs: 1000, updatedMs: 1000
        )
        fixture.store.pendingChannelDrafts = [draft]

        let result = await fixture.store.approveChannelDraft(draft, in: fixture.connection)
        if case .success = result {
            Issue.record("Expected approveChannelDraft to fail")
        }
        #expect(fixture.store.pendingChannelDrafts.count == 1)
        #expect(fixture.store.channelDraftErrors[draft.key] == "WhatsApp session disconnected")
        #expect(fixture.store.channelDraftActing[draft.key] == nil)
    }

    @MainActor @Test func matchesInlineChatDraftCardWithoutBreakingUnsavedFences() {
        let fixture = ChannelDraftFixture { _ in (200, #"{"accounts":[]}"#) }
        let pending = PendingChannelDraft(
            channel: .whatsapp, draftID: "wa-99", accountID: "wa-1", accountLabel: "Personal",
            botName: "Jarvis", chatID: "48500123456@s.whatsapp.net", recipientName: "Maya",
            body: "See you at 3pm!", replyTo: nil, status: "pending", cardID: nil, providerMsgID: nil,
            error: nil, createdMs: 1000, updatedMs: 1000
        )
        fixture.store.pendingChannelDrafts = [pending]

        let matchingCard = ChannelDraftCard(
            to: "Maya",
            from: "+48 500 111 222",
            subject: nil,
            channel: "WhatsApp",
            body: "  See you   at 3pm! \n",
            emailFence: false,
            direction: nil
        )
        #expect(fixture.store.matchingPendingChannelDraft(for: matchingCard, botName: "Jarvis") == pending)

        // Unsaved fence with different body must NOT match (preserves copy-only fallback).
        let unsavedCard = ChannelDraftCard(
            to: "Maya",
            from: nil,
            subject: nil,
            channel: "WhatsApp",
            body: "Different unsaved text",
            emailFence: false,
            direction: nil
        )
        #expect(fixture.store.matchingPendingChannelDraft(for: unsavedCard, botName: "Jarvis") == nil)

        // Inbound message or email fence must NOT match.
        let inboundCard = ChannelDraftCard(
            to: "Maya",
            from: nil,
            subject: nil,
            channel: "WhatsApp",
            body: "See you at 3pm!",
            emailFence: false,
            direction: "inbound"
        )
        #expect(fixture.store.matchingPendingChannelDraft(for: inboundCard) == nil)
    }

    @Test func detectsLineMessengerWeChatBrandsWithoutFalsePositives() {
        #expect(ChannelBrand.detect(channel: "LINE") == .line)
        #expect(ChannelBrand.detect(channel: "line_draft") == .line)
        #expect(ChannelBrand.detect(channel: "GitHub") == .github)
        #expect(ChannelBrand.detect(channel: "github_draft") == .github)
        // GitHub has a draft type of its own. It is not a chat with recipients.
        #expect(!MessagingChannel.allCases.map(\.rawValue).contains("github"))
        #expect(ChannelBrand.detect(channel: "Messenger") == .messenger)
        #expect(ChannelBrand.detect(channel: "Facebook Messenger") == .messenger)
        #expect(ChannelBrand.detect(channel: "WeChat") == .wechat)
        #expect(ChannelBrand.detect(channel: "WeCom") == .wechat)
        // Guard against "line" substring false positives.
        #expect(ChannelBrand.detect(channel: "LinkedIn") == .linkedin)
        #expect(ChannelBrand.detect(channel: "Bash", hintText: "echo online headline") == .other)
    }
}

// MARK: - Test Helpers

private struct RecordedRequest: Sendable {
    let method: String
    let path: String
    let bodyData: Data?

    var json: [String: Any]? {
        guard let bodyData, !bodyData.isEmpty else { return nil }
        return try? JSONSerialization.jsonObject(with: bodyData) as? [String: Any]
    }
}

private final class RequestRecorder: @unchecked Sendable {
    private let lock = NSLock()
    private var items: [RecordedRequest] = []

    func record(_ request: URLRequest) {
        let body: Data?
        if let direct = request.httpBody {
            body = direct
        } else if let stream = request.httpBodyStream {
            stream.open()
            defer { stream.close() }
            var data = Data()
            var buffer = [UInt8](repeating: 0, count: 4096)
            while stream.hasBytesAvailable {
                let read = stream.read(&buffer, maxLength: buffer.count)
                if read <= 0 { break }
                data.append(buffer, count: read)
            }
            body = data
        } else {
            body = nil
        }
        let item = RecordedRequest(
            method: request.httpMethod ?? "GET",
            path: request.url?.path ?? "",
            bodyData: body
        )
        lock.withLock { items.append(item) }
    }

    func all() -> [RecordedRequest] {
        lock.withLock { items }
    }
}

private final class ChannelDraftProtocol: URLProtocol, @unchecked Sendable {
    private static let lock = NSLock()
    nonisolated(unsafe) private static var handlers: [String: @Sendable (URLRequest) -> (Int, String)] = [:]

    static func register(host: String, handler: @escaping @Sendable (URLRequest) -> (Int, String)) {
        lock.withLock { handlers[host] = handler }
    }

    override class func canInit(with request: URLRequest) -> Bool { true }
    override class func canonicalRequest(for request: URLRequest) -> URLRequest { request }

    override func startLoading() {
        let host = request.url?.host ?? ""
        let handler = Self.lock.withLock { Self.handlers[host] }
        let (status, body) = handler?(request) ?? (404, #"{}"#)
        let response = HTTPURLResponse(
            url: request.url!,
            statusCode: status,
            httpVersion: "HTTP/1.1",
            headerFields: ["Content-Type": "application/json"]
        )!
        client?.urlProtocol(self, didReceive: response, cacheStoragePolicy: .notAllowed)
        client?.urlProtocol(self, didLoad: Data(body.utf8))
        client?.urlProtocolDidFinishLoading(self)
    }

    override func stopLoading() {}
}

@MainActor private struct ChannelDraftFixture {
    let host = UUID().uuidString.lowercased() + ".channeldrafts.test"
    let store: MobileStore
    let connection: UUID
    let directory = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)

    init(handler: @escaping @Sendable (URLRequest) -> (Int, String)) {
        ChannelDraftProtocol.register(host: host, handler: handler)
        let config = URLSessionConfiguration.ephemeral
        config.protocolClasses = [ChannelDraftProtocol.self]
        var api = WorkspaceAPI(base: URL(string: "https://" + host)!, token: String(repeating: "a", count: 64))
        api.session = URLSession(configuration: config)
        store = MobileStore(defaults: UserDefaults(suiteName: host)!, api: api, journalDirectory: directory)
        connection = store.connectionID
    }
}
