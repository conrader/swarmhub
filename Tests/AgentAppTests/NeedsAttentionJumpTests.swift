import CoreGraphics
import Foundation
import SwiftUI
import Testing
@testable import AgentApp

/// Needs Attention -> exact unsent/failed message jump, stable identity resolution,
/// bottom auto-scroll suppression, bounded older-history loading, and temporary highlight lifecycle.
@Suite(.serialized) @MainActor struct NeedsAttentionJumpTests {
    private final class RecordingProxy: ChatScrolling {
        struct Call: Equatable {
            let id: String
            let anchor: UnitPoint?
        }

        private(set) var calls: [Call] = []

        func scrollTo<ID: Hashable>(_ id: ID, anchor: UnitPoint?) {
            calls.append(Call(id: String(describing: id), anchor: anchor))
        }
    }

    private func makeStore() -> AppStore {
        AppStore(
            storeURL: temporaryStore(),
            autoStart: false,
            backendFactory: { _ in MockBackend() },
            keyStore: InMemoryKeyStore(),
            defaults: isolatedDefaults()
        )
    }

    private func failedAssistant(for user: ChatMessage, metadata extra: [String: String] = [:]) -> ChatMessage {
        var meta = extra
        meta[TurnKey.forUser] = user.id.uuidString
        return ChatMessage(role: .assistant, content: "", metadata: meta, turnState: .notSent)
    }

    private func failedSteer(text: String, recipient: UUID) -> ChatMessage {
        ChatMessage(
            role: .user,
            content: text,
            metadata: [SteerKey.steer: "failed", SteerKey.failedRecipient: recipient.uuidString]
        )
    }

    @Test func stableIdentityResolvesAcrossBotSwitchesAndReconciledMetadataWithoutResending() async throws {
        let store = makeStore()
        let botA = Bot(name: "Alpha", backend: .mock, messages: [
            ChatMessage(role: .user, content: "Hello Alpha"),
            ChatMessage(role: .assistant, content: "Hi!", turnState: .finished),
        ])
        let userPrompt = ChatMessage(role: .user, content: "Send the invoice")
        let failedReply = failedAssistant(
            for: userPrompt,
            metadata: [AppStore.herdrTaskIDKey: "srv:991", "herdrTeamEntry": "srv:55"]
        )
        let botB = Bot(name: "Beta", backend: .mock, messages: [userPrompt, failedReply])
        store.bots = [botA, botB]
        store.open(botA, remember: false)
        store.showOnlyAttention = true

        let item = try #require(store.attentionCache.snapshot([:]).attention.first { $0.chat.id == botB.id })
        let turnItem = try #require(item.primaryTurnItem)
        #expect(turnItem.messageID == failedReply.id)
        #expect(turnItem.identity.taskID == "srv:991")
        #expect(turnItem.identity.teamEntryID == "srv:55")
        #expect(turnItem.preview == "Send the invoice")

        // Opening the Needs Attention item switches from Alpha -> Beta without resending or mutating turnState.
        store.open(turnItem, in: .bot(botB))
        #expect(!store.showOnlyAttention)
        #expect(store.selectedBot === botB)
        #expect(botB.messages.count == 2)
        let storedReply = try #require(botB.messages.first { $0.id == failedReply.id })
        #expect(storedReply.turnState == .notSent)
        #expect(store.chatScroll.hasPendingJump(botB.id))

        let viewport = ChatViewport()
        let proxy = RecordingProxy()
        viewport.attach(proxy)
        let queue = botB.transcriptCache.projection(botB.messages, revision: botB.historyRevision)
        viewport.show(botB.id, order: queue.order, model: store.chatScroll, rows: queue.transcript, revision: botB.historyRevision)
        await viewport.reveal(store.scrollTarget, in: store)

        #expect(viewport.destination == .row(failedReply.id, .center))
        #expect(store.scrollTarget == nil)
        #expect(store.messageHighlight.isHighlighted(failedReply.id, in: botB.id))

        // Once the row is laid out, position() scrolls directly to the exact message at .center.
        let frames = ChatVisibleRows(
            rows: [
                userPrompt.id: CGRect(x: 0, y: 0, width: 500, height: 40),
                failedReply.id: CGRect(x: 0, y: 44, width: 500, height: 36),
            ],
            start: 0,
            bottom: 80,
            height: 600
        )
        viewport.measured(frames)
        await viewport.position(proxy: proxy)
        #expect(proxy.calls.contains(RecordingProxy.Call(id: failedReply.id.uuidString, anchor: .center)))
        #expect(!proxy.calls.contains(RecordingProxy.Call(id: ChatScrollAnchor.bottom, anchor: .bottom)))

        // Stable identity fallback: if the local row UUID was replaced by a reconciled server row
        // sharing the same stable taskID, ChatMessageIdentity resolves to the reconciled row.
        let reconciled = ChatMessage(
            role: .assistant,
            content: "",
            metadata: [AppStore.herdrTaskIDKey: "srv:991"],
            turnState: .notSent
        )
        let reconciledRows = [userPrompt, reconciled]
        let resolvedID = turnItem.identity.resolve(in: reconciledRows, order: reconciledRows.map(\.id))
        #expect(resolvedID == reconciled.id)
    }

    @Test func multipleFailedMessagesInSameChatTargetAndHighlightTheExactClickedOne() async throws {
        let store = makeStore()
        let bot = Bot(name: "Multi", backend: .mock)
        let u1 = ChatMessage(role: .user, content: "First unsent question")
        let f1 = failedAssistant(for: u1)
        let mid1 = ChatMessage(role: .user, content: "Working turn")
        let mid2 = ChatMessage(role: .assistant, content: "That one worked.", turnState: .finished)
        let f2 = failedSteer(text: "Second failed steer", recipient: bot.id)
        bot.messages = [u1, f1, mid1, mid2, f2]
        store.bots = [bot]

        let row = try #require(store.attentionCache.snapshot([:]).attention.first { $0.chat.id == bot.id })
        #expect(row.turnItems.count == 2)
        #expect(row.actionCount == 2)
        #expect(row.extraTurnItems.count == 1)

        let item1 = try #require(row.turnItems.first { $0.messageID == f1.id })
        let item2 = try #require(row.turnItems.first { $0.messageID == f2.id })
        #expect(item1.preview == "First unsent question")
        #expect(item2.preview == "Second failed steer")

        let viewport = ChatViewport()
        let proxy = RecordingProxy()
        viewport.attach(proxy)
        let queue = bot.transcriptCache.projection(bot.messages, revision: bot.historyRevision)
        viewport.show(bot.id, order: queue.order, model: store.chatScroll, rows: queue.transcript, revision: bot.historyRevision)

        // Click failure #1 -> targets and highlights ONLY failure #1.
        store.open(item1, in: .bot(bot))
        await viewport.reveal(store.scrollTarget, in: store)
        #expect(viewport.destination == .row(f1.id, .center))
        #expect(store.messageHighlight.isHighlighted(f1.id, in: bot.id))
        #expect(!store.messageHighlight.isHighlighted(f2.id, in: bot.id))

        // Click failure #2 -> targets and highlights ONLY failure #2.
        store.open(item2, in: .bot(bot))
        await viewport.reveal(store.scrollTarget, in: store)
        #expect(viewport.destination == .row(f2.id, .center))
        #expect(store.messageHighlight.isHighlighted(f2.id, in: bot.id))
        #expect(!store.messageHighlight.isHighlighted(f1.id, in: bot.id))
        #expect(bot.messages.count == 5)
        let storedF1 = try #require(bot.messages.first { $0.id == f1.id })
        let storedF2 = try #require(bot.messages.first { $0.id == f2.id })
        #expect(storedF1.turnState == .notSent)
        #expect(storedF2.failedSteerRecipient == bot.id)
    }

    @Test func bottomAutoScrollIsSuppressedWhileJumpingAndSettlingOnTargetMessage() async throws {
        let store = makeStore()
        var messages: [ChatMessage] = []
        for i in 0..<240 {
            messages.append(ChatMessage(role: i.isMultiple(of: 2) ? .user : .assistant, content: "Message \(i)", turnState: .finished))
        }
        let targetUser = ChatMessage(role: .user, content: "Failed early prompt")
        let targetFailure = failedAssistant(for: targetUser)
        messages.insert(contentsOf: [targetUser, targetFailure], at: 20)

        let bot = Bot(name: "NoClobber", backend: .mock, messages: messages)
        store.bots = [bot]

        let viewport = ChatViewport()
        let proxy = RecordingProxy()
        viewport.attach(proxy)
        let queue = bot.transcriptCache.projection(bot.messages, revision: bot.historyRevision)

        // Open with pending focus on the older failure.
        let turnItem = try #require(store.attentionCache.snapshot([:]).attention.first?.primaryTurnItem)
        store.open(turnItem, in: .bot(bot))
        #expect(store.chatScroll.hasPendingJump(bot.id))
        #expect(!store.chatScroll.follows(bot.id))

        viewport.show(bot.id, order: queue.order, model: store.chatScroll, rows: queue.transcript, revision: bot.historyRevision)

        // Before reveal completes: position(), syncForPoolReveal(), arrived(), and grew() must NOT jump to bottom.
        await viewport.position(proxy: proxy)
        viewport.syncForPoolReveal(order: queue.order, model: store.chatScroll, rows: queue.transcript, revision: bot.historyRevision, follow: true)
        viewport.arrived(2, follow: true)
        viewport.grew(proxy: proxy)
        #expect(!proxy.calls.contains(RecordingProxy.Call(id: ChatScrollAnchor.bottom, anchor: .bottom)))

        // Reveal jumps to the exact target row outside the initial bottom page.
        await viewport.reveal(store.scrollTarget, in: store)
        #expect(viewport.destination == .row(targetFailure.id, .center))
        #expect(viewport.range.contains(21))
        #expect(viewport.hasLater)
        #expect(!store.chatScroll.follows(bot.id))

        // Lay out the target row and settle: scrolls to targetFailure at .center, never bottom.
        let layoutFrames = ChatVisibleRows(
            rows: [targetFailure.id: CGRect(x: 0, y: 260, width: 500, height: 40)],
            start: -400,
            bottom: 2400,
            height: 600
        )
        viewport.measured(layoutFrames)
        await viewport.position(proxy: proxy)
        #expect(proxy.calls.contains(RecordingProxy.Call(id: targetFailure.id.uuidString, anchor: .center)))
        #expect(!proxy.calls.contains(RecordingProxy.Call(id: ChatScrollAnchor.bottom, anchor: .bottom)))

        // After settling: pool reveal, new arrivals, and tail growth must STILL not snap to bottom.
        let callsBefore = proxy.calls.count
        viewport.syncForPoolReveal(order: queue.order, model: store.chatScroll, rows: queue.transcript, revision: bot.historyRevision, follow: true)
        viewport.arrived(3, follow: true)
        viewport.grew(proxy: proxy)
        let grownFrames = ChatVisibleRows(
            rows: [targetFailure.id: CGRect(x: 0, y: 260, width: 500, height: 40)],
            start: -400,
            bottom: 2600,
            height: 600
        )
        viewport.measured(grownFrames)
        #expect(viewport.destination == .row(targetFailure.id, .center))
        #expect(proxy.calls.dropFirst(callsBefore).allSatisfy { $0.id != ChatScrollAnchor.bottom })
        #expect(store.chatScroll.jumpLabel(bot.id)?.contains("new") == true)
    }

    @Test func olderHistoryLongChatTargetLoadingBoundedPaginationAndHighlightLifecycle() async throws {
        let store = makeStore()
        store.messageHighlight.duration = .milliseconds(30)

        // 1. Long chat where target is far above the initial bottom window (index 10 of 500).
        var longMessages: [ChatMessage] = (0..<500).map { i in
            ChatMessage(role: i.isMultiple(of: 2) ? .user : .assistant, content: "Long chat row \(i)", turnState: .finished)
        }
        let oldUser = ChatMessage(role: .user, content: "Ancient failed request")
        let oldFailure = failedAssistant(for: oldUser)
        longMessages.insert(contentsOf: [oldUser, oldFailure], at: 10)
        let longBot = Bot(name: "LongChat", backend: .mock, messages: longMessages)
        let otherBot = Bot(name: "Other", backend: .mock)
        store.bots = [longBot, otherBot]

        let viewport = ChatViewport()
        let queue = longBot.transcriptCache.projection(longBot.messages, revision: longBot.historyRevision)
        viewport.show(longBot.id, order: queue.order, model: store.chatScroll, rows: queue.transcript, revision: longBot.historyRevision)
        #expect(!viewport.range.contains(11), "Target should start outside the initial bottom page")

        let turnItem = try #require(store.attentionCache.snapshot([:]).attention.first { $0.chat.id == longBot.id }?.primaryTurnItem)
        store.open(turnItem, in: .bot(longBot))
        await viewport.reveal(store.scrollTarget, in: store)
        #expect(viewport.range.contains(11))
        #expect(viewport.mountedRange.contains(11))
        #expect(viewport.destination == .row(oldFailure.id, .center))
        #expect(store.messageHighlight.isHighlighted(oldFailure.id, in: longBot.id))

        // Highlight auto-clears after duration. Wait past the 30ms timer first so clearTask queues on
        // @MainActor ahead of this test even under heavy parallel MainActor contention, then poll generously.
        try await Task.sleep(for: .milliseconds(45))
        let deadline = ContinuousClock.now + .seconds(3)
        while store.messageHighlight.current != nil && ContinuousClock.now < deadline {
            try await Task.sleep(for: .milliseconds(10))
        }
        #expect(!store.messageHighlight.isHighlighted(oldFailure.id, in: longBot.id))
        #expect(store.messageHighlight.current == nil)

        // Highlight also clears immediately on next navigation.
        store.messageHighlight.duration = .seconds(10)
        store.open(turnItem, in: .bot(longBot))
        await viewport.reveal(store.scrollTarget, in: store)
        #expect(store.messageHighlight.isHighlighted(oldFailure.id, in: longBot.id))
        store.open(otherBot, remember: false)
        #expect(store.messageHighlight.current == nil)

        // 2. Paginated older-history loading: target appears on page 3 -> stops immediately and highlights it.
        let pagedBot = Bot(name: "Paged", backend: .mock, messages: [
            ChatMessage(role: .user, content: "Recent question"),
            ChatMessage(role: .assistant, content: "Recent answer", turnState: .finished),
        ])
        store.bots.append(pagedBot)
        let deferredFailure = ChatMessage(role: .assistant, content: "", turnState: .notSent)
        let pagedViewport = ChatViewport()
        let initialPagedQueue = pagedBot.transcriptCache.projection(pagedBot.messages, revision: pagedBot.historyRevision)
        pagedViewport.show(pagedBot.id, order: initialPagedQueue.order, model: store.chatScroll, rows: initialPagedQueue.transcript, revision: pagedBot.historyRevision)

        var pagesLoaded = 0
        store.open(.bot(pagedBot), focusing: ChatMessageIdentity(deferredFailure), highlight: true)
        await pagedViewport.reveal(store.scrollTarget, in: store) { conversation, pageIndex in
            guard conversation == pagedBot.id else { return false }
            pagesLoaded += 1
            if pageIndex == 2 {
                pagedBot.messages.insert(deferredFailure, at: 0)
            } else {
                pagedBot.messages.insert(ChatMessage(role: .assistant, content: "Older page \(pageIndex)", turnState: .finished), at: 0)
            }
            return true
        }
        #expect(pagesLoaded == 3)
        #expect(pagedViewport.destination == .row(deferredFailure.id, .center))
        #expect(store.messageHighlight.isHighlighted(deferredFailure.id, in: pagedBot.id))

        // 3. Bounded pagination: a missing message must stop at maxTargetPaginationPages and never loop infinitely.
        let missingID = UUID()
        var missingAttempts = 0
        store.open(.bot(pagedBot), focusing: ChatMessageIdentity(messageID: missingID), highlight: true)
        await pagedViewport.reveal(store.scrollTarget, in: store) { _, _ in
            missingAttempts += 1
            return true
        }
        #expect(missingAttempts == ChatViewport.maxTargetPaginationPages)
        #expect(store.scrollTarget == nil)
        #expect(!store.chatScroll.hasPendingJump(pagedBot.id))
        #expect(!store.messageHighlight.isHighlighted(missingID, in: pagedBot.id))
    }

    @Test func missingTargetJumpRestoresFollowsAndSettlesNewlyOpenedChatWithoutCorruptingPriorAwayState() async throws {
        let store = makeStore()
        let msg1 = ChatMessage(role: .user, content: "Hello")
        let msg2 = ChatMessage(role: .assistant, content: "World", turnState: .finished)
        let newlyOpenedBot = Bot(name: "Fresh", backend: .mock, messages: [msg1, msg2])
        let scrolledUpBot = Bot(name: "ScrolledUp", backend: .mock, messages: [msg1, msg2])
        store.bots = [newlyOpenedBot, scrolledUpBot]

        // 1. Newly opened chat targeting a missing message: stays unsettled while pending,
        // then falls back cleanly to .latest / follows == true and settles once reveal fails.
        let freshViewport = ChatViewport()
        let freshProxy = RecordingProxy()
        freshViewport.attach(freshProxy)
        let missingID = UUID()
        store.open(.bot(newlyOpenedBot), focusing: ChatMessageIdentity(messageID: missingID), highlight: true)
        #expect(store.chatScroll.hasPendingJump(newlyOpenedBot.id))
        #expect(!store.chatScroll.follows(newlyOpenedBot.id))
        #expect(store.chatScroll.away[newlyOpenedBot.id] == nil)

        let freshQueue = newlyOpenedBot.transcriptCache.projection(newlyOpenedBot.messages, revision: newlyOpenedBot.historyRevision)
        freshViewport.show(newlyOpenedBot.id, order: freshQueue.order, model: store.chatScroll, rows: freshQueue.transcript, revision: newlyOpenedBot.historyRevision)
        await freshViewport.position(proxy: freshProxy)
        #expect(!freshViewport.settled)
        #expect(freshProxy.calls.isEmpty)

        await freshViewport.reveal(store.scrollTarget, in: store) { _, _ in false }
        #expect(!store.chatScroll.hasPendingJump(newlyOpenedBot.id))
        #expect(store.chatScroll.follows(newlyOpenedBot.id))
        #expect(store.chatScroll.away[newlyOpenedBot.id] == nil)
        #expect(store.scrollTarget == nil)
        #expect(freshViewport.destination == .latest)

        await freshViewport.position(proxy: freshProxy)
        #expect(freshViewport.settled)
        #expect(freshProxy.calls.contains(RecordingProxy.Call(id: ChatScrollAnchor.bottom, anchor: .bottom)))
        #expect(store.chatScroll.follows(newlyOpenedBot.id))

        // 2. Already-settled chat scrolled up (away == 2): failed jump clears pending jump
        // without clobbering the user's prior away count or yanking them to bottom.
        let scrolledViewport = ChatViewport()
        let scrolledProxy = RecordingProxy()
        scrolledViewport.attach(scrolledProxy)
        let scrolledQueue = scrolledUpBot.transcriptCache.projection(scrolledUpBot.messages, revision: scrolledUpBot.historyRevision)
        scrolledViewport.show(scrolledUpBot.id, order: scrolledQueue.order, model: store.chatScroll, rows: scrolledQueue.transcript, revision: scrolledUpBot.historyRevision)
        await scrolledViewport.position(proxy: scrolledProxy)
        #expect(scrolledViewport.settled)
        store.chatScroll.saw(scrolledUpBot.id, top: msg1.id, atBottom: false)
        _ = store.chatScroll.arrived(scrolledUpBot.id, count: 2)
        #expect(store.chatScroll.away[scrolledUpBot.id] == 2)

        store.requestScrollTarget(ChatMessageLocation(conversation: scrolledUpBot.id, identity: ChatMessageIdentity(messageID: UUID()), highlight: true))
        #expect(store.chatScroll.hasPendingJump(scrolledUpBot.id))
        await scrolledViewport.reveal(store.scrollTarget, in: store) { _, _ in false }
        #expect(!store.chatScroll.hasPendingJump(scrolledUpBot.id))
        #expect(store.chatScroll.away[scrolledUpBot.id] == 2)
        #expect(scrolledViewport.settled)
    }

    @Test func supersededAndCancelledJumpsCleanUpPendingStateWithoutClobberingNewerJump() async throws {
        let store = makeStore()
        let msgA1 = ChatMessage(role: .user, content: "A1")
        let msgA2 = ChatMessage(role: .assistant, content: "A2", turnState: .finished)
        let botA = Bot(name: "BotA", backend: .mock, messages: [msgA1, msgA2])
        let botB = Bot(name: "BotB", backend: .mock, messages: [ChatMessage(role: .user, content: "B1")])
        let group = GroupChat(name: "GroupA", memberIDs: [botA.id, botB.id])
        store.bots = [botA, botB]
        store.groups = [group]

        // 1. Switching away via open(botB) clears botA's pending jump and leaves follows(botA) clean.
        store.open(.bot(botA), focusing: msgA1, highlight: true)
        #expect(store.chatScroll.hasPendingJump(botA.id))
        store.open(botB, remember: false)
        #expect(!store.chatScroll.hasPendingJump(botA.id))
        #expect(store.chatScroll.away[botA.id] == nil)
        #expect(store.chatScroll.follows(botA.id))
        #expect(store.scrollTarget == nil)

        // 2. Re-opening the already-selected bot with preserveScrollTarget == false clears its pending jump.
        store.open(.bot(botA), focusing: msgA1, highlight: true)
        #expect(store.selectedBot === botA)
        #expect(store.chatScroll.hasPendingJump(botA.id))
        store.open(botA, remember: false)
        #expect(!store.chatScroll.hasPendingJump(botA.id))
        #expect(store.chatScroll.away[botA.id] == nil)
        #expect(store.chatScroll.follows(botA.id))
        #expect(store.scrollTarget == nil)

        // 3. Overwriting scrollTarget for another conversation via requestScrollTarget clears the prior conversation's pending jump.
        store.open(.bot(botA), focusing: msgA1, highlight: true)
        #expect(store.chatScroll.hasPendingJump(botA.id))
        store.requestScrollTarget(ChatMessageLocation(conversation: botB.id, message: botB.messages[0].id))
        #expect(!store.chatScroll.hasPendingJump(botA.id))
        #expect(store.chatScroll.away[botA.id] == nil)
        #expect(store.chatScroll.follows(botA.id))
        #expect(store.chatScroll.hasPendingJump(botB.id))

        // 4. Switching to a group clears the prior bot's pending jump.
        store.open(group, remember: false)
        #expect(!store.chatScroll.hasPendingJump(botB.id))
        #expect(store.chatScroll.away[botB.id] == nil)
        #expect(store.chatScroll.follows(botB.id))
        #expect(store.scrollTarget == nil)

        // 5. Early exit of an older reveal due to a newer jump on the SAME conversation must NOT clobber the newer pending jump.
        let viewport = ChatViewport()
        let queueA = botA.transcriptCache.projection(botA.messages, revision: botA.historyRevision)
        viewport.show(botA.id, order: queueA.order, model: store.chatScroll, rows: queueA.transcript, revision: botA.historyRevision)
        store.open(.bot(botA), focusing: ChatMessageIdentity(messageID: UUID()), highlight: true)
        let firstTarget = try #require(store.scrollTarget)
        let newerLocation = ChatMessageLocation(conversation: botA.id, identity: ChatMessageIdentity(msgA2), highlight: true)

        await viewport.reveal(firstTarget, in: store) { _, _ in
            store.requestScrollTarget(newerLocation)
            return true
        }
        #expect(store.scrollTarget == newerLocation)
        #expect(store.chatScroll.hasPendingJump(botA.id))
        #expect(!store.chatScroll.follows(botA.id))

        // Newer jump then resolves cleanly.
        await viewport.reveal(store.scrollTarget, in: store)
        #expect(viewport.destination == .row(msgA2.id, .center))
        #expect(store.messageHighlight.isHighlighted(msgA2.id, in: botA.id))

        // 6. Cancelling a reveal task cleans up its pending jump and restores follows.
        store.chatScroll.toBottom(botA.id)
        store.open(.bot(botA), focusing: ChatMessageIdentity(messageID: UUID()), highlight: true)
        let cancelledTarget = try #require(store.scrollTarget)
        var loaderStarted: CheckedContinuation<Void, Never>?
        var releaseLoader: CheckedContinuation<Void, Never>?
        let revealTask = Task { @MainActor in
            await viewport.reveal(cancelledTarget, in: store) { _, _ in
                await withCheckedContinuation { cont in
                    releaseLoader = cont
                    loaderStarted?.resume()
                    loaderStarted = nil
                }
                return true
            }
        }
        await withCheckedContinuation { cont in
            if releaseLoader != nil {
                cont.resume()
            } else {
                loaderStarted = cont
            }
        }
        revealTask.cancel()
        releaseLoader?.resume()
        releaseLoader = nil
        await revealTask.value
        #expect(!store.chatScroll.hasPendingJump(botA.id))
        #expect(store.chatScroll.away[botA.id] == nil)
        #expect(store.chatScroll.follows(botA.id))
    }

    @Test func jumpingToBottomOfShortOrScrollableChatRestoresFollowsAfterSettle() async throws {
        let store = makeStore()

        // 1. Short/non-scrollable chat: jumping to a message at the bottom restores follows == true after settle().
        let shortUser = ChatMessage(role: .user, content: "Short question")
        let shortFailure = failedAssistant(for: shortUser)
        let shortBot = Bot(name: "Short", backend: .mock, messages: [shortUser, shortFailure])
        store.bots = [shortBot]

        let shortViewport = ChatViewport()
        let shortProxy = RecordingProxy()
        shortViewport.attach(shortProxy)
        let shortQueue = shortBot.transcriptCache.projection(shortBot.messages, revision: shortBot.historyRevision)
        shortViewport.show(shortBot.id, order: shortQueue.order, model: store.chatScroll, rows: shortQueue.transcript, revision: shortBot.historyRevision)

        let shortItem = try #require(store.attentionCache.snapshot([:]).attention.first { $0.chat.id == shortBot.id }?.primaryTurnItem)
        store.open(shortItem, in: .bot(shortBot))
        await shortViewport.reveal(store.scrollTarget, in: store)
        #expect(shortViewport.destination == .row(shortFailure.id, .center))

        let shortFrames = ChatVisibleRows(
            rows: [
                shortUser.id: CGRect(x: 0, y: 0, width: 500, height: 40),
                shortFailure.id: CGRect(x: 0, y: 44, width: 500, height: 36),
            ],
            start: 0,
            bottom: 80,
            height: 600
        )
        shortViewport.measured(shortFrames)
        await shortViewport.position(proxy: shortProxy)
        #expect(shortViewport.settled)
        #expect(store.chatScroll.follows(shortBot.id))
        #expect(store.chatScroll.away[shortBot.id] == nil)
        #expect(store.chatScroll.jumpLabel(shortBot.id) == nil)
        #expect(shortViewport.destination == .latest)
        #expect(store.messageHighlight.isHighlighted(shortFailure.id, in: shortBot.id))

        // 2. Scrollable chat fitting in one page: jumping to the newest message at the bottom restores follows == true,
        // while jumping to an older message far above keeps follows == false even before post-scroll frames arrive.
        var messages: [ChatMessage] = (0..<48).map { i in
            ChatMessage(role: i.isMultiple(of: 2) ? .user : .assistant, content: "Row \(i)", turnState: .finished)
        }
        let newestUser = ChatMessage(role: .user, content: "Latest failed")
        let newestFailure = failedAssistant(for: newestUser)
        messages.append(contentsOf: [newestUser, newestFailure])
        let tallBot = Bot(name: "Tall", backend: .mock, messages: messages)
        store.bots.append(tallBot)

        let tallViewport = ChatViewport()
        let tallProxy = RecordingProxy()
        tallViewport.attach(tallProxy)
        let tallQueue = tallBot.transcriptCache.projection(tallBot.messages, revision: tallBot.historyRevision)
        tallViewport.show(tallBot.id, order: tallQueue.order, model: store.chatScroll, rows: tallQueue.transcript, revision: tallBot.historyRevision)

        // Jump to the newest row (at bottom of viewport).
        store.open(.bot(tallBot), focusing: newestFailure, highlight: true)
        await tallViewport.reveal(store.scrollTarget, in: store)
        tallViewport.measured(ChatVisibleRows(
            rows: [
                messages[10].id: CGRect(x: 0, y: -1760, width: 500, height: 40),
                newestFailure.id: CGRect(x: 0, y: 550, width: 500, height: 40),
            ],
            start: -2400,
            bottom: 600,
            height: 600
        ))
        await tallViewport.position(proxy: tallProxy)
        #expect(tallViewport.settled)
        #expect(store.chatScroll.follows(tallBot.id))
        #expect(tallViewport.destination == .latest)

        // Jump to an older row (messages[10] far above viewport) while stale visible.bottom is still 600.
        store.open(.bot(tallBot), focusing: messages[10], highlight: true)
        await tallViewport.reveal(store.scrollTarget, in: store)
        await tallViewport.position(proxy: tallProxy)
        #expect(tallViewport.settled)
        #expect(!store.chatScroll.follows(tallBot.id))
        #expect(tallViewport.destination == .row(messages[10].id, .center))
    }
}
