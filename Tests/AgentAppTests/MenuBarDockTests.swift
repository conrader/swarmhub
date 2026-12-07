import AppKit
import Foundation
import Testing
@testable import AgentApp

@MainActor private final class PolicyRecorder {
    var policies: [NSApplication.ActivationPolicy] = []
    var reapplyCount = 0
}

@MainActor private final class PretendWindows {
    var items: [DockWindowDescriptor] = []
}

@Suite(.serialized) @MainActor struct MenuBarDockTests {
    private static func workspaceWindow(visible: Bool = true, miniaturized: Bool = false) -> DockWindowDescriptor {
        DockWindowDescriptor(
            className: "SwiftUI.AppKitWindow",
            isPanel: false,
            isVisible: visible,
            isMiniaturized: miniaturized,
            isNormalLevel: true,
            canBecomeMain: true,
            canBecomeKey: true
        )
    }

    private static func statusBarWindow() -> DockWindowDescriptor {
        DockWindowDescriptor(
            className: "NSStatusBarWindow",
            isPanel: false,
            isVisible: true,
            isMiniaturized: false,
            isNormalLevel: false,
            canBecomeMain: false,
            canBecomeKey: false
        )
    }

    private static func utilityPanel() -> DockWindowDescriptor {
        DockWindowDescriptor(
            className: "NSPanel",
            isPanel: true,
            isVisible: true,
            isMiniaturized: false,
            isNormalLevel: true,
            canBecomeMain: false,
            canBecomeKey: true
        )
    }

    private static func decodeApproval(id: Int, agent: String) throws -> HerdrClient.Approval {
        let json = #"{"id":\#(id),"agent":"\#(agent)","provider":"codex","tool":"send_whatsapp","cwd":"/","arguments":"{}"}"#
        return try JSONDecoder().decode(HerdrClient.Approval.self, from: Data(json.utf8))
    }

    // MARK: DockIconMode

    @Test func dockIconModeParsingDefaultsAndLabels() {
        #expect(DockIconMode.defaultMode == .both)
        #expect(DockIconMode.from(rawValue: nil) == .both)
        #expect(DockIconMode.from(rawValue: "") == .both)
        #expect(DockIconMode.from(rawValue: "unknown") == .both)
        #expect(DockIconMode.from(rawValue: "both") == .both)
        #expect(DockIconMode.from(rawValue: "whenWindowOpen") == .whenWindowOpen)
        #expect(DockIconMode.from(rawValue: "menuBarOnly") == .menuBarOnly)

        #expect(DockIconMode.both.label == "Both (Dock and menu bar)")
        #expect(DockIconMode.whenWindowOpen.label == "Dock only while a window is open")
        #expect(DockIconMode.menuBarOnly.label == "Menu bar only")

        let defaults = isolatedDefaults()
        #expect(DockIconMode.current(defaults: defaults) == .both)
        defaults.set(DockIconMode.whenWindowOpen.rawValue, forKey: DockIconMode.preferenceKey)
        #expect(DockIconMode.current(defaults: defaults) == .whenWindowOpen)
        defaults.set(DockIconMode.menuBarOnly.rawValue, forKey: DockIconMode.preferenceKey)
        #expect(DockIconMode.current(defaults: defaults) == .menuBarOnly)
    }

    @Test func activationPolicyResolutionAcrossAllModes() {
        #expect(DockIconMode.both.activationPolicy(hasVisibleWorkspaceWindow: false) == .regular)
        #expect(DockIconMode.both.activationPolicy(hasVisibleWorkspaceWindow: true) == .regular)

        #expect(DockIconMode.whenWindowOpen.activationPolicy(hasVisibleWorkspaceWindow: false) == .accessory)
        #expect(DockIconMode.whenWindowOpen.activationPolicy(hasVisibleWorkspaceWindow: true) == .regular)

        #expect(DockIconMode.menuBarOnly.activationPolicy(hasVisibleWorkspaceWindow: false) == .accessory)
        #expect(DockIconMode.menuBarOnly.activationPolicy(hasVisibleWorkspaceWindow: true) == .accessory)
    }

    @Test func workspaceWindowClassificationIgnoresStatusBarPanelsAndHiddenWindows() {
        #expect(Self.workspaceWindow(visible: true).isWorkspaceWindow)
        #expect(Self.workspaceWindow(visible: false, miniaturized: true).isWorkspaceWindow)
        #expect(!Self.workspaceWindow(visible: false, miniaturized: false).isWorkspaceWindow)
        #expect(!Self.statusBarWindow().isWorkspaceWindow)
        #expect(!Self.utilityPanel().isWorkspaceWindow)

        let normalLevelStatusBar = DockWindowDescriptor(
            className: "NSStatusBarWindow",
            isPanel: false,
            isVisible: true,
            isMiniaturized: false,
            isNormalLevel: true,
            canBecomeMain: true,
            canBecomeKey: true
        )
        #expect(!normalLevelStatusBar.isWorkspaceWindow)

        let popover = DockWindowDescriptor(
            className: "_NSPopoverWindow",
            isPanel: false,
            isVisible: true,
            isMiniaturized: false,
            isNormalLevel: true,
            canBecomeMain: false,
            canBecomeKey: true
        )
        #expect(!popover.isWorkspaceWindow)
    }

    @Test func coordinatorTransitionsPolicyAndReappliesIcon() {
        let defaults = isolatedDefaults()
        let windows = PretendWindows()
        let recorder = PolicyRecorder()
        let coordinator = DockIconCoordinator(
            defaults: defaults,
            windowDescriptors: { _ in windows.items },
            setActivationPolicy: { policy in
                recorder.policies.append(policy)
                return true
            },
            reapplyIcon: { recorder.reapplyCount += 1 },
            shouldApply: { true }
        )

        // Default (.both) stays .regular even with no workspace windows.
        windows.items = [Self.statusBarWindow(), Self.utilityPanel()]
        coordinator.refreshPolicy()
        #expect(coordinator.appliedPolicy == .regular)
        #expect(recorder.policies == [.regular])
        #expect(recorder.reapplyCount == 1)

        // Switching to .whenWindowOpen with only status bar + panel switches to .accessory.
        defaults.set(DockIconMode.whenWindowOpen.rawValue, forKey: DockIconMode.preferenceKey)
        coordinator.refreshPolicy()
        #expect(coordinator.appliedPolicy == .accessory)
        #expect(recorder.policies == [.regular, .accessory])
        #expect(recorder.reapplyCount == 1)

        // Opening a workspace window returns to .regular and reapplies the custom Dock icon.
        windows.items.append(Self.workspaceWindow(visible: true))
        coordinator.refreshPolicy()
        #expect(coordinator.appliedPolicy == .regular)
        #expect(recorder.policies == [.regular, .accessory, .regular])
        #expect(recorder.reapplyCount == 2)

        // Redundant refresh does not re-apply the same policy.
        coordinator.refreshPolicy()
        #expect(recorder.policies.count == 3)

        // Switching to .menuBarOnly stays .accessory even with an open workspace window.
        defaults.set(DockIconMode.menuBarOnly.rawValue, forKey: DockIconMode.preferenceKey)
        coordinator.refreshPolicy()
        #expect(coordinator.appliedPolicy == .accessory)
        #expect(recorder.policies == [.regular, .accessory, .regular, .accessory])
    }

    @Test func coordinatorSkipsPolicyChangesDuringAutomatedRuns() {
        let defaults = isolatedDefaults()
        let recorder = PolicyRecorder()
        let coordinator = DockIconCoordinator(
            defaults: defaults,
            windowDescriptors: { _ in [] },
            setActivationPolicy: { policy in
                recorder.policies.append(policy)
                return true
            },
            shouldApply: { false }
        )
        coordinator.refreshPolicy()
        #expect(coordinator.appliedPolicy == nil)
        #expect(recorder.policies.isEmpty)
        #expect(DockIconCoordinator.isAutomatedRun(), "XCTest / Swift Testing runs must be detected as automated")
    }

    @Test func appDelegateKeepsAppAliveAfterLastWindowClosed() {
        let delegate = AppIconAppearance(defaults: isolatedDefaults()) { _ in }
        #expect(delegate.applicationShouldTerminateAfterLastWindowClosed(NSApplication.shared) == false)
    }

    // MARK: MenuBarIcon & MenuBarSummary

    @Test func menuBarTemplateIconIsMonochromeTemplateImage() {
        let normal = MenuBarIcon.templateImage(hasAttention: false)
        let badged = MenuBarIcon.templateImage(hasAttention: true)
        #expect(normal.isTemplate)
        #expect(badged.isTemplate)
        #expect(normal.size == MenuBarIcon.pointSize)
        #expect(badged.size == MenuBarIcon.pointSize)
    }

    @Test func menuBarSummaryReflectsQuietWorkspace() {
        let store = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
        store.bots = []
        let empty = MenuBarSummary.build(from: store)
        #expect(!empty.hasAttention)
        #expect(empty.attentionCount == 0)
        #expect(empty.statusLine == "No bots yet")

        store.bots = [Bot(name: "Mira", backend: .herdr), Bot(name: "Hidden", backend: .herdr, isHidden: true)]
        let quiet = MenuBarSummary.build(from: store)
        #expect(quiet.visibleBotsCount == 1)
        #expect(!quiet.hasAttention)
        #expect(quiet.statusLine == "All quiet · 1 bot")
    }

    @Test func menuBarSummaryDerivesUnreadApprovalsChoicesActiveBotsAndRunningHelpers() throws {
        let defaults = isolatedDefaults()
        let server = HerdrServer(id: "srv-1", name: "Local", kind: .local, address: "http://127.0.0.1:8787")
        defaults.set(HerdrServerList.json([server]), forKey: HerdrServer.listKey)
        let store = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: defaults)

        let alpha = Bot(name: "Alpha", backend: .herdr, unreadCount: 2)
        let beta = Bot(name: "Beta", backend: .herdr)
        let gamma = Bot(name: "Gamma", backend: .herdr)
        gamma.messages = [
            ChatMessage(role: .assistant, content: "Pick one:\n\n```choices\nDeploy now?\n- Yes\n- Later\n```")
        ]
        let hidden = Bot(name: "Hidden", backend: .herdr, unreadCount: 5, isHidden: true)
        store.bots = [alpha, beta, gamma, hidden]

        // Active bot via live Herdr agent presence.
        let workingAgent = HerdrClient.Agent(
            address: "a1",
            name: alpha.herdrAgentName,
            state: "live",
            createdMs: 1,
            template: nil,
            status: .init(state: "working")
        )
        store.herdrAgentPresence[alpha.id] = HerdrAgentPresence(server: server, agent: workingAgent)

        // Running helpers: 2 live, 1 finished, 1 gone.
        let liveA = HerdrClient.Helper(address: "h1", createdMs: 1, name: "lint", state: "live")
        let liveB = HerdrClient.Helper(address: "h2", createdMs: 2, name: "tests", state: "live")
        let finished = HerdrClient.Helper(address: "h3", createdMs: 3, name: "build", state: "finished")
        let gone = HerdrClient.Helper(address: "h4", createdMs: 4, name: "old", state: "gone")
        store.herdrHelpers[HerdrHelperParent(botID: alpha.id)] = HerdrClient.Helpers(
            core: "local",
            parent: .init(address: "p1", createdMs: 1),
            helpers: [liveA, liveB, finished, gone]
        )

        // Pending approval on Beta.
        let approval = try Self.decodeApproval(id: 42, agent: beta.herdrAgentName)
        store.workspaceApprovalInboxes = [
            server.id: WorkspaceApprovalInbox(
                server: server,
                requests: [beta.herdrAgentName: [approval]],
                unavailable: false
            )
        ]

        let summary = MenuBarSummary.build(from: store)
        #expect(summary.visibleBotsCount == 3)
        #expect(summary.activeBotsCount == 1)
        #expect(summary.runningHelpersCount == 2)
        #expect(summary.pendingApprovalsCount == 1)
        #expect(summary.openChoiceCardsCount == 1)
        #expect(summary.unreadBotsCount == 1)
        #expect(summary.unreadMessagesCount == 2)
        #expect(summary.hasAttention)
        #expect(summary.attentionCount == 3)
        #expect(summary.statusLine == "1 bot active · 2 helpers running · 1 approval waiting")

        // Attention bots ordered: approvals (Beta) -> choices (Gamma) -> unread (Alpha). Hidden excluded.
        #expect(summary.attentionBots.map(\.name) == ["Beta", "Gamma", "Alpha"])
        #expect(summary.attentionBots[0].reason == "1 approval")
        #expect(summary.attentionBots[1].reason == "choice waiting")
        #expect(summary.attentionBots[2].reason == "2 unread")
    }
}
