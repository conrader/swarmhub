import Foundation
import Testing
@testable import AgentApp

/// Needs Attention: dismiss one item, clear all, and hide items that still need an answer until they change.
@Suite(.serialized) @MainActor struct AttentionDismissTests {
    private let start = Date(timeIntervalSinceReferenceDate: 800_000_000)

    private func at(_ store: AppStore, _ seconds: TimeInterval) {
        let date = start.addingTimeInterval(seconds)
        store.now = { date }
    }

    private func failedSend() -> ChatMessage {
        ChatMessage(role: .assistant, content: "", turnState: .notSent)
    }

    private func approval(_ id: Int, _ agent: String) throws -> HerdrClient.Approval {
        let json = #"{"id":\#(id),"agent":"\#(agent)","provider":"codex","tool":"send_whatsapp","cwd":"/","arguments":"{}"}"#
        return try JSONDecoder().decode(HerdrClient.Approval.self, from: Data(json.utf8))
    }

    private func row(_ store: AppStore, _ name: String, _ inboxes: [String: WorkspaceApprovalInbox] = [:]) -> WorkspaceActivityItem? {
        store.attentionCache.snapshot(inboxes).attention.first { $0.chat.displayName == name }
    }

    @Test func dismissHidesAFailedSendUntilANewerOneArrives() throws {
        let fixture = ServerFixture { _ in (503, [:]) }
        let store = fixture.store
        at(store, 0)
        let bot = Bot(name: "Writer", backend: .herdr)
        let failed = failedSend()
        bot.messages = [ChatMessage(role: .user, content: "Hi"), failed]
        store.bots = [bot]
        let mark = try #require(row(store, "Writer")?.chatAction)
        #expect(mark.kind == .turn && mark.clearable)
        #expect(store.needsAttention(bot))

        store.dismiss(mark)
        #expect(row(store, "Writer") == nil)
        #expect(store.attentionCache.snapshot([:]).count == 0)
        #expect(!store.needsAttention(bot))
        // The message stays in the chat, with its retry.
        #expect(bot.messages.last === failed && failed.turnState == .notSent)

        bot.messages.append(failedSend())
        #expect(row(store, "Writer")?.chatAction?.kind == .turn)
        #expect(store.needsAttention(bot))
    }

    @Test func hiddenPromptComesBackWhenANewOneIsAsked() throws {
        let fixture = ServerFixture { _ in (503, [:]) }
        let store = fixture.store
        at(store, 10)
        let bot = Bot(name: "Coder", backend: .herdr)
        store.bots = [bot]
        store.herdrPrompts[bot.id] = HerdrPrompt(since: start)
        let mark = try #require(row(store, "Coder")?.chatAction)
        #expect(mark.kind == .prompt && !mark.clearable)

        store.dismiss(mark)
        #expect(row(store, "Coder") == nil && !store.needsAttention(bot))
        #expect(store.isDismissed(key: mark.key, eventDate: start.addingTimeInterval(5)))

        store.herdrPrompts[bot.id] = HerdrPrompt(since: start.addingTimeInterval(20))
        #expect(row(store, "Coder")?.chatAction?.kind == .prompt)
        #expect(store.needsAttention(bot))
    }

    @Test func clearAllKeepsApprovalsAndSaysWhatIsLeft() async throws {
        let fixture = ServerFixture { _ in (503, [:]) }
        let store = fixture.store
        let failing = Bot(name: "Failing", backend: .herdr), asking = Bot(name: "Asking", backend: .herdr)
        failing.messages = [failedSend()]
        store.bots = [failing, asking]
        let inboxes = [fixture.server.id: WorkspaceApprovalInbox(server: fixture.server,
                                                                 requests: [asking.herdrAgentName: [try approval(1, asking.herdrAgentName)]],
                                                                 unavailable: false)]
        #expect(store.attentionBadgeCount(inboxes: inboxes, readings: [:]) == 2)

        let result = store.clearAttention(inboxes: inboxes, readings: [:]).result
        #expect(result == AttentionClearResult(cleared: 1, remaining: 1))
        #expect(result.summary == "Cleared 1 · 1 still needs an answer")
        #expect(row(store, "Failing", inboxes) == nil)
        let kept = try #require(row(store, "Asking", inboxes))
        #expect(kept.reviews.map(\.request.id) == [1])

        // Hide until it changes: the same request stays hidden, a new request shows.
        let review = try #require(kept.reviews.first)
        store.dismiss(.approval(review, in: kept.chat))
        #expect(row(store, "Asking", inboxes) == nil)
        let changed = [fixture.server.id: WorkspaceApprovalInbox(server: fixture.server,
                                                                 requests: [asking.herdrAgentName: [try approval(2, asking.herdrAgentName)]],
                                                                 unavailable: false)]
        #expect(row(store, "Asking", changed)?.reviews.map(\.request.id) == [2])
    }

    @Test func dismissingACIFailureMarksItReviewedOnTheServer() async throws {
        let fixture = ServerFixture { request in
            let path = request.url?.path ?? ""
            return path.hasPrefix("/api/attention/ci/") && path.hasSuffix("/review") ? (200, ["reviewed": true]) : (404, [:])
        }
        let store = fixture.store
        let failure = HerdrClient.CIFailure(id: 42, bot: "Writer", pullRequest: "https://github.com/a/b/pull/1", checkRun: "")
        let readings = [fixture.server.id: WorkspaceAttentionReading(server: fixture.server, failures: [failure])]
        #expect(store.pendingCI(on: fixture.server, readings: readings) == [failure])
        #expect(store.attentionBadgeCount(inboxes: [:], readings: readings) == 1)

        try await store.dismissCI(failure, on: fixture.server)
        #expect(fixture.paths.contains("/api/attention/ci/42/review"))
        #expect(MockHTTPProtocol.recorded(fixture.host).first { $0.url?.path == "/api/attention/ci/42/review" }?.httpMethod == "POST")
        #expect(store.pendingCI(on: fixture.server, readings: readings).isEmpty)
        #expect(store.attentionBadgeCount(inboxes: [:], readings: readings) == 0)
        #expect(store.dismissedAttention[AttentionMark.ci(failure, on: fixture.server).key] != nil)

        // Clear all reviews every CI failure too.
        let other = HerdrClient.CIFailure(id: 43, bot: "Writer", pullRequest: "2", checkRun: "")
        let next = [fixture.server.id: WorkspaceAttentionReading(server: fixture.server, failures: [failure, other])]
        let clear = store.clearAttention(inboxes: [:], readings: next)
        #expect(clear.result == AttentionClearResult(cleared: 1, remaining: 0))
        #expect(await store.finishClearing(clear) == 0)
        #expect(fixture.paths.contains("/api/attention/ci/43/review"))
        #expect(store.pendingCI(on: fixture.server, readings: next).isEmpty)
    }

    @Test func badgeCountMatchesTheVisibleItems() throws {
        let fixture = ServerFixture { _ in (503, [:]) }
        let store = fixture.store
        let a = Bot(name: "A", backend: .herdr), b = Bot(name: "B", backend: .herdr), c = Bot(name: "C", backend: .herdr)
        a.messages = [failedSend()]
        b.messages = [failedSend()]
        store.bots = [a, b, c]
        store.herdrPrompts[c.id] = HerdrPrompt(since: start)
        let inboxes = [fixture.server.id: WorkspaceApprovalInbox(server: fixture.server,
                                                                 requests: [c.herdrAgentName: [try approval(7, c.herdrAgentName)]],
                                                                 unavailable: false)]
        let failure = HerdrClient.CIFailure(id: 9, bot: "A", pullRequest: "9", checkRun: "")
        let readings = [fixture.server.id: WorkspaceAttentionReading(server: fixture.server, failures: [failure])]
        func visible() -> Int {
            store.attentionCache.snapshot(inboxes).attention.reduce(0) { $0 + $1.actionCount }
                + store.pendingCI(on: fixture.server, readings: readings).count
        }
        #expect(store.attentionBadgeCount(inboxes: inboxes, readings: readings) == 5)
        #expect(visible() == 5)

        store.dismiss(try #require(row(store, "A", inboxes)?.chatAction))
        store.dismiss(try #require(row(store, "C", inboxes)?.chatAction))
        #expect(store.attentionBadgeCount(inboxes: inboxes, readings: readings) == visible())
        #expect(visible() == 3)
        #expect(!store.needsAttention(a) && store.needsAttention(b) && !store.needsAttention(c))
    }

    @Test func dismissalsSurviveARestoreAndExpireAfterThirtyDays() throws {
        let fixture = ServerFixture { _ in (503, [:]) }
        let store = fixture.store
        at(store, 0)
        let bot = Bot(name: "Writer", backend: .herdr)
        bot.messages = [failedSend()]
        store.bots = [bot]
        let mark = try #require(row(store, "Writer")?.chatAction)
        store.dismiss(mark)
        let file = try StoreFile.decode(JSONEncoder().encode(store.storeFile))
        #expect(file.dismissedAttention?[mark.key] == start)

        let restored = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
        restored.now = { self.start.addingTimeInterval(86_400) }
        restored.adoptStoreFile(file)
        #expect(restored.attentionCache.snapshot([:]).attention.isEmpty)
        #expect(restored.isDismissed(mark))

        let later = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
        later.now = { self.start.addingTimeInterval(31 * 86_400) }
        later.adoptStoreFile(file)
        #expect(later.dismissedAttention.isEmpty)
        #expect(later.attentionCache.snapshot([:]).count == 1)
    }

    @Test func markAsReadClearsUnreadWithoutOpening() {
        let fixture = ServerFixture { _ in (503, [:]) }
        let store = fixture.store
        let open = Bot(name: "Open", backend: .herdr), other = Bot(name: "Other", backend: .herdr, unreadCount: 3)
        let group = GroupChat(name: "Team", memberIDs: [open.id])
        group.manualUnread = true
        store.bots = [open, other]
        store.groups = [group]
        store.open(open)
        store.markRead(.bot(other))
        store.markRead(.group(group))
        #expect(!other.isUnread && !group.isUnread)
        #expect(store.selectedBot === open && store.selectedGroup == nil)
    }

    @Test func hiddenJobResultsStayHidden() {
        let fixture = ServerFixture { _ in (503, [:]) }
        let store = fixture.store
        let json = #"{"id":"job-1","owner_bot_id":"x","verdict":"passed","state":"pending"}"#
        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase
        guard let job = try? decoder.decode(HerdrClient.JobCompletion.self, from: Data(json.utf8)) else {
            Issue.record("JobCompletion did not decode"); return
        }
        let readings = [fixture.server.id: WorkspaceAttentionReading(server: fixture.server, completions: [job])]
        #expect(store.visibleCompletions(on: fixture.server, readings: readings) == [job])
        store.dismiss(.job(job, on: fixture.server))
        #expect(store.visibleCompletions(on: fixture.server, readings: readings).isEmpty)
    }

    @Test func aRefusedCIReviewShowsTheFailureAgainWithItsReason() async throws {
        let fixture = ServerFixture { request in
            request.url?.path == "/api/attention/ci/42/review" ? (500, ["error": "down"]) : (404, [:])
        }
        let store = fixture.store
        let failure = HerdrClient.CIFailure(id: 42, bot: "Writer", pullRequest: "1", checkRun: "")
        let readings = [fixture.server.id: WorkspaceAttentionReading(server: fixture.server, failures: [failure])]
        await #expect(throws: (any Error).self) { try await store.dismissCI(failure, on: fixture.server) }
        #expect(store.pendingCI(on: fixture.server, readings: readings) == [failure])
        #expect(store.dismissedAttention.isEmpty)
        #expect(store.ciReviewProblems[AttentionMark.ci(failure, on: fixture.server).key] != nil)

        let bot = Bot(name: "Writer", backend: .herdr)
        bot.messages = [failedSend()]
        store.bots = [bot]
        let clear = store.clearAttention(inboxes: [:], readings: readings)
        #expect(await store.finishClearing(clear) == 1)
        #expect(AttentionClearResult(cleared: 1, remaining: 0, unreviewed: 1).summary == "Cleared 1 · 1 couldn’t be marked reviewed")
        #expect(store.pendingCI(on: fixture.server, readings: readings) == [failure])
    }

    @Test func clearAllAlsoClearsAFailedSendBehindAPrompt() throws {
        let fixture = ServerFixture { _ in (503, [:]) }
        let store = fixture.store
        at(store, 10)
        let bot = Bot(name: "Coder", backend: .herdr)
        let failed = failedSend()
        bot.messages = [failed]
        store.bots = [bot]
        store.herdrPrompts[bot.id] = HerdrPrompt(since: start)
        #expect(row(store, "Coder")?.chatAction?.kind == .prompt)
        let marks = store.clearableMarks(in: .bot(bot), inboxes: [:])
        #expect(marks == [.turn(failed, in: .bot(bot))])
        store.dismiss(marks)
        store.dismiss(try #require(row(store, "Coder")?.chatAction))
        #expect(row(store, "Coder") == nil && !store.needsAttention(bot))
    }

    @Test func hiddenItemsAreListedAndCanBeShownAgain() throws {
        let fixture = ServerFixture { _ in (503, [:]) }
        let store = fixture.store
        at(store, 10)
        let bot = Bot(name: "Coder", backend: .herdr)
        store.bots = [bot]
        store.herdrPrompts[bot.id] = HerdrPrompt(since: start)
        let failure = HerdrClient.CIFailure(id: 5, bot: "Coder", pullRequest: "https://github.com/a/b/pull/5", checkRun: "")
        let readings = [fixture.server.id: WorkspaceAttentionReading(server: fixture.server, failures: [failure])]
        #expect(store.hiddenAttention(inboxes: [:], readings: readings).isEmpty)

        let mark = try #require(row(store, "Coder")?.chatAction)
        store.dismiss([mark, .ci(failure, on: fixture.server)])
        let hidden = store.hiddenAttention(inboxes: [:], readings: readings)
        #expect(hidden.map(\.mark.kind) == [.prompt, .ci])
        #expect(hidden.first?.place == "Coder" && hidden.last?.label == "Failed check · a/b/pull/5")

        store.showAgain(mark)
        #expect(row(store, "Coder")?.chatAction == mark)
        #expect(store.hiddenAttention(inboxes: [:], readings: readings).map(\.mark.kind) == [.ci])
        // A dismissal of something that no longer exists is not listed.
        store.herdrPrompts[bot.id] = nil
        store.dismiss(mark)
        #expect(store.hiddenAttention(inboxes: [:], readings: readings).map(\.mark.kind) == [.ci])
    }
}
