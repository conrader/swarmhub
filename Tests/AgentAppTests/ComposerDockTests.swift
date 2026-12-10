import Testing
@testable import AgentApp

@Suite struct ComposerDockTests {
    @Test func dockJoinsOnlyWhenItHasContent() {
        let empty = ChatComposerDockState(waitingCount: 0, hasDecision: false, hasNotice: false)
        #expect(!empty.isJoined)
        #expect(empty.composerShape.cornerRadii.topLeading == 12)
        #expect(!empty.defaultQueueExpanded)

        let waiting = ChatComposerDockState(waitingCount: 2, hasDecision: false, hasNotice: false)
        #expect(waiting.isJoined)
        #expect(waiting.composerShape.cornerRadii.topLeading == 0)
        #expect(waiting.composerShape.cornerRadii.bottomTrailing == 12)
        #expect(waiting.dockShape.cornerRadii.topTrailing == 12)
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
        #expect(!idle.routesToQueue(steerNow: false) && !idle.routesToQueue(steerNow: true))
        #expect(idle.keyboardHint == "↩ send")

        let busy = ComposerActions(streaming: true, hasQueue: true, workspaceQueued: false,
                                   canStop: true, stopping: false, canSteer: true, hasContent: true, reading: false)
        #expect(busy.showsStop && busy.showsFollowUpChoices && busy.canSubmit)
        #expect(busy.routesToQueue(steerNow: false) && !busy.routesToQueue(steerNow: true))
        #expect(busy.keyboardHint == "↩ queue · ⌘↩ steer")

        let queueOnly = ComposerActions(streaming: true, hasQueue: true, workspaceQueued: false,
                                        canStop: true, stopping: false, canSteer: false, hasContent: true, reading: false)
        #expect(queueOnly.routesToQueue(steerNow: false) && queueOnly.routesToQueue(steerNow: true))
        #expect(queueOnly.keyboardHint == "↩ queue")

        let reading = ComposerActions(streaming: true, hasQueue: true, workspaceQueued: true,
                                      canStop: false, stopping: false, canSteer: false, hasContent: true, reading: true)
        #expect(!reading.canSubmit && !reading.showsStop)
        #expect(reading.routesToQueue(steerNow: false) && reading.routesToQueue(steerNow: true))

        let stopping = ComposerActions(streaming: false, hasQueue: true, workspaceQueued: false,
                                       canStop: false, stopping: true, canSteer: false, hasContent: false, reading: false)
        #expect(stopping.showsStop && !stopping.canSubmit && !stopping.showsFollowUpChoices)
    }
}
