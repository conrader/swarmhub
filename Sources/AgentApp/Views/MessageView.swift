import SwiftUI

enum UserBubbleAppearance {
    case standard, pending, unconfirmed

    init(_ message: ChatMessage) {
        if message.isQueuedUserMessage || message.isHeldForBurst { self = .pending; return }
        switch message.metadata[SteerKey.correction] {
        case "stopping": self = .pending; return
        case "stopped", "followup": self = .standard; return
        default: break
        }
        switch message.metadata[SteerKey.steer] {
        case "sent", "queued", "next": self = .pending
        case nil, "delivered", "server", "sentNext", "goalContext": self = .standard
        default: self = .unconfirmed
        }
    }
}

struct MessageView: View {
    @EnvironmentObject private var store: AppStore
    @ObservedObject var message: ChatMessage
    let repliedMessage: ChatMessage?
    let answerMessage: ChatMessage?
    var isAfterLatestReply = false
    let onJump: ((UUID) -> Void)?
    var isHighlighted = false
    let reply: () -> Void
    /// Renders open the steps row.
    var stepsExpanded = false
    /// The chat its cards answer into.
    let actionTarget: ConversationActionTarget?
    static let tapbacks = ["👍", "❤️", "😂", "‼️", "?"]
    /// Set on the reply that opens a run of the bot's rows: its face and name go above it, in its colour.
    var author: Bot? = nil
    var showsRemovedAuthor = false
    var reviewBot: Bot?
    var proposals: [HerdrCreationProposal]

    init(message: ChatMessage, repliedMessage: ChatMessage? = nil, answerMessage: ChatMessage? = nil, isAfterLatestReply: Bool = false, onJump: ((UUID) -> Void)? = nil, isHighlighted: Bool = false, actionTarget: ConversationActionTarget? = nil, reply: @escaping () -> Void = {}, author: Bot? = nil, showsRemovedAuthor: Bool = false, reviewBot: Bot? = nil, proposals: [HerdrCreationProposal] = []) {
        self.actionTarget = actionTarget; self.message = message; self.repliedMessage = repliedMessage
        self.answerMessage = answerMessage; self.isAfterLatestReply = isAfterLatestReply; self.onJump = onJump; self.isHighlighted = isHighlighted
        self.reply = reply; self.author = author
        self.showsRemovedAuthor = showsRemovedAuthor
        self.reviewBot = reviewBot; self.proposals = proposals
    }

    var body: some View {
        MessageRowView(
            message: message,
            repliedMessage: repliedMessage,
            answerMessage: answerMessage,
            isAfterLatestReply: isAfterLatestReply,
            onJump: onJump,
            isHighlighted: isHighlighted,
            actionTarget: actionTarget,
            reply: reply,
            stepsExpanded: stepsExpanded,
            author: author,
            showsRemovedAuthor: showsRemovedAuthor,
            reviewBot: reviewBot,
            proposals: proposals,
            isLastShown: false,
            botName: reviewBot?.name ?? store.selectedBot?.name ?? "your bot"
        )
        .environment(\.appStoreRef, store.storeRef)
    }
}

struct MessageRowView: View, @MainActor Equatable {
    @Environment(\.appStoreRef) private var storeRef
    @Environment(\.chatBotTint) private var botTint
    @ObservedObject var message: ChatMessage
    let messageRevision: Int
    let repliedMessage: ChatMessage?
    let repliedRevision: Int
    let answerMessage: ChatMessage?
    let answerRevision: Int
    let receiptAnswerMessage: ChatMessage?
    let receiptAnswerRevision: Int
    var isAfterLatestReply = false
    let onJump: ((UUID) -> Void)?
    var isHighlighted = false
    let reply: () -> Void
    var stepsExpanded = false
    let actionTarget: ConversationActionTarget?
    var author: Bot? = nil
    var showsRemovedAuthor = false
    var reviewBot: Bot?
    var proposals: [HerdrCreationProposal]
    var isLastShown = false
    var botName: String = "your bot"
    let coalescedMessages: [ChatMessage]
    let coalescedRevisions: [Int]
    let coalescedAnswerMessages: [ChatMessage]
    let coalescedAnswerRevisions: [Int]
    let hasFollowingAssistantReply: Bool
    let coalescedFindMatchesByID: [UUID: [ChatFindMatches.Match]]
    let currentFindMatch: ChatFindMatches.Match?

    @State private var showingReactions = false
    @State private var hovering = false
    @FocusState private var actionsFocused: Bool
    @FocusState private var rowFocused: Bool
    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    @Environment(\.accessibilityVoiceOverEnabled) private var voiceOver
    @Environment(\.showTranscriptActions) private var showActions
    private var feedback = CopyFeedback()

    private var revealed: Bool { hovering || rowFocused || actionsFocused || showingReactions || voiceOver || showActions }

    init(
        message: ChatMessage,
        repliedMessage: ChatMessage? = nil,
        answerMessage: ChatMessage? = nil,
        receiptAnswerMessage: ChatMessage? = nil,
        isAfterLatestReply: Bool = false,
        onJump: ((UUID) -> Void)? = nil,
        isHighlighted: Bool = false,
        actionTarget: ConversationActionTarget? = nil,
        reply: @escaping () -> Void = {},
        stepsExpanded: Bool = false,
        author: Bot? = nil,
        showsRemovedAuthor: Bool = false,
        reviewBot: Bot? = nil,
        proposals: [HerdrCreationProposal] = [],
        isLastShown: Bool = false,
        botName: String = "your bot",
        coalescedMessages: [ChatMessage] = [],
        coalescedAnswerMessages: [ChatMessage] = [],
        hasFollowingAssistantReply: Bool = false,
        coalescedFindMatchesByID: [UUID: [ChatFindMatches.Match]] = [:],
        currentFindMatch: ChatFindMatches.Match? = nil
    ) {
        self.message = message
        self.messageRevision = message.contentRevision
        self.repliedMessage = repliedMessage
        self.repliedRevision = repliedMessage?.contentRevision ?? 0
        self.answerMessage = answerMessage
        self.answerRevision = answerMessage?.contentRevision ?? 0
        self.receiptAnswerMessage = receiptAnswerMessage
        self.receiptAnswerRevision = receiptAnswerMessage?.contentRevision ?? 0
        self.isAfterLatestReply = isAfterLatestReply
        self.onJump = onJump
        self.isHighlighted = isHighlighted
        self.actionTarget = actionTarget
        self.reply = reply
        self.stepsExpanded = stepsExpanded
        self.author = author
        self.showsRemovedAuthor = showsRemovedAuthor
        self.reviewBot = reviewBot
        self.proposals = proposals
        self.isLastShown = isLastShown
        self.botName = botName
        self.coalescedMessages = coalescedMessages
        self.coalescedRevisions = coalescedMessages.map(\.contentRevision)
        self.coalescedAnswerMessages = coalescedAnswerMessages
        self.coalescedAnswerRevisions = coalescedAnswerMessages.map(\.contentRevision)
        self.hasFollowingAssistantReply = hasFollowingAssistantReply
        self.coalescedFindMatchesByID = coalescedFindMatchesByID
        self.currentFindMatch = currentFindMatch
    }

    static func == (lhs: Self, rhs: Self) -> Bool {
        lhs.message === rhs.message
            && lhs.messageRevision == rhs.messageRevision
            && lhs.repliedMessage?.id == rhs.repliedMessage?.id
            && lhs.repliedRevision == rhs.repliedRevision
            && lhs.answerMessage?.id == rhs.answerMessage?.id
            && lhs.answerRevision == rhs.answerRevision
            && lhs.receiptAnswerMessage?.id == rhs.receiptAnswerMessage?.id
            && lhs.receiptAnswerRevision == rhs.receiptAnswerRevision
            && lhs.isAfterLatestReply == rhs.isAfterLatestReply
            && lhs.isHighlighted == rhs.isHighlighted
            && lhs.stepsExpanded == rhs.stepsExpanded
            && lhs.actionTarget == rhs.actionTarget
            && lhs.author?.id == rhs.author?.id
            && lhs.showsRemovedAuthor == rhs.showsRemovedAuthor
            && lhs.reviewBot?.id == rhs.reviewBot?.id
            && lhs.proposals == rhs.proposals
            && lhs.isLastShown == rhs.isLastShown
            && lhs.botName == rhs.botName
            && lhs.coalescedMessages.map(\.id) == rhs.coalescedMessages.map(\.id)
            && lhs.coalescedRevisions == rhs.coalescedRevisions
            && lhs.coalescedAnswerMessages.map(\.id) == rhs.coalescedAnswerMessages.map(\.id)
            && lhs.coalescedAnswerRevisions == rhs.coalescedAnswerRevisions
            && lhs.hasFollowingAssistantReply == rhs.hasFollowingAssistantReply
            && lhs.coalescedFindMatchesByID == rhs.coalescedFindMatchesByID
            && lhs.currentFindMatch == rhs.currentFindMatch
    }

    private var userBubbleFill: AnyShapeStyle {
        // The person's own words carry the colour of the bot they talk to; a group has no single one.
        AnyShapeStyle(botTint?.words ?? AppColor.adaptive(Palette.userBubble))
    }

    var body: some View {
        let _ = (ChatScrollProfiler.messageRowBodyCount &+= 1)
        row
            .task(id: message.id) {
            // A reply read from the team history links the files its turn published by their paths on the bot's
            // machine. Fetch those publications once, so the links open them and the images show.
            guard case .bot(let botID)? = actionTarget, message.publishedResults?.files.isEmpty != false,
                  let store = storeRef?.store,
                  !store.checkedPublicationMessageIDs.contains(message.id),
                  HerdrJournalReceipt(message) != nil, !message.isStreaming,
                  let bot = store.bots.first(where: { $0.id == botID }), !message.localFileLinks.isEmpty else { return }
            await store.attachJournalPublications(to: message, in: bot)
        }
    }

    private var mightHaveLiveUserStatus: Bool {
        message.role == .user && (
            isAfterLatestReply
            || isLastShown
            || allOutgoingMessages.contains { msg in
                msg.isQueuedUserMessage
                || msg.isHeldForBurst
                || (HerdrMessageDelivery(msg) == .queued && msg.metadata[AppStore.Submission.server] != nil)
                || msg.failedSteerRecipient != nil
                || msg.metadata[TurnKey.deliveryRetryTarget] != nil
                || msg.metadata[SteerKey.steer] != nil
                || msg.metadata[SteerKey.correction] != nil
            }
        )
    }

    private var row: some View {
        let showsQueue = message.isQueuedUserMessage && !message.isSteer && !message.isCorrection
        let knownConversation: (any Conversation)? = mightHaveLiveUserStatus
            ? (actionTarget.flatMap { storeRef?.store.actionConversation($0)?.1 } ?? reviewBot)
            : nil
        // Reserve the opposite gutter directly. Negotiating with a Spacer makes
        // HStack probe every rich-text row at both minimum and maximum widths.
        return Group {
            VStack(alignment: mine ? .trailing : .leading, spacing: 8) {
                let fallbackExcerpt = message.role == .assistant ? message.metadata[AppStore.herdrReplyToExcerptKey] : nil
                if let quote = message.displayedChoiceQuote ?? repliedMessage.map(SidebarFragment.preview) ?? fallbackExcerpt {
                    if let target = repliedMessage, let onJump {
                        Button { onJump(target.id) } label: {
                            HStack(spacing: 5) {
                                Rectangle().fill(Color.secondary.opacity(0.35)).frame(width: 2, height: 24)
                                Text(quote).lineLimit(2).multilineTextAlignment(.leading)
                            }
                            .font(.caption)
                            .foregroundStyle(.secondary)
                            .padding(.horizontal, 4)
                            .padding(.vertical, 2)
                            .contentShape(RoundedRectangle(cornerRadius: 5))
                        }
                        .buttonStyle(TranscriptLinkButtonStyle())
                        .help(quote)
                    } else {
                        HStack(spacing: 5) {
                            Rectangle().fill(.secondary.opacity(0.35)).frame(width: 2, height: 24)
                            Text(quote).lineLimit(2)
                        }.font(.caption).foregroundStyle(.secondary).help(quote)
                    }
                }
                if let automatic = ChoiceReply.automaticCaption(message) {
                    Label(automatic, systemImage: "clock.arrow.circlepath").font(.caption2).foregroundStyle(.secondary)
                }
                if let problem = message.metadata[AppStore.Submission.problem] {
                    Text("Draft on this Mac · workspace acceptance unconfirmed. " + problem)
                        .font(.caption).foregroundStyle(.secondary)
                    Button("Check or retry") { storeRef?.store.retrySubmission(message) }
                    if message.metadata[AppStore.Submission.attempted] != nil {
                        Text("This may already have run. Sending again could duplicate it.").font(.caption)
                        Button("Stop checking and continue queue") { storeRef?.store.abandonSubmission(message) }
                    }
                }
                if let line = message.workspaceStatusLine {
                    Text(verbatim: line).font(.caption).foregroundStyle(.secondary)
                        .accessibilityIdentifier("chat.message.workspaceStatus")
                }
                if let delivery = HerdrMessageDelivery(message) {
                    if message.workspaceStatusLine == nil || delivery == .failed || delivery == .unconfirmed {
                        // Only the server can say whether another turn blocks a durable message.
                        let legacy = message.metadata[AppStore.Submission.server] == nil
                        Text(legacy ? delivery.queuedTranscriptLine ?? delivery.line : delivery.line)
                            .font(.caption2).foregroundStyle(.secondary)
                            .accessibilityIdentifier("chat.message.deliveryStatus")
                    }
                }
                if message.workspaceLine == nil, message.isSteer || message.isCorrection, let caption = SteerCopy.caption(message) {
                    if message.failedSteerRecipient != nil {
                        Label(TurnKey.notSentLabel, systemImage: "exclamationmark.circle.fill").font(.caption2).foregroundStyle(AppColor.failure)
                    } else {
                        MessageSteerCaption(message: message, knownConversation: knownConversation, caption: caption)
                    }
                }
                if showsHeading {
                    HStack(spacing: 6) {
                        HStack(spacing: 6) {
                            if let author {
                                BotAvatar(bot: author, size: 18)
                            } else {
                                Image(systemName: "person.crop.circle.badge.questionmark")
                            }
                            Text(author?.name ?? "Removed bot").font(.caption.weight(.semibold))
                                .foregroundStyle(author?.tintInk ?? .primary).lineLimit(1)
                            Text(shownDate, format: timestampFormat)
                                .font(.caption.monospacedDigit()).foregroundStyle(AppColor.secondaryText)
                                .fixedSize().help(MessageActionTimestamp.tooltip(for: shownDate))
                        }.accessibilityElement(children: .combine)
                        Spacer(minLength: 4)
                    }
                }
                let displayedAttachments = coalescedMessages.isEmpty ? message.attachments : allOutgoingMessages.flatMap(\.attachments)
                if !displayedAttachments.isEmpty { AttachmentThumbnails(attachments: displayedAttachments) }
                if let exchange = BotExchangeInfo(message: message) {
                    BotExchangeCard(info: exchange)
                } else { content }
                if mightHaveLiveUserStatus {
                    MessageLiveStatusSection(
                        message: message,
                        allOutgoingMessages: allOutgoingMessages,
                        knownConversation: knownConversation,
                        mine: mine,
                        answerMessage: answerMessage,
                        showsWaitingForAnswer: showsWaitingForAnswer,
                        onJump: onJump
                    )
                } else if mine, let answer = answerMessage, let onJump {
                    Button { onJump(answer.id) } label: {
                        Text("Jump to answer ↓")
                            .font(.caption2)
                            .foregroundStyle(.secondary)
                    }
                    .buttonStyle(TranscriptLinkButtonStyle())
                    .accessibilityIdentifier("message.jumpToAnswer")
                } else if showsWaitingForAnswer {
                    Text("Waiting for answer")
                        .font(.caption2)
                        .foregroundStyle(.tertiary)
                        .accessibilityIdentifier("message.waitingForAnswer")
                }
                if message.role == .system, let reviewer = message.commandReview { CommandReviewNote(reviewer: reviewer) }
                if let bot = reviewBot, message.role == .assistant {
                    if let review = bot.sampleReview, review.belongs(to: message) {
                        SampleChatDecisionCard(bot: bot, review: review)
                    }
                    if !proposals.isEmpty {
                        HerdrBotRequestCard(manager: bot, showsCreatedBots: false, proposals: proposals)
                            .accessibilityElement(children: .contain).accessibilityIdentifier("chat.botProposal")
                    }
                    ForEach(message.metadata.keys.filter { $0.hasPrefix(HerdrCreationProposal.decisionKey) }.sorted(), id: \.self) { key in
                        let name = String(key.dropFirst(HerdrCreationProposal.decisionKey.count))
                        Label((message.metadata[key] ?? "") + " · " + name, systemImage: "checkmark.circle.fill")
                            .font(.callout.weight(.medium)).foregroundStyle(AppColor.good)
                            .accessibilityIdentifier("chat.botProposal.result")
                    }
                }
                if let outcome = message.metadata[GoalKey.outcome] {
                    Text("Goal step · " + outcome.replacingOccurrences(of: "_", with: " ").capitalized)
                        .font(.caption).foregroundStyle(.secondary)
                        .help(message.metadata[GoalKey.evidence] ?? outcome)
                }
                replyAttachments
                if message.turnState == .finished, !ActivityCopy.canUnfold(message.activity), let summary = message.runSummary {
                    Text(summary.line).font(.caption).foregroundStyle(.secondary)
                        .help("Elapsed time and tool calls reported to SwarmHub. The model label comes from this reply’s session.")
                }
                if !message.reactions.isEmpty {
                    HStack(spacing: 3) { ForEach(message.reactions, id: \.self) { emoji in Button { storeRef?.store.toggleReaction(emoji, on: message) } label: { Text(emoji).font(.caption).padding(4).background(AppColor.card, in: Capsule()).overlay(Capsule().stroke(AppColor.separator)) }.buttonStyle(.plain).help("Remove tapback") } }
                }
                if TurnStateFooter.isShown(for: message) { TurnStateFooter(message: message) }
            }
            .frame(maxWidth: .infinity, alignment: mine ? .trailing : .leading)
            .padding(.top, mine ? 14 : 9)
            .padding(.bottom, 24)
            .overlay(alignment: mine ? .bottomTrailing : .bottomLeading) {
                if revealed && offersActions && !showsQueue && !message.isHeldForBurst {
                    actions.focused($actionsFocused)
                } else if let receipt = outgoingReceipt {
                    outgoingTimestampAndReceipt(receipt)
                }
            }
            .contentShape(Rectangle())
            .focusable(offersActions && !showsQueue && !message.isHeldForBurst)
            .focused($rowFocused)
            .onHover { hovering = $0 }
            .contextMenu { rowCommands }
            .accessibilityActions { rowCommands }
            .accessibilityValue(shownDate.formatted(date: .abbreviated, time: .shortened))
        }
        .padding(.leading, mine ? 24 : 0)
        .modifier(ReadingInset())
            .background {
                if isHighlighted {
                    RoundedRectangle(cornerRadius: 10, style: .continuous)
                        .fill(Color.accentColor.opacity(0.14))
                        .overlay {
                            RoundedRectangle(cornerRadius: 10, style: .continuous)
                                .strokeBorder(Color.accentColor.opacity(0.55), lineWidth: 1.5)
                        }
                        .padding(.horizontal, 16)
                        .padding(.vertical, 2)
                        .transition(.opacity)
                }
            }
            .animation(reduceMotion ? nil : .easeInOut(duration: 0.25), value: isHighlighted)
    }

    private var showsWaitingForAnswer: Bool {
        mine
        && isAfterLatestReply
        && answerMessage == nil
        && message.metadata[AppStore.herdrTaskIDKey] != nil
        && HerdrMessageDelivery(message)?.queuedTranscriptLine == nil
        && !message.isQueuedUserMessage
        && !message.isHeldForBurst
        && !message.isSteer
        && !message.isCorrection
        && message.failedSteerRecipient == nil
        && UserBubbleStyle(message).outline != .failed
        && message.turnState != .notSent
        && message.turnState != .stopped
        && message.metadata[TurnKey.why] == nil
        && message.metadata[HelperGuidanceKey.helper] == nil
        && reviewBot?.isReadOnlyArchive != true
    }

    private var showsHeading: Bool { message.role == .assistant && (author != nil || showsRemovedAuthor) }

    private var allOutgoingMessages: [ChatMessage] {
        coalescedMessages.isEmpty ? [message] : [message] + coalescedMessages
    }

    private var latestOutgoingMessage: ChatMessage {
        coalescedMessages.last ?? message
    }

    private var outgoingReceipt: OutgoingMessageReceipt? {
        guard mine else { return nil }
        var answersByQuestion: [UUID: ChatMessage] = [:]
        if let leadAnswer = receiptAnswerMessage ?? answerMessage {
            answersByQuestion[message.id] = leadAnswer
        }
        for answer in coalescedAnswerMessages {
            for questionID in answer.answeredQuestionIDs where answersByQuestion[questionID] == nil {
                answersByQuestion[questionID] = answer
            }
            if let forUser = answer.metadata[TurnKey.forUser].flatMap(UUID.init(uuidString:)),
               answersByQuestion[forUser] == nil {
                answersByQuestion[forUser] = answer
            }
        }
        return OutgoingMessageReceipt.resolve(
            for: allOutgoingMessages,
            answerByQuestionID: answersByQuestion,
            hasFollowingAssistantReply: hasFollowingAssistantReply
        )
    }

    /// A reply that continued after the person's follow-ups sits below them, so it shows when it continued, not when
    /// its turn started.
    private var shownDate: Date { MessageActionTimestamp.shownDate(for: mine ? latestOutgoingMessage : message) }

    private var timestampFormat: Date.FormatStyle {
        MessageActionTimestamp.formatStyle(for: shownDate)
    }

    private var offersActions: Bool {
        message.role != .system && !message.isStreaming && !isEmptyReply && !isAppWrittenMessage
    }

    /// The person's own message sits on the right; what the app wrote for the agent does not.
    private var mine: Bool { message.role == .user && !isAppWrittenMessage }

    private var isAppWrittenMessage: Bool {
        message.role == .user && (message.metadata[GoalKey.attempt] != nil || message.metadata[HerdrBotRelay.Key.kind] != nil || message.metadata[HerdrIntro.Key.kind] != nil)
    }

    /// An empty assistant text row (not sent, stopped before a token) offers no tapback or reply.
    private var isEmptyReply: Bool {
        message.role == .assistant && message.presentation == .text && message.attachments.isEmpty && message.content.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
    }

    @ViewBuilder private var rowCommands: some View {
        if message.role == .user {
            if let claim = allOutgoingMessages.reversed().compactMap({ storeRef?.store.waitingDirectClaim(for: $0) }).first {
                if storeRef?.store.queuedSteerTarget(for: claim) != nil {
                    Button("Send now") { storeRef?.store.steerQueuedSend(claim) }
                }
                if storeRef?.store.editableQueuedSend(claim) == true,
                   let bot = claim.conversation as? Bot,
                   storeRef?.store.drafts.text(for: bot.id).trimmingCharacters(in: .whitespacesAndNewlines).isEmpty == true,
                   storeRef?.store.draftReplyIDs[bot.id] == nil {
                    Button("Edit queued send") { storeRef?.store.requestQueuedSendEdit(claim) }
                }
                Button("Cancel queued send") { storeRef?.store.cancelQueuedSend(claim) }
            } else if let serverQueued = storeRef?.store.serverQueuedCancelTarget(in: allOutgoingMessages) {
                Button("Cancel queued send") { storeRef?.store.cancelSubmission(serverQueued) }
            }
        }
        if offersActions && !message.isQueuedUserMessage && !message.isHeldForBurst {
            if message.role == .assistant && message.presentation == .text {
                Button("Copy reply") {
                    feedback.copy(SwarmhubBlock.visibleText(message.finalText), announcement: "Copied reply")
                }
            }
            Button("Reply to message", action: reply)
            ForEach(MessageView.tapbacks, id: \.self) { emoji in
                Button("React \(emoji)") { storeRef?.store.toggleReaction(emoji, on: message) }
            }
        }
    }

    private var actionTimestamp: some View {
        HStack(spacing: 4) {
            Text(shownDate, format: timestampFormat)
                .font(.caption2.monospacedDigit())
                .foregroundStyle(AppColor.secondaryText)
                .lineLimit(1)
                .fixedSize()
                .help(MessageActionTimestamp.tooltip(for: shownDate))
                .accessibilityIdentifier("message.actionTimestamp")
            if let receipt = outgoingReceipt {
                OutgoingReceiptView(receipt: receipt)
                    .equatable()
            }
        }
    }

    private func outgoingTimestampAndReceipt(_ receipt: OutgoingMessageReceipt) -> some View {
        HStack(spacing: 4) {
            Text(shownDate, format: timestampFormat)
                .font(.caption2.monospacedDigit())
                .foregroundStyle(AppColor.secondaryText)
                .lineLimit(1)
                .fixedSize()
                .help(MessageActionTimestamp.tooltip(for: shownDate))
            OutgoingReceiptView(receipt: receipt)
                .equatable()
        }
        .padding(.bottom, 4)
        .accessibilityElement(children: .contain)
        .accessibilityIdentifier("message.outgoingReceiptRow")
    }

    private var actionButtons: some View {
        HStack(spacing: 4) {
            Button { showingReactions.toggle() } label: { Image(systemName: "face.smiling") }.accessibilityLabel("Add reaction").help("Tapback")
            Button(action: reply) { Image(systemName: "arrowshape.turn.up.left") }.accessibilityLabel("Reply to message").help("Reply")
            if message.role == .assistant && message.presentation == .text {
                CopyButton(text: SwarmhubBlock.visibleText(message.finalText), subject: "reply")
            }
        }
        .buttonStyle(MessageActionStyle())
        .popover(isPresented: $showingReactions) {
            HStack { ForEach(MessageView.tapbacks, id: \.self) { emoji in Button(emoji) { storeRef?.store.toggleReaction(emoji, on: message); showingReactions = false }.buttonStyle(.plain).padding(4).background(message.reactions.contains(emoji) ? AnyShapeStyle(TintShapeStyle().opacity(0.3)) : AnyShapeStyle(.clear), in: RoundedRectangle(cornerRadius: 6))
                .overlay { if message.reactions.contains(emoji) { RoundedRectangle(cornerRadius: 6).strokeBorder(.tint, lineWidth: 1.5) } }
                .accessibilityAddTraits(message.reactions.contains(emoji) ? .isSelected : []) } }.padding(10)
        }
    }

    private var actions: some View {
        let placement = MessageActionTimestamp.placement(mine: mine)
        return HStack(spacing: 6) {
            if placement == .leading { actionTimestamp }
            actionButtons
            if placement == .trailing { actionTimestamp }
        }
    }

    @ViewBuilder private var replyAttachments: some View {
        let local = message.role == .assistant && showsAssistantBody &&
            storeRef?.store.replyMediaIsOnThisMac(message, target: actionTarget) == true
            ? message.replyAttachmentLinks : []
        if let results = resolvedPublishedResults {
            HerdrReplyFiles(messageID: message.id, results: results, localMedia: local)
        } else if !local.isEmpty {
            StoreAware { relay in
                ChatReplyAttachmentCards(store: relay.store, attachments: local.map { ReplyAttachment($0.url, messageID: message.id) })
            }
        }
    }

    private var resolvedPublishedResults: HerdrReplyResults? {
        if let results = message.publishedResults { return results }
        guard message.role == .assistant else { return nil }
        let trimmed = message.content.trimmingCharacters(in: .whitespacesAndNewlines)
        guard trimmed == "A memory was suggested." || trimmed == "An email draft was suggested.",
              let journal = message.metadata["herdrJournal"]?.split(separator: " ").first,
              let split = journal.lastIndex(of: ":"),
              let id = Int(journal[journal.index(after: split)...]) else { return nil }
        let serverID = String(journal[..<split])
        guard !serverID.isEmpty else { return nil }
        if trimmed == "An email draft was suggested." {
            let session = message.deliveryReceipt.map {
                HerdrEmailDraft.Session(core: $0.core, address: $0.address, createdMs: $0.createdMs)
            }
            return HerdrReplyResults(serverID: serverID, items: [HerdrPublishedResult(emailJournalID: id, session: session)])
        }
        return HerdrReplyResults(serverID: serverID, items: [HerdrPublishedResult(memoryJournalID: id)])
    }

    private var showsAssistantBody: Bool {
        if message.role == .assistant {
            let trimmed = message.content.trimmingCharacters(in: .whitespacesAndNewlines)
            if trimmed == "A memory was suggested.",
               resolvedPublishedResults?.items.contains(where: { $0.kind == .memory }) == true {
                return false
            }
            if trimmed == "An email draft was suggested.",
               resolvedPublishedResults?.items.contains(where: { $0.kind == .emailDraft }) == true {
                return false
            }
        }
        return true
    }

    @ViewBuilder private var content: some View {
        if let passedOn = storeRef?.store.herdrPassedOnRow(message) {
            // A message between bots, on either side of it: one folded row in the colour of the bot whose words it is.
            PassedOnCard(row: passedOn)
        } else if message.role == .system {
            Label { literalBody } icon: { Image(systemName: message.metadata[TurnKey.tone] == "warning" ? "exclamationmark.triangle" : message.metadata[TurnWaitCopy.key] == "line" ? "clock" : "checkmark.circle") }.font(.caption).foregroundStyle(.secondary).padding(.vertical, 4)
        } else if let intro = message.metadata[HerdrIntro.Key.kind] {
            // The note that asks the main bot to introduce itself: one line says so, the note is the agent's to read.
            Label(HerdrIntro.caption(bot: botName, again: intro == HerdrIntro.again), systemImage: "hand.wave").font(.caption).foregroundStyle(.secondary).padding(.vertical, 4)
        } else if message.role == .user, message.metadata[GoalKey.attempt] != nil {
            Label { literalBody } icon: { Image(systemName: "scope") }.font(.caption).foregroundStyle(.secondary)
        } else if message.role == .user {
            if let helper = message.metadata[HelperGuidanceKey.helper] {
                Label("Guidance for " + helper, systemImage: "arrow.turn.down.right").font(.caption).foregroundStyle(.secondary)
            }
            let textSegments = allOutgoingMessages.filter { !$0.content.isEmpty }
            if !textSegments.isEmpty {
                let style = UserBubbleStyle(message)
                let bubble = style.shape
                Group {
                    if textSegments.count == 1, let single = textSegments.first {
                        MessageBubbleLayout { UserMessageText(projection: single.userText) }
                    } else {
                        VStack(alignment: .leading, spacing: 6) {
                            ForEach(textSegments) { segment in
                                MessageBubbleLayout { UserMessageText(projection: segment.userText) }
                                    .chatFindRow(segment.id,
                                                 matches: coalescedFindMatchesByID[segment.id],
                                                 current: currentFindMatch,
                                                 deferText: false)
                            }
                        }
                    }
                }
                    .font(.system(size: ReadingMetrics.typeSize)).lineSpacing(4)
                    .padding(.horizontal, 14).padding(.vertical, 10)
                    .background(userBubbleFill, in: bubble)
                    .background(AppColor.chat, in: bubble)
                    .overlay {
                        if style.outline == .failed {
                            bubble.strokeBorder(AppColor.caution, lineWidth: 1)
                        }
                    }
                    .modifier(MessageFlight(ids: [message.id] + textSegments.map(\.id)))
            }
            // Work that ended without an answer.
            if let plan = message.turnPlan { MessagePlanView(plan: plan) }
        } else if message.isClaudeError, !message.isStreaming {
            ClaudeErrorNotice(text: message.content.trimmingCharacters(in: .whitespacesAndNewlines))
            // What it did before it failed.
            ActivityRow(message: message, expanded: stepsExpanded)
            if let plan = message.turnPlan { MessagePlanView(plan: plan) }
        } else if showsAssistantBody {
            OrderedReply(message: message, actionTarget: actionTarget, stepsExpanded: stepsExpanded)
            // Below the answer: it arrives a moment later and must not move what is being read.
            if !message.isStreaming, let plan = message.turnPlan { MessagePlanView(plan: plan) }
        }
    }
    private var literalBody: some View {
        TranscriptRunView(run: .init(value: AttributedString(message.content), offset: 0), style: .caption)
    }
}

/// Why a Claude turn ended without an answer, in the workspace's masked words. They are shown as they are: an error can
/// quote a request, and nothing in it is a card or a link of the bot.
struct ClaudeErrorNotice: View {
    var title = "Claude Code error"
    let text: String

    var body: some View {
        HStack(alignment: .top, spacing: 10) {
            Image(systemName: "exclamationmark.triangle.fill").font(.system(size: 14)).foregroundStyle(AppColor.failure)
                .padding(.top, 1).accessibilityHidden(true)
            VStack(alignment: .leading, spacing: 3) {
                Text(title).font(.callout.weight(.semibold))
                Text(verbatim: text).font(.callout).foregroundStyle(AppColor.secondaryText)
                    .textSelection(.enabled).fixedSize(horizontal: false, vertical: true)
            }
            Spacer(minLength: 0)
        }
        .padding(12).frame(maxWidth: .infinity, alignment: .leading)
        .background(AppColor.failure.opacity(0.1), in: RoundedRectangle(cornerRadius: 10, style: .continuous))
        .overlay { RoundedRectangle(cornerRadius: 10, style: .continuous).strokeBorder(AppColor.failure.opacity(0.35), lineWidth: 1) }
        .accessibilityElement(children: .combine)
        .accessibilityIdentifier("message.claudeError")
    }
}

private struct MessageSteerCaption: View {
    @ObservedObject var message: ChatMessage
    let knownConversation: (any Conversation)?
    let caption: String

    var body: some View {
        StoreAware { relay in
            MessageSteerCaptionBody(store: relay.store, message: message, knownConversation: knownConversation, caption: caption)
        }
    }
}

private struct MessageSteerCaptionBody: View {
    let store: AppStore
    @ObservedObject var message: ChatMessage
    let knownConversation: (any Conversation)?
    let caption: String

    var body: some View {
        let canSendAsNext = store.canSendAsNextMessage(message, in: knownConversation)
        Label(canSendAsNext ? SteerCopy.notDelivered : caption, systemImage: "arrow.turn.down.right")
            .font(.caption2).foregroundStyle(.secondary)
    }
}

private struct MessageLiveStatusSection: View {
    @ObservedObject var message: ChatMessage
    var allOutgoingMessages: [ChatMessage] = []
    let knownConversation: (any Conversation)?
    let mine: Bool
    let answerMessage: ChatMessage?
    let showsWaitingForAnswer: Bool
    let onJump: ((UUID) -> Void)?

    var body: some View {
        StoreAware { relay in
            MessageLiveStatusSectionBody(store: relay.store, message: message,
                                         allOutgoingMessages: allOutgoingMessages.isEmpty ? [message] : allOutgoingMessages,
                                         knownConversation: knownConversation,
                                         mine: mine, answerMessage: answerMessage, showsWaitingForAnswer: showsWaitingForAnswer, onJump: onJump)
        }
    }
}

private struct MessageLiveStatusSectionBody: View {
    let store: AppStore
    @ObservedObject var message: ChatMessage
    let allOutgoingMessages: [ChatMessage]
    let knownConversation: (any Conversation)?
    let mine: Bool
    let answerMessage: ChatMessage?
    let showsWaitingForAnswer: Bool
    let onJump: ((UUID) -> Void)?

    var body: some View {
        let now = store.now()
        let liveDeliveryTarget = allOutgoingMessages.reversed().first { msg in
            HerdrMessageDelivery(msg)?.queuedTranscriptLine == nil
                && store.deliveryStatusLine(for: msg, now: now) != nil
        }
        let showsLiveDelivery = liveDeliveryTarget != nil
        let heldBurstBot = allOutgoingMessages.reversed().compactMap { store.heldBurstBot(forLastRow: $0) }.first
        let waitingClaim = heldBurstBot == nil
            ? allOutgoingMessages.reversed().compactMap { store.waitingDirectClaim(for: $0) }.first
            : nil
        let canSteerWaiting = waitingClaim.map { store.queuedSteerTarget(for: $0) != nil } ?? false
        let serverQueuedTarget: ChatMessage? = (heldBurstBot == nil && waitingClaim == nil)
            ? store.serverQueuedCancelTarget(in: allOutgoingMessages, conversation: knownConversation)
            : nil
        let retryRow = allOutgoingMessages.reversed().compactMap { store.idempotentRetryRow(for: $0, in: knownConversation) }.first
        let sendAsNextTarget = allOutgoingMessages.reversed().first { store.canSendAsNextMessage($0, in: knownConversation) }
        if showsLiveDelivery || heldBurstBot != nil || waitingClaim != nil || serverQueuedTarget != nil {
            HStack(spacing: 6) {
                if let deliveryMessage = liveDeliveryTarget {
                    TimelineView(.periodic(from: .now, by: 1)) { context in
                        Text(store.deliveryStatusLine(for: deliveryMessage, now: context.date) ?? "")
                            .font(.caption2).foregroundStyle(.secondary).monospacedDigit()
                    }
                }
                if let bot = heldBurstBot {
                    if showsLiveDelivery {
                        Text("·").font(.caption2).foregroundStyle(.tertiary)
                    }
                    Button("Send now") {
                        store.flushBurst(for: bot, settle: true)
                    }
                    .buttonStyle(.plain)
                    .font(.caption2.weight(.medium))
                    .foregroundStyle(.secondary)
                    .help("Send now without waiting")
                    .accessibilityIdentifier("message.burst.sendNow")

                    Text("·").font(.caption2).foregroundStyle(.tertiary)

                    Button("Cancel") {
                        store.cancelHeldBurst(for: bot)
                    }
                    .buttonStyle(.plain)
                    .font(.caption2.weight(.medium))
                    .foregroundStyle(.secondary)
                    .help("Cancel sending and restore to the composer")
                    .accessibilityIdentifier("message.burst.cancel")
                } else if let claim = waitingClaim {
                    if showsLiveDelivery {
                        Text("·").font(.caption2).foregroundStyle(.tertiary)
                    }
                    if canSteerWaiting {
                        Button("Send now") {
                            store.steerQueuedSend(claim)
                        }
                        .buttonStyle(.plain)
                        .font(.caption2.weight(.medium))
                        .foregroundStyle(.secondary)
                        .help("Send into the current answer")
                        .accessibilityIdentifier("message.queued.sendNow")

                        Text("·").font(.caption2).foregroundStyle(.tertiary)
                    }
                    Button("Cancel") {
                        store.cancelQueuedSend(claim)
                    }
                    .buttonStyle(.plain)
                    .font(.caption2.weight(.medium))
                    .foregroundStyle(.secondary)
                    .help("Cancel queued send")
                    .accessibilityIdentifier("message.queued.cancel")
                } else if let queued = serverQueuedTarget {
                    if showsLiveDelivery {
                        Text("·").font(.caption2).foregroundStyle(.tertiary)
                    }
                    Button("Cancel") {
                        store.cancelSubmission(queued)
                    }
                    .buttonStyle(.plain)
                    .font(.caption2.weight(.medium))
                    .foregroundStyle(.secondary)
                    .help("Cancel queued message")
                    .accessibilityIdentifier("message.queued.cancel")
                }
            }
        }
        if mine, let answer = answerMessage, let onJump {
            Button { onJump(answer.id) } label: {
                Text("Jump to answer ↓")
                    .font(.caption2)
                    .foregroundStyle(.secondary)
            }
            .buttonStyle(TranscriptLinkButtonStyle())
            .accessibilityIdentifier("message.jumpToAnswer")
        } else if showsWaitingForAnswer && !showsLiveDelivery {
            Text("Waiting for answer")
                .font(.caption2)
                .foregroundStyle(.tertiary)
                .accessibilityIdentifier("message.waitingForAnswer")
        }
        if let retry = retryRow {
            Button("Retry") { store.retry(retry) }
                .controlSize(.small)
                .accessibilityIdentifier("message.delivery.retry")
        } else if let target = sendAsNextTarget {
            Button(store.resendTitle(for: target)) { store.sendAsNextMessage(target) }
                .controlSize(.small).help("Sends this text as a normal message once the current answer ends")
        }
    }
}

/// NSTextView can accept all the offered space. Keep short messages at their text width
/// and measure longer Markdown at its actual wrapping width.
private struct MessageBubbleLayout: Layout {
    func sizeThatFits(proposal: ProposedViewSize, subviews: Subviews, cache: inout ()) -> CGSize {
        let text = subviews[0]
        let ideal = text.sizeThatFits(.unspecified)
        guard let width = proposal.width, width < ideal.width else { return ideal }
        return text.sizeThatFits(.init(width: width, height: nil))
    }

    func placeSubviews(in bounds: CGRect, proposal: ProposedViewSize, subviews: Subviews, cache: inout ()) {
        subviews[0].place(at: bounds.origin, anchor: .topLeading, proposal: .init(width: bounds.width, height: nil))
    }
}

/// Lightweight press-only button style for quote/jump controls inside transcript rows (avoids per-row `HoverResponder`).
private struct TranscriptLinkButtonStyle: ButtonStyle {
    func makeBody(configuration: Configuration) -> some View {
        configuration.label
            .opacity(configuration.isPressed ? 0.65 : 1)
    }
}

/// The small actions under a message (tapback, reply, copy): symbols in a colour that reads at 4.5:1 on the chat
/// (they were drawn in the faintest text colour), with press feedback and zero per-row `HoverResponder` overhead.
struct MessageActionStyle: ButtonStyle {
    func makeBody(configuration: Configuration) -> some View {
        configuration.label
            .font(.system(size: 12, weight: .medium))
            .foregroundStyle(configuration.isPressed ? AnyShapeStyle(.primary) : AnyShapeStyle(AppColor.mark))
            .frame(minWidth: 22).frame(height: 22)
            .background(Capsule().fill(Color.primary.opacity(configuration.isPressed ? 0.16 : 0)))
            .contentShape(Capsule())
    }
}

extension AppStore {
    /// Materialize an unmounted row only when Copy or Select All needs its text.
    /// Disclosure labels, card actions and the prompts behind them have their own UI.
    func transcriptBody(_ message: ChatMessage) -> String {
        guard message.metadata["herdrExchangeTitle"] == nil, herdrPassedOnRow(message) == nil else { return "" }
        if message.role != .system, message.metadata[HerdrIntro.Key.kind] != nil { return "" }
        switch message.role {
        case .system: return message.content
        case .user:
            if message.metadata[GoalKey.attempt] != nil { return message.content }
            return message.userText.string
        case .assistant:
            return message.replyLayout.text.string
        }
    }
}
