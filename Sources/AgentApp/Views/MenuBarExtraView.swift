import AppKit
import SwiftUI

/// Renders the SwarmHub three-bot mark as a crisp monochrome macOS menu bar template image.
enum MenuBarIcon {
    static let pointSize = NSSize(width: 18, height: 18)

    @MainActor private static var cached: [Bool: NSImage] = [:]

    @MainActor static func templateImage(hasAttention: Bool = false) -> NSImage {
        if let existing = cached[hasAttention] { return existing }
        let image = NSImage(size: pointSize, flipped: true) { rect in
            guard let ctx = NSGraphicsContext.current?.cgContext else { return false }
            ctx.saveGState()
            // Map the 1024×1024 SwarmHub-mark.svg coordinate space into 18×18pt.
            let scale = min(rect.width, rect.height) * 0.00126
            ctx.translateBy(x: rect.midX, y: rect.midY)
            ctx.scaleBy(x: scale, y: scale)
            ctx.translateBy(x: -512, y: -491)

            func roundedRectPath(_ r: CGRect, radius: CGFloat) -> CGPath {
                CGPath(roundedRect: r, cornerWidth: radius, cornerHeight: radius, transform: nil)
            }

            // Back-left bot silhouette (tilted -11 deg).
            ctx.saveGState()
            ctx.translateBy(x: 330, y: 360)
            ctx.rotate(by: -11 * .pi / 180)
            ctx.translateBy(x: -330, y: -360)
            ctx.setFillColor(NSColor.black.cgColor)
            ctx.addPath(roundedRectPath(CGRect(x: 180, y: 210, width: 300, height: 300), radius: 82))
            ctx.fillPath()
            ctx.restoreGState()

            // Back-right bot silhouette (tilted +11 deg).
            ctx.saveGState()
            ctx.translateBy(x: 694, y: 360)
            ctx.rotate(by: 11 * .pi / 180)
            ctx.translateBy(x: -694, y: -360)
            ctx.setFillColor(NSColor.black.cgColor)
            ctx.addPath(roundedRectPath(CGRect(x: 544, y: 210, width: 300, height: 300), radius: 82))
            ctx.fillPath()
            ctx.restoreGState()

            // Clear halo around the front bot so the three silhouettes separate crisply at 18pt.
            ctx.saveGState()
            ctx.setBlendMode(.clear)
            ctx.addPath(roundedRectPath(CGRect(x: 274, y: 352, width: 476, height: 476), radius: 132))
            ctx.fillPath()
            ctx.restoreGState()

            // Front-center bot silhouette.
            ctx.setFillColor(NSColor.black.cgColor)
            ctx.addPath(roundedRectPath(CGRect(x: 304, y: 382, width: 416, height: 416), radius: 112))
            ctx.fillPath()

            // Punched-out pill eyes (tilted -9 deg) so the menu bar shows through cleanly.
            ctx.saveGState()
            ctx.setBlendMode(.clear)
            ctx.translateBy(x: 512, y: 565.04)
            ctx.rotate(by: -9 * .pi / 180)
            ctx.translateBy(x: -512, y: -565.04)
            ctx.addPath(roundedRectPath(CGRect(x: 424.64, y: 500.56, width: 52, height: 128.96), radius: 26))
            ctx.addPath(roundedRectPath(CGRect(x: 547.36, y: 500.56, width: 52, height: 128.96), radius: 26))
            ctx.fillPath()
            ctx.restoreGState()

            ctx.restoreGState()

            if hasAttention {
                ctx.saveGState()
                let dot = CGRect(x: rect.maxX - 4.5, y: rect.minY + 0.5, width: 4, height: 4)
                ctx.setBlendMode(.clear)
                ctx.fillEllipse(in: dot.insetBy(dx: -1, dy: -1))
                ctx.setBlendMode(.normal)
                ctx.setFillColor(NSColor.black.cgColor)
                ctx.fillEllipse(in: dot)
                ctx.restoreGState()
            }
            return true
        }
        image.isTemplate = true
        cached[hasAttention] = image
        return image
    }
}

/// One bot surfaced in the menu bar's quick-jump section because it needs attention.
struct MenuBarAttentionBot: Identifiable, Equatable {
    let botID: UUID
    let name: String
    let reason: String
    let pendingApprovals: Int
    let openCards: Int
    let unreadCount: Int
    let manualUnread: Bool

    var id: UUID { botID }
}

/// Pure, testable snapshot of SwarmHub state displayed in the macOS menu bar icon and menu.
struct MenuBarSummary: Equatable {
    let visibleBotsCount: Int
    let activeBotsCount: Int
    let runningHelpersCount: Int
    let pendingApprovalsCount: Int
    let openChoiceCardsCount: Int
    let unreadBotsCount: Int
    let unreadMessagesCount: Int
    let attentionBots: [MenuBarAttentionBot]

    var hasAttention: Bool {
        pendingApprovalsCount > 0 || openChoiceCardsCount > 0 || unreadBotsCount > 0 || !attentionBots.isEmpty
    }

    /// Compact badge count shown beside the menu bar icon when something needs attention.
    var attentionCount: Int {
        pendingApprovalsCount + openChoiceCardsCount + unreadBotsCount
    }

    var statusLine: String {
        var parts: [String] = []
        if activeBotsCount > 0 {
            parts.append(activeBotsCount == 1 ? L10n.tr("1 bot active") : L10n.tr("%lld bots active", activeBotsCount))
        }
        if runningHelpersCount > 0 {
            parts.append(runningHelpersCount == 1 ? L10n.tr("1 helper running") : L10n.tr("%lld helpers running", runningHelpersCount))
        }
        if pendingApprovalsCount > 0 {
            parts.append(pendingApprovalsCount == 1 ? L10n.tr("1 approval waiting") : L10n.tr("%lld approvals waiting", pendingApprovalsCount))
        }
        if !parts.isEmpty { return parts.joined(separator: " · ") }
        if openChoiceCardsCount > 0 {
            return openChoiceCardsCount == 1 ? L10n.tr("1 choice waiting") : L10n.tr("%lld choices waiting", openChoiceCardsCount)
        }
        if unreadBotsCount > 0 {
            return unreadBotsCount == 1 ? L10n.tr("1 unread bot") : L10n.tr("%lld unread bots", unreadBotsCount)
        }
        if visibleBotsCount == 0 { return L10n.tr("No bots yet") }
        return visibleBotsCount == 1 ? L10n.tr("All quiet · 1 bot") : L10n.tr("All quiet · %lld bots", visibleBotsCount)
    }

    @MainActor static func build(from store: AppStore, inboxes: [String: WorkspaceApprovalInbox]? = nil) -> MenuBarSummary {
        let approvalInboxes = inboxes ?? store.workspaceApprovalInboxes
        var hasher = Hasher()
        hasher.combine(store.attentionCache.builds)
        hasher.combine(store.attentionCache.invalidationGeneration)
        hasher.combine(store.dismissedAttention.count)
        for key in store.dismissedAttention.keys.sorted() {
            hasher.combine(key)
            hasher.combine(store.dismissedAttention[key])
        }
        hasher.combine(store.completedWorkspaceReviews.count)
        for review in store.completedWorkspaceReviews { hasher.combine(review.id) }
        hasher.combine(store.bots.count)
        for bot in store.bots {
            hasher.combine(bot.id)
            hasher.combine(bot.isHidden)
            hasher.combine(bot.historyRevision)
            hasher.combine(bot.unreadCount)
            hasher.combine(bot.manualUnread)
            hasher.combine(store.herdrAgentPresence[bot.id]?.isActive == true)
        }
        for group in store.groups {
            hasher.combine(group.id)
            hasher.combine(group.isHidden)
        }
        hasher.combine(store.runningTurns.count)
        for key in store.runningTurns.keys.sorted() { hasher.combine(key) }
        let cacheKey = hasher.finalize()
        if let cached = store.lookupCaches.menuBarSummaryCache,
           cached.key == cacheKey,
           cached.helpers == store.herdrHelpers,
           cached.inboxes == approvalInboxes {
            return cached.summary
        }
        let visibleBots = store.bots.filter { !$0.isHidden }
        let runningBotIDs = Set(store.runningTurns.values.compactMap(\.botID))

        var activeBots = 0
        var totalApprovals = 0
        var totalOpenCards = 0
        var unreadBots = 0
        var unreadMessages = 0
        var attention: [MenuBarAttentionBot] = []

        for bot in visibleBots {
            let isActive = runningBotIDs.contains(bot.id)
                || store.isStreaming(in: bot)
                || store.herdrAgentPresence[bot.id]?.isActive == true
            if isActive { activeBots += 1 }

            let chat = SidebarChat.bot(bot)
            let botApprovals = store.workspaceReviews(in: chat, inboxes: approvalInboxes).filter { review in
                !store.completedWorkspaceReviews.contains { $0.refers(to: review) }
                    && !store.isDismissed(.approval(review, in: chat))
            }.count
            let botOpenCards = store.attentionCache.openCards(in: chat).filter { card in
                !store.isDismissed(.card(card, in: chat))
            }.count
            let isUnread = bot.isUnread

            totalApprovals += botApprovals
            totalOpenCards += botOpenCards
            if isUnread {
                unreadBots += 1
                unreadMessages += max(bot.unreadCount, bot.manualUnread ? 1 : 0)
            }

            if botApprovals > 0 || botOpenCards > 0 || isUnread {
                var reasons: [String] = []
                if botApprovals > 0 {
                    reasons.append("\(botApprovals) \(botApprovals == 1 ? "approval" : "approvals")")
                }
                if botOpenCards > 0 {
                    reasons.append(botOpenCards == 1 ? "choice waiting" : "\(botOpenCards) choices")
                }
                if isUnread {
                    reasons.append(bot.unreadCount > 0 ? "\(bot.unreadCount) unread" : "unread")
                }
                attention.append(MenuBarAttentionBot(
                    botID: bot.id,
                    name: bot.name,
                    reason: reasons.joined(separator: " · "),
                    pendingApprovals: botApprovals,
                    openCards: botOpenCards,
                    unreadCount: bot.unreadCount,
                    manualUnread: bot.manualUnread
                ))
            }
        }

        // Also count pending approvals in visible groups so the summary stays accurate.
        for group in store.groups where !group.isHidden {
            let chat = SidebarChat.group(group)
            let groupApprovals = store.workspaceReviews(in: chat, inboxes: approvalInboxes).filter { review in
                !store.completedWorkspaceReviews.contains { $0.refers(to: review) }
                    && !store.isDismissed(.approval(review, in: chat))
            }.count
            totalApprovals += groupApprovals
        }

        // Count live helpers across all tracked helper listings (deduplicated by helper id).
        var liveHelperIDs = Set<String>()
        for listing in store.herdrHelpers.values {
            for helper in listing.helpers where helper.isLive {
                liveHelperIDs.insert(helper.id)
            }
        }

        attention.sort { lhs, rhs in
            if lhs.pendingApprovals != rhs.pendingApprovals { return lhs.pendingApprovals > rhs.pendingApprovals }
            if lhs.openCards != rhs.openCards { return lhs.openCards > rhs.openCards }
            if lhs.unreadCount != rhs.unreadCount { return lhs.unreadCount > rhs.unreadCount }
            return lhs.name.localizedStandardCompare(rhs.name) == .orderedAscending
        }

        let summary = MenuBarSummary(
            visibleBotsCount: visibleBots.count,
            activeBotsCount: activeBots,
            runningHelpersCount: liveHelperIDs.count,
            pendingApprovalsCount: totalApprovals,
            openChoiceCardsCount: totalOpenCards,
            unreadBotsCount: unreadBots,
            unreadMessagesCount: unreadMessages,
            attentionBots: attention
        )
        store.lookupCaches.menuBarSummaryCache = (cacheKey, store.herdrHelpers, approvalInboxes, summary)
        return summary
    }
}

/// The top-bar icon and optional subtle attention count rendered inside `MenuBarExtra`.
struct MenuBarLabelView: View {
    @EnvironmentObject private var store: AppStore

    var body: some View {
        MenuBarLabelContent(store: store, recorder: store.meetingRecorder)
    }
}

private struct MenuBarLabelContent: View {
    let store: AppStore
    @ObservedObject var recorder: MeetingRecorderController

    var body: some View {
        AttentionObserving(cache: store.attentionCache) {
            let _ = (store.herdrPolling.fleet.presenceRevision, store.herdrPolling.fleet.helpersRevision)
            let summary = MenuBarSummary.build(from: store)
            HStack(spacing: 4) {
                if recorder.isRecording {
                    Image(systemName: "record.circle.fill")
                        .symbolRenderingMode(.palette)
                        .foregroundStyle(.red)
                    Text(recorder.formattedElapsed)
                        .monospacedDigit()
                } else {
                    Image(nsImage: MenuBarIcon.templateImage(hasAttention: false))
                        .renderingMode(.template)
                    if summary.attentionCount > 0 {
                        Text("\(summary.attentionCount)")
                            .monospacedDigit()
                    }
                }
            }
            .accessibilityLabel(
                recorder.isRecording
                    ? "\(AppConstants.name), recording meeting \(recorder.formattedElapsed)"
                    : (summary.hasAttention ? "\(AppConstants.name), \(summary.statusLine)" : AppConstants.name)
            )
        }
    }
}

/// The dropdown menu for `MenuBarExtra(.menu)`.
struct MenuBarMenuView: View {
    @EnvironmentObject private var store: AppStore
    @Environment(\.openWindow) private var openWindow
    @Environment(\.openSettings) private var openSettings
    @AppStorage(DockIconMode.preferenceKey) private var dockIconModeRaw = DockIconMode.defaultMode.rawValue

    var body: some View {
        MenuBarMenuContent(
            store: store,
            recorder: store.meetingRecorder,
            dockIconModeRaw: $dockIconModeRaw,
            openMainWindow: openMainWindow,
            openSettings: {
                openSettings()
                NSApp.activate(ignoringOtherApps: true)
            }
        )
    }

    private func openMainWindow() {
        let existing = NSApp.orderedWindows.first { window in
            let isMain = window.identifier?.rawValue.hasPrefix(ContentView.windowID) == true
                || window.title == AppConstants.name
            return isMain && (window.isVisible || window.isMiniaturized)
        }
        if let existing {
            if existing.isMiniaturized { existing.deminiaturize(nil) }
            existing.makeKeyAndOrderFront(nil)
        } else {
            openWindow(id: ContentView.windowID)
        }
        NSApp.activate(ignoringOtherApps: true)
    }
}

private struct MenuBarMenuContent: View {
    let store: AppStore
    @ObservedObject var recorder: MeetingRecorderController
    @Binding var dockIconModeRaw: String
    let openMainWindow: () -> Void
    let openSettings: () -> Void

    private static let maxQuickJumpBots = 6

    var body: some View {
        AttentionObserving(cache: store.attentionCache) {
            let _ = (store.herdrPolling.fleet.presenceRevision, store.herdrPolling.fleet.helpersRevision)
            let summary = MenuBarSummary.build(from: store)
            Button(L10n.tr("Open %@", AppConstants.name)) {
                openMainWindow()
            }

            Text(summary.statusLine)

            Divider()

            Section(L10n.tr("Meeting Recorder")) {
                if recorder.isRecording {
                    Text(L10n.tr("Recording · %@ · %@", recorder.formattedElapsed, recorder.mode.shortLabel))
                    if let notice = recorder.fallbackNotice {
                        Text(notice)
                    }
                    Button(L10n.tr("Stop & Save Recording")) {
                        Task { await recorder.stopRecording() }
                    }
                    Button(L10n.tr("Cancel Recording")) {
                        Task { await recorder.cancelRecording() }
                    }
                } else {
                    if case .processing(let stage) = recorder.state {
                        Text(stage.label)
                        if case .awaitingUploadConfirmation = stage {
                            Button(L10n.tr("Confirm deAPI Upload")) {
                                Task { await recorder.confirmStagedUpload() }
                            }
                            Button(L10n.tr("Switch to Local ($0)")) {
                                Task { await recorder.switchStagedUploadToLocal() }
                            }
                        }
                    } else {
                        Button(L10n.tr("Start Recording (%@)", recorder.mode.shortLabel)) {
                            Task { await recorder.startRecording() }
                        }
                    }
                    Menu(L10n.tr("Mode: %@", recorder.mode.label)) {
                        ForEach(MeetingCaptureMode.allCases) { item in
                            Button(recorder.mode == item ? "✓ \(item.label)" : item.label) {
                                recorder.mode = item
                            }
                        }
                    }
                    Menu(L10n.tr("Visibility: %@", recorder.visibility.detailLabel)) {
                        ForEach(MeetingVisibility.allCases) { item in
                            Button(recorder.visibility == item ? "✓ \(item.detailLabel)" : item.detailLabel) {
                                recorder.visibility = item
                            }
                        }
                    }
                    Menu(L10n.tr("Engine: %@", recorder.engine.label)) {
                        ForEach(MeetingTranscriptionEngine.allCases) { item in
                            Button(recorder.engine == item ? "✓ \(item.label)" : item.label) {
                                recorder.engine = item
                            }
                        }
                    }
                    if recorder.engine == .deAPI {
                        Text(recorder.preUploadPriceText)
                    }
                    if !recorder.pendingUploads.isEmpty {
                        Button(L10n.tr("Retry Pending Upload (%lld)", recorder.pendingUploads.count)) {
                            Task { await recorder.retryPendingUploads() }
                        }
                    }
                }
            }

            if !summary.attentionBots.isEmpty {
                Divider()
                Section(L10n.tr("Needs Attention")) {
                    ForEach(summary.attentionBots.prefix(Self.maxQuickJumpBots)) { item in
                        Button("\(item.name) — \(item.reason)") {
                            if let bot = store.bots.first(where: { $0.id == item.botID }) {
                                store.open(bot)
                            }
                            openMainWindow()
                        }
                    }
                }
            }

            Divider()

            Button(L10n.tr("Settings…")) {
                openSettings()
            }

            Menu(L10n.tr("Dock Icon")) {
                Picker(L10n.tr("Dock Icon"), selection: $dockIconModeRaw) {
                    ForEach(DockIconMode.allCases) { mode in
                        Text(mode.label).tag(mode.rawValue)
                    }
                }
                .pickerStyle(.inline)
            }

            Divider()

            Button(L10n.tr("Quit %@", AppConstants.name)) {
                NSApp.terminate(nil)
            }
        }
    }
}
