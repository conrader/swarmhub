import Foundation
import Testing
@testable import AgentApp

@Suite struct ComposerDockTests {
    @Test func dockJoinsOnlyForDecisionsOrNoticesNotQueuedMessages() {
        let empty = ChatComposerDockState(waitingCount: 0, hasDecision: false, hasNotice: false)
        #expect(!empty.isJoined)
        #expect(empty.composerShape.cornerRadii.topLeading == 16)
        #expect(!empty.defaultQueueExpanded)

        // Queued/sent messages remain in the transcript as bubbles and must never jump into the composer dock.
        let waiting = ChatComposerDockState(waitingCount: 2, hasDecision: false, hasNotice: false)
        #expect(!waiting.isJoined)
        #expect(waiting.composerShape.cornerRadii.topLeading == 16)
        #expect(waiting.composerShape.cornerRadii.bottomTrailing == 16)
        #expect(!waiting.defaultQueueExpanded)
        #expect(!ChatComposerDockState(waitingCount: 1, hasDecision: false, hasNotice: false).isJoined)
        #expect(!ChatComposerDockState(waitingCount: 3, hasDecision: false, hasNotice: false).defaultQueueExpanded)

        let withDecision = ChatComposerDockState(waitingCount: 0, hasDecision: true, hasNotice: false)
        #expect(withDecision.isJoined)
        #expect(withDecision.composerShape.cornerRadii.topLeading == 0)
        #expect(withDecision.dockShape.cornerRadii.topTrailing == 16)
        #expect(withDecision.dockShape.cornerRadii.bottomLeading == 0)
        #expect(ChatComposerDockState(waitingCount: 0, hasDecision: false, hasNotice: true).isJoined)
    }

    @Test @MainActor func normalQueuedAndSentMessagesDoNotOpenComposerNotice() {
        let backend = ScriptedTurnBackend()
        let (store, bot) = steerStore(backend)
        let user = ChatMessage(role: .user, content: "Hello")
        bot.messages = [user]

        // Locally queued waiting for workspace confirmation / turn: stays a bubble, no composer notice.
        user.metadata[TurnWaitCopy.key] = "waiting"
        let projection = ChatQueuePresentation(bot.messages)
        #expect(projection.transcript.map(\.id) == [user.id])
        #expect(store.herdrComposerNotice(for: bot) == nil)
        #expect(!ChatComposerDockState(waitingCount: projection.waiting.count,
                                       hasDecision: false,
                                       hasNotice: store.herdrComposerNotice(for: bot) != nil).isJoined)

        // Workspace-acknowledged / queued / sent / delivered: still no composer notice.
        user.metadata[TurnWaitCopy.key] = nil
        let reply = ChatMessage(role: .assistant, content: "", metadata: [TurnKey.forUser: user.id.uuidString], turnState: .incomplete)
        bot.messages.append(reply)
        for normalState in [HerdrMessageDelivery.acknowledged, .queued, .sent, .delivered] {
            store.updateHerdrDelivery(normalState, for: reply, in: bot)
            #expect(store.herdrComposerNotice(for: bot) == nil)
        }

        // Actual failures and active unconfirmed notices still surface in the composer notice.
        store.updateHerdrDelivery(.failed, for: reply, in: bot)
        #expect(store.herdrComposerNotice(for: bot) == HerdrMessageDelivery.failed.line)
        store.updateHerdrDelivery(.unconfirmed, for: reply, in: bot)
        #expect(store.herdrComposerNotice(for: bot) == HerdrMessageDelivery.unconfirmed.line)

        // Ordinary steer states do not open the composer notice, while steer failures/unconfirmed states still surface.
        let steerBubble = ChatMessage(role: .user, content: "Follow-up steer")
        bot.messages.append(steerBubble)
        for normalSteer in ["sent", "queued", "next", "delivered", "server", "sentNext", "goalContext", "draftReturned"] {
            steerBubble.metadata[SteerKey.steer] = normalSteer
            #expect(store.herdrComposerNotice(for: bot) == nil, "normal steer state '\(normalSteer)' must not pop open composer notice")
        }
        steerBubble.metadata[SteerKey.steer] = "failed"
        #expect(store.herdrComposerNotice(for: bot) == SteerCopy.notDelivered)
        steerBubble.metadata[SteerKey.steer] = "uncertain"
        #expect(store.herdrComposerNotice(for: bot) == SteerCopy.caption(steerBubble))
    }

    @Test @MainActor func serverQueuedCancelResolvesRealUploadSubmissionMetadataAndRetiresOnCancel() async throws {
        let defaults = isolatedDefaults()
        let bot = Bot(name: "Fixture", backend: .herdr)
        let id = bot.id.uuidString.lowercased()
        let cancels = AwaitableLog<String>()
        let http = MockHTTPProtocol.serve { request in
            switch request.url?.path {
            case "/api/bots/\(id)/messages":
                return (202, ["queued": true, "task_id": 41])
            case "/api/bots/\(id)/messages/41":
                return (200, ["id": 41, "kind": "task", "state": "pending", "text": "Queued on server"])
            case "/api/bots/\(id)/messages/41/cancel":
                cancels.append(request.url?.path ?? "")
                return (200, ["cancelled": true])
            default:
                return (404, [:])
            }
        }
        let store = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: defaults)
        let server = HerdrServer(id: HerdrServer.defaultID, name: "Fixture", kind: .address, address: "http://\(http.host)")
        store.saveHerdrServer(server, token: "fixture")
        store.herdrClientSetup = { $0.session = http.session }
        store.bots = [bot]
        store.botQueueCores[server] = "core1"
        defaults.set([id], forKey: "herdrTeamMembers.\(server.id)")

        let earlier = ChatMessage(role: .user, content: "Earlier")
        let user = ChatMessage(role: .user, content: "Queued on server")
        bot.messages = [earlier, user]
        try #require(store.waitForTurn(user, in: bot, reason: "waiting", predecessor: .independent))
        store.sendQueuedNextMessage()

        try await waitUntil {
            HerdrMessageDelivery(user) == .queued
                && user.metadata[AppStore.Submission.server] == server.id
                && bot.messages.contains { $0.role == .assistant && $0.metadata[TurnKey.forUser] == user.id.uuidString && $0.deliveryReceipt?.taskID == 41 }
        }
        let placeholder = try #require(bot.messages.first { $0.role == .assistant && $0.metadata[TurnKey.forUser] == user.id.uuidString })

        // User bubble resolves for cancellation (both standalone and in a coalesced burst); assistant placeholder never does.
        #expect(store.canCancelSubmission(user, in: bot))
        #expect(store.serverQueuedCancelTarget(in: [user], conversation: bot) === user)
        #expect(store.serverQueuedCancelTarget(in: [earlier, user], conversation: bot) === user)
        #expect(!store.canCancelSubmission(placeholder, in: bot))
        #expect(store.serverQueuedCancelTarget(in: [placeholder], conversation: bot) == nil)

        // Cancelling the server-queued submission retires its workspace status and immediately drops the cancel target.
        store.cancelSubmission(user)
        try await waitUntil { !cancels.all.isEmpty && user.workspaceRetired }
        #expect(!store.canCancelSubmission(user, in: bot))
        #expect(store.serverQueuedCancelTarget(in: [earlier, user], conversation: bot) == nil)
    }

    @Test @MainActor func requestQueuedSendEditPublishesPendingEditForWaitingBubble() throws {
        let backend = ScriptedTurnBackend()
        let (store, bot) = steerStore(backend)
        let waiting = ChatMessage(role: .user, content: "Edit me later")
        bot.messages = [waiting]
        try #require(store.waitForTurn(waiting, in: bot, reason: "waiting", predecessor: .independent))
        let claim = try #require(store.waitingDirectClaim(for: waiting))

        #expect(store.editableQueuedSend(claim))
        store.requestQueuedSendEdit(claim)
        #expect(store.pendingQueuedSendEdit?.botID == bot.id)
        #expect(store.pendingQueuedSendEdit?.claimID == claim.id)
    }

    @Test func composerDeliveryRoutesReturnAndCommandReturn() {
        let idle = ComposerActions(streaming: false, hasQueue: true, workspaceQueued: false,
                                   canStop: false, stopping: false, canSteer: false, hasContent: true, reading: false)
        #expect(idle.canSubmit && !idle.showsStop && !idle.showsFollowUpChoices)
        #expect(!idle.showsSteerPill && !idle.showsQueuePill)
        #expect(!idle.routesToQueue(explicitQueue: false) && !idle.routesToQueue(explicitQueue: true))
        #expect(idle.roundButtonAccessibilityLabel == "Send message")
        #expect(idle.roundButtonHelp == "Send message")
        #expect(idle.keyboardHint == "↩ send")

        let busy = ComposerActions(streaming: true, hasQueue: true, workspaceQueued: false,
                                   canStop: true, stopping: false, canSteer: true, hasContent: true, reading: false)
        #expect(busy.showsStop && busy.showsFollowUpChoices && busy.canSubmit)
        #expect(busy.showsSteerPill && busy.showsQueuePill)
        // Return defaults to Steer when steering is available; ⌘Return explicitly queues.
        #expect(!busy.routesToQueue(explicitQueue: false) && busy.routesToQueue(explicitQueue: true))
        #expect(busy.keyboardHint == "↩ steer · ⌘↩ queue")

        let queueOnly = ComposerActions(streaming: true, hasQueue: true, workspaceQueued: false,
                                        canStop: true, stopping: false, canSteer: false, hasContent: true, reading: false)
        #expect(!queueOnly.showsSteerPill && queueOnly.showsQueuePill)
        #expect(queueOnly.routesToQueue(explicitQueue: false) && queueOnly.routesToQueue(explicitQueue: true))
        #expect(queueOnly.keyboardHint == "↩ queue")

        let reading = ComposerActions(streaming: true, hasQueue: true, workspaceQueued: true,
                                      canStop: false, stopping: false, canSteer: false, hasContent: true, reading: true)
        #expect(!reading.canSubmit && !reading.showsStop)
        #expect(!reading.showsSteerPill && !reading.showsQueuePill)
        #expect(reading.routesToQueue(explicitQueue: false) && reading.routesToQueue(explicitQueue: true))
        #expect(reading.roundButtonAccessibilityLabel == "Queue message")
        #expect(reading.roundButtonHelp == "Queue as the next message")

        let stopping = ComposerActions(streaming: false, hasQueue: true, workspaceQueued: false,
                                       canStop: false, stopping: true, canSteer: false, hasContent: false, reading: false)
        #expect(stopping.showsStop && !stopping.canSubmit && !stopping.showsFollowUpChoices)
        #expect(!stopping.showsSteerPill && !stopping.showsQueuePill)
    }

    @Test func steerableWithoutStopShowsQueuePillAndSteerRoundButton() {
        // Workspace-queued / routine working turn: canSteer is true while showsStop is false.
        // Round button handles Steer and the pill offers Queue — never two Steer buttons and zero Queue button.
        let workspaceSteer = ComposerActions(streaming: true, hasQueue: true, workspaceQueued: true,
                                             canStop: false, stopping: false, canSteer: true, hasContent: true, reading: false)
        #expect(!workspaceSteer.showsStop)
        #expect(workspaceSteer.showsFollowUpChoices)
        #expect(!workspaceSteer.showsSteerPill)
        #expect(workspaceSteer.showsQueuePill)
        #expect(!workspaceSteer.routesToQueue(explicitQueue: false))
        #expect(workspaceSteer.routesToQueue(explicitQueue: true))
        #expect(workspaceSteer.roundButtonAccessibilityLabel == "Steer message")
        #expect(workspaceSteer.roundButtonHelp == "Send into the current answer")
        #expect(workspaceSteer.keyboardHint == "↩ steer · ⌘↩ queue")

        // Even without local isStreaming, canSteer aligns follow-up routing, hints, and round-button Steer copy.
        let steerWithoutLocalStream = ComposerActions(streaming: false, hasQueue: true, workspaceQueued: false,
                                                      canStop: false, stopping: false, canSteer: true, hasContent: true, reading: false)
        #expect(steerWithoutLocalStream.separatesFollowUps)
        #expect(!steerWithoutLocalStream.showsStop)
        #expect(!steerWithoutLocalStream.showsSteerPill)
        #expect(steerWithoutLocalStream.showsQueuePill)
        #expect(!steerWithoutLocalStream.routesToQueue(explicitQueue: false))
        #expect(steerWithoutLocalStream.routesToQueue(explicitQueue: true))
        #expect(steerWithoutLocalStream.roundButtonAccessibilityLabel == "Steer message")
        #expect(steerWithoutLocalStream.roundButtonHelp == "Send into the current answer")
        #expect(steerWithoutLocalStream.keyboardHint == "↩ steer · ⌘↩ queue")
    }

    @Test func busySteerableComposerPlaceholderPrefersSteerCopy() {
        let steerable = ComposerView(
            text: .constant(""), attachments: .constant([]), isStreaming: true,
            canSteer: true, send: {}, stop: {}, queueFollowUp: {}
        )
        #expect(steerable.placeholder == SteerCopy.placeholder)

        let steerableWithoutLocalStream = ComposerView(
            text: .constant(""), attachments: .constant([]), isStreaming: false,
            canSteer: true, send: {}, stop: {}, queueFollowUp: {}
        )
        #expect(steerableWithoutLocalStream.placeholder == SteerCopy.placeholder)

        let queueOnly = ComposerView(
            text: .constant(""), attachments: .constant([]), isStreaming: true,
            canSteer: false, send: {}, stop: {}, queueFollowUp: {}
        )
        #expect(queueOnly.placeholder == "Queue the next message…")

        // The workspace runs a turn that takes no further message (Antigravity ACP, #todo-8305).
        let busyWithoutSteer = ComposerView(
            text: .constant(""), attachments: .constant([]), isStreaming: false, canStop: true,
            canSteer: false, send: {}, stop: {}, queueFollowUp: {}
        )
        #expect(busyWithoutSteer.placeholder == "Queue the next message…")
    }
}
