import Foundation
import Testing
@testable import AgentApp

@Suite("Herdr async message ingest")
struct HerdrAsyncIngestTests {
    @Test("Workspace decodes async_message_ingest capability")
    func workspaceDecodesAsyncMessageIngest() throws {
        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase

        let supported = try decoder.decode(
            HerdrClient.Workspace.self,
            from: Data(#"{"agents":[],"templates":[],"async_message_ingest":true}"#.utf8)
        )
        #expect(supported.supportsAsyncMessageIngest)

        let older = try decoder.decode(
            HerdrClient.Workspace.self,
            from: Data(#"{"agents":[],"templates":[]}"#.utf8)
        )
        #expect(!older.supportsAsyncMessageIngest)
    }

    @Test("MessageDelivery decodes accepted_async receipt")
    func messageDeliveryDecodesAcceptedAsync() throws {
        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase

        let receipt = try decoder.decode(
            HerdrClient.MessageDelivery.self,
            from: Data(#"{"delivered":true,"task_id":42,"queued":true,"priority":"person","accepted_async":true}"#.utf8)
        )
        #expect(receipt.queued == true)
        #expect(receipt.taskId == 42)
        #expect(receipt.priority == "person")
        #expect(receipt.acceptedAsync == true)
    }

    @Test("Brief sending transport state shows clean Sending… without elapsed timer")
    func sendingTransportShowsNoElapsedTimer() {
        let start = Date(timeIntervalSinceReferenceDate: 1_000)
        #expect(ActivityCopy.liveLine(nil, since: start, now: start + 1, status: .sending) == "Sending…")
        #expect(ActivityCopy.liveLine(nil, since: start, now: start + 27, status: .sending) == "Sending…")
    }
}
