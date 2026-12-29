import PhotosUI
import SwarmHubCore
import SwiftUI
import UIKit

/// A bot's conversation: its newest session on the server, what the person wrote and what the bot answered, with
/// the workspace's own lines between. Question cards answer with a tap.
struct ChatView: View {
    @Environment(MobileStore.self) private var store
    @Environment(\.scenePhase) private var phase
    let bot: Bot
    let connection: UUID
    @State private var showsMission = false
    @State private var showsRulesPlaybooks = false
    @State private var showsBrowserBox = false
    @State private var showsVault = false
    @State private var showsModelPicker = false
    @State private var showsActiveHelpers = false
    @State private var showsServerStatus = false
    @State private var editing: BotEditorDraft?
    @State private var browserBoxWaiting: BrowserBoxWaitingForPerson?
    @State private var draft = ""
    @State private var lastSyncedDraft = ""
    @State private var draftSyncTask: Task<Void, Never>?
    @State private var pickedPhotos: [PhotosPickerItem] = []
    @State private var pendingPhotos: [PendingPhoto] = []
    @State private var lastSyncedAttachments: [TaskAttachment] = []
    @State private var photoLoadTask: Task<Void, Never>?
    @State private var photoProblem: String?
    @State private var initialNoticesScope: NoticesFetchScope?
    @State private var box = ComposerBox()
    @State private var voiceHold: VoiceHold?
    @State private var lastSend: ContinuousClock.Instant?

    private var voice: VoiceMessageController {
        store.voiceController(for: bot.id, in: connection)
    }

    struct PendingPhoto: Identifiable, Equatable {
        enum State: Equatable {
            case encoding
            case ready(TaskAttachment)
            case failed(String)
        }
        let id: UUID
        var state: State

        var attachment: TaskAttachment? {
            if case .ready(let item) = state { return item }
            return nil
        }

        var failureMessage: String? {
            if case .failed(let reason) = state { return reason }
            return nil
        }
    }

    private var readyAttachments: [TaskAttachment] {
        pendingPhotos.compactMap(\.attachment)
    }

    private var isEncodingPhotos: Bool {
        pendingPhotos.contains {
            if case .encoding = $0.state { return true }
            return false
        }
    }

    private var hasInvalidAttachmentBatch: Bool {
        (try? TaskAttachment.validate(readyAttachments)) == nil
    }

    private func refreshPhotoProblem() {
        do {
            try TaskAttachment.validate(readyAttachments)
        } catch {
            photoProblem = error.localizedDescription
            return
        }
        if pendingPhotos.count > TaskAttachment.maxCount {
            photoProblem = ImageAttachmentError.tooMany(TaskAttachment.maxCount).localizedDescription
            return
        }
        photoProblem = pendingPhotos.compactMap(\.failureMessage).first
    }

    private var currentBot: Bot {
        connection == store.connectionID ? (store.bots.first(where: { $0.id == bot.id }) ?? bot) : bot
    }
    private var avatar: BotListModel.Avatar {
        connection == store.connectionID ? store.avatar(of: currentBot) : BotListModel.avatar(nil, botID: bot.id)
    }
    private var chat: MobileStore.Chat { connection == store.connectionID ? store.chats[bot.id] ?? .init() : .init() }
    private var content: ChatContent { connection == store.connectionID ? store.chatContent(for: bot.id) : .loading }
    private var heldBurst: MobileStore.HeldBurst? { connection == store.connectionID ? store.heldBursts[bot.id] : nil }
    private var shouldPollLiveSteps: Bool {
        guard connection == store.connectionID else { return false }
        if chat.sending { return true }
        if store.activity(of: bot) != .idle { return true }
        if store.livePlan(of: bot.id) != nil { return true }
        return false
    }

    private var isChatSSEConnected: Bool {
        connection == store.connectionID && store.isChatSSEConnected(for: bot.id)
    }

    private var isFleetSSEConnected: Bool {
        connection == store.connectionID && store.isFleetSSEConnected
    }

    private var isBrowserBot: Bool {
        connection == store.connectionID && BotListModel.isBrowserBot(bot, holder: store.browserBot)
    }

    private var botVaultRequests: [VaultRequest] {
        connection == store.connectionID ? store.vaultRequests(for: bot) : []
    }

    private var botStaleVaultSession: MobileStore.StaleVaultSession? {
        connection == store.connectionID ? store.staleVaultSession(for: bot) : nil
    }

    private struct StatusPollKey: Equatable {
        let active: Bool
        let connection: UUID
    }

    private struct VaultPollKey: Equatable {
        let active: Bool
        let botID: String
        let connection: UUID
    }

    private struct BrowserBoxWaitPollKey: Equatable {
        let active: Bool
        let isBrowserBot: Bool
        let connection: UUID
    }

    private struct NoticesFetchScope: Equatable {
        let connection: UUID
        let session: SessionRef?
    }

    private struct ChatSSEKey: Equatable {
        let active: Bool
        let session: SessionRef?
        let connection: UUID
    }

    private struct ChatPollKey: Equatable {
        let lastCompletedWrite: String?
        let sseConnected: Bool
        let front: Int
    }

    /// The current messages come in as a new view, which opens at the bottom.
    private struct TranscriptKey: Hashable {
        let session: SessionRef?
        let loading: Bool
    }

    private struct NoticesPollKey: Equatable {
        let loaded: Bool
        let connection: UUID
        let session: SessionRef?
        let fleetSSEConnected: Bool
    }

    private struct IdentityPollKey: Equatable {
        let botID: String
        let sseConnected: Bool
    }

    private struct LiveStepsPollKey: Equatable {
        let session: SessionRef?
        let active: Bool
        let sseConnected: Bool
    }

    private struct BackfillKey: Equatable {
        let botID: String
        let session: SessionRef?
        let loaded: Bool
    }

    private func syncDraftToStore(immediately: Bool) {
        draftSyncTask?.cancel()
        draftSyncTask = nil
        let attachments = readyAttachments
        guard connection == store.connectionID, (draft != lastSyncedDraft || attachments != lastSyncedAttachments) else { return }
        lastSyncedDraft = draft
        lastSyncedAttachments = attachments
        store.setDraft(draft, attachments: attachments, for: bot, in: connection, immediately: immediately)
    }

    private func syncAttachmentsToStore(immediately: Bool = false) {
        let attachments = readyAttachments
        guard connection == store.connectionID, attachments != lastSyncedAttachments else { return }
        lastSyncedAttachments = attachments
        store.setDraftAttachments(attachments, for: bot, in: connection, immediately: immediately)
    }

    private func loadPickedPhotos(_ items: [PhotosPickerItem]) {
        guard !items.isEmpty else { return }
        let slotsLeft = max(0, TaskAttachment.maxCount - pendingPhotos.count)
        let batch = Array(items.prefix(slotsLeft))
        if items.count > slotsLeft {
            photoProblem = ImageAttachmentError.tooMany(TaskAttachment.maxCount).localizedDescription
        } else {
            photoProblem = nil
        }
        guard !batch.isEmpty else { return }

        let placeholders = batch.map { item in
            (id: UUID(), item: item)
        }
        pendingPhotos.append(contentsOf: placeholders.map { PendingPhoto(id: $0.id, state: .encoding) })

        let previousTask = photoLoadTask
        photoLoadTask = Task {
            await previousTask?.value
            for (index, entry) in placeholders.enumerated() {
                if Task.isCancelled { break }
                let fallbackName = "photo-\(index + 1).jpg"
                do {
                    guard let data = try await entry.item.loadTransferable(type: Data.self) else {
                        throw ImageAttachmentError.unreadable(fallbackName)
                    }
                    let encoded = try await Task.detached(priority: .userInitiated) {
                        try ImageAttachmentEncoder.encode(data, name: fallbackName)
                    }.value
                    if Task.isCancelled { break }
                    if let pos = pendingPhotos.firstIndex(where: { $0.id == entry.id }) {
                        let candidate = readyAttachments + [encoded]
                        do {
                            try TaskAttachment.validate(candidate)
                            pendingPhotos[pos].state = .ready(encoded)
                            syncAttachmentsToStore()
                        } catch {
                            pendingPhotos[pos].state = .failed(error.localizedDescription)
                            photoProblem = error.localizedDescription
                        }
                    }
                } catch {
                    if let pos = pendingPhotos.firstIndex(where: { $0.id == entry.id }) {
                        let message = error.localizedDescription
                        pendingPhotos[pos].state = .failed(message)
                        photoProblem = message
                    }
                }
            }
        }
    }

    private func removePendingPhoto(_ id: UUID) {
        pendingPhotos.removeAll { $0.id == id }
        refreshPhotoProblem()
        syncAttachmentsToStore()
    }

    var body: some View {
        let content = self.content
        let shown = content == .loading ? chat.outgoingOnly() : chat
        VStack(spacing: 0) {
            Group {
                if chat.lines.isEmpty && chat.before == nil && heldBurst == nil {
                    if let problem = chat.problem {
                        ContentUnavailableView {
                            Label("Couldn’t load messages", systemImage: "exclamationmark.triangle")
                        } description: { Text(problem) } actions: {
                            Button("Try again") { Task { await store.loadChat(bot, in: connection) } }
                        }
                    } else if chat.loaded, content != .loading {
                        EmptyDestination(title: "No messages yet", symbol: "bubble.left", description: "Write to \(bot.name). Its agent starts on the server if it is not running.")
                    } else {
                        ChatLoadingView()
                    }
                } else if content == .loading, shown.lines.isEmpty, heldBurst == nil {
                    ChatLoadingView()
                } else {
                    // While the messages load, what the person sent and is still waiting stays in view.
                    if content == .loading { ChatLoadingView() }
                    ChatTranscriptView(chat: shown,
                                       connection: connection,
                                       draftIsEmpty: draft.isEmpty && pendingPhotos.isEmpty,
                                       heldBurst: heldBurst,
                                       tint: ChatBubbleTint(avatar: avatar),
                                       readSignal: store.outgoingReadSignal(for: bot, in: connection),
                                       loadOlder: { Task { await store.loadOlder(bot, in: connection) } },
                                       answer: { option, choices, lineID in
                                           store.submitChoice(option, to: choices, on: lineID, from: bot, in: connection) != nil
                                       },
                                       restore: { restoredText, restoredAttachments in
                                           draftSyncTask?.cancel()
                                           draftSyncTask = nil
                                           photoLoadTask?.cancel()
                                           photoLoadTask = nil
                                           draft = restoredText
                                           lastSyncedDraft = restoredText
                                           pendingPhotos = restoredAttachments.map { PendingPhoto(id: $0.id, state: .ready($0)) }
                                           lastSyncedAttachments = restoredAttachments
                                           photoProblem = nil
                                           store.setDraft(restoredText, attachments: restoredAttachments, for: bot, in: connection, immediately: false)
                                       },
                                       allowAnotherSend: { store.allowAnotherSend($0, for: bot, in: connection) },
                                       dismissSendFailure: { store.dismissSendFailure($0, for: bot, in: connection) },
                                       cancelQueued: { itemID in
                                           guard connection == store.connectionID,
                                                 let item = store.chats[bot.id]?.outbox.first(where: { $0.id == itemID }) else { return }
                                           Task { await store.cancelQueuedMessage(item, for: bot, in: connection) }
                                       },
                                       sendHeldNow: { store.flushHeldBurst(for: bot.id) },
                                       cancelHeld: {
                                           guard let cancelled = store.cancelHeldBurstWithAttachments(for: bot.id) else { return }
                                           draftSyncTask?.cancel()
                                           draftSyncTask = nil
                                           let combined = draft.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
                                               ? cancelled.text
                                               : (cancelled.text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty ? draft : cancelled.text + "\n" + draft)
                                           let restoredPhotos = cancelled.attachments.map { PendingPhoto(id: $0.id, state: .ready($0)) }
                                           pendingPhotos = restoredPhotos + pendingPhotos
                                           let combinedAttachments = readyAttachments
                                           draft = combined
                                           lastSyncedDraft = combined
                                           lastSyncedAttachments = combinedAttachments
                                           refreshPhotoProblem()
                                           store.setDraft(combined, attachments: combinedAttachments, for: bot, in: connection, immediately: false)
                                       })
                        .id(TranscriptKey(session: chat.session, loading: content == .loading))
                }
            }
            .frame(maxWidth: .infinity, maxHeight: .infinity)
            if content == .saved { SavedMessagesNotice() }
            if connection == store.connectionID, let plan = store.livePlan(of: bot.id) {
                LiveChecklistView(plan: plan)
            }
            if let nextVaultRequest = botVaultRequests.first {
                VStack(alignment: .leading, spacing: 6) {
                    if botVaultRequests.count > 1 {
                        Text("\(botVaultRequests.count) Vault requests waiting")
                            .font(.caption.weight(.semibold))
                            .foregroundStyle(.secondary)
                            .padding(.horizontal, 4)
                    }
                    VaultRequestCardView(request: nextVaultRequest, connection: connection, showBotName: false)
                        .id(nextVaultRequest.id)
                }
                .padding(.horizontal, 12)
                .padding(.vertical, 8)
                .background(.bar)
                .overlay(alignment: .top) { Divider() }
                .accessibilityIdentifier("chat.vaultRequestCard")
            }
            if connection == store.connectionID {
                ChatBotStand(bot: currentBot, chat: chat)
                // First to get its height: with the keyboard open the messages give way to it.
                BotMentionList(box: box, draft: draft).layoutPriority(1)
            }
            composer
        }
        .onAppear {
            store.chatDidAppear(bot.id)
            store.reconcileSessionIfNeeded(for: bot, in: connection)
            draft = chat.draft
            lastSyncedDraft = chat.draft
            pendingPhotos = chat.draftAttachments.map { PendingPhoto(id: $0.id, state: .ready($0)) }
            lastSyncedAttachments = chat.draftAttachments
            refreshPhotoProblem()
        }
        .onDisappear {
            initialNoticesScope = nil
            store.chatDidDisappear(bot.id)
            voice.handleViewDisappear()
            photoLoadTask?.cancel()
            syncDraftToStore(immediately: false)
            store.flushHeldBurst(for: bot.id)
        }
        .onChange(of: pickedPhotos) { _, next in
            guard !next.isEmpty else { return }
            pickedPhotos = []
            loadPickedPhotos(next)
        }
        .onChange(of: phase) { _, next in
            if next == .background {
                voice.handleAppDidBackground()
            }
            if next != .active {
                syncDraftToStore(immediately: true)
                store.flushHeldBurst(for: bot.id)
            }
        }
        .onChange(of: draft) { _, next in
            if connection == store.connectionID {
                let hasDraft = !next.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty || !pendingPhotos.isEmpty
                store.noteComposerTyping(for: bot.id, hasDraft: hasDraft)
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
            if readyAttachments == lastSyncedAttachments && chat.draftAttachments != readyAttachments {
                let inFlight = pendingPhotos.filter { $0.attachment == nil }
                pendingPhotos = chat.draftAttachments.map { PendingPhoto(id: $0.id, state: .ready($0)) } + inFlight
                lastSyncedAttachments = chat.draftAttachments
                refreshPhotoProblem()
            }
        }
        .safeAreaInset(edge: .top) {
            VStack(spacing: 0) {
                if connection == store.connectionID, let mission = store.missions[bot.id], mission.state != "stopped" {
                    Button { showsMission = true } label: { MissionStrip(mission: mission) }
                        .buttonStyle(.plain)
                }
                if let stale = botStaleVaultSession {
                    Button { showsVault = true } label: {
                        HStack(spacing: 8) {
                            Image(systemName: "lock.trianglebadge.exclamationmark")
                                .font(.subheadline.weight(.semibold))
                                .foregroundStyle(.orange)
                            VStack(alignment: .leading, spacing: 1) {
                                Text("Vault session expired")
                                    .font(.caption.weight(.semibold))
                                    .foregroundStyle(.primary)
                                Text(stale.isBusy
                                     ? "Wait for the bot to finish, then recover in Vault."
                                     : "Open Vault to recover this bot's session.")
                                    .font(.caption2)
                                    .foregroundStyle(.secondary)
                                    .lineLimit(1)
                            }
                            Spacer(minLength: 6)
                            Text("Vault")
                                .font(.caption.weight(.semibold))
                                .foregroundStyle(.orange)
                            Image(systemName: "chevron.right")
                                .font(.caption2.weight(.semibold))
                                .foregroundStyle(.secondary)
                        }
                        .padding(.horizontal, 14)
                        .padding(.vertical, 8)
                        .background(.bar)
                        .overlay(alignment: .bottom) { Divider() }
                    }
                    .buttonStyle(.plain)
                    .accessibilityIdentifier("chat.vaultStaleBanner")
                }
                if connection == store.connectionID {
                    let activeHelpers = store.activeHelpers(for: bot, in: connection)
                    if !activeHelpers.isEmpty {
                        ChatActiveHelpersBanner(helpers: activeHelpers) {
                            showsActiveHelpers = true
                        }
                    }
                }
                if isBrowserBot, let wait = browserBoxWaiting {
                    Button { showsBrowserBox = true } label: {
                        HStack(spacing: 8) {
                            Image(systemName: "globe")
                                .font(.subheadline.weight(.semibold))
                                .foregroundStyle(.orange)
                            VStack(alignment: .leading, spacing: 1) {
                                Text("Browser waiting for you")
                                    .font(.caption.weight(.semibold))
                                    .foregroundStyle(.primary)
                                if let reason = wait.reason, !reason.isEmpty {
                                    Text(reason)
                                        .font(.caption2)
                                        .foregroundStyle(.secondary)
                                        .lineLimit(1)
                                }
                            }
                            Spacer(minLength: 6)
                            Text("Open")
                                .font(.caption.weight(.semibold))
                                .foregroundStyle(.orange)
                            Image(systemName: "chevron.right")
                                .font(.caption2.weight(.semibold))
                                .foregroundStyle(.secondary)
                        }
                        .padding(.horizontal, 14)
                        .padding(.vertical, 8)
                        .background(.bar)
                        .overlay(alignment: .bottom) { Divider() }
                    }
                    .buttonStyle(.plain)
                    .accessibilityIdentifier("chat.browserWaitingBanner")
                }
            }
        }
        .navigationTitle(currentBot.name)
        .navigationBarTitleDisplayMode(.inline)
        .toolbar {
            ToolbarItem(placement: .principal) {
                ChatHeaderButton(bot: currentBot, avatar: avatar, edit: editBot)
            }
            ToolbarItemGroup(placement: .primaryAction) {
                if isBrowserBot {
                    Button { showsBrowserBox = true } label: { Image(systemName: "globe") }
                        .accessibilityLabel("Browser Box")
                        .accessibilityIdentifier("chat.browserBox")
                }
                Menu {
                    Button(L10n.tr("Edit name or avatar"), systemImage: "pencil", action: editBot)
                        .accessibilityIdentifier("chat.more.edit")
                    Button(L10n.tr("Model"), systemImage: "cpu") { showsModelPicker = true }
                        .accessibilityIdentifier("chat.more.model")
                    Button(L10n.tr("Mission"), systemImage: "flag") { showsMission = true }
                        .accessibilityIdentifier("chat.more.mission")
                    Button(L10n.tr("Rules & Playbooks"), systemImage: "pin") { showsRulesPlaybooks = true }
                        .accessibilityIdentifier("chat.more.rules")
                } label: {
                    Image(systemName: "ellipsis.circle")
                }
                .accessibilityLabel(L10n.tr("More"))
                .accessibilityIdentifier("chat.more")
            }
        }
        .sheet(item: $editing) { MobileBotEditorSheet(draft: $0, connection: connection) }
        .sheet(isPresented: $showsMission) { MissionView(bot: currentBot, connection: connection) }
        .sheet(isPresented: $showsRulesPlaybooks) { BotRulesPlaybooksSheet(bot: currentBot, connection: connection) }
        .sheet(isPresented: $showsVault) { MobileVaultSheet(connection: connection) }
        .sheet(isPresented: $showsModelPicker) { MobileModelPickerSheet(bot: currentBot, connection: connection) }
        .sheet(isPresented: $showsServerStatus) { ChatServerStatusSheet(bot: currentBot, connection: connection) }
        .task(id: StatusPollKey(active: phase == .active, connection: connection)) {
            // The chat's own stream carries only this bot's helpers; the counts beside the model are of the whole server.
            guard phase == .active, connection == store.connectionID else { return }
            while !Task.isCancelled {
                await store.refreshPresenceAndHelpers(in: connection, withHelpers: true)
                try? await Task.sleep(for: ServerStatus.chatRefresh)
            }
        }
        .sheet(isPresented: $showsActiveHelpers) { MobileActiveHelpersSheet(bot: currentBot, connection: connection) }
        .task(id: VaultPollKey(active: phase == .active, botID: bot.id, connection: connection)) {
            guard phase == .active, connection == store.connectionID else { return }
            while !Task.isCancelled {
                await store.refreshVaultRequests(in: connection)
                try? await Task.sleep(for: .seconds(5))
            }
        }
        .fullScreenCover(isPresented: $showsBrowserBox) {
            if let api = store.api, connection == store.connectionID {
                MobileBrowserBoxView(bot: bot, api: api, initialWaitingForPerson: browserBoxWaiting)
            }
        }
        .workspaceFileLinkHandler(bot: bot, connection: connection)
        .task(id: BrowserBoxWaitPollKey(active: phase == .active, isBrowserBot: isBrowserBot, connection: connection)) {
            guard phase == .active, isBrowserBot, let api = store.api, connection == store.connectionID else {
                browserBoxWaiting = nil
                return
            }
            while !Task.isCancelled {
                if let server = try? await api.browserBoxServerStatus(),
                   server.bot == nil || server.bot?.lowercased() == bot.id.lowercased() {
                    browserBoxWaiting = server.waitingForPerson
                } else {
                    browserBoxWaiting = nil
                }
                try? await Task.sleep(for: .seconds(15))
            }
        }
        .task(id: ChatSSEKey(active: phase == .active, session: chat.session, connection: connection)) {
            guard phase == .active, let session = chat.session else { return }
            await store.runChatSSE(for: bot, session: session, in: connection)
        }
        .task(id: NoticesPollKey(loaded: chat.loaded, connection: connection, session: chat.session, fleetSSEConnected: isFleetSSEConnected)) {
            guard chat.loaded else { return }
            let scope = NoticesFetchScope(connection: connection, session: chat.session)
            let sseLive = isFleetSSEConnected
            if initialNoticesScope != scope || !sseLive {
                await store.loadNotices(bot, in: connection)
                guard !Task.isCancelled else { return }
                initialNoticesScope = scope
            }
            // Bot notices and cards arrive over Fleet SSE (/api/bots/events); keep a 30s safety-net
            // while Fleet SSE is live and revert to 4s polling whenever it drops.
            while !Task.isCancelled {
                try? await Task.sleep(for: .seconds(sseLive ? 30 : 4))
                guard !Task.isCancelled else { break }
                await store.loadNotices(bot, in: connection)
            }
        }
        .task(id: BackfillKey(botID: bot.id, session: chat.session, loaded: chat.loaded)) {
            guard chat.loaded, chat.session != nil, chat.before != nil,
                  chat.lines.count < MobileStore.initialVisibleMessageTarget else { return }
            await store.backfillInitialHistory(bot, in: connection)
        }
        .task(id: chat.readTarget) {
            if let target = chat.readTarget { await store.acknowledgeWhileOpen(bot, through: target, in: connection) }
        }
        .task(id: IdentityPollKey(botID: bot.id, sseConnected: isChatSSEConnected)) {
            // Reconcile immediately at T=0s against liveSession / bot.latestSession, then poll identity lightly
            // without hitting /api/profiles once a session is known (demoted to 30s safety-net while SSE is live).
            store.reconcileSessionIfNeeded(for: bot, in: connection)
            let interval = isChatSSEConnected ? 30 : 12
            while !Task.isCancelled {
                try? await Task.sleep(for: .seconds(interval))
                guard !Task.isCancelled else { break }
                let sessionUnknown = store.chats[bot.id]?.session == nil
                await store.refreshChatIdentity(bot, in: connection, allowProfilesFallback: sessionUnknown)
            }
        }
        .task(id: store.front) {
            // Without the bot directory the app cannot know that this session is still the bot's: ask until it answers.
            while !store.knowsSessions {
                try? await Task.sleep(for: .seconds(1))
                guard !Task.isCancelled, connection == store.connectionID else { return }
                if !store.knowsSessions { await store.refresh(in: connection, lightweight: true) }
            }
        }
        .task(id: ChatPollKey(lastCompletedWrite: chat.lastCompletedWrite, sseConnected: isChatSSEConnected, front: store.front)) {
            // While chat SSE is connected, demote HTTP history polling to a 30s safety-net reconciliation;
            // automatically revert to 2-4s polling whenever SSE drops.
            if isChatSSEConnected && chat.loaded && store.hasCurrentHistory(bot.id) {
                while !Task.isCancelled {
                    try? await Task.sleep(for: .seconds(30))
                    guard !Task.isCancelled else { break }
                    await store.loadChat(bot, in: connection)
                }
                return
            }
            while !Task.isCancelled {
                await store.loadChat(bot, in: connection)
                // A refused or failed read is tried again soon while the person waits for the messages.
                try? await Task.sleep(for: .seconds(!store.hasCurrentHistory(bot.id) ? 1 : chat.sending ? 2 : 4))
            }
        }
        .task(id: LiveStepsPollKey(session: chat.session, active: shouldPollLiveSteps, sseConnected: isChatSSEConnected)) {
            guard shouldPollLiveSteps else { return }
            if isChatSSEConnected {
                while !Task.isCancelled {
                    try? await Task.sleep(for: .seconds(30))
                    guard !Task.isCancelled else { break }
                    await store.refreshLiveSteps(for: bot, in: connection)
                }
                return
            }
            while !Task.isCancelled {
                await store.refreshLiveSteps(for: bot, in: connection)
                try? await Task.sleep(for: .seconds(3))
            }
        }
    }

    private func editBot() {
        guard connection == store.connectionID else { return }
        editing = BotEditorDraft(editing: currentBot, avatar: avatar)
    }

    private func sendDraft() {
        // What stands in the box is what goes out, also while a dictation or a correction is still open.
        if let settled = box.settle(), settled != draft { draft = settled }
        let text = draft
        let attachments = readyAttachments
        syncDraftToStore(immediately: false)
        store.submit(text, attachments: attachments, to: bot, in: connection)
        lastSend = .now
        let clearedText = connection == store.connectionID && store.chats[bot.id]?.draft.isEmpty == true
        let clearedFiles = connection == store.connectionID && store.chats[bot.id]?.draftAttachments.isEmpty == true
        if clearedText && !text.isEmpty {
            box.clear(sent: text)
            draft = ""
            lastSyncedDraft = ""
        }
        if clearedFiles && !pendingPhotos.isEmpty {
            pendingPhotos = []
            lastSyncedAttachments = []
            photoProblem = nil
        }
    }

    private func startVoiceRecording(held: Bool) {
        // The microphone takes the place of Send as the box empties: the second tap of a double tap is not for it.
        if !held, let lastSend, lastSend.duration(to: .now) < .milliseconds(700) { return }
        box.endComposition()
        store.stopOtherActiveVoiceRecordings(except: bot.id)
        Task {
            await voice.startRecording(transcriber: voiceTranscriber, onTranscript: makeVoiceTranscriptHandler())
        }
    }

    private var voiceTranscriber: WorkspaceVoiceTranscriber {
        WorkspaceVoiceTranscriber { [store, connection] in
            connection == store.connectionID ? store.api : nil
        }
    }

    /// Captures store + originating bot + connection so a transcription that finishes after
    /// leaving this chat still submits to the chat where it started and never touches typed drafts/photos.
    private func makeVoiceTranscriptHandler() -> @MainActor (String) -> Bool {
        let targetStore = store
        let targetBot = bot
        let targetConnection = connection
        return { transcript in
            targetStore.submitVoiceTranscript(transcript, to: targetBot, in: targetConnection)
        }
    }

    private var composer: some View {
        VStack(spacing: 6) {
            if connection == store.connectionID, let problem = store.journalProblem {
                Label(problem, systemImage: "exclamationmark.triangle").font(.footnote).foregroundStyle(.orange)
                Button("Retry saving") { store.retryChatStorage(in: connection) }.font(.footnote)
            }
            if let problem = chat.problem, !chat.lines.isEmpty, content != .loading {
                Label(problem, systemImage: "exclamationmark.triangle").font(.footnote).foregroundStyle(.orange)
                    .frame(maxWidth: .infinity, alignment: .leading)
            }
            if let photoProblem {
                Label(photoProblem, systemImage: "exclamationmark.triangle")
                    .font(.footnote)
                    .foregroundStyle(.red)
                    .frame(maxWidth: .infinity, alignment: .leading)
            }
            if case .readyToSend(_, let duration, let notice) = voice.phase {
                HStack(spacing: 8) {
                    VStack(alignment: .leading, spacing: 2) {
                        Label(notice, systemImage: "waveform")
                            .font(.footnote)
                            .foregroundStyle(.primary)
                        if duration > 0 {
                            Text(VoiceMessageController.formattedElapsed(duration))
                                .font(.caption2.monospacedDigit())
                                .foregroundStyle(.secondary)
                        }
                    }
                    .frame(maxWidth: .infinity, alignment: .leading)
                    Button(L10n.tr("Send")) {
                        voice.sendPendingRecording(
                            transcriber: voiceTranscriber,
                            onTranscript: makeVoiceTranscriptHandler()
                        )
                    }
                    .font(.footnote.weight(.semibold))
                    .buttonStyle(.borderedProminent)
                    .controlSize(.small)
                    .accessibilityIdentifier("chat.voiceSendPending")
                    Button {
                        voice.discardRetainedRecording()
                    } label: {
                        Image(systemName: "xmark.circle.fill")
                            .foregroundStyle(.secondary)
                    }
                    .buttonStyle(.plain)
                    .accessibilityLabel(L10n.tr("Discard voice recording"))
                    .accessibilityIdentifier("chat.voiceDiscardPending")
                }
                .padding(.horizontal, 10)
                .padding(.vertical, 6)
                .background(.quaternary.opacity(0.6), in: RoundedRectangle(cornerRadius: 12))
                .accessibilityElement(children: .contain)
                .accessibilityIdentifier("chat.voicePending")
            }
            if case .failed(let audioURL, _, let voiceError) = voice.phase {
                HStack(spacing: 8) {
                    Label(voiceError, systemImage: "exclamationmark.triangle")
                        .font(.footnote)
                        .foregroundStyle(.red)
                        .frame(maxWidth: .infinity, alignment: .leading)
                    if audioURL != nil {
                        Button(L10n.tr("Retry")) {
                            voice.retryTranscription(
                                transcriber: voiceTranscriber,
                                onTranscript: makeVoiceTranscriptHandler()
                            )
                        }
                        .font(.footnote.weight(.semibold))
                        .buttonStyle(.bordered)
                        .controlSize(.small)
                        .accessibilityIdentifier("chat.voiceRetry")
                    }
                    Button {
                        voice.discardFailedRecording()
                    } label: {
                        Image(systemName: "xmark.circle.fill")
                            .foregroundStyle(.secondary)
                    }
                    .buttonStyle(.plain)
                    .accessibilityLabel(L10n.tr("Discard voice recording"))
                    .accessibilityIdentifier("chat.voiceDiscard")
                }
                .accessibilityElement(children: .contain)
                .accessibilityIdentifier("chat.voiceError")
            }
            if !pendingPhotos.isEmpty {
                attachmentPreviewStrip
            }
            if connection == store.connectionID {
                HStack(spacing: 8) {
                    ChatModelPillButton(
                        label: MobileModelChoice.pillLabel(bot: currentBot, workspace: store.workspace)
                    ) {
                        showsModelPicker = true
                    }
                    ChatServerStatusButton(bot: currentBot) { showsServerStatus = true }
                }
                .frame(maxWidth: .infinity, alignment: .leading)
            }
            if voice.phase.isTranscribing {
                HStack(spacing: 10) {
                    ProgressView()
                        .controlSize(.small)
                    Text(L10n.tr("Transcribing…"))
                        .font(.subheadline)
                        .foregroundStyle(.secondary)
                        .accessibilityIdentifier("chat.voiceTranscribing")
                    Spacer(minLength: 0)
                    Button(L10n.tr("Cancel")) {
                        voice.cancelRecording()
                    }
                    .font(.footnote.weight(.medium))
                    .foregroundStyle(.secondary)
                    .accessibilityIdentifier("chat.voiceCancelTranscribing")
                }
                .padding(.horizontal, 12)
                .padding(.vertical, 6)
                .background(.quaternary.opacity(0.6), in: RoundedRectangle(cornerRadius: 12))
            }
            messageRow
        }
        .padding(.horizontal, 12).padding(.vertical, 8)
        .background(.bar)
    }

    /// The box with its round button. The button beside an empty box is the microphone, and it stays the same view while
    /// it records, so a finger that holds it is not lost.
    private var messageRow: some View {
        HStack(alignment: .bottom, spacing: 8) {
            let working = store.isBotWorking(bot, in: connection)
            let hasDraft = !draft.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty || !pendingPhotos.isEmpty
            let recording = voice.phase.isRecording
            let slotsLeft = max(0, TaskAttachment.maxCount - pendingPhotos.count)
            ZStack(alignment: .bottom) {
                HStack(alignment: .bottom, spacing: 8) {
                    PhotosPicker(
                        selection: $pickedPhotos,
                        maxSelectionCount: max(1, slotsLeft),
                        matching: .images,
                        photoLibrary: .shared()
                    ) {
                        Image(systemName: "photo.badge.plus")
                            .font(.system(size: 22))
                            .foregroundStyle(slotsLeft == 0 ? .tertiary : .secondary)
                            .frame(width: 32, height: 34)
                    }
                    .disabled(slotsLeft == 0)
                    .accessibilityLabel("Attach photos")
                    .accessibilityIdentifier("chat.attachPhotos")
                    ComposerTextBox(placeholder: String(localized: "Message \(bot.name)"), text: $draft, identifier: "chat.input", box: box)
                        .background(.quaternary.opacity(0.6), in: RoundedRectangle(cornerRadius: 18))
                }
                // Hidden, not removed: the keyboard stays open for the next message.
                .opacity(recording ? 0 : 1)
                .allowsHitTesting(!recording)
                .accessibilityHidden(recording)
                if case .recording(let elapsed, let level) = voice.phase {
                    recordingRow(elapsed: elapsed, level: level)
                }
            }
            if working && !recording {
                Button {
                    Task { await store.stop(bot, in: connection) }
                } label: {
                    Image(systemName: "stop.circle.fill").font(.system(size: 30))
                }
                .disabled(store.isStopping(bot))
                .accessibilityLabel("Stop").accessibilityIdentifier("chat.stop")
            }
            if recording || !hasDraft {
                VoiceRecordButton(
                    isRecording: recording,
                    isEnabled: connection == store.connectionID && store.api != nil && voice.phase.canStartNewRecording,
                    hold: $voiceHold,
                    start: startVoiceRecording,
                    send: { voice.sendRecording(transcriber: voiceTranscriber, onTranscript: makeVoiceTranscriptHandler()) },
                    cancel: { voice.cancelRecording() }
                )
            } else {
                Button(action: sendDraft) {
                    Image(systemName: chat.sending ? "ellipsis.circle.fill" : "arrow.up.circle.fill").font(.system(size: 30))
                }
                .disabled(isEncodingPhotos || hasInvalidAttachmentBatch || !chat.canSend(draft, attachments: readyAttachments))
                .accessibilityLabel("Send").accessibilityIdentifier("chat.send")
            }
        }
    }

    private func recordingRow(elapsed: TimeInterval, level: Float) -> some View {
        HStack(spacing: 10) {
            Button {
                voice.cancelRecording()
            } label: {
                Image(systemName: "trash")
                    .font(.system(size: 18, weight: .medium))
                    .foregroundStyle(.red)
                    .frame(width: 34, height: 34)
            }
            .accessibilityLabel(L10n.tr("Cancel recording"))
            .accessibilityIdentifier("chat.voiceCancel")

            HStack(spacing: 8) {
                Circle()
                    .fill(Color.red)
                    .frame(width: 8, height: 8)
                Text(VoiceMessageController.formattedElapsed(elapsed))
                    .font(.subheadline.monospacedDigit().weight(.medium))
                    .accessibilityIdentifier("chat.voiceElapsed")
                if let voiceHold {
                    Text(voiceHold == .cancel ? L10n.tr("Release to cancel") : L10n.tr("Slide left to cancel"))
                        .font(.footnote)
                        .foregroundStyle(.secondary)
                        .lineLimit(1)
                        .minimumScaleFactor(0.7)
                        .frame(maxWidth: .infinity)
                } else {
                    GeometryReader { proxy in
                        let fraction = CGFloat(max(0.08, min(1.0, level)))
                        Capsule()
                            .fill(Color.red.opacity(0.22))
                            .overlay(alignment: .leading) {
                                Capsule()
                                    .fill(Color.red)
                                    .frame(width: max(6, proxy.size.width * fraction))
                            }
                    }
                    .frame(height: 6)
                }
            }
            .padding(.horizontal, 12)
            .padding(.vertical, 9)
            .background(.quaternary.opacity(0.6), in: RoundedRectangle(cornerRadius: 18))
        }
    }

    private var attachmentPreviewStrip: some View {
        ScrollView(.horizontal, showsIndicators: false) {
            HStack(spacing: 8) {
                ForEach(pendingPhotos) { item in
                    ZStack(alignment: .topTrailing) {
                        Group {
                            switch item.state {
                            case .encoding:
                                RoundedRectangle(cornerRadius: 10)
                                    .fill(.quaternary)
                                    .overlay { ProgressView().controlSize(.small) }
                            case .ready(let attachment):
                                if let image = UIImage(data: attachment.data) {
                                    Image(uiImage: image)
                                        .resizable()
                                        .scaledToFill()
                                } else {
                                    RoundedRectangle(cornerRadius: 10)
                                        .fill(.quaternary)
                                        .overlay { Image(systemName: "photo").foregroundStyle(.secondary) }
                                }
                            case .failed:
                                RoundedRectangle(cornerRadius: 10)
                                    .fill(Color.red.opacity(0.15))
                                    .overlay { Image(systemName: "exclamationmark.triangle.fill").foregroundStyle(.red) }
                            }
                        }
                        .frame(width: 56, height: 56)
                        .clipShape(RoundedRectangle(cornerRadius: 10))
                        .overlay(
                            RoundedRectangle(cornerRadius: 10)
                                .strokeBorder(.separator.opacity(0.5), lineWidth: 0.5)
                        )

                        Button {
                            removePendingPhoto(item.id)
                        } label: {
                            Image(systemName: "xmark.circle.fill")
                                .font(.system(size: 18))
                                .symbolRenderingMode(.palette)
                                .foregroundStyle(.white, .black.opacity(0.7))
                        }
                        .offset(x: 5, y: -5)
                        .accessibilityLabel("Remove photo")
                    }
                    .padding(.top, 5)
                    .padding(.trailing, 5)
                }
            }
        }
        .accessibilityIdentifier("chat.attachmentStrip")
    }
}

/// Subtle held-burst bubble(s) shown at the bottom of the transcript during the post-send grace window.
struct HeldBurstView: View, Equatable {
    let burst: MobileStore.HeldBurst
    let canSendNow: Bool
    let sendNow: (() -> Void)?
    let canCancel: Bool
    let cancel: (() -> Void)?
    let tint: ChatBubbleTint

    init(burst: MobileStore.HeldBurst, tint: ChatBubbleTint = .neutral, sendNow: (() -> Void)? = nil, cancel: (() -> Void)? = nil) {
        self.burst = burst
        self.tint = tint
        self.canSendNow = sendNow != nil
        self.sendNow = sendNow
        self.canCancel = cancel != nil
        self.cancel = cancel
    }

    nonisolated static func == (lhs: HeldBurstView, rhs: HeldBurstView) -> Bool {
        lhs.burst == rhs.burst
            && lhs.tint == rhs.tint
            && lhs.canSendNow == rhs.canSendNow
            && lhs.canCancel == rhs.canCancel
    }

    private var statusText: String {
        burst.isComposingFollowUp ? "Waiting while you type…" : "Sending in a moment…"
    }

    var body: some View {
        VStack(alignment: .trailing, spacing: 4) {
            if !burst.attachments.isEmpty {
                AttachmentThumbnailGrid(attachments: burst.attachments, opacity: 0.65, tint: tint)
            }
            if !burst.lines.isEmpty {
                VStack(alignment: .leading, spacing: 6) {
                    ForEach(Array(burst.lines.enumerated()), id: \.offset) { _, text in
                        Text(text)
                            .textSelection(.enabled)
                    }
                }
                .padding(.horizontal, 12)
                .padding(.vertical, 8)
                .background(tint.fill.opacity(0.68), in: RoundedRectangle(cornerRadius: 16))
                .foregroundStyle(.primary)
            }
            HStack(spacing: 10) {
                OutgoingReceiptTicksView(status: .pending).equatable()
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
                        .font(.caption.weight(.medium))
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

struct AttachmentThumbnailGrid: View, Equatable {
    let attachments: [TaskAttachment]
    var opacity: Double = 1.0
    var tint: ChatBubbleTint = .neutral

    var body: some View {
        HStack(spacing: 6) {
            ForEach(attachments) { attachment in
                if let image = UIImage(data: attachment.data) {
                    Image(uiImage: image)
                        .resizable()
                        .scaledToFill()
                        .frame(width: 72, height: 72)
                        .clipShape(RoundedRectangle(cornerRadius: 12))
                        .opacity(opacity)
                } else {
                    Label(attachment.name, systemImage: "photo")
                        .font(.caption)
                        .padding(.horizontal, 10)
                        .padding(.vertical, 6)
                        .background(tint.fill, in: RoundedRectangle(cornerRadius: 12))
                        .foregroundStyle(.primary)
                        .opacity(opacity)
                }
            }
        }
    }
}

struct LineView: View, Equatable {
    let line: ChatLine
    /// The line's time ("14:05"), shown small under it.
    let time: String
    let restoreText: String?
    let restoreAttachments: [TaskAttachment]
    let canRestore: Bool
    let restore: ((String, [TaskAttachment]) -> Void)?
    let reviewed: Bool
    let canReview: Bool
    let review: (() -> Void)?
    let canDismissFailure: Bool
    let dismissFailure: ((String) -> Void)?
    let cancelQueuedID: String?
    let cancelQueued: ((String) -> Void)?
    let isHighlighted: Bool
    let isAwaitingAnswer: Bool
    let choiceState: MobileStore.Chat.ChoiceState
    let canJump: Bool
    let onJump: ((Int) -> Void)?
    let exchangeSender: BotExchangePartyLook?
    let exchangeReceiver: BotExchangePartyLook?
    let exchangeOpen: Bool
    let toggleExchange: (() -> Void)?
    let emailDraftSession: SessionRef?
    let emailDraftConnection: UUID?
    let coalescedTexts: [String]
    let receiptStatus: OutgoingReceiptStatus?
    /// The person's own words lie on a wash of the bot's colour.
    let tint: ChatBubbleTint
    @State private var showsReview = false
    @State private var localExchangeOpen = false
    let choose: (String, ChatLine.Choices) -> Bool

    init(line: ChatLine, time: String = "", restoreText: String? = nil, restoreAttachments: [TaskAttachment] = [],
         restore: ((String, [TaskAttachment]) -> Void)? = nil,
         reviewed: Bool = false, review: (() -> Void)? = nil, dismissFailure: ((String) -> Void)? = nil,
         cancelQueuedID: String? = nil, cancelQueued: ((String) -> Void)? = nil,
         isHighlighted: Bool = false, isAwaitingAnswer: Bool = false,
         choiceState: MobileStore.Chat.ChoiceState = .open(),
         onJump: ((Int) -> Void)? = nil,
         exchangeSender: BotExchangePartyLook? = nil, exchangeReceiver: BotExchangePartyLook? = nil,
         exchangeOpen: Bool = false, toggleExchange: (() -> Void)? = nil,
         emailDraftSession: SessionRef? = nil, emailDraftConnection: UUID? = nil,
         coalescedTexts: [String] = [], receiptStatus: OutgoingReceiptStatus? = nil,
         tint: ChatBubbleTint = .neutral,
         choose: @escaping (String, ChatLine.Choices) -> Bool) {
        self.line = line
        self.time = time
        self.restoreText = restoreText
        self.restoreAttachments = restoreAttachments
        self.canRestore = restore != nil
        self.restore = restore
        self.reviewed = reviewed
        self.canReview = review != nil
        self.review = review
        self.canDismissFailure = dismissFailure != nil
        self.dismissFailure = dismissFailure
        self.cancelQueuedID = cancelQueued != nil ? cancelQueuedID : nil
        self.cancelQueued = cancelQueued
        self.isHighlighted = isHighlighted
        self.isAwaitingAnswer = isAwaitingAnswer
        self.choiceState = choiceState
        self.canJump = onJump != nil
        self.onJump = onJump
        self.exchangeSender = exchangeSender
        self.exchangeReceiver = exchangeReceiver
        self.exchangeOpen = exchangeOpen
        self.toggleExchange = toggleExchange
        self.emailDraftSession = emailDraftSession
        self.emailDraftConnection = emailDraftConnection
        self.coalescedTexts = coalescedTexts
        self.receiptStatus = receiptStatus
        self.tint = tint
        self.choose = choose
    }

    nonisolated static func == (lhs: LineView, rhs: LineView) -> Bool {
        lhs.line == rhs.line
            && lhs.time == rhs.time
            && lhs.restoreText == rhs.restoreText
            && lhs.restoreAttachments == rhs.restoreAttachments
            && lhs.canRestore == rhs.canRestore
            && lhs.reviewed == rhs.reviewed
            && lhs.canReview == rhs.canReview
            && lhs.canDismissFailure == rhs.canDismissFailure
            && lhs.cancelQueuedID == rhs.cancelQueuedID
            && lhs.isHighlighted == rhs.isHighlighted
            && lhs.isAwaitingAnswer == rhs.isAwaitingAnswer
            && lhs.choiceState == rhs.choiceState
            && lhs.canJump == rhs.canJump
            && lhs.exchangeSender == rhs.exchangeSender
            && lhs.exchangeReceiver == rhs.exchangeReceiver
            && lhs.exchangeOpen == rhs.exchangeOpen
            && lhs.emailDraftSession == rhs.emailDraftSession
            && lhs.emailDraftConnection == rhs.emailDraftConnection
            && lhs.coalescedTexts == rhs.coalescedTexts
            && lhs.receiptStatus == rhs.receiptStatus
            && lhs.tint == rhs.tint
    }

    static func isVisuallyPending(line: ChatLine, receiptStatus: OutgoingReceiptStatus?) -> Bool {
        if let receiptStatus {
            return receiptStatus == .pending
        }
        return line.pending
    }

    static func attachmentThumbnailOpacity(line: ChatLine, receiptStatus: OutgoingReceiptStatus?) -> Double {
        isVisuallyPending(line: line, receiptStatus: receiptStatus) ? 0.72 : 1.0
    }

    static func attachmentChipOpacity(line: ChatLine, receiptStatus: OutgoingReceiptStatus?) -> Double {
        isVisuallyPending(line: line, receiptStatus: receiptStatus) ? 0.55 : 0.78
    }

    static func visibleAttachmentNames(for line: ChatLine) -> [String] {
        guard !line.attachmentNames.isEmpty else { return [] }
        guard !line.attachments.isEmpty else { return line.attachmentNames }
        var covered = Set<String>()
        for attachment in line.attachments {
            covered.insert(attachment.name.lowercased())
            covered.insert(attachment.uploadName.lowercased())
        }
        return line.attachmentNames.filter { !covered.contains($0.lowercased()) }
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
                if let exchange = line.exchange {
                    let isOpen = toggleExchange != nil ? exchangeOpen : localExchangeOpen
                    BotExchangeCardView(
                        info: exchange,
                        time: time,
                        sender: exchangeSender,
                        receiver: exchangeReceiver,
                        isOpen: isOpen,
                        toggle: {
                            if let toggleExchange {
                                toggleExchange()
                            } else {
                                localExchangeOpen.toggle()
                            }
                        }
                    )
                    .equatable()
                } else {
                    Text(time.isEmpty ? line.text : "\(line.text) · \(time)").font(.caption).foregroundStyle(.secondary)
                        .frame(maxWidth: .infinity).multilineTextAlignment(.center).padding(.vertical, 2)
                }
            case .person:
                let bubbleOpacity: Double = {
                    if let receiptStatus {
                        return receiptStatus == .pending ? 0.68 : 1
                    }
                    return line.pending ? 0.55 : 1
                }()
                let thumbnailOpacity = Self.attachmentThumbnailOpacity(line: line, receiptStatus: receiptStatus)
                let chipOpacity = Self.attachmentChipOpacity(line: line, receiptStatus: receiptStatus)
                let visibleAttachmentNames = Self.visibleAttachmentNames(for: line)
                VStack(alignment: .trailing, spacing: 3) {
                    if let answering = line.answering {
                        Text("In reply to “\(answering)”").font(.caption2).foregroundStyle(.secondary).lineLimit(2)
                    }
                    if !line.attachments.isEmpty {
                        AttachmentThumbnailGrid(attachments: line.attachments, opacity: thumbnailOpacity, tint: tint)
                    }
                    if !visibleAttachmentNames.isEmpty {
                        HStack(spacing: 6) {
                            ForEach(Array(visibleAttachmentNames.enumerated()), id: \.offset) { _, name in
                                Label(name, systemImage: "photo")
                                    .font(.caption)
                                    .padding(.horizontal, 10).padding(.vertical, 6)
                                    .background(tint.fill.opacity(chipOpacity), in: RoundedRectangle(cornerRadius: 12))
                                    .foregroundStyle(.primary)
                            }
                        }
                    }
                    if coalescedTexts.count > 1 {
                        VStack(alignment: .leading, spacing: 6) {
                            ForEach(Array(coalescedTexts.enumerated()), id: \.offset) { _, segment in
                                Text(segment).textSelection(.enabled)
                            }
                        }
                        .padding(.horizontal, 12).padding(.vertical, 8)
                        .background(tint.fill.opacity(bubbleOpacity), in: RoundedRectangle(cornerRadius: 16))
                        .foregroundStyle(.primary)
                    } else if !line.text.isEmpty {
                        Text(line.text).textSelection(.enabled)
                            .padding(.horizontal, 12).padding(.vertical, 8)
                            .background(tint.fill.opacity(bubbleOpacity), in: RoundedRectangle(cornerRadius: 16))
                            .foregroundStyle(.primary)
                    }
                    // Work that ended without an answer.
                    if let plan = line.plan { MessagePlanView(plan: plan) }
                    if let delivery = line.delivery, delivery.isFailure || delivery.isUncertain {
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
                            Button("Edit message") { restore(restoreText ?? line.text, restoreAttachments) }.font(.footnote)
                        }
                        if let dismissFailure {
                            Button("Dismiss failure badge") { dismissFailure(line.displayID) }.font(.footnote)
                        }
                    }
                    if let answerID = line.answerID, let onJump {
                        Button { onJump(answerID) } label: {
                            Text("Jump to answer ↓")
                                .font(.caption2)
                                .foregroundStyle(.secondary)
                        }
                        .buttonStyle(.plain)
                        .accessibilityIdentifier("line.jumpToAnswer")
                    }
                    if !time.isEmpty || receiptStatus != nil || (cancelQueuedID != nil && cancelQueued != nil) {
                        HStack(spacing: 6) {
                            if let cancelQueuedID, let cancelQueued {
                                Button("Cancel") { cancelQueued(cancelQueuedID) }
                                    .font(.caption.weight(.medium))
                                    .buttonStyle(.plain)
                                    .foregroundStyle(.secondary)
                                    .accessibilityIdentifier("line.cancelQueued")
                            }
                            if !time.isEmpty { stamp }
                            if let receiptStatus {
                                OutgoingReceiptTicksView(status: receiptStatus).equatable()
                            }
                        }
                    }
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
                    if line.isClaudeError {
                        ClaudeErrorNotice(text: line.text)
                    } else if !line.text.isEmpty {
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
                                    ChannelDraftCardView(draft: draft, connection: emailDraftConnection)
                                case .table(let table):
                                    MarkdownTableView(table: table)
                                }
                            }
                        }
                        .textSelection(.enabled)
                        .padding(.horizontal, 12).padding(.vertical, 8)
                        .background(.quaternary.opacity(0.55), in: RoundedRectangle(cornerRadius: 16))
                    }
                    // Below the answer: it arrives a moment later and must not move what is being read.
                    if let plan = line.plan { MessagePlanView(plan: plan) }
                    if let emailDraftState = line.emailDraftState, let messageID = line.messageID {
                        EmailDraftCardView(
                            session: emailDraftSession,
                            messageID: Int64(messageID),
                            initialState: emailDraftState,
                            connection: emailDraftConnection
                        )
                    }
                    if let choices = line.choices {
                        ChoiceCardView(choices: choices, state: choiceState) { option in
                            choose(option, choices)
                        }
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

/// Why a Claude turn ended without an answer, in the server's masked words.
struct ClaudeErrorNotice: View {
    let text: String

    var body: some View {
        HStack(alignment: .top, spacing: 8) {
            Image(systemName: "exclamationmark.triangle.fill").foregroundStyle(.red).accessibilityHidden(true)
            VStack(alignment: .leading, spacing: 3) {
                Text(L10n.tr("Claude Code error")).font(.subheadline.weight(.semibold))
                Text(verbatim: text).font(.subheadline).foregroundStyle(.secondary).textSelection(.enabled)
            }
        }
        .padding(.horizontal, 12).padding(.vertical, 10)
        .background(.red.opacity(0.1), in: RoundedRectangle(cornerRadius: 16))
        .overlay { RoundedRectangle(cornerRadius: 16).strokeBorder(.red.opacity(0.35), lineWidth: 1) }
        .accessibilityElement(children: .combine)
        .accessibilityIdentifier("line.claudeError")
    }
}

/// Interactive single- or multi-choice card that locks synchronously on first tap and closes once answered.
struct ChoiceCardView: View {
    let choices: ChatLine.Choices
    let state: MobileStore.Chat.ChoiceState
    let onSelect: (String) -> Bool

    @State private var localSubmittingOption: String?
    @State private var selectedOptions: Set<String> = []

    private var effectiveState: MobileStore.Chat.ChoiceState {
        if state.isInteractive, let pending = localSubmittingOption {
            return .submitting(option: pending)
        }
        return state
    }

    private func submit(_ option: String) {
        guard effectiveState.isInteractive else { return }
        localSubmittingOption = option
        if !onSelect(option) {
            localSubmittingOption = nil
        }
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            if !choices.prompt.isEmpty {
                Text(choices.prompt)
                    .font(.subheadline.weight(.semibold))
            }
            switch effectiveState {
            case .open(let error):
                if choices.isMultiple {
                    ForEach(choices.options, id: \.self) { option in
                        let checked = selectedOptions.contains(option)
                        Button {
                            if checked { selectedOptions.remove(option) } else { selectedOptions.insert(option) }
                        } label: {
                            HStack(alignment: .firstTextBaseline, spacing: 8) {
                                Image(systemName: checked ? "checkmark.square.fill" : "square")
                                    .foregroundStyle(checked ? Color.accentColor : .secondary)
                                Text(option)
                                    .multilineTextAlignment(.leading)
                                    .frame(maxWidth: .infinity, alignment: .leading)
                            }
                        }
                        .buttonStyle(.bordered)
                        .tint(checked ? .accentColor : .secondary)
                    }
                    Button("Send") {
                        let ordered = choices.options.filter { selectedOptions.contains($0) }
                        let reply = ordered.joined(separator: ", ")
                        guard !reply.isEmpty else { return }
                        submit(reply)
                    }
                    .buttonStyle(.borderedProminent)
                    .disabled(selectedOptions.isEmpty)
                    .accessibilityIdentifier("choice.multiSend")
                } else {
                    ForEach(choices.options, id: \.self) { option in
                        let isRecommended = choices.recommended == option
                        Button {
                            submit(option)
                        } label: {
                            HStack(alignment: .firstTextBaseline, spacing: 6) {
                                Text(option)
                                    .multilineTextAlignment(.leading)
                                    .frame(maxWidth: .infinity, alignment: .leading)
                                if isRecommended {
                                    Image(systemName: "star.fill")
                                        .font(.caption2)
                                        .foregroundStyle(.secondary)
                                        .accessibilityHidden(true)
                                }
                            }
                        }
                        .buttonStyle(.bordered)
                        .accessibilityLabel(isRecommended ? "\(option), recommended" : option)
                    }
                }
                if let error, !error.isEmpty {
                    Label(error, systemImage: "exclamationmark.triangle.fill")
                        .font(.caption)
                        .foregroundStyle(.red)
                        .accessibilityIdentifier("choice.error")
                }
            case .submitting(let option):
                HStack(alignment: .firstTextBaseline, spacing: 8) {
                    ProgressView().controlSize(.small)
                    VStack(alignment: .leading, spacing: 2) {
                        Text("Sending…")
                            .font(.caption.weight(.medium))
                            .foregroundStyle(.secondary)
                        Text(option)
                            .font(.subheadline)
                            .foregroundStyle(.primary)
                    }
                }
                .frame(maxWidth: .infinity, alignment: .leading)
                .accessibilityIdentifier("choice.submitting")
            case .answered(let option):
                VStack(alignment: .leading, spacing: 3) {
                    Label("Answered", systemImage: "checkmark.circle.fill")
                        .font(.caption.weight(.medium))
                        .foregroundStyle(.secondary)
                    Text(option)
                        .font(.subheadline)
                        .foregroundStyle(.primary)
                }
                .frame(maxWidth: .infinity, alignment: .leading)
                .accessibilityIdentifier("choice.answered")
            case .unconfirmed(let option, let reason):
                VStack(alignment: .leading, spacing: 3) {
                    Label(option, systemImage: "exclamationmark.circle")
                        .font(.subheadline)
                        .foregroundStyle(.orange)
                    Text(reason)
                        .font(.caption)
                        .foregroundStyle(.secondary)
                }
                .frame(maxWidth: .infinity, alignment: .leading)
                .accessibilityIdentifier("choice.unconfirmed")
            case .closed(let reason):
                Label(reason, systemImage: "clock.badge.xmark")
                    .font(.caption)
                    .foregroundStyle(.secondary)
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .accessibilityIdentifier("choice.closed")
            }
        }
        .padding(12)
        .background(.quaternary.opacity(0.35), in: RoundedRectangle(cornerRadius: 14))
        .onChange(of: state) { _, _ in
            localSubmittingOption = nil
        }
    }
}
