import SwiftUI

/// A bot's conversation: its newest session on the server, what the person wrote and what the bot answered, with
/// the workspace's own lines between. Question cards answer with a tap.
struct ChatView: View {
    @Environment(MobileStore.self) private var store
    @Environment(\.scenePhase) private var phase
    let bot: Bot
    let connection: UUID
    @State private var showsMission = false
    @State private var draft = ""
    @State private var lastSyncedDraft = ""
    @State private var draftSyncTask: Task<Void, Never>?
    @FocusState private var typing: Bool

    private var chat: MobileStore.Chat { connection == store.connectionID ? store.chats[bot.id] ?? .init() : .init() }
    private var heldBurst: MobileStore.HeldBurst? { connection == store.connectionID ? store.heldBursts[bot.id] : nil }
    private var shouldPollLiveSteps: Bool {
        guard connection == store.connectionID else { return false }
        if chat.sending { return true }
        if store.activity(of: bot) != .idle { return true }
        if let steps = store.liveSteps[bot.id], !steps.isEmpty { return true }
        return false
    }

    private struct LiveStepsPollKey: Equatable {
        let session: SessionRef?
        let active: Bool
    }

    private func syncDraftToStore(immediately: Bool) {
        draftSyncTask?.cancel()
        draftSyncTask = nil
        guard connection == store.connectionID, draft != lastSyncedDraft else { return }
        lastSyncedDraft = draft
        store.setDraft(draft, for: bot, in: connection, immediately: immediately)
    }

    var body: some View {
        VStack(spacing: 0) {
            Group {
                if chat.lines.isEmpty && chat.before == nil && heldBurst == nil {
                    if let problem = chat.problem {
                        ContentUnavailableView {
                            Label("Couldn’t load messages", systemImage: "exclamationmark.triangle")
                        } description: { Text(problem) } actions: {
                            Button("Try again") { Task { await store.loadChat(bot, in: connection) } }
                        }
                    } else if chat.loaded {
                        EmptyDestination(title: "No messages yet", symbol: "bubble.left", description: "Write to \(bot.name). Its agent starts on the server if it is not running.")
                    } else {
                        ProgressView("Loading messages")
                    }
                } else {
                    ChatTranscriptView(chat: chat,
                                       draftIsEmpty: draft.isEmpty,
                                       heldBurst: heldBurst,
                                       loadOlder: { Task { await store.loadOlder(bot, in: connection) } },
                                       answer: { option, choices in Task { await store.answer(option, to: choices, from: bot, in: connection) } },
                                       restore: { restored in
                                           draftSyncTask?.cancel()
                                           draftSyncTask = nil
                                           draft = restored
                                           lastSyncedDraft = restored
                                           store.setDraft(restored, for: bot, in: connection, immediately: false)
                                       },
                                       allowAnotherSend: { store.allowAnotherSend($0, for: bot, in: connection) },
                                       dismissSendFailure: { store.dismissSendFailure($0, for: bot, in: connection) },
                                       sendHeldNow: { store.flushHeldBurst(for: bot.id) },
                                       cancelHeld: {
                                           guard let cancelled = store.cancelHeldBurst(for: bot.id) else { return }
                                           draftSyncTask?.cancel()
                                           draftSyncTask = nil
                                           let combined = draft.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
                                               ? cancelled
                                               : cancelled + "\n" + draft
                                           draft = combined
                                           lastSyncedDraft = combined
                                           store.setDraft(combined, for: bot, in: connection, immediately: false)
                                       })
                        .id(chat.session)
                }
            }
            .frame(maxWidth: .infinity, maxHeight: .infinity)
            if connection == store.connectionID, let steps = store.liveSteps[bot.id], !steps.isEmpty {
                LiveChecklistView(steps: steps)
            }
            composer
        }
        .onAppear {
            draft = chat.draft
            lastSyncedDraft = chat.draft
        }
        .onDisappear {
            syncDraftToStore(immediately: false)
            store.flushHeldBurst(for: bot.id)
        }
        .onChange(of: phase) { _, next in
            if next != .active {
                syncDraftToStore(immediately: true)
                store.flushHeldBurst(for: bot.id)
            }
        }
        .onChange(of: draft) { _, next in
            if connection == store.connectionID {
                store.noteComposerTyping(for: bot.id, hasDraft: !next.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
            }
            guard next != lastSyncedDraft else { return }
            draftSyncTask?.cancel()
            draftSyncTask = Task {
                try? await Task.sleep(for: .milliseconds(300))
                guard !Task.isCancelled else { return }
                if draft == next {
                    syncDraftToStore(immediately: false)
                }
            }
        }
        .onChange(of: chat.draftRevision) { _, _ in
            if draft == lastSyncedDraft && chat.draft != draft {
                draft = chat.draft
                lastSyncedDraft = chat.draft
            }
        }
        .safeAreaInset(edge: .top) {
            if connection == store.connectionID, let mission = store.missions[bot.id], mission.state != "stopped" {
                Button { showsMission = true } label: { MissionStrip(mission: mission) }
                    .buttonStyle(.plain)
            }
        }
        .navigationTitle(bot.name)
        .navigationBarTitleDisplayMode(.inline)
        .toolbar {
            ToolbarItem(placement: .primaryAction) {
                Button { showsMission = true } label: { Image(systemName: "flag") }
                    .accessibilityLabel("Mission")
            }
        }
        .sheet(isPresented: $showsMission) { MissionView(bot: bot, connection: connection) }
        .task(id: chat.loaded) {
            guard chat.loaded else { return }
            while !Task.isCancelled {
                await store.loadNotices(bot, in: connection)
                try? await Task.sleep(for: .seconds(4))
            }
        }
        .task(id: chat.readTarget) {
            if let target = chat.readTarget { await store.acknowledgeWhileOpen(bot, through: target, in: connection) }
        }
        .task(id: bot.id) {
            while !Task.isCancelled {
                await store.refreshChatIdentity(bot, in: connection)
                try? await Task.sleep(for: .seconds(4))
            }
        }
        .task(id: chat.lastCompletedWrite) {
            // The open chat follows its session while it is on screen.
            while !Task.isCancelled {
                await store.loadChat(bot, in: connection)
                try? await Task.sleep(for: .seconds(chat.sending ? 2 : 4))
            }
        }
        .task(id: LiveStepsPollKey(session: chat.session, active: shouldPollLiveSteps)) {
            guard shouldPollLiveSteps else { return }
            while !Task.isCancelled {
                await store.refreshLiveSteps(for: bot, in: connection)
                try? await Task.sleep(for: .seconds(3))
            }
        }
    }

    private var composer: some View {
        VStack(spacing: 6) {
            if connection == store.connectionID, let problem = store.journalProblem {
                Label(problem, systemImage: "exclamationmark.triangle").font(.footnote).foregroundStyle(.orange)
                Button("Retry saving") { store.retryChatStorage(in: connection) }.font(.footnote)
            }
            if let problem = chat.problem, !chat.lines.isEmpty {
                Label(problem, systemImage: "exclamationmark.triangle").font(.footnote).foregroundStyle(.orange)
                    .frame(maxWidth: .infinity, alignment: .leading)
            }
            HStack(alignment: .bottom, spacing: 8) {
                let working = store.isBotWorking(bot, in: connection)
                let hasDraft = !draft.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
                let stopping = store.isStopping(bot)
                TextField("Message \(bot.name)", text: $draft, axis: .vertical)
                    .lineLimit(1...6).focused($typing)
                    .padding(.horizontal, 12).padding(.vertical, 8)
                    .background(.quaternary.opacity(0.6), in: RoundedRectangle(cornerRadius: 18))
                    .accessibilityIdentifier("chat.input")
                if working && !hasDraft {
                    Button {
                        Task { await store.stop(bot, in: connection) }
                    } label: {
                        Image(systemName: "stop.circle.fill").font(.system(size: 30))
                    }
                    .disabled(stopping)
                    .accessibilityLabel("Stop").accessibilityIdentifier("chat.stop")
                } else {
                    if working {
                        Button {
                            Task { await store.stop(bot, in: connection) }
                        } label: {
                            Image(systemName: "stop.circle.fill").font(.system(size: 30))
                        }
                        .disabled(stopping)
                        .accessibilityLabel("Stop").accessibilityIdentifier("chat.stop")
                    }
                    Button {
                        let text = draft
                        syncDraftToStore(immediately: false)
                        store.submit(text, to: bot, in: connection)
                        if connection == store.connectionID, store.chats[bot.id]?.draft.isEmpty == true, !draft.isEmpty {
                            draft = ""
                            lastSyncedDraft = ""
                        }
                    } label: {
                        Image(systemName: chat.sending ? "ellipsis.circle.fill" : "arrow.up.circle.fill").font(.system(size: 30))
                    }
                    .disabled(!chat.canSend(draft))
                    .accessibilityLabel("Send").accessibilityIdentifier("chat.send")
                }
            }
        }
        .padding(.horizontal, 12).padding(.vertical, 8)
        .background(.bar)
    }
}

/// Subtle held-burst bubble(s) shown at the bottom of the transcript during the post-send grace window.
struct HeldBurstView: View, Equatable {
    let burst: MobileStore.HeldBurst
    let canSendNow: Bool
    let sendNow: (() -> Void)?
    let canCancel: Bool
    let cancel: (() -> Void)?

    init(burst: MobileStore.HeldBurst, sendNow: (() -> Void)? = nil, cancel: (() -> Void)? = nil) {
        self.burst = burst
        self.canSendNow = sendNow != nil
        self.sendNow = sendNow
        self.canCancel = cancel != nil
        self.cancel = cancel
    }

    nonisolated static func == (lhs: HeldBurstView, rhs: HeldBurstView) -> Bool {
        lhs.burst == rhs.burst
            && lhs.canSendNow == rhs.canSendNow
            && lhs.canCancel == rhs.canCancel
    }

    private var statusText: String {
        burst.isComposingFollowUp ? "Waiting while you type…" : "Sending in a moment…"
    }

    var body: some View {
        VStack(alignment: .trailing, spacing: 4) {
            ForEach(Array(burst.lines.enumerated()), id: \.offset) { _, text in
                Text(text)
                    .textSelection(.enabled)
                    .padding(.horizontal, 12)
                    .padding(.vertical, 8)
                    .background(Color.accentColor.opacity(0.45), in: RoundedRectangle(cornerRadius: 16))
                    .foregroundStyle(.white)
            }
            HStack(spacing: 10) {
                Text(statusText)
                    .font(.caption)
                    .foregroundStyle(.secondary)
                    .accessibilityIdentifier("chat.heldStatus")
                if let sendNow {
                    Button("Send now", action: sendNow)
                        .font(.caption.weight(.medium))
                        .buttonStyle(.plain)
                        .foregroundStyle(Color.accentColor)
                        .accessibilityIdentifier("chat.heldSendNow")
                }
                if let cancel {
                    Button("Cancel", action: cancel)
                        .font(.caption)
                        .buttonStyle(.plain)
                        .foregroundStyle(.secondary)
                        .accessibilityIdentifier("chat.heldCancel")
                }
            }
            .padding(.top, 2)
        }
        .frame(maxWidth: .infinity, alignment: .trailing)
        .padding(.leading, 40)
    }
}

/// "Today", "Yesterday" or the date, where a chat's lines move to another day.
struct DayLine: View, Equatable {
    let title: String
    var body: some View {
        Text(title).font(.caption.weight(.semibold)).foregroundStyle(.secondary)
            .padding(.horizontal, 10).padding(.vertical, 3)
            .background(.quaternary.opacity(0.5), in: Capsule())
            .frame(maxWidth: .infinity).padding(.vertical, 4)
            .accessibilityAddTraits(.isHeader)
    }
}

struct LineView: View, Equatable {
    let line: ChatLine
    /// The line's time ("14:05"), shown small under it.
    let time: String
    let restoreText: String?
    let canRestore: Bool
    let restore: ((String) -> Void)?
    let reviewed: Bool
    let canReview: Bool
    let review: (() -> Void)?
    let canDismissFailure: Bool
    let dismissFailure: ((String) -> Void)?
    let isHighlighted: Bool
    let isAwaitingAnswer: Bool
    let canJump: Bool
    let onJump: ((Int) -> Void)?
    @State private var showsReview = false
    let choose: (String, ChatLine.Choices) -> Void

    init(line: ChatLine, time: String = "", restoreText: String? = nil, restore: ((String) -> Void)? = nil,
         reviewed: Bool = false, review: (() -> Void)? = nil, dismissFailure: ((String) -> Void)? = nil,
         isHighlighted: Bool = false, isAwaitingAnswer: Bool = false, onJump: ((Int) -> Void)? = nil,
         choose: @escaping (String, ChatLine.Choices) -> Void) {
        self.line = line
        self.time = time
        self.restoreText = restoreText
        self.canRestore = restore != nil
        self.restore = restore
        self.reviewed = reviewed
        self.canReview = review != nil
        self.review = review
        self.canDismissFailure = dismissFailure != nil
        self.dismissFailure = dismissFailure
        self.isHighlighted = isHighlighted
        self.isAwaitingAnswer = isAwaitingAnswer
        self.canJump = onJump != nil
        self.onJump = onJump
        self.choose = choose
    }

    nonisolated static func == (lhs: LineView, rhs: LineView) -> Bool {
        lhs.line == rhs.line
            && lhs.time == rhs.time
            && lhs.restoreText == rhs.restoreText
            && lhs.canRestore == rhs.canRestore
            && lhs.reviewed == rhs.reviewed
            && lhs.canReview == rhs.canReview
            && lhs.canDismissFailure == rhs.canDismissFailure
            && lhs.isHighlighted == rhs.isHighlighted
            && lhs.isAwaitingAnswer == rhs.isAwaitingAnswer
            && lhs.canJump == rhs.canJump
    }

    private var stamp: some View {
        Text(time).font(.caption2).foregroundStyle(.tertiary).monospacedDigit()
    }

    private func replyToHeader(quote: String) -> some View {
        HStack(spacing: 6) {
            Rectangle()
                .fill(Color.accentColor)
                .frame(width: 2, height: 24)
            Text(quote)
                .font(.caption)
                .foregroundStyle(.secondary)
                .lineLimit(2)
                .multilineTextAlignment(.leading)
        }
        .padding(.horizontal, 4)
        .padding(.vertical, 2)
        .contentShape(Rectangle())
    }

    var body: some View {
        Group {
            switch line.role {
            case .system:
                Text(time.isEmpty ? line.text : "\(line.text) · \(time)").font(.caption).foregroundStyle(.secondary)
                    .frame(maxWidth: .infinity).multilineTextAlignment(.center).padding(.vertical, 2)
            case .person:
                VStack(alignment: .trailing, spacing: 3) {
                    if let answering = line.answering {
                        Text("In reply to “\(answering)”").font(.caption2).foregroundStyle(.secondary).lineLimit(2)
                    }
                    Text(line.text).textSelection(.enabled)
                        .padding(.horizontal, 12).padding(.vertical, 8)
                        .background(Color.accentColor.opacity(line.pending ? 0.45 : 0.9), in: RoundedRectangle(cornerRadius: 16))
                        .foregroundStyle(.white)
                    if let delivery = line.delivery {
                        if delivery.isConfirmedFailure {
                            Label(delivery.label, systemImage: "exclamationmark.circle.fill")
                                .font(.caption).foregroundStyle(.red)
                        } else {
                            Text(delivery.label).font(.caption).foregroundStyle(.secondary)
                        }
                        if let review {
                            Button("Review delivery") { showsReview = true }
                                .font(.footnote)
                                .confirmationDialog("This message may already have arrived. Allow sending it again?", isPresented: $showsReview) {
                                    Button("Allow another send", action: review)
                                    Button("Cancel", role: .cancel) {}
                                }
                        }
                        if let restore, reviewed || delivery.isFailure {
                            Button("Edit message") { restore(restoreText ?? line.text) }.font(.footnote)
                        }
                        if let dismissFailure {
                            Button("Dismiss failure badge") { dismissFailure(line.displayID) }.font(.footnote)
                        }
                    }
                    if let answerID = line.answerID {
                        if let onJump {
                            Button { onJump(answerID) } label: {
                                Text("Jump to answer ↓")
                                    .font(.caption2)
                                    .foregroundStyle(.secondary)
                            }
                            .buttonStyle(.plain)
                            .accessibilityIdentifier("line.jumpToAnswer")
                        }
                    } else if isAwaitingAnswer && !line.pending && line.delivery == nil {
                        Text("Waiting for answer")
                            .font(.caption2)
                            .foregroundStyle(.tertiary)
                            .accessibilityIdentifier("line.waitingForAnswer")
                    }
                    if !time.isEmpty { stamp }
                }
                .frame(maxWidth: .infinity, alignment: .trailing).padding(.leading, 40)
            case .bot:
                VStack(alignment: .leading, spacing: 8) {
                    if let replyToID = line.replyToID {
                        let excerpt = line.replyToExcerpt?.trimmingCharacters(in: .whitespacesAndNewlines)
                        let quoteText = (excerpt?.isEmpty == false ? excerpt : nil) ?? "Earlier message"
                        if let onJump {
                            Button { onJump(replyToID) } label: { replyToHeader(quote: quoteText) }
                                .buttonStyle(.plain)
                                .accessibilityLabel("Jump to quoted message: \(quoteText)")
                                .accessibilityIdentifier("line.replyToHeader")
                        } else {
                            replyToHeader(quote: quoteText)
                        }
                    }
                    if !line.text.isEmpty {
                        let blocks = TranscriptRenderCache.shared.renderedBlocks(lineID: line.id, text: line.text)
                        VStack(alignment: .leading, spacing: 6) {
                            ForEach(Array(blocks.enumerated()), id: \.offset) { _, block in
                                switch block {
                                case .heading(let text): Text(text).font(.headline)
                                case .item(let text): HStack(alignment: .firstTextBaseline, spacing: 6) { Text("•"); Text(text) }
                                case .text(let text): Text(text)
                                case .code(let text):
                                    Text(text).font(.system(.footnote, design: .monospaced))
                                        .padding(8).frame(maxWidth: .infinity, alignment: .leading)
                                        .background(.black.opacity(0.25), in: RoundedRectangle(cornerRadius: 8))
                                case .draft(let draft):
                                    ChannelDraftCardView(draft: draft)
                                }
                            }
                        }
                        .textSelection(.enabled)
                        .padding(.horizontal, 12).padding(.vertical, 8)
                        .background(.quaternary.opacity(0.55), in: RoundedRectangle(cornerRadius: 16))
                    }
                    if let choices = line.choices {
                        VStack(alignment: .leading, spacing: 6) {
                            if !choices.prompt.isEmpty { Text(choices.prompt).font(.subheadline.weight(.semibold)) }
                            ForEach(choices.options, id: \.self) { option in
                                Button(option) { choose(option, choices) }
                                    .buttonStyle(.bordered).frame(maxWidth: .infinity, alignment: .leading)
                            }
                        }
                        .padding(12).background(.quaternary.opacity(0.35), in: RoundedRectangle(cornerRadius: 14))
                    }
                    if !time.isEmpty { stamp.padding(.leading, 4) }
                }
                .frame(maxWidth: .infinity, alignment: .leading).padding(.trailing, 30)
            }
        }
        .background {
            if isHighlighted {
                RoundedRectangle(cornerRadius: 12)
                    .fill(Color.accentColor.opacity(0.14))
                    .padding(.horizontal, -6)
                    .padding(.vertical, -4)
                    .transition(.opacity)
            }
        }
    }
}
