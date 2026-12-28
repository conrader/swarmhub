/// The control names the local interaction log may write. A control is written by name only when its name is a constant of
/// this app's source. Accessibility identifiers can carry private words (`vault.secret.reveal.<entry>`,
/// `integrations.connect.<provider>.<account>`), so a changing part is cut to `*`, and an identifier this file does not
/// know is not written at all: the click is then only "button" or "content". Labels and values are never read here.
///
/// A new control shows up by name once its identifier is added below; `UIInteractionLogTests` checks the names are real.
enum UIInteractionControls {
    /// Window chrome, by its `chromeProbe`. These win over identifiers, so one button has one name.
    @MainActor static let probes: Set<String> = UIClickDiagnostics.interactiveButtonProbes.union([
        "chat_actions", "chat_model", "chat_terminal", "composer_model", "composer_queue", "composer_voice", "sidebar_settings"
    ])

    /// Identifiers that start with a constant and go on with an id, an account or a name: only the constant is written.
    static let families: [String] = [
        "avatar-color-", "avatar-shape-", "chat.helper.terminal.",
        "inspector.todos.attention.", "inspector.todos.flat.", "inspector.todos.group.", "inspector.todos.step.",
        "integrations.connect.", "integrations.manageAccess.", "integrations.reconnect.", "integrations.setAll.",
        "meeting.quickAction.", "vault.secret.copy.", "vault.secret.reveal.", "vault.secret.value.",
        "workspace.attention.card.", "workspace.attention.turn."
    ]

    /// The last part of a todo row's identifier, when it is one of the row's own buttons.
    static let rowActions: Set<String> = ["actions", "add", "blocked", "disclosure", "forceStart", "mention", "ready"]

    static let identifiers: Set<String> = [
        "approval.commandReview", "avatar-preview", "avatar.browserBot", "avatar.mainBotStar", "board.refresh",
        "bot.autoMode", "bot.autonomy", "bot.autonomyAll", "bot.commandReviewer", "bot.reviewEveryTool",
        "botEditor.mission", "browserBox.addPassword", "browserBox.browserBot", "browserBox.elsewhere",
        "browserBox.expand", "browserBox.expanded.collapse", "browserBox.expanded.signInWithIPhone",
        "browserBox.install.problem", "browserBox.install.progress", "browserBox.install.retry", "browserBox.setup",
        "browserBox.signInWithIPhone", "browserBox.state", "browserBox.switch.problem", "browserChrome.code",
        "browserChrome.mode", "browserChrome.pairingQuestion", "browserChrome.state", "chat.actions",
        "chat.agent_readiness", "chat.bot.edit", "chat.bot.editInMenu", "chat.bot.mission", "chat.bot.model.choices",
        "chat.botProposal", "chat.botProposal.result", "chat.botStand", "chat.emailDraft", "chat.heartbeat",
        "chat.helperAgents", "chat.helperAgents.toggle", "chat.memoryProposal", "chat.message.deliveryStatus",
        "chat.message.workspaceStatus", "chat.mission", "chat.mission.details", "chat.passed_on", "chat.prompt.answer",
        "chat.quotaFallback", "chat.sample.model", "chat.sampleReview", "chat.showDetails", "chat.suggestion",
        "chat.terminal", "chat.terminal.menu", "choice.closed", "claudeChild.stop", "commandReview.note",
        "composer.contextUsage", "composer.deliveryStatus", "composer.modelPicker", "composer.todoMentions",
        "composer.voiceMemo.cancel", "composer.voiceMemo.deliveryFailure", "composer.voiceMemo.error",
        "composer.voiceMemo.start", "composer.voiceMemo.stop", "composer.voiceMessage.cancel",
        "composer.voiceMessage.discard", "composer.voiceMessage.dismiss", "composer.voiceMessage.elapsed",
        "composer.voiceMessage.error", "composer.voiceMessage.record", "composer.voiceMessage.recordingBar",
        "composer.voiceMessage.retry", "composer.voiceMessage.send", "composer.voiceMessage.transcribing",
        "connection.notice", "details.close", "emailDraft.editSheet", "frame.back", "frame.close", "frame.refresh",
        "heartbeat.interval", "heartbeat.switch", "helper.answer", "helper.chatReply", "helper.chatSteps",
        "helper.chatTask", "helper.chatTerminal", "helper.guidance", "helper.promote", "helper.steerViaParent",
        "helper.stop", "inspector.bot.edit", "inspector.tabs.more", "inspector.todos", "inspector.todos.add",
        "inspector.todos.add.eta", "inspector.todos.add.submit", "inspector.todos.add.title",
        "inspector.todos.completedToday", "inspector.todos.groupAttention", "inspector.todos.groups",
        "inspector.todos.refresh", "inspector.todos.scope", "inspector.vault.recover", "inspector.vault.refresh",
        "inspector.vault.status", "integrations.botAccess.search", "meeting.quickActions.botPicker",
        "meeting.recorder.activePill", "meeting.recorder.button", "meeting.recorder.engine",
        "meeting.recorder.fallbackNotice", "meeting.recorder.import", "meeting.recorder.mode",
        "meeting.recorder.priceEstimate", "meeting.recorder.refresh", "meeting.recorder.start",
        "meeting.recorder.stop", "meeting.recorder.timer", "meeting.recorder.title", "meeting.recorder.visibility",
        "message.actionTimestamp", "message.burst.cancel", "message.burst.sendNow", "message.delivery.retry",
        "message.jumpToAnswer", "message.outgoingReceiptRow", "message.queued.cancel", "message.queued.sendNow",
        "message.waitingForAnswer", "mission.clearHint", "mission.objective", "mission.save",
        "nativeSession.commandOutput", "nativeSession.details", "overview.activeHelpers", "overview.sessionUsage",
        "overview.signInError", "page.preview", "quota.popover.serverLoad", "reply.quickAckPlaceholder",
        "reply.reconnecting", "reply.status", "server.alertAddress", "settings.diagnostics.copyPath", "settings.diagnostics.interactionLog",
        "settings.diagnostics.revealInteractionLog",
        "settings.diagnostics.reveal", "setup.useServer", "sidebar.settings", "signIn.code", "signIn.details",
        "signIn.open", "signIn.retry", "todos.refresh", "workspace.activity.scroll", "workspace.attention.clearAll",
        "workspace.attention.cleared", "workspace.attention.emailDraft", "workspace.attention.undoClear",
        "workspace.coverage.warning", "workspace.integrations", "workspace.messageBoard", "workspace.todos"
    ]
}
