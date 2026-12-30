import Foundation
import Testing
@testable import AgentApp

// MARK: - Receipt State Transitions (pending -> sent -> delivered -> read)

@Test @MainActor func outgoingReceiptTransitionsAcrossWorkspaceLifecycle() {
    let user = ChatMessage(role: .user, content: "Check deploy status")

    // 1. In-flight pre-ack: subtle pending/clock state
    #expect(OutgoingMessageReceipt.resolve(for: user) == .pending)

    // 2. Accepted/persisted by SwarmHub server / queued in journal -> single grey ✓ (sent)
    user.confirmWorkspaceTask(42, server: "server-1")
    user.metadata[HerdrMessageDelivery.key] = HerdrMessageDelivery.queued.rawValue
    #expect(OutgoingMessageReceipt.resolve(for: user) == .sent)

    // Workspace status `received` / `queued_behind_active_work` stays `.sent`
    let botID = UUID()
    let queuedStatus = HerdrClient.TaskStatus(
        bot: botID.uuidString,
        clientId: user.id.uuidString,
        taskId: 42,
        revision: "rev-1",
        state: "queued_behind_active_work",
        text: "Queued behind active work.",
        final: false
    )
    user.projectWorkspaceStatus(queuedStatus, task: 42, bot: botID, server: "server-1", started: .now)
    #expect(OutgoingMessageReceipt.resolve(for: user) == .sent)

    // 3. Dispatched/delivered into bot runtime turn -> double grey ✓✓ (delivered)
    user.metadata[HerdrMessageDelivery.key] = HerdrMessageDelivery.sent.rawValue
    #expect(OutgoingMessageReceipt.resolve(for: user) == .delivered)

    // 4. Bot actively processing (`working` task_status) -> double BLUE ✓✓ (read)
    let workingStatus = HerdrClient.TaskStatus(
        bot: botID.uuidString,
        clientId: user.id.uuidString,
        taskId: 42,
        revision: "rev-1",
        state: "working",
        text: "Working on your message.",
        final: false
    )
    user.projectWorkspaceStatus(workingStatus, task: 42, bot: botID, server: "server-1", started: .now)
    #expect(OutgoingMessageReceipt.resolve(for: user) == .read)
    #expect(user.metadata[OutgoingMessageReceipt.readKey] == "1")

    // Monotonic: retiring transient workspaceStatus does not regress `.read`
    user.retireWorkspaceStatus()
    #expect(OutgoingMessageReceipt.resolve(for: user) == .read)
}

@Test @MainActor func outgoingReceiptTransitionsViaStreamingTurnAndReply() {
    let user = ChatMessage(role: .user, content: "Ship it")
    let reply = ChatMessage(
        role: .assistant,
        content: "",
        isStreaming: true,
        metadata: [TurnKey.forUser: user.id.uuidString, TurnKey.agent: HerdrTurnStatus.connecting.code],
        turnState: .incomplete
    )
    reply.workspaceQuestion = user

    // Pre-ack: pending
    #expect(OutgoingMessageReceipt.resolve(for: user, answerMessage: reply) == .pending)

    // Server accepted -> sent (✓)
    user.metadata[HerdrMessageDelivery.key] = HerdrMessageDelivery.acknowledged.rawValue
    #expect(OutgoingMessageReceipt.resolve(for: user, answerMessage: reply) == .sent)

    // Delivered into runtime -> delivered (✓✓)
    reply.metadata[TurnKey.agent] = HerdrTurnStatus.delivered(program: "Codex").code
    #expect(OutgoingMessageReceipt.resolve(for: user, answerMessage: reply) == .delivered)

    // Bot working -> read (blue ✓✓)
    reply.metadata[TurnKey.agent] = HerdrTurnStatus.working(program: "Codex").code
    #expect(OutgoingMessageReceipt.resolve(for: user, answerMessage: reply) == .read)

    // First visible reply text also permanently marks linked question as read
    let user2 = ChatMessage(role: .user, content: "Second")
    let reply2 = ChatMessage(role: .assistant, content: "", isStreaming: true, metadata: [TurnKey.forUser: user2.id.uuidString])
    reply2.workspaceQuestion = user2
    user2.confirmWorkspaceTask(99, server: "srv")
    #expect(OutgoingMessageReceipt.resolve(for: user2) == .sent)
    reply2.content = "On it!"
    #expect(OutgoingMessageReceipt.resolve(for: user2) == .read)
}

@Test @MainActor func failedAndAppWrittenMessagesDoNotShowReceipts() {
    let failedDelivery = ChatMessage(role: .user, content: "Oops", metadata: [HerdrMessageDelivery.key: HerdrMessageDelivery.failed.rawValue])
    let failedSteer = ChatMessage(role: .user, content: "Oops", metadata: [SteerKey.steer: "failed"])
    let submissionProblem = ChatMessage(role: .user, content: "Oops", metadata: [AppStore.Submission.problem: "Offline"])
    let relay = ChatMessage(role: .user, content: "From bot", metadata: [HerdrBotRelay.Key.kind: HerdrBotRelay.message])
    let goal = ChatMessage(role: .user, content: "Goal step", metadata: [GoalKey.attempt: UUID().uuidString])
    let assistant = ChatMessage(role: .assistant, content: "Hello")

    for row in [failedDelivery, failedSteer, submissionProblem, relay, goal, assistant] {
        #expect(OutgoingMessageReceipt.resolve(for: row) == nil)
    }
}

@Test func readReceiptBlueHasHighContrastInLightAndDarkMode() {
    for dark in [false, true] {
        let blue = Palette.rgb(Palette.receiptReadBlue, dark: dark)
        let bubble = Palette.rgb(Palette.userBubble, dark: dark)
        let selection = Palette.rgb(Palette.selection, dark: dark)
        let chat = Palette.rgb(Palette.chat, dark: dark)
        let greyMark = Palette.rgb(Palette.mark, dark: dark)

        #expect(blue.contrast(with: bubble) >= 4.5, "Blue ✓✓ must be high-contrast on outgoing bubble (dark=\(dark))")
        #expect(blue.contrast(with: selection) >= 4.4, "Blue ✓✓ must be high-contrast on non-blue accent bubble (dark=\(dark))")
        #expect(blue.contrast(with: chat) >= 4.5, "Blue ✓✓ must be high-contrast on chat surface (dark=\(dark))")
        #expect(blue.chroma > 0.65, "Blue ✓✓ must be unmistakably saturated blue (dark=\(dark))")
        #expect(blue.blue > blue.red + 0.45, "Blue ✓✓ must be clearly blue-dominant (dark=\(dark))")
        #expect(greyMark.chroma < 0.12, "Grey ✓/✓✓ must stay neutral grey (dark=\(dark))")
    }
}

// MARK: - WhatsApp-style Immediate Composer Clear & Failure Restore

@Test @MainActor func composerClearsImmediatelyOnSubmitAndRestoresOnlyIfEmptyOnFailure() {
    let attachment = ChatAttachment(id: UUID(), kind: .image, name: "spec.png", mimeType: "image/png", byteCount: 128, fileName: "spec.png")

    // 1. Successful submit clears immediately BEFORE dispatch finishes.
    var draft = "Hello world"
    var attachments = [attachment]
    var sawClearedDuringDispatch = false
    let ok = ComposerSendCoordinator.submit(
        text: draft,
        attachments: attachments,
        clear: {
            draft = ""
            attachments = []
        },
        dispatch: { text, items in
            sawClearedDuringDispatch = draft.isEmpty && attachments.isEmpty
            #expect(text == "Hello world")
            #expect(items == [attachment])
            return true
        },
        restore: { text, items in
            ComposerSendCoordinator.restoreIfEmpty(text: text, attachments: items, into: &draft, attachments: &attachments)
        }
    )
    #expect(ok)
    #expect(sawClearedDuringDispatch)
    #expect(draft.isEmpty && attachments.isEmpty)

    // 2. Failed submit restores draft & attachments when user has not typed anything newer.
    draft = "Retry me"
    attachments = [attachment]
    let failed = ComposerSendCoordinator.submit(
        text: draft,
        attachments: attachments,
        clear: {
            draft = ""
            attachments = []
        },
        dispatch: { _, _ in false },
        restore: { text, items in
            ComposerSendCoordinator.restoreIfEmpty(text: text, attachments: items, into: &draft, attachments: &attachments)
        }
    )
    #expect(!failed)
    #expect(draft == "Retry me")
    #expect(attachments == [attachment])

    // 3. Failed submit does NOT overwrite a newer draft typed by the user in the meantime.
    draft = "First message"
    attachments = [attachment]
    let failedWhileTyping = ComposerSendCoordinator.submit(
        text: draft,
        attachments: attachments,
        clear: {
            draft = ""
            attachments = []
        },
        dispatch: { _, _ in
            draft = "Newer message user already started typing"
            return false
        },
        restore: { text, items in
            ComposerSendCoordinator.restoreIfEmpty(text: text, attachments: items, into: &draft, attachments: &attachments)
        }
    )
    #expect(!failedWhileTyping)
    #expect(draft == "Newer message user already started typing")
    #expect(attachments.isEmpty)
}

// MARK: - Only an unsent burst shares a bubble (#81566)

@MainActor private func expectSeparateBubbles(_ messages: [ChatMessage], _ comment: Comment? = nil,
                                              sourceLocation: SourceLocation = #_sourceLocation) {
    let shown = ChatQueuePresentation(messages)
    #expect(shown.coalescedHiddenIDs.isEmpty, comment, sourceLocation: sourceLocation)
    #expect(shown.coalescedFollowersByLeadID.isEmpty, comment, sourceLocation: sourceLocation)
    #expect(shown.coalescedLeadByFollowerID.isEmpty, comment, sourceLocation: sourceLocation)
}

@Test @MainActor func messageSentAfterAnEarlierOneKeepsItsOwnBubbleInEveryState() {
    let first = ChatMessage(role: .user, content: "First")
    let second = ChatMessage(role: .user, content: "Second")
    expectSeparateBubbles([first, second], "two submissions on their way")

    first.confirmWorkspaceTask(10, server: "srv")
    first.metadata[HerdrMessageDelivery.key] = HerdrMessageDelivery.queued.rawValue
    expectSeparateBubbles([first, second], "first is sent")

    first.markReceiptDelivered()
    expectSeparateBubbles([first, second], "first is delivered")

    second.confirmWorkspaceTask(11, server: "srv")
    second.markReceiptDelivered()
    expectSeparateBubbles([first, second], "both are delivered, neither is read")

    first.markReceiptRead()
    second.markReceiptRead()
    expectSeparateBubbles([first, second], "both are read")

    // A line held for the next burst does not join a message that was already sent.
    let held = ChatMessage(role: .user, content: "Third", metadata: [QuickAckKey.held: UUID().uuidString])
    expectSeparateBubbles([first, second, held])
}

@Test @MainActor func reloadedJournalMessagesStaySeparateEvenWithASharedReply() {
    let j1 = ChatMessage(role: .user, content: "Hey from phone", metadata: [
        AppStore.herdrTaskIDKey: "srv:201",
        HerdrMessageDelivery.key: HerdrMessageDelivery.sent.rawValue
    ])
    let j2 = ChatMessage(role: .user, content: "Also check staging", metadata: [
        AppStore.herdrTaskIDKey: "srv:202",
        HerdrMessageDelivery.key: HerdrMessageDelivery.queued.rawValue
    ])
    expectSeparateBubbles([j1, j2])

    let sharedReply = ChatMessage(role: .assistant, content: "Checked both!", metadata: [
        "herdrJournal": "srv:203",
        "sharedWorkspaceQuestionIDs": "\(j1.id.uuidString),\(j2.id.uuidString)"
    ], turnState: .finished)
    expectSeparateBubbles([j1, j2, sharedReply])
}

@Test @MainActor func groupStampSavedByAnEarlierVersionNoLongerMergesSentMessages() throws {
    let first = ChatMessage(role: .user, content: "First", metadata: [AppStore.herdrTaskIDKey: "srv:301"])
    let second = ChatMessage(role: .user, content: "Second", metadata: [
        AppStore.herdrTaskIDKey: "srv:302",
        "outgoingBubbleGroup": first.id.uuidString
    ])
    let data = try JSONEncoder().encode([first, second])
    let reloaded = try JSONDecoder().decode([ChatMessage].self, from: data)
    #expect(reloaded.map(\.content) == ["First", "Second"])
    expectSeparateBubbles(reloaded)
}

@Test @MainActor func linesOfOneUnsentBurstShareABubbleAndAnotherBurstDoesNotJoin() {
    let burst = UUID().uuidString
    let b1 = ChatMessage(role: .user, content: "Burst lead", metadata: [QuickAckKey.held: burst])
    let b2 = ChatMessage(role: .user, content: "Burst follower", metadata: [QuickAckKey.held: burst])
    let other = ChatMessage(role: .user, content: "Next burst", metadata: [QuickAckKey.held: UUID().uuidString])

    let shown = ChatQueuePresentation([b1, b2, other])
    #expect(shown.coalescedFollowersByLeadID[b1.id]?.map(\.id) == [b2.id])
    #expect(shown.coalescedLeadByFollowerID == [b2.id: b1.id])
    #expect(shown.coalescedHiddenIDs == [b2.id])
    #expect(OutgoingMessageReceipt.resolve(for: [b1, b2]) == .pending)

    // The burst's receipt follows its lead.
    b1.confirmWorkspaceTask(501, server: "srv")
    #expect(OutgoingMessageReceipt.resolve(for: [b1, b2]) == .sent)
    b1.markReceiptDelivered()
    #expect(OutgoingMessageReceipt.resolve(for: [b1, b2]) == .delivered)
    b1.markReceiptRead()
    #expect(OutgoingMessageReceipt.resolve(for: [b1, b2]) == .read)
}

// MARK: - Review-17 Regression Tests

@Test @MainActor func pendingAndQueuedMessagesAreNeverFalselyMarkedReadByUnlinkedAssistantReply() {
    // 1. Local pending message followed by a proactive/earlier bot reply stays `.pending`
    let pending = ChatMessage(role: .user, content: "Still leaving this Mac")
    #expect(OutgoingMessageReceipt.resolve(for: pending, hasFollowingAssistantReply: true) == .pending)

    // 2. Server-queued message behind active work stays `.sent`, NOT `.read`
    let queued = ChatMessage(role: .user, content: "Queued behind active work", metadata: [
        AppStore.herdrTaskIDKey: "srv:601",
        HerdrMessageDelivery.key: HerdrMessageDelivery.queued.rawValue
    ])
    #expect(OutgoingMessageReceipt.resolve(for: queued, hasFollowingAssistantReply: true) == .sent)

    // 3. Delivered message CAN be promoted to `.read` by a following assistant reply
    let delivered = ChatMessage(role: .user, content: "Delivered message", metadata: [
        AppStore.herdrTaskIDKey: "srv:602",
        OutgoingMessageReceipt.deliveredKey: "1"
    ])
    #expect(OutgoingMessageReceipt.resolve(for: delivered, hasFollowingAssistantReply: true) == .read)

    // 4. Queued message explicitly answered by a linked assistant row DOES become `.read`
    let linkedReply = ChatMessage(
        role: .assistant,
        content: "Answered!",
        replyToID: queued.id,
        turnState: .finished
    )
    #expect(OutgoingMessageReceipt.resolve(for: queued, answerMessage: linkedReply, hasFollowingAssistantReply: true) == .read)
}

@Test @MainActor func paginationBoundaryNeverHidesFollowerWhoseLeadIsOutsideMountedPage() {
    let burst = [QuickAckKey.held: UUID().uuidString]
    let m1 = ChatMessage(role: .user, content: "Lead off-page", metadata: burst)
    let m2 = ChatMessage(role: .user, content: "First in-page follower", metadata: burst)
    let m3 = ChatMessage(role: .user, content: "Second in-page follower", metadata: burst)
    let reply = ChatMessage(role: .assistant, content: "Done", turnState: .finished)
    let transcript = [m1, m2, m3, reply]

    let full = ChatQueuePresentation(transcript)
    #expect(full.coalescedHiddenIDs == [m2.id, m3.id])
    #expect(full.coalescedLeadByFollowerID[m2.id] == m1.id)
    #expect(full.coalescedLeadByFollowerID[m3.id] == m1.id)

    // Mounted page starts at m2 (m1 is outside the mounted page): m2 must be promoted to visible lead,
    // NEVER hidden, and m3 coalesces under m2!
    let page = transcript[1...]
    let paged = OutgoingBubbleCoalescer.project(page: page, from: full.coalescing)
    #expect(!paged.hiddenIDs.contains(m2.id))
    #expect(paged.hiddenIDs == [m3.id])
    #expect(paged.followersByLeadID[m2.id]?.map(\.id) == [m3.id])
    #expect(paged.leadIDByFollowerID[m3.id] == m2.id)
}

@Test @MainActor func followerFailureAndReceiptTransitionsInvalidateProjectionAndUncoalesceImmediately() {
    let bot = Bot(name: "Jarvis", backend: .herdr)
    let burst = [QuickAckKey.held: UUID().uuidString]
    let m1 = ChatMessage(role: .user, content: "First", metadata: burst)
    let m2 = ChatMessage(role: .user, content: "Second", metadata: burst)
    bot.messages = [m1, m2]

    var structureInvalidations = 0
    bot.transcriptCache.onStructureChange = { structureInvalidations += 1 }

    let initial = bot.transcriptCache.projection(bot.messages, revision: bot.historyRevision)
    let initialBuilds = bot.transcriptCache.builds
    #expect(initial.coalescedHiddenIDs == [m2.id])

    // Receipt transition on follower (`deliveredKey`) invalidates cache & triggers notification
    m2.markReceiptDelivered()
    #expect(structureInvalidations == 1)
    _ = bot.transcriptCache.projection(bot.messages, revision: bot.historyRevision)
    #expect(bot.transcriptCache.builds == initialBuilds + 1)

    // Failure on follower (`Submission.problem`) invalidates cache and immediately un-coalesces/unhides m2
    m2.metadata[AppStore.Submission.problem] = "Offline"
    #expect(structureInvalidations == 2)
    let afterFailure = bot.transcriptCache.projection(bot.messages, revision: bot.historyRevision)
    #expect(bot.transcriptCache.builds == initialBuilds + 2)
    #expect(!afterFailure.coalescedHiddenIDs.contains(m2.id))
    #expect(afterFailure.coalescedFollowersByLeadID[m1.id] == nil)

    // Clearing problem and failing via `turnState = .notSent` also invalidates & un-coalesces
    m2.metadata[AppStore.Submission.problem] = nil
    let recoalesced = bot.transcriptCache.projection(bot.messages, revision: bot.historyRevision)
    #expect(recoalesced.coalescedHiddenIDs == [m2.id])
    m2.turnState = .notSent
    let afterNotSent = bot.transcriptCache.projection(bot.messages, revision: bot.historyRevision)
    #expect(!afterNotSent.coalescedHiddenIDs.contains(m2.id))
}

@Test @MainActor func goalContextAndStoppedNonHerdrEdgeCases() {
    // 1. SteerKey.steer == "goalContext" does not stay stuck on .pending clock
    let goalNote = ChatMessage(role: .user, content: "Focus on tests", metadata: [SteerKey.steer: "goalContext"])
    #expect(OutgoingMessageReceipt.resolve(for: goalNote) == .delivered)
    #expect(OutgoingMessageReceipt.resolve(for: goalNote, hasFollowingAssistantReply: true) == .read)

    // 2. Non-Herdr local turn stopped without an assistant reply does not stay stuck on .pending clock
    let localPrompt = ChatMessage(role: .user, content: "Stopped early")
    let stoppedReply = ChatMessage(role: .assistant, content: "", metadata: [TurnKey.forUser: localPrompt.id.uuidString], turnState: .stopped)
    #expect(OutgoingMessageReceipt.resolve(for: localPrompt, answerMessage: stoppedReply) == nil)
}
