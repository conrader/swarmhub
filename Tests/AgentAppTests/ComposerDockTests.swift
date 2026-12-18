import Testing
@testable import AgentApp

@Suite struct ComposerDockTests {
    @Test func dockJoinsOnlyWhenItHasContent() {
        let empty = ChatComposerDockState(waitingCount: 0, hasDecision: false, hasNotice: false)
        #expect(!empty.isJoined)
        #expect(empty.composerShape.cornerRadii.topLeading == 16)
        #expect(!empty.defaultQueueExpanded)

        let waiting = ChatComposerDockState(waitingCount: 2, hasDecision: false, hasNotice: false)
        #expect(waiting.isJoined)
        #expect(waiting.composerShape.cornerRadii.topLeading == 0)
        #expect(waiting.composerShape.cornerRadii.bottomTrailing == 16)
        #expect(waiting.dockShape.cornerRadii.topTrailing == 16)
        #expect(waiting.dockShape.cornerRadii.bottomLeading == 0)
        #expect(waiting.defaultQueueExpanded)
        #expect(!ChatComposerDockState(waitingCount: 3, hasDecision: false, hasNotice: false).defaultQueueExpanded)
        #expect(ChatComposerDockState(waitingCount: 0, hasDecision: true, hasNotice: false).isJoined)
        #expect(ChatComposerDockState(waitingCount: 0, hasDecision: false, hasNotice: true).isJoined)
    }

    @Test func composerDeliveryRoutesReturnAndCommandReturn() {
        let idle = ComposerActions(streaming: false, hasQueue: true, workspaceQueued: false,
                                   canStop: false, stopping: false, canSteer: false, hasContent: true, reading: false)
        #expect(idle.canSubmit && !idle.showsStop && !idle.showsFollowUpChoices)
        #expect(!idle.routesToQueue(explicitQueue: false) && !idle.routesToQueue(explicitQueue: true))
        #expect(idle.keyboardHint == "↩ send")

        let busy = ComposerActions(streaming: true, hasQueue: true, workspaceQueued: false,
                                   canStop: true, stopping: false, canSteer: true, hasContent: true, reading: false)
        #expect(busy.showsStop && busy.showsFollowUpChoices && busy.canSubmit)
        // Return defaults to Steer when steering is available; ⌘Return explicitly queues.
        #expect(!busy.routesToQueue(explicitQueue: false) && busy.routesToQueue(explicitQueue: true))
        #expect(busy.keyboardHint == "↩ steer · ⌘↩ queue")

        let queueOnly = ComposerActions(streaming: true, hasQueue: true, workspaceQueued: false,
                                        canStop: true, stopping: false, canSteer: false, hasContent: true, reading: false)
        #expect(queueOnly.routesToQueue(explicitQueue: false) && queueOnly.routesToQueue(explicitQueue: true))
        #expect(queueOnly.keyboardHint == "↩ queue")

        let reading = ComposerActions(streaming: true, hasQueue: true, workspaceQueued: true,
                                      canStop: false, stopping: false, canSteer: false, hasContent: true, reading: true)
        #expect(!reading.canSubmit && !reading.showsStop)
        #expect(reading.routesToQueue(explicitQueue: false) && reading.routesToQueue(explicitQueue: true))

        let stopping = ComposerActions(streaming: false, hasQueue: true, workspaceQueued: false,
                                       canStop: false, stopping: true, canSteer: false, hasContent: false, reading: false)
        #expect(stopping.showsStop && !stopping.canSubmit && !stopping.showsFollowUpChoices)
    }

    @Test func busySteerableComposerPlaceholderPrefersSteerCopy() {
        let steerable = ComposerView(
            text: .constant(""), attachments: .constant([]), isStreaming: true,
            canSteer: true, send: {}, stop: {}, queueFollowUp: {}
        )
        #expect(steerable.placeholder == SteerCopy.placeholder)

        let queueOnly = ComposerView(
            text: .constant(""), attachments: .constant([]), isStreaming: true,
            canSteer: false, send: {}, stop: {}, queueFollowUp: {}
        )
        #expect(queueOnly.placeholder == "Queue the next message…")
    }
}
