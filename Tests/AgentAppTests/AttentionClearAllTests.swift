import Foundation
import Testing
@testable import AgentApp

/// Needs Attention's Clear All: dismisses what only reports, hides until it changes what waits for an answer,
/// keeps the approvals a server waits on, and Undo brings back exactly what it cleared.
@Suite(.serialized) @MainActor struct AttentionClearAllTests {
    private let start = Date(timeIntervalSinceReferenceDate: 800_000_000)

    private func at(_ store: AppStore, _ seconds: TimeInterval) {
        let date = start.addingTimeInterval(seconds)
        store.now = { date }
    }

    private func failedSend() -> ChatMessage { ChatMessage(role: .assistant, content: "", turnState: .notSent) }

    private func choice() -> ChatMessage {
        ChatMessage(role: .assistant, content: "Before I continue:\n\n```choices\nWhich van?\n- Keep it\n- Replace it\n```")
    }

    private func approval(_ id: Int, _ agent: String) throws -> HerdrClient.Approval {
        let json = #"{"id":\#(id),"agent":"\#(agent)","provider":"codex","tool":"send_whatsapp","cwd":"/","arguments":"{}"}"#
        return try JSONDecoder().decode(HerdrClient.Approval.self, from: Data(json.utf8))
    }

    private func names(_ store: AppStore, _ inboxes: [String: WorkspaceApprovalInbox]) -> [String] {
        store.attentionCache.snapshot(inboxes).attention.map(\.chat.displayName)
    }

    @Test func clearAllDismissesReportsHidesRequestsAndKeepsApprovals() throws {
        let fixture = ServerFixture { _ in (503, [:]) }
        let store = fixture.store
        at(store, 10)
        let failing = Bot(name: "Failing", backend: .herdr), asking = Bot(name: "Asking", backend: .herdr)
        let coder = Bot(name: "Coder", backend: .herdr), chooser = Bot(name: "Chooser", backend: .herdr)
        let failed = failedSend(), behind = failedSend(), card = choice()
        failing.messages = [failed]
        coder.messages = [behind]
        chooser.messages = [ChatMessage(role: .user, content: "Pick a van"), card]
        store.bots = [failing, asking, coder, chooser]
        let prompt = HerdrPrompt(since: start)
        store.herdrPrompts[coder.id] = prompt
        let inboxes = [fixture.server.id: WorkspaceApprovalInbox(server: fixture.server,
                                                                 requests: [asking.herdrAgentName: [try approval(1, asking.herdrAgentName)]],
                                                                 unavailable: false)]
        #expect(names(store, inboxes) == ["Asking", "Chooser", "Coder", "Failing"])
        let open = try #require(store.attentionCache.openCards(in: .bot(chooser)).first)

        let clear = store.clearAttention(inboxes: inboxes, readings: [:])
        #expect(Set(clear.marks) == [.turn(failed, in: .bot(failing)), .turn(behind, in: .bot(coder)),
                                     .prompt(prompt, of: coder, in: .bot(coder)), .card(open, in: .bot(chooser))])
        #expect(clear.marks.filter(\.clearable).count == 2)
        #expect(!clear.marks.contains { $0.kind == .approval })
        #expect(clear.result == AttentionClearResult(cleared: 4, remaining: 1))
        #expect(clear.result.summary == "Cleared 4 · 1 still needs an answer")
        // The sidebar badge drops at once; only the approval stays.
        #expect(names(store, inboxes) == ["Asking"])
        #expect(store.attentionBadgeCount(inboxes: inboxes, readings: [:]) == 1)
        #expect(store.attentionCache.snapshot(inboxes).attention.first?.reviews.map(\.request.id) == [1])
    }

    @Test func undoRestoresExactlyWhatWasCleared() throws {
        let fixture = ServerFixture { _ in (503, [:]) }
        let store = fixture.store
        at(store, 0)
        let failing = Bot(name: "Failing", backend: .herdr), coder = Bot(name: "Coder", backend: .herdr)
        let chooser = Bot(name: "Chooser", backend: .herdr), quiet = Bot(name: "Quiet", backend: .herdr)
        failing.messages = [failedSend()]
        chooser.messages = [choice()]
        quiet.messages = [failedSend()]
        store.bots = [failing, coder, chooser, quiet]
        // Hidden before, with an older dismissal of an earlier question that a newer one replaced.
        let earlier = AttentionMark.prompt(HerdrPrompt(since: start), of: coder, in: .bot(coder))
        store.dismiss(earlier)
        store.herdrPrompts[coder.id] = HerdrPrompt(since: start.addingTimeInterval(5))
        store.dismiss(try #require(store.attentionCache.snapshot([:]).attention.first { $0.chat.displayName == "Quiet" }?.chatAction))
        let before = store.dismissedAttention
        #expect(names(store, [:]) == ["Chooser", "Coder", "Failing"])

        at(store, 20)
        let clear = store.clearAttention(inboxes: [:], readings: [:])
        #expect(clear.marks.count == 3 && names(store, [:]).isEmpty)
        #expect(store.attentionBadgeCount(inboxes: [:], readings: [:]) == 0)

        store.undoClear(clear)
        #expect(store.dismissedAttention == before)
        #expect(names(store, [:]) == ["Chooser", "Coder", "Failing"])
        #expect(store.attentionBadgeCount(inboxes: [:], readings: [:]) == 3)
    }

    @Test func clearedItemsReturnWhenSomethingNewHappens() {
        let fixture = ServerFixture { _ in (503, [:]) }
        let store = fixture.store
        at(store, 10)
        let coder = Bot(name: "Coder", backend: .herdr), writer = Bot(name: "Writer", backend: .herdr)
        writer.messages = [failedSend()]
        store.bots = [coder, writer]
        store.herdrPrompts[coder.id] = HerdrPrompt(since: start)
        _ = store.clearAttention(inboxes: [:], readings: [:])
        #expect(names(store, [:]).isEmpty)

        store.herdrPrompts[coder.id] = HerdrPrompt(since: start.addingTimeInterval(20))
        writer.messages.append(failedSend())
        #expect(names(store, [:]) == ["Coder", "Writer"])
        #expect(store.attentionBadgeCount(inboxes: [:], readings: [:]) == 2)
    }

    @Test func ciFailuresAreReviewedOnTheServerOnlyAfterUndoIsNoLongerOffered() async throws {
        let fixture = ServerFixture { request in
            let path = request.url?.path ?? ""
            return path.hasPrefix("/api/attention/ci/") && path.hasSuffix("/review") ? (200, ["reviewed": true]) : (404, [:])
        }
        let store = fixture.store
        let failure = HerdrClient.CIFailure(id: 42, bot: "Writer", pullRequest: "1", checkRun: "")
        let readings = [fixture.server.id: WorkspaceAttentionReading(server: fixture.server, failures: [failure])]

        let undone = store.clearAttention(inboxes: [:], readings: readings)
        #expect(undone.result == AttentionClearResult(cleared: 1, remaining: 0))
        #expect(store.pendingCI(on: fixture.server, readings: readings).isEmpty)
        #expect(store.attentionBadgeCount(inboxes: [:], readings: readings) == 0)
        store.undoClear(undone)
        #expect(store.pendingCI(on: fixture.server, readings: readings) == [failure])
        #expect(await store.finishClearing(undone) == 0)
        #expect(!fixture.paths.contains("/api/attention/ci/42/review"))
        #expect(store.pendingCI(on: fixture.server, readings: readings) == [failure])

        let kept = store.clearAttention(inboxes: [:], readings: readings)
        #expect(!fixture.paths.contains("/api/attention/ci/42/review"))
        #expect(await store.finishClearing(kept) == 0)
        #expect(fixture.paths.contains("/api/attention/ci/42/review"))
        #expect(store.pendingCI(on: fixture.server, readings: readings).isEmpty)
    }

    @Test func aRefusedReviewAfterClearAllShowsTheFailureAgain() async throws {
        let fixture = ServerFixture { request in
            request.url?.path == "/api/attention/ci/42/review" ? (500, ["error": "down"]) : (404, [:])
        }
        let store = fixture.store
        let bot = Bot(name: "Writer", backend: .herdr)
        bot.messages = [failedSend()]
        store.bots = [bot]
        let failure = HerdrClient.CIFailure(id: 42, bot: "Writer", pullRequest: "1", checkRun: "")
        let readings = [fixture.server.id: WorkspaceAttentionReading(server: fixture.server, failures: [failure])]
        let clear = store.clearAttention(inboxes: [:], readings: readings)
        #expect(clear.result.cleared == 2)
        #expect(await store.finishClearing(clear) == 1)
        #expect(store.pendingCI(on: fixture.server, readings: readings) == [failure])
    }
}
