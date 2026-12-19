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

// MARK: - Unread Outgoing Bubble Coalescing (#55347)

@Test @MainActor func optimisticSendsCoalesceIntoUnreadBubbleUntilReadOrReplied() {
    let store = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
    let bot = Bot(name: "Jarvis", backend: .herdr)
    store.bots = [bot]

    // First message: sent (✓), NOT yet read
    let m1 = ChatMessage(role: .user, content: "First part")
    m1.confirmWorkspaceTask(10, server: "srv")
    m1.metadata[HerdrMessageDelivery.key] = HerdrMessageDelivery.queued.rawValue
    store.stampOutgoingBubbleGroupIfUnread(m1, in: bot)
    bot.messages.append(m1)

    // Second message sent while m1 is still `.sent` (✓) -> attaches to m1 immediately
    let m2 = ChatMessage(role: .user, content: "Second part")
    m2.confirmWorkspaceTask(11, server: "srv")
    m2.metadata[HerdrMessageDelivery.key] = HerdrMessageDelivery.sent.rawValue // delivered ✓✓, still unread
    store.stampOutgoingBubbleGroupIfUnread(m2, in: bot)
    bot.messages.append(m2)
    #expect(m2.metadata[OutgoingMessageReceipt.attachedToKey] == m1.id.uuidString)

    // Third message sent while bubble is still unread (`.pending`) -> attaches to same root m1
    let m3 = ChatMessage(role: .user, content: "Third part")
    store.stampOutgoingBubbleGroupIfUnread(m3, in: bot)
    bot.messages.append(m3)
    #expect(m3.metadata[OutgoingMessageReceipt.attachedToKey] == m1.id.uuidString)

    let unreadProjection = ChatQueuePresentation(bot.messages)
    #expect(unreadProjection.coalescedFollowersByLeadID[m1.id]?.map(\.id) == [m2.id, m3.id])
    #expect(unreadProjection.coalescedHiddenIDs == [m2.id, m3.id])
    // Aggregate receipt uses least-advanced state (`m3` is still pending)
    #expect(OutgoingMessageReceipt.resolve(for: [m1, m2, m3]) == .pending)

    // Once m1..m3 are read (blue ✓✓), they STAY coalesced together, and m4 starts a FRESH bubble!
    m1.markReceiptRead()
    m2.markReceiptRead()
    m3.markReceiptRead()
    #expect(OutgoingMessageReceipt.resolve(for: [m1, m2, m3]) == .read)

    let m4 = ChatMessage(role: .user, content: "Fresh bubble after read")
    m4.markReceiptDelivered()
    store.stampOutgoingBubbleGroupIfUnread(m4, in: bot)
    bot.messages.append(m4)
    #expect(m4.metadata[OutgoingMessageReceipt.attachedToKey] == nil)

    let afterReadProjection = ChatQueuePresentation(bot.messages)
    #expect(afterReadProjection.coalescedFollowersByLeadID[m1.id]?.map(\.id) == [m2.id, m3.id])
    #expect(afterReadProjection.coalescedFollowersByLeadID[m4.id] == nil)
    #expect(!afterReadProjection.coalescedHiddenIDs.contains(m4.id))

    // Once a bot reply appears after delivered m4, m5 starts a FRESH bubble and delivered m4 becomes `.read`
    let reply = ChatMessage(role: .assistant, content: "Got it!", turnState: .finished)
    bot.messages.append(reply)
    let m5 = ChatMessage(role: .user, content: "Fresh bubble after bot reply")
    store.stampOutgoingBubbleGroupIfUnread(m5, in: bot)
    bot.messages.append(m5)
    #expect(m5.metadata[OutgoingMessageReceipt.attachedToKey] == nil)

    let afterReplyProjection = ChatQueuePresentation(bot.messages)
    #expect(afterReplyProjection.hasFollowingAssistantReplyByID.contains(m4.id))
    #expect(!afterReplyProjection.coalescedHiddenIDs.contains(m5.id))
    #expect(OutgoingMessageReceipt.resolve(for: m4, hasFollowingAssistantReply: true) == .read)
}

@Test @MainActor func reconciledJournalItemsCoalesceWhenUnreadAndSplitAfterReadOrReply() {
    // Reconciled journal items arriving from server (no local `attachedToKey` stamped):
    let j1 = ChatMessage(role: .user, content: "Hey from phone", metadata: [
        AppStore.herdrTaskIDKey: "srv:201",
        "herdrJournal": "srv:201",
        HerdrMessageDelivery.key: HerdrMessageDelivery.queued.rawValue
    ])
    let j2 = ChatMessage(role: .user, content: "Also check staging", metadata: [
        AppStore.herdrTaskIDKey: "srv:202",
        "herdrJournal": "srv:202",
        HerdrMessageDelivery.key: HerdrMessageDelivery.sent.rawValue
    ])

    // Both unread -> coalesce into one expanded bubble; aggregate receipt is `.sent` (min of sent & delivered).
    let unread = ChatQueuePresentation([j1, j2])
    #expect(unread.coalescedFollowersByLeadID[j1.id]?.map(\.id) == [j2.id])
    #expect(unread.coalescedHiddenIDs == [j2.id])
    #expect(OutgoingMessageReceipt.resolve(for: [j1, j2]) == .sent)

    // Reconciled shared reply answering both j1 and j2 -> stay coalesced and turn `.read` (blue ✓✓).
    let sharedReply = ChatMessage(
        role: .assistant,
        content: "Checked both!",
        metadata: [
            "herdrJournal": "srv:203",
            "sharedWorkspaceQuestionIDs": "\(j1.id.uuidString),\(j2.id.uuidString)"
        ],
        turnState: .finished
    )
    let j3 = ChatMessage(role: .user, content: "Next question", metadata: [
        AppStore.herdrTaskIDKey: "srv:204",
        "herdrJournal": "srv:204"
    ])
    let afterSharedReply = ChatQueuePresentation([j1, j2, sharedReply, j3])
    #expect(afterSharedReply.coalescedFollowersByLeadID[j1.id]?.map(\.id) == [j2.id])
    #expect(afterSharedReply.coalescedHiddenIDs == [j2.id])
    #expect(!afterSharedReply.coalescedHiddenIDs.contains(j3.id))
    #expect(OutgoingMessageReceipt.resolve(
        for: [j1, j2],
        answerByQuestionID: afterSharedReply.answerByQuestionID,
        hasFollowingAssistantReply: true
    ) == .read)
    #expect(OutgoingMessageReceipt.resolve(for: j3) == .sent)

    // Reconciled message already read before next message arrived -> fresh bubble (no coalescing).
    let readJournal = ChatMessage(role: .user, content: "Already read", metadata: [
        AppStore.herdrTaskIDKey: "srv:301",
        OutgoingMessageReceipt.readKey: "1"
    ])
    let nextJournal = ChatMessage(role: .user, content: "Separate message", metadata: [
        AppStore.herdrTaskIDKey: "srv:302"
    ])
    let split = ChatQueuePresentation([readJournal, nextJournal])
    #expect(split.coalescedFollowersByLeadID[readJournal.id] == nil)
    #expect(split.coalescedHiddenIDs.isEmpty)
}

// MARK: - Review-17 Regression Tests

@Test @MainActor func burstFollowerReceiptProgressesWithBurstLeadAndSplitsAfterRead() {
    let store = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
    let bot = Bot(name: "Jarvis", backend: .herdr)
    store.bots = [bot]

    let burstToken = UUID().uuidString
    let b1 = ChatMessage(role: .user, content: "Burst lead", metadata: [QuickAckKey.held: burstToken])
    store.stampOutgoingBubbleGroupIfUnread(b1, in: bot)
    bot.messages.append(b1)

    let b2 = ChatMessage(role: .user, content: "Burst follower", metadata: [QuickAckKey.held: burstToken])
    store.stampOutgoingBubbleGroupIfUnread(b2, in: bot)
    bot.messages.append(b2)
    #expect(b2.metadata[OutgoingMessageReceipt.attachedToKey] == b1.id.uuidString)

    // Initially both pending
    #expect(OutgoingMessageReceipt.resolve(for: [b1, b2]) == .pending)

    // Lead acked by server -> group advances to .sent (not stuck on .pending due to b2)
    b1.confirmWorkspaceTask(501, server: "srv")
    #expect(OutgoingMessageReceipt.resolve(for: [b1, b2]) == .sent)

    // Lead delivered -> group advances to .delivered
    b1.markReceiptDelivered()
    #expect(OutgoingMessageReceipt.resolve(for: [b1, b2]) == .delivered)

    // Lead enters working/read BEFORE any visible reply text arrives -> group advances to .read
    b1.markReceiptRead()
    #expect(OutgoingMessageReceipt.resolve(for: [b1, b2]) == .read)

    // A new message sent after the burst was read (even while b2 itself has no readKey and no visible reply exists)
    // MUST start a fresh bubble instead of attaching to the read burst!
    let fresh = ChatMessage(role: .user, content: "Sent after burst was read")
    store.stampOutgoingBubbleGroupIfUnread(fresh, in: bot)
    bot.messages.append(fresh)
    #expect(fresh.metadata[OutgoingMessageReceipt.attachedToKey] == nil)

    let projection = ChatQueuePresentation(bot.messages)
    #expect(projection.coalescedFollowersByLeadID[b1.id]?.map(\.id) == [b2.id])
    #expect(!projection.coalescedHiddenIDs.contains(fresh.id))
    #expect(projection.coalescedFollowersByLeadID[fresh.id] == nil)
}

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
    let m1 = ChatMessage(role: .user, content: "Lead off-page", metadata: [AppStore.herdrTaskIDKey: "srv:701"])
    let m2 = ChatMessage(role: .user, content: "First in-page follower", metadata: [
        AppStore.herdrTaskIDKey: "srv:702",
        OutgoingMessageReceipt.attachedToKey: m1.id.uuidString
    ])
    let m3 = ChatMessage(role: .user, content: "Second in-page follower", metadata: [
        AppStore.herdrTaskIDKey: "srv:703",
        OutgoingMessageReceipt.attachedToKey: m1.id.uuidString
    ])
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
    let m1 = ChatMessage(role: .user, content: "First", metadata: [AppStore.herdrTaskIDKey: "srv:801"])
    let m2 = ChatMessage(role: .user, content: "Second", metadata: [
        AppStore.herdrTaskIDKey: "srv:802",
        OutgoingMessageReceipt.attachedToKey: m1.id.uuidString
    ])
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

@Test @MainActor func goalContextStoppedNonHerdrAndGroupChatEdgeCases() {
    // 1. SteerKey.steer == "goalContext" does not stay stuck on .pending clock
    let goalNote = ChatMessage(role: .user, content: "Focus on tests", metadata: [SteerKey.steer: "goalContext"])
    #expect(OutgoingMessageReceipt.resolve(for: goalNote) == .delivered)
    #expect(OutgoingMessageReceipt.resolve(for: goalNote, hasFollowingAssistantReply: true) == .read)

    // 2. Non-Herdr local turn stopped without an assistant reply does not stay stuck on .pending clock
    let localPrompt = ChatMessage(role: .user, content: "Stopped early")
    let stoppedReply = ChatMessage(role: .assistant, content: "", metadata: [TurnKey.forUser: localPrompt.id.uuidString], turnState: .stopped)
    #expect(OutgoingMessageReceipt.resolve(for: localPrompt, answerMessage: stoppedReply) == nil)

    // 3. Group chats do not stamp outgoingBubbleGroup (GroupChatView does not coalesce)
    let store = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
    let group = GroupChat(name: "Team", memberIDs: [])
    let g1 = ChatMessage(role: .user, content: "First group msg", metadata: [AppStore.herdrTaskIDKey: "srv:901"])
    group.messages.append(g1)
    let g2 = ChatMessage(role: .user, content: "Second group msg")
    store.stampOutgoingBubbleGroupIfUnread(g2, in: group)
    #expect(g2.metadata[OutgoingMessageReceipt.attachedToKey] == nil)
}
