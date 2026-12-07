import AppKit
import Foundation
import Testing
@testable import AgentApp

@Suite("Notification policy and bot avatar rendering")
struct NotificationPolicyTests {
    private static let pngSignature: [UInt8] = [0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A]

    @Test func defaultsToCriticalOnlyAndMigratesLegacyBoolean() {
        let fresh = isolatedDefaults()
        #expect(NotificationLevel.current(in: fresh) == .criticalOnly)

        let legacyEnabled = isolatedDefaults()
        legacyEnabled.set(true, forKey: NotificationLevel.legacyEnabledKey)
        #expect(NotificationLevel.current(in: legacyEnabled) == .criticalOnly)

        let legacyDisabled = isolatedDefaults()
        legacyDisabled.set(false, forKey: NotificationLevel.legacyEnabledKey)
        #expect(NotificationLevel.current(in: legacyDisabled) == .off)

        NotificationLevel.save(.all, to: legacyDisabled)
        #expect(NotificationLevel.current(in: legacyDisabled) == .all)
        #expect(legacyDisabled.bool(forKey: NotificationLevel.legacyEnabledKey) == true)

        NotificationLevel.save(.off, to: legacyDisabled)
        #expect(NotificationLevel.current(in: legacyDisabled) == .off)
        #expect(legacyDisabled.bool(forKey: NotificationLevel.legacyEnabledKey) == false)
    }

    @Test func criticalOnlyAllowsCriticalEventsAndSuppressesRoutineTraffic() {
        for criticalKind: NotificationKind in [.approval, .decision, .failure, .urgentAlert] {
            let input = NotificationDecisionInput(level: .criticalOnly, kind: criticalKind)
            #expect(NotificationPolicy.shouldNotify(input) == true, "Expected \(criticalKind) to notify under criticalOnly")
        }

        for quietKind: NotificationKind in [.routineReply, .backgroundUpdate] {
            let input = NotificationDecisionInput(level: .criticalOnly, kind: quietKind)
            #expect(NotificationPolicy.shouldNotify(input) == false, "Expected \(quietKind) to be suppressed under criticalOnly")
        }
    }

    @Test func allModeAllowsRepliesWhileOffSuppressesEverything() {
        #expect(NotificationPolicy.shouldNotify(.init(level: .all, kind: .routineReply)) == true)
        #expect(NotificationPolicy.shouldNotify(.init(level: .all, kind: .approval)) == true)
        #expect(NotificationPolicy.shouldNotify(.init(level: .all, kind: .decision)) == true)
        #expect(NotificationPolicy.shouldNotify(.init(level: .all, kind: .failure)) == true)
        #expect(NotificationPolicy.shouldNotify(.init(level: .all, kind: .backgroundUpdate)) == false)

        for kind: NotificationKind in [.approval, .decision, .failure, .urgentAlert, .routineReply, .backgroundUpdate] {
            #expect(NotificationPolicy.shouldNotify(.init(level: .off, kind: kind)) == false)
        }
    }

    @Test func suppressesActiveAppFocusedChatSilentRepliesAndMutedBots() {
        #expect(NotificationPolicy.shouldNotify(.init(level: .criticalOnly, kind: .approval, isAppActive: true)) == false)
        #expect(NotificationPolicy.shouldNotify(.init(level: .criticalOnly, kind: .decision, isViewingConversation: true)) == false)
        #expect(NotificationPolicy.shouldNotify(.init(level: .all, kind: .routineReply, isSilentReply: true)) == false)
        #expect(NotificationPolicy.shouldNotify(.init(level: .criticalOnly, kind: .approval, botNotificationsEnabled: false)) == false)
        #expect(NotificationPolicy.shouldNotify(.init(level: .criticalOnly, kind: .approval, groupIsMuted: true)) == false)
        // Blocking choice cards with deadlines bypass per-bot/group mute.
        #expect(NotificationPolicy.shouldNotify(.init(level: .criticalOnly, kind: .decision, botNotificationsEnabled: false, bypassesConversationMute: true)) == true)
        #expect(NotificationPolicy.shouldNotify(.init(level: .off, kind: .decision, botNotificationsEnabled: false, bypassesConversationMute: true)) == false)
    }

    @Test func classifierDistinguishesDecisionsApprovalsFailuresAndRoutineUpdates() {
        let openChoices = """
        Which rollout window should I use?

        ```choices
        Pick a rollout window:
        - Tonight at 22:00
        - Tomorrow morning
        ```
        """
        #expect(NotificationClassifier.classifyReply(openChoices) == .decision)
        #expect(NotificationClassifier.decisionBody(from: openChoices).contains("Pick a rollout window:"))

        let blockingChoices = """
        ```choices
        Revert #382?
        default: Hold
        deadline: 30m
        - Hold
        - Revert #382
        ```
        """
        #expect(NotificationClassifier.classifyReply(blockingChoices) == .decision)
        #expect(NotificationClassifier.decisionBody(from: blockingChoices) == "Revert #382?")
        #expect(!NotificationClassifier.decisionBody(from: blockingChoices).contains("Without an answer"))

        let emailDraft = """
        Ready to send:

        ```draft
        To: ops@example.com
        Subject: Status

        All green.
        ```
        """
        #expect(NotificationClassifier.classifyReply(emailDraft) == .approval)

        #expect(NotificationClassifier.classifyReply("All tests passed, nothing else needed.") == .routineReply)
        #expect(NotificationClassifier.classifyReply("Helper finished checking logs.", isHelper: true) == .backgroundUpdate)

        // Team history classification
        #expect(NotificationClassifier.classifyTeamHistoryItem(kind: "message", code: nil, text: "FYI synced", notify: true, isWarningTone: false) == .backgroundUpdate)
        #expect(NotificationClassifier.classifyTeamHistoryItem(kind: "said", code: "routine_result", text: "Daily check-in: all green", notify: true, isWarningTone: false) == .backgroundUpdate)
        #expect(NotificationClassifier.classifyTeamHistoryItem(kind: "said", code: "direct_followup", text: "Helper done", notify: true, isWarningTone: false) == .backgroundUpdate)
        #expect(NotificationClassifier.classifyTeamHistoryItem(kind: "notice", code: "not_sent", text: "Message was not sent.", notify: false, isWarningTone: true) == .failure)
        #expect(NotificationClassifier.classifyTeamHistoryItem(kind: "said", code: "routine_result", text: openChoices, notify: true, isWarningTone: false) == .decision)
    }

    @Test func headerFormatsBotNameAndReasonBadge() {
        let decision = NotificationPolicy.header(botName: "BankRelay", groupName: nil, kind: .decision)
        #expect(decision.title == "BankRelay · Decision needed")
        #expect(decision.subtitle.isEmpty)

        let approval = NotificationPolicy.header(botName: "Comms", groupName: "Ops Team", kind: .approval)
        #expect(approval.title == "Comms · Approval needed")
        #expect(approval.subtitle == "Ops Team")

        let failure = NotificationPolicy.header(botName: "SwarmHub", groupName: nil, kind: .failure)
        #expect(failure.title == "SwarmHub · Action failed")

        let routine = NotificationPolicy.header(botName: "Comms", groupName: "Ops Team", kind: .routineReply)
        #expect(routine.title == "Comms in Ops Team")
    }

    @MainActor @Test func storeDeliversCriticalChoicesAndApprovalsWhileSuppressingRoutineReplies() throws {
        let defaults = isolatedDefaults()
        let store = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: defaults)
        let server = HerdrServer(id: HerdrServer.defaultID, name: "Mini", kind: .local, address: "http://127.0.0.1:9999")
        store.saveHerdrServer(server, token: nil)
        let bot = Bot(name: "BankRelay", backend: .herdr)
        store.bots = [bot]
        store.selectedBot = nil

        var delivered: [BotNotificationPayload] = []
        store.notificationBook.deliver = { delivered.append($0) }

        // Routine reply is suppressed under default criticalOnly.
        let routineReply = ChatMessage(role: .assistant, content: "Checked the ledger, everything looks normal.")
        store.directReplyArrived(routineReply, from: bot)
        #expect(delivered.isEmpty)

        // Open choices card notifies as .decision.
        let choiceReply = ChatMessage(role: .assistant, content: "```choices\nApprove transfer?\n- Yes\n- No\n```")
        store.directReplyArrived(choiceReply, from: bot)
        #expect(delivered.count == 1)
        #expect(delivered.last?.kind == .decision)
        #expect(delivered.last?.title == "BankRelay · Decision needed")

        // Workspace approval notifies once per approval ID and deduplicates subsequent polls.
        let approvalJSON = Data("""
        {"id":42,"agent":"\(bot.herdrAgentName)","provider":"claude","tool":"Bash","cwd":"/tmp","arguments":"{\\"command\\":\\"git push\\"}"}
        """.utf8)
        let approval = try JSONDecoder().decode(HerdrClient.Approval.self, from: approvalJSON)
        let inbox = WorkspaceApprovalInbox(server: server, requests: [bot.herdrAgentName: [approval]], unavailable: false)
        store.updateWorkspaceApprovalInbox(inbox, for: server.id)
        store.updateWorkspaceApprovalInbox(inbox, for: server.id)
        #expect(delivered.count == 2)
        #expect(delivered.last?.kind == .approval)
        #expect(delivered.last?.title == "BankRelay · Approval needed")
        #expect(delivered.last?.body.contains("git push") == true)

        // Switching to .all allows routine replies too.
        NotificationLevel.save(.all, to: defaults)
        store.directReplyArrived(routineReply, from: bot)
        #expect(delivered.count == 3)
        #expect(delivered.last?.kind == .routineReply)
    }

    @MainActor @Test func notificationAvatarRendersValidPNGForMarkAndClassicAndCachesCleanly() throws {
        _ = NSApplication.shared
        let cacheDir = FileManager.default.temporaryDirectory
            .appending(path: "swarmhub-notif-avatar-test-\(UUID().uuidString)", directoryHint: .isDirectory)
        let stagingDir = FileManager.default.temporaryDirectory
            .appending(path: "swarmhub-notif-staging-test-\(UUID().uuidString)", directoryHint: .isDirectory)
        defer {
            try? FileManager.default.removeItem(at: cacheDir)
            try? FileManager.default.removeItem(at: stagingDir)
        }

        // 1. Mark avatar (.mark(shape, colour)) in both light and dark modes.
        let markBot = Bot(name: "BankRelay", backend: .mock)
        markBot.avatarMark = AvatarMark(shape: "star", colour: "orange")

        let lightURL = try #require(BotNotificationAvatar.cachedImageURL(for: markBot, isDark: false, cacheDirectory: cacheDir))
        let lightData = try Data(contentsOf: lightURL)
        #expect(lightData.count > 100)
        #expect(Array(lightData.prefix(8)) == Self.pngSignature)

        // Second call hits cache and returns the exact same URL without rewriting.
        let lightModDate = try FileManager.default.attributesOfItem(atPath: lightURL.path)[.modificationDate] as? Date
        let cachedAgain = try #require(BotNotificationAvatar.cachedImageURL(for: markBot, isDark: false, cacheDirectory: cacheDir))
        #expect(cachedAgain == lightURL)
        let modDateAfter = try FileManager.default.attributesOfItem(atPath: cachedAgain.path)[.modificationDate] as? Date
        #expect(modDateAfter == lightModDate)

        // Dark mode produces a distinct cached file.
        let darkURL = try #require(BotNotificationAvatar.cachedImageURL(for: markBot, isDark: true, cacheDirectory: cacheDir))
        #expect(darkURL != lightURL)
        let darkData = try Data(contentsOf: darkURL)
        #expect(Array(darkData.prefix(8)) == Self.pngSignature)

        // Changing bot color invalidates the cache key.
        markBot.avatarMark = AvatarMark(shape: "star", colour: "blue")
        let recoloredURL = try #require(BotNotificationAvatar.cachedImageURL(for: markBot, isDark: false, cacheDirectory: cacheDir))
        #expect(recoloredURL != lightURL)

        // Staging creates a unique copy while preserving the cached file.
        let stagedURL = try #require(BotNotificationAvatar.stagedAttachmentURL(for: lightURL, stagingDirectory: stagingDir))
        #expect(stagedURL != lightURL)
        #expect(FileManager.default.fileExists(atPath: lightURL.path))
        #expect(FileManager.default.fileExists(atPath: stagedURL.path))

        // 2. Classic flat face avatar.
        let faceBot = Bot(name: "Comms", backend: .mock, avatarName: .faceCoral)
        faceBot.accentColor = "#FF6700"
        let faceURL = try #require(BotNotificationAvatar.cachedImageURL(for: faceBot, isDark: false, cacheDirectory: cacheDir))
        let faceData = try Data(contentsOf: faceURL)
        #expect(faceData.count > 100)
        #expect(Array(faceData.prefix(8)) == Self.pngSignature)

        // 3. Classic bundled picture avatar.
        let pictureBot = Bot(name: "Scout", backend: .mock, avatarName: .robot)
        let pictureURL = try #require(BotNotificationAvatar.cachedImageURL(for: pictureBot, isDark: false, cacheDirectory: cacheDir))
        let pictureData = try Data(contentsOf: pictureURL)
        #expect(pictureData.count > 100)
        #expect(Array(pictureData.prefix(8)) == Self.pngSignature)
    }
}
