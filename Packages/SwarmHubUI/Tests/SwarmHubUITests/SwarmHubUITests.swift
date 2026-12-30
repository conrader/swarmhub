import Foundation
import SwarmHubCore
import SwiftUI
import Testing
@testable import SwarmHubUI

struct SwarmHubUITests {

    // MARK: - SwarmHubAdaptiveColor & SwarmHubPalette

    @Test func adaptiveColorResolvesLightAndDarkHexesAndOpacity() {
        let token = SwarmHubAdaptiveColor(light: 0x102030, dark: 0xA0B0C0)
        #expect(token.hex(for: .light) == 0x102030)
        #expect(token.hex(for: .dark) == 0xA0B0C0)
        #expect(token.opacity == 1.0)

        let lightRGB = token.rgbComponents(for: .light)
        #expect(abs(lightRGB.red - (16.0 / 255.0)) < 0.0001)
        #expect(abs(lightRGB.green - (32.0 / 255.0)) < 0.0001)
        #expect(abs(lightRGB.blue - (48.0 / 255.0)) < 0.0001)

        let faded = token.withOpacity(0.35)
        #expect(faded.lightHex == 0x102030)
        #expect(faded.darkHex == 0xA0B0C0)
        #expect(faded.opacity == 0.35)

        // Verify shared palette tokens match macOS AppColor / iOS BotExchangePalette contract.
        #expect(SwarmHubPalette.card.hex(for: .light) == 0xF8F9FB)
        #expect(SwarmHubPalette.card.hex(for: .dark) == 0x17171D)
        #expect(SwarmHubPalette.caution.hex(for: .light) == 0x9A5B0A)
        #expect(SwarmHubPalette.caution.hex(for: .dark) == 0xE8B25C)
        #expect(SwarmHubPalette.separator.hex(for: .light) == 0xDCDDE0)
        #expect(SwarmHubPalette.separator.hex(for: .dark) == 0x303037)
    }

    // MARK: - SharedTodoPresentation

    @Test func waitingTodoShowsItsReasonAndNextCheckAndNoLock() {
        let waiting = FleetBotTodo(
            id: 5, botID: "bot-1", botName: "Builder", title: "Send the offer", status: "waiting", source: "bot",
            eta: "~10m", blockedBy: [7], waiting: FleetTodoWait(what: " the customer's reply ", next: "2031-05-04")
        )
        #expect(SharedTodoPresentation.waitingReason(for: waiting) == "Waits for: the customer's reply")
        #expect(SharedTodoPresentation.nextCheck(for: waiting, locale: Locale(identifier: "en_US")) == "Next check: May 4, 2031")
        #expect(SharedTodoPresentation.iconName(for: waiting) == "hourglass")
        #expect(SharedTodoPresentation.tone(for: waiting) == .neutral)
        #expect(SharedTodoPresentation.formattedETA(for: waiting) == nil)
        #expect(SharedTodoPresentation.continueAccessibilityLabel(for: waiting) == "Continue Send the offer now")

        let queued = makeTodo(status: "queued")
        #expect(SharedTodoPresentation.waitingReason(for: queued) == nil && SharedTodoPresentation.nextCheck(for: queued) == nil)
    }

    private func makeTodo(
        id: Int = 1,
        title: String = "Ship build",
        status: String = "queued",
        source: String = "bot",
        detail: String? = nil,
        eta: String? = nil,
        parentID: Int? = nil,
        blockedBy: [Int] = []
    ) -> FleetBotTodo {
        FleetBotTodo(
            id: id,
            botID: "bot-1",
            botName: "Builder",
            title: title,
            status: status,
            source: source,
            eta: eta,
            detail: detail,
            createdMs: 1_000,
            updatedMs: 2_000,
            parentID: parentID,
            blockedBy: blockedBy
        )
    }

    @Test func todoPresentationIconAndToneCoverBlockedFailedReviewInProgressQueuedDone() {
        let failed = makeTodo(status: "failed", detail: "CI red")
        #expect(SharedTodoPresentation.iconName(for: failed) == failed.symbolName)
        #expect(SharedTodoPresentation.tone(for: failed) == .failure)
        #expect(SharedTodoPresentation.tone(for: failed, highlightAllStatuses: false) == .neutral)

        let review = makeTodo(status: "in_review", detail: "Approve deploy")
        #expect(SharedTodoPresentation.tone(for: review) == .caution)
        #expect(SharedTodoPresentation.tone(for: review, highlightAllStatuses: false) == .caution)

        let inProgress = makeTodo(status: "in_progress")
        #expect(SharedTodoPresentation.tone(for: inProgress) == .accent)

        let queued = makeTodo(status: "queued", eta: " ~10m ")
        #expect(SharedTodoPresentation.tone(for: queued) == .neutral)
        #expect(SharedTodoPresentation.formattedETA(for: queued) == "ETA ~10m")

        let blocked = makeTodo(status: "queued", blockedBy: [7, 8])
        #expect(SharedTodoPresentation.iconName(for: blocked) == "lock.fill")
        #expect(SharedTodoPresentation.tone(for: blocked) == .neutral)
        #expect(SharedTodoPresentation.blockedHelpText(for: blocked)?.contains("#todo-7") == true)

        let done = makeTodo(status: "done")
        #expect(SharedTodoPresentation.tone(for: done) == .good)
        #expect(SharedTodoPresentation.formattedETA(for: done) == nil)
    }

    @Test func todoPresentationAccessibilityLabelsDetailsAndTreeHelpers() {
        let parent = makeTodo(id: 10, title: "Phase 2", status: "in_progress")
        let child = makeTodo(id: 11, title: "Verify simulator", status: "in_review", detail: "Reviewer: Jarvis — verify build", parentID: 10)
        #expect(SharedTodoPresentation.accessibilityTitleLabel(for: child, parent: parent) == "Phase 2 · Verify simulator, In review")
        #expect(SharedTodoPresentation.reopenAccessibilityLabel(for: child, parent: parent) == "Reopen Phase 2 · Verify simulator")
        #expect(SharedTodoPresentation.dismissAccessibilityLabel(for: child, parent: parent) == "Dismiss Phase 2 · Verify simulator")
        #expect(SharedTodoPresentation.visibleDetail(for: child) == "Reviewer: Jarvis — verify build")

        let failedWithDetail = makeTodo(status: "failed", detail: "  Build failed  ")
        #expect(SharedTodoPresentation.visibleDetail(for: failedWithDetail, includeFailed: true) == "Build failed")
        #expect(SharedTodoPresentation.visibleDetail(for: failedWithDetail, includeFailed: false) == nil)

        let queuedWithDetail = makeTodo(status: "queued", detail: "Hidden detail")
        #expect(SharedTodoPresentation.visibleDetail(for: queuedWithDetail) == nil)

        #expect(SharedTodoPresentation.treeRatioBadge(done: 2, total: 5) == "2/5")
        #expect(SharedTodoPresentation.treeProgressValue(done: 2, total: 5) == "2 of 5 steps done")
        #expect(SharedTodoPresentation.treeAccessibilityLabel(for: parent, showsBotTag: false) == "Phase 2")
        #expect(SharedTodoPresentation.treeAccessibilityLabel(for: parent, showsBotTag: true) == "Builder, Phase 2")
    }

    // MARK: - SharedBotExchangeCopy

    @Test func botExchangeCopyAccessibilityAndInlineMarkdown() {
        #expect(SharedBotExchangeCopy.accessibilityValue(isOpen: true) == "Unfolded")
        #expect(SharedBotExchangeCopy.accessibilityValue(isOpen: false) == "Folded")
        #expect(SharedBotExchangeCopy.accessibilityHint(isOpen: true) == "Fold the message")
        #expect(SharedBotExchangeCopy.accessibilityHint(isOpen: false) == "Show the whole message")
        #expect(SharedBotExchangeCopy.fallbackAvatarSymbol(wakes: true) == "bolt.horizontal.circle")
        #expect(SharedBotExchangeCopy.fallbackAvatarSymbol(wakes: false) == "arrow.left.arrow.right")
        #expect(SharedBotExchangeCopy.accessibilityIdentifier == "chat.bot_exchange")

        let styled = SharedBotExchangeCopy.styledBody("Run `swift test` and **verify**")
        #expect(String(styled.characters) == "Run swift test and verify")
    }

    // MARK: - SharedPlaybookPresentation

    private func makePlaybook(
        slug: String = "deploy-check",
        title: String = "Deploy Check",
        always: Bool = false,
        keywords: [String] = ["deploy", "release"],
        enabled: Bool = true,
        verifiedAtMs: Int64 = 1_760_000_000_000,
        stale: Bool = false,
        bodyMd: String = "Run tests."
    ) -> BotPlaybook {
        BotPlaybook(
            slug: slug,
            title: title,
            triggers: BotPlaybookTriggers(keywords: keywords, always: always),
            priority: 50,
            bodyMd: bodyMd,
            verifiedAtMs: verifiedAtMs,
            staleAfterD: 14,
            stale: stale,
            enabled: enabled,
            version: 1,
            botID: "bot-1",
            isFleet: false
        )
    }

    @Test func playbookPresentationStatusTonesTriggersAndBudgetLabels() {
        let disabled = makePlaybook(enabled: false)
        #expect(SharedPlaybookPresentation.statusTone(for: disabled) == .disabled)

        let standingRule = makePlaybook(slug: "tone-rule", title: "Tone", always: true, keywords: [], bodyMd: "Be concise.")
        #expect(SharedPlaybookPresentation.statusTone(for: standingRule) == .standingRule)
        #expect(!SharedPlaybookPresentation.shouldShowKeywordPills(for: standingRule))
        #expect(SharedPlaybookPresentation.byteCountLabel(for: standingRule) == "\(standingRule.bodyByteCount) B")
        #expect(SharedPlaybookPresentation.bodySectionTitle(for: standingRule) == "Rule text")

        let stalePlaybook = makePlaybook(stale: true)
        #expect(SharedPlaybookPresentation.statusTone(for: stalePlaybook) == .attention)
        #expect(SharedPlaybookPresentation.shouldShowKeywordPills(for: stalePlaybook))
        #expect(SharedPlaybookPresentation.bodySectionTitle(for: stalePlaybook) == "Steps")

        let unverifiedPlaybook = makePlaybook(verifiedAtMs: 0)
        #expect(SharedPlaybookPresentation.statusTone(for: unverifiedPlaybook) == .attention)

        let activePlaybook = makePlaybook(verifiedAtMs: 1_760_000_000_000, stale: false)
        #expect(SharedPlaybookPresentation.statusTone(for: activePlaybook) == .active)

        #expect(SharedPlaybookPresentation.standingRuleCountLabel(1) == "1 rule")
        #expect(SharedPlaybookPresentation.standingRuleCountLabel(3) == "3 rules")

        let partition = BotPlaybookPartition([standingRule, activePlaybook])
        let ratio = SharedPlaybookPresentation.standingRulesHeaderRatio(for: partition)
        #expect(ratio.hasPrefix("1/\(BotPlaybookDraft.standingRuleMaxCount) · "))
    }
}
