import Foundation
import SwarmHubCore
import Testing
@testable import AgentApp

/// Cross-platform drift guardrails ensuring macOS and iOS stay aligned on tracked Todos
/// (commit c8b3fb6ec) without reintroducing obsolete Promises/Handoffs UI or dead APIs.
struct CrossPlatformParityTests {
    private static var repoRoot: URL {
        URL(fileURLWithPath: #filePath)
            .deletingLastPathComponent() // AgentAppTests
            .deletingLastPathComponent() // Tests
            .deletingLastPathComponent() // repo root
    }

    private func readRepoFile(_ relativePath: String) throws -> String {
        let url = Self.repoRoot.appendingPathComponent(relativePath)
        return try String(contentsOf: url, encoding: .utf8)
    }

    @MainActor
    @Test func canonicalFleetTodosPayloadMatchesTrackedTodoContract() throws {
        let payload = #"""
        {
          "generated_ms": 1796644800000,
          "promises": [
            {
              "id": 12,
              "bot_id": "bot-1",
              "bot_name": "SwarmHub",
              "text": "Legacy promise",
              "due_ms": 1796646000000,
              "created_ms": 1796640000000,
              "overdue": true
            }
          ],
          "handoffs": [
            {
              "id": 3406,
              "kind": "handoff",
              "state": "accepted",
              "sender_id": "bot-1",
              "sender_name": "SwarmHub",
              "receiver_id": "bot-2",
              "receiver_name": "Builder",
              "text": "Legacy handoff",
              "created_ms": 1796640000000,
              "deadline_ms": null
            }
          ],
          "todos": [
            {
              "id": 10,
              "bot_id": "11111111-1111-1111-1111-111111111111",
              "bot_name": "SwarmHub",
              "title": "Internal helper run",
              "status": "in_progress",
              "source": "helper",
              "helper_launch": 77,
              "helper_name": "flaky-build",
              "created_ms": 1000,
              "updated_ms": 2000
            },
            {
              "id": 11,
              "bot_id": "11111111-1111-1111-1111-111111111111",
              "bot_name": "SwarmHub",
              "title": "Fix iOS build gate",
              "status": "failed",
              "source": "bot",
              "detail": "Simulator SDK missing",
              "created_ms": 1100,
              "updated_ms": 2100
            },
            {
              "id": 12,
              "bot_id": "22222222-2222-2222-2222-222222222222",
              "bot_name": "Builder",
              "title": "Approve Phase 0 parity",
              "status": "in_review",
              "source": "bot",
              "detail": "Ready for 1-tap sign-off",
              "created_ms": 1200,
              "updated_ms": 2200,
              "parent_id": 11,
              "sort_order": 2,
              "depends_on": [11],
              "blocked_by": [11]
            },
            {
              "id": 13,
              "bot_id": "22222222-2222-2222-2222-222222222222",
              "bot_name": "Builder",
              "title": "Cut next build",
              "status": "queued",
              "source": "user",
              "eta": "~10m",
              "created_ms": 1300,
              "updated_ms": 1300
            },
            {
              "id": 14,
              "bot_id": "11111111-1111-1111-1111-111111111111",
              "bot_name": "SwarmHub",
              "title": "Already shipped",
              "status": "done",
              "source": "bot",
              "created_ms": 900,
              "updated_ms": 1200,
              "completed_ms": 1200
            }
          ]
        }
        """#

        let decoded = try JSONDecoder().decode(FleetTodosResponse.self, from: Data(payload.utf8))
        let snapshotMac = try SwarmHubWire.makeDecoder().decode(FleetTodosSnapshot.self, from: Data(payload.utf8))
        let snapshotIOS = try SwarmHubWire.makeSnakeCaseDecoder().decode(FleetTodosSnapshot.self, from: Data(payload.utf8))
        #expect(snapshotMac == snapshotIOS)
        #expect(decoded.trackedTodos == snapshotMac.trackedTodos)
        #expect(decoded.trackedTodos.map(\.id) == [11, 12, 13, 14])
        #expect(decoded.openBadgeCount == 3)
        #expect(snapshotIOS.openBadgeCount == 3)

        let sortedOpen = AppStore.sortedBotTodos(decoded.trackedTodos.filter(\.isOpen))
        #expect(sortedOpen == snapshotIOS.openTrackedTodos)
        #expect(sortedOpen.map(\.id) == [11, 12, 13])
        #expect(sortedOpen[0].parsedStatus == .failed)
        #expect(sortedOpen[1].parsedStatus == .inReview)
        #expect(sortedOpen[1].isApprovalGate)
        #expect(sortedOpen[1].isBlocked)
        #expect(sortedOpen[2].parsedStatus == .queued)
        #expect(sortedOpen[2].isReady)
    }

    @Test func iosTodosRemoveObsoletePromisesAndHandoffsUIAndMatchMacOSContract() throws {
        let coreTodoModels = try readRepoFile("Packages/SwarmHubCore/Sources/SwarmHubCore/TodoModels.swift")
        let iosModels = try readRepoFile("Apps/iOS/SwarmHub/TodoModels.swift")
        let macTodoModels = try readRepoFile("Sources/AgentApp/Models/TodoModels.swift")
        let iosView = try readRepoFile("Apps/iOS/SwarmHub/FleetTodosView.swift")
        let iosStore = try readRepoFile("Apps/iOS/SwarmHub/MobileStore.swift")
        let iosAPI = try readRepoFile("Apps/iOS/SwarmHub/WorkspaceAPI.swift")
        let iosApp = try readRepoFile("Apps/iOS/SwarmHub/SwarmHubApp.swift")
        let macClient = try readRepoFile("Sources/AgentApp/Backends/HerdrClient.swift")
        let macStore = try readRepoFile("Sources/AgentApp/Stores/AppStore+Todos.swift")

        // Dead closePromise API must be absent on both macOS and iOS.
        for (path, source) in [
            ("Apps/iOS/SwarmHub/MobileStore.swift", iosStore),
            ("Apps/iOS/SwarmHub/WorkspaceAPI.swift", iosAPI),
            ("Apps/iOS/SwarmHub/FleetTodosView.swift", iosView),
            ("Sources/AgentApp/Backends/HerdrClient.swift", macClient),
            ("Sources/AgentApp/Stores/AppStore+Todos.swift", macStore),
        ] {
            #expect(!source.contains("closePromise"), "Obsolete closePromise must not exist in \(path)")
        }

        // Shared SwarmHubCore TodoModels must not carry obsolete Promise / Handoff UI models and must define tracked todos.
        for forbidden in ["struct Promise", "struct Handoff", "var promises:", "var handoffs:"] {
            #expect(!coreTodoModels.contains(forbidden), "Obsolete model '\(forbidden)' should not exist in SwarmHubCore TodoModels.swift")
            #expect(!iosModels.contains(forbidden), "Obsolete model '\(forbidden)' should not exist in iOS TodoModels.swift")
        }
        for required in [
            "public struct FleetBotTodo",
            "public struct BotTodoEnvelope",
            "public struct FleetTodosSnapshot",
            "public var trackedTodos: [FleetBotTodo]",
            "public var openBadgeCount: Int",
            "public var isBlocked: Bool",
            "public var isApprovalGate: Bool",
            "public var priorityRank: Int",
            "public mutating func applyTodoUpdate(",
            "public static func sorted(_ todos: [FleetBotTodo])",
        ] {
            #expect(coreTodoModels.contains(required), "SwarmHubCore TodoModels.swift must define '\(required)'")
        }

        // Neither macOS nor iOS may redeclare duplicated FleetBotTodo / BotTodoEnvelope / BotPlaybook models.
        #expect(iosModels.contains("import SwarmHubCore"), "iOS TodoModels.swift must re-export SwarmHubCore")
        #expect(macTodoModels.contains("import SwarmHubCore"), "macOS TodoModels.swift must re-export SwarmHubCore")
        for (path, source) in [
            ("Apps/iOS/SwarmHub/TodoModels.swift", iosModels),
            ("Sources/AgentApp/Models/TodoModels.swift", macTodoModels),
            ("Apps/iOS/SwarmHub/WorkspaceAPI.swift", iosAPI),
        ] {
            #expect(!source.contains("struct FleetBotTodo"), "Duplicated FleetBotTodo must not exist in \(path)")
            #expect(!source.contains("struct BotTodoEnvelope"), "Duplicated BotTodoEnvelope must not exist in \(path)")
            #expect(!source.contains("struct BotPlaybook:"), "Duplicated BotPlaybook must not exist in \(path)")
        }

        // iOS FleetTodosView must have zero obsolete Promise/Handoff tabs/sections/filters,
        // keep tracked todos + Reopen/Dismiss, and NEVER show a person-facing Approve button.
        for forbidden in [
            "case promises",
            "case handoffs",
            "Section(\"Promises\")",
            "Section(\"Hand-offs\")",
            "PromiseRow",
            "HandoffRow",
            "enum Filter",
            "onApprove",
            "Approve",
        ] {
            #expect(!iosView.contains(forbidden), "Forbidden Todos UI '\(forbidden)' must not exist in iOS FleetTodosView.swift")
        }
        for required in [
            "groupedOpenSections()",
            "SharedTodoRowView",
            "SharedTodoSectionHeader",
            "SharedEmptyTodosView",
            "store.updateTodo(",
            "onReopen:",
            "onDismiss:",
        ] {
            #expect(iosView.contains(required), "iOS FleetTodosView.swift missing tracked-todo feature '\(required)'")
        }
        let sharedTodoViews = try readRepoFile("Packages/SwarmHubUI/Sources/SwarmHubUI/SharedTodoViews.swift")
        for required in [
            "isBlocked",
            "onReopen",
            "onDismiss",
            "reopenButton",
            "dismissButton",
        ] {
            #expect(sharedTodoViews.contains(required), "SwarmHubUI SharedTodoViews.swift missing tracked-todo feature '\(required)'")
        }
        #expect(!sharedTodoViews.contains("Button(SwarmHubL10n.tr(\"Approve\")"), "SharedTodoViews must not render a person-facing Approve button")
        #expect(!sharedTodoViews.contains("onApprove"), "SharedTodoViews must not expose onApprove")
        let macFleetTodos = try readRepoFile("Sources/AgentApp/Views/FleetTodosView.swift")
        #expect(!macFleetTodos.contains("onApprove"), "macOS FleetTodosView must not expose onApprove")
        #expect(macFleetTodos.contains("onReopen:") && macFleetTodos.contains("onDismiss:"))
        let macBotTodosPanel = try readRepoFile("Sources/AgentApp/Views/BotTodosPanel.swift")
        #expect(!macBotTodosPanel.contains("title: \"Approve\""), "macOS BotTodosPanel must not render a person-facing Approve button")
        #expect(!macBotTodosPanel.contains("Failed / In review"), "Review by a bot must not ask for the person's attention")
        for key in ["Reopen", "Dismiss", "More"] {
            #expect(SwarmHubL10n.tr(key, locale: "pl") != key, "\(key) needs a translation")
        }
        #expect(!macBotTodosPanel.contains("Needs Approval"), "macOS BotTodosPanel must not label in_review as Needs Approval")

        let domainHelpers = try readRepoFile("Packages/SwarmHubCore/Sources/SwarmHubCore/DomainStateHelpers.swift")
        #expect(domainHelpers.contains("priorityRank"))

        // iOS API & App wiring parity: both macOS and iOS route tracked-todo mutations through SwarmHubCore.
        let coreEndpoints = try readRepoFile("Packages/SwarmHubCore/Sources/SwarmHubCore/SwarmHubEndpoint.swift")
        #expect(coreEndpoints.contains("/api/bots/\\(bot)/todos/\\(todoID)"))
        #expect(coreEndpoints.contains("method: .patch"))
        #expect(iosAPI.contains("coreAPI.updateTodo("))
        #expect(macClient.contains("coreAPI.updateTodo("))
        #expect(iosApp.contains(".badge(store.fleetTodos.openBadgeCount)"))
    }

    @Test func bothMacOSAndIOSUseSharedSwarmHubCoreTransportAndDomainStateHelpers() throws {
        let iosAPI = try readRepoFile("Apps/iOS/SwarmHub/WorkspaceAPI.swift")
        let macClient = try readRepoFile("Sources/AgentApp/Backends/HerdrClient.swift")
        let macMissions = try readRepoFile("Sources/AgentApp/Backends/HerdrMissions.swift")
        let macEmailDraft = try readRepoFile("Sources/AgentApp/Backends/HerdrEmailDraft.swift")
        let macPlaybooksPanel = try readRepoFile("Sources/AgentApp/Views/BotPlaybooksPanel.swift")
        let iosPlaybooksSheet = try readRepoFile("Apps/iOS/SwarmHub/BotRulesPlaybooksSheet.swift")
        let macTodosView = try readRepoFile("Sources/AgentApp/Views/FleetTodosView.swift")
        let iosTodosView = try readRepoFile("Apps/iOS/SwarmHub/FleetTodosView.swift")
        let iosMissionView = try readRepoFile("Apps/iOS/SwarmHub/MissionView.swift")

        // Both transports conform to SwarmHubHTTPTransport and delegate to SwarmHubAPIClient.
        #expect(macClient.contains("extension HerdrClient: SwarmHubHTTPTransport"))
        #expect(iosAPI.contains("extension WorkspaceAPI: SwarmHubHTTPTransport"))
        for requiredCall in [
            "coreAPI.fleetTodos(",
            "coreAPI.listPlaybooks(",
            "coreAPI.upsertPlaybook(",
            "coreAPI.verifyPlaybook(",
            "coreAPI.setPlaybookEnabled(",
            "coreAPI.createTodo(",
            "coreAPI.updateTodo(",
            "coreAPI.dismissTodo(",
        ] {
            #expect(macClient.contains(requiredCall), "macOS HerdrClient must delegate \(requiredCall) to SwarmHubCore")
            #expect(iosAPI.contains(requiredCall), "iOS WorkspaceAPI must delegate \(requiredCall) to SwarmHubCore")
        }

        #expect(macMissions.contains("snakeCaseCoreAPI.mission("))
        #expect(macMissions.contains("MissionPresentation."))
        #expect(iosMissionView.contains("MissionPresentation."))
        #expect(iosAPI.contains("coreAPI.mission("))
        #expect(macEmailDraft.contains("snakeCaseCoreAPI.emailDraft("))
        #expect(macEmailDraft.contains("snakeCaseCoreAPI.sendEmailDraft("))
        #expect(macEmailDraft.contains("snakeCaseCoreAPI.pendingEmailDrafts("))
        #expect(iosAPI.contains("coreAPI.emailDraft("))
        #expect(iosAPI.contains("coreAPI.sendEmailDraft("))
        #expect(iosAPI.contains("coreAPI.pendingEmailDrafts("))

        // Both apps share Playbook partitioning and Todo grouping helpers from SwarmHubCore.
        #expect(macPlaybooksPanel.contains("BotPlaybookPartition"))
        #expect(iosPlaybooksSheet.contains("BotPlaybookPartition"))
        #expect(macTodosView.contains("FleetTodoGrouping.group("))
        #expect(iosTodosView.contains("snapshot.groupedOpenSections()"))
    }

    @Test func iosPreservesLegitimateExchangeRotationAndMeetingHandoffFeatures() throws {
        let exchangeCard = try readRepoFile("Apps/iOS/SwarmHub/BotExchangeCard.swift")
        let transcript = try readRepoFile("Apps/iOS/SwarmHub/Transcript.swift")
        let meetingRecorder = try readRepoFile("Apps/iOS/SwarmHub/MeetingRecorderView.swift")

        #expect(exchangeCard.contains("struct BotExchangeCardView"))
        #expect(exchangeCard.contains("handoff"))
        #expect(transcript.contains("context_rotation"))
        #expect(meetingRecorder.contains("Handoff Bot"))
    }

    @Test func bothMacOSAndIOSConsumePureSwiftSwarmHubCore() throws {
        let rootManifest = try readRepoFile("Package.swift")
        let iosProject = try readRepoFile("Apps/iOS/SwarmHub.xcodeproj/project.pbxproj")

        #expect(rootManifest.contains(#".package(path: "Packages/SwarmHubCore")"#))
        #expect(rootManifest.contains(#".product(name: "SwarmHubCore", package: "SwarmHubCore")"#))
        #expect(rootManifest.contains(#""Packages""#), "Root Package.swift must exclude Packages from AgentApp root target")

        #expect(iosProject.contains("relativePath = ../../Packages/SwarmHubCore;"))
        #expect(iosProject.contains("productName = SwarmHubCore;"))

        // SwarmHubCore must stay pure Swift (no AppKit, UIKit, or SwiftUI imports).
        let coreSourcesDir = Self.repoRoot.appendingPathComponent("Packages/SwarmHubCore/Sources/SwarmHubCore")
        let files = try FileManager.default.contentsOfDirectory(at: coreSourcesDir, includingPropertiesForKeys: nil)
            .filter { $0.pathExtension == "swift" }
        #expect(!files.isEmpty)
        for file in files {
            let text = try String(contentsOf: file, encoding: .utf8)
            for forbidden in ["import AppKit", "import UIKit", "import SwiftUI"] {
                #expect(!text.contains(forbidden), "SwarmHubCore/\(file.lastPathComponent) must stay pure Swift (found \(forbidden))")
            }
        }
    }

    @Test func bothMacOSAndIOSConsumePureSwiftUISwarmHubUIAndShareComponents() throws {
        let rootManifest = try readRepoFile("Package.swift")
        let iosProject = try readRepoFile("Apps/iOS/SwarmHub.xcodeproj/project.pbxproj")

        // Root Package.swift wires Packages/SwarmHubUI into both AgentApp and AgentAppTests.
        #expect(rootManifest.contains(#".package(path: "Packages/SwarmHubUI")"#))
        let swarmHubUIProductMatches = rootManifest.components(separatedBy: #".product(name: "SwarmHubUI", package: "SwarmHubUI")"#).count - 1
        #expect(swarmHubUIProductMatches >= 2, "Root Package.swift must link SwarmHubUI on both AgentApp and AgentAppTests")

        // iOS project links SwarmHubUI ONLY on SwarmHub app target (not duplicated on SwarmHubTests).
        #expect(iosProject.contains("relativePath = ../../Packages/SwarmHubUI;"))
        #expect(iosProject.contains("productName = SwarmHubUI;"))
        let iosFrameworksLinkCount = iosProject.components(separatedBy: "SwarmHubUI in Frameworks").count - 1
        #expect(iosFrameworksLinkCount == 2, "SwarmHubUI in Frameworks should appear only once in PBXBuildFile and once in SwarmHub app Frameworks build phase (not SwarmHubTests)")

        if let testsTargetRange = iosProject.range(of: "name = SwarmHubTests;") {
            let suffix = String(iosProject[testsTargetRange.lowerBound...])
            if let endRange = suffix.range(of: "productType =") {
                let testsTargetBlock = String(suffix[..<endRange.upperBound])
                #expect(!testsTargetBlock.contains("SwarmHubUI"), "SwarmHubTests must not duplicate static linkage on SwarmHubUI")
                #expect(!testsTargetBlock.contains("SwarmHubCore"), "SwarmHubTests must not duplicate static linkage on SwarmHubCore")
            }
        }

        // SwarmHubUI must stay pure SwiftUI + Foundation (no AppKit or UIKit imports).
        let uiSourcesDir = Self.repoRoot.appendingPathComponent("Packages/SwarmHubUI/Sources/SwarmHubUI")
        let uiFiles = try FileManager.default.contentsOfDirectory(at: uiSourcesDir, includingPropertiesForKeys: nil)
            .filter { $0.pathExtension == "swift" }
        #expect(!uiFiles.isEmpty)
        for file in uiFiles {
            let text = try String(contentsOf: file, encoding: .utf8)
            for forbidden in ["import AppKit", "import UIKit"] {
                #expect(!text.contains(forbidden), "SwarmHubUI/\(file.lastPathComponent) must stay pure SwiftUI + Foundation (found \(forbidden))")
            }
        }

        // Both macOS and iOS FleetTodosView, BotExchangeCard, and Playbook views import/use SwarmHubUI components.
        let macTodosView = try readRepoFile("Sources/AgentApp/Views/FleetTodosView.swift")
        let macBotTodosPanel = try readRepoFile("Sources/AgentApp/Views/BotTodosPanel.swift")
        let iosTodosView = try readRepoFile("Apps/iOS/SwarmHub/FleetTodosView.swift")
        let macExchangeCard = try readRepoFile("Sources/AgentApp/Views/BotExchangeCard.swift")
        let iosExchangeCard = try readRepoFile("Apps/iOS/SwarmHub/BotExchangeCard.swift")
        let macPlaybooksPanel = try readRepoFile("Sources/AgentApp/Views/BotPlaybooksPanel.swift")
        let iosPlaybooksSheet = try readRepoFile("Apps/iOS/SwarmHub/BotRulesPlaybooksSheet.swift")

        for (path, source, requiredTokens) in [
            ("Sources/AgentApp/Views/FleetTodosView.swift", macTodosView, ["import SwarmHubUI", "SharedTodoRowView", "SharedTodoSectionHeader", "SharedEmptyTodosView"]),
            ("Sources/AgentApp/Views/BotTodosPanel.swift", macBotTodosPanel, ["import SwarmHubUI", "SharedTodoSectionHeader", "SharedTodoTreeRow", "SharedTodoStatusBadge"]),
            ("Apps/iOS/SwarmHub/FleetTodosView.swift", iosTodosView, ["import SwarmHubUI", "SharedTodoRowView", "SharedTodoSectionHeader", "SharedEmptyTodosView"]),
            ("Sources/AgentApp/Views/BotExchangeCard.swift", macExchangeCard, ["import SwarmHubUI", "SharedBotExchangeCard", "SharedBotExchangeDeliveryBadge", "SharedBotExchangeFallbackAvatar"]),
            ("Apps/iOS/SwarmHub/BotExchangeCard.swift", iosExchangeCard, ["import SwarmHubUI", "SharedBotExchangeCard", "SharedBotExchangeDeliveryBadge", "SharedBotExchangeFallbackAvatar"]),
            ("Sources/AgentApp/Views/BotPlaybooksPanel.swift", macPlaybooksPanel, ["import SwarmHubUI", "SharedPlaybookRowView", "SharedPlaybookSectionHeader"]),
            ("Apps/iOS/SwarmHub/BotRulesPlaybooksSheet.swift", iosPlaybooksSheet, ["import SwarmHubUI", "SharedPlaybookRowView", "SharedPlaybookSectionHeader"]),
        ] {
            for token in requiredTokens {
                #expect(source.contains(token), "\(path) must use shared SwarmHubUI token '\(token)'")
            }
        }

        // Duplicated private iOS todo row struct must be removed now that SharedTodoRowView is shared.
        #expect(!iosTodosView.contains("struct BotTodoRow"))
    }

    @Test func messageBoardIsSharedReadOnlyAndAlignedAcrossMacOSAndIOS() throws {
        let coreModels = try readRepoFile("Packages/SwarmHubCore/Sources/SwarmHubCore/MessageBoardModels.swift")
        let coreEndpoints = try readRepoFile("Packages/SwarmHubCore/Sources/SwarmHubCore/SwarmHubEndpoint.swift")
        let coreClient = try readRepoFile("Packages/SwarmHubCore/Sources/SwarmHubCore/SwarmHubAPIClient.swift")
        let sharedViews = try readRepoFile("Packages/SwarmHubUI/Sources/SwarmHubUI/SharedMessageBoardViews.swift")
        let macClient = try readRepoFile("Sources/AgentApp/Backends/HerdrClient.swift")
        let macView = try readRepoFile("Sources/AgentApp/Views/FleetMessageBoardView.swift")
        let macSidebar = try readRepoFile("Sources/AgentApp/Views/SidebarView.swift")
        let iosAPI = try readRepoFile("Apps/iOS/SwarmHub/WorkspaceAPI.swift")
        let iosView = try readRepoFile("Apps/iOS/SwarmHub/FleetMessageBoardView.swift")
        let iosApp = try readRepoFile("Apps/iOS/SwarmHub/SwarmHubApp.swift")

        // Shared models, endpoints, and read-only API calls exist in SwarmHubCore.
        #expect(coreModels.contains("public struct FleetBoardEntry"))
        #expect(coreModels.contains("public enum FleetBoardGrouping"))
        #expect(coreModels.contains("collapsedByDefault: Bool { self == .closed }"))
        #expect(coreEndpoints.contains("/api/fleet/board"))
        #expect(coreEndpoints.contains("func fleetBoardEntry(id: Int64)"))
        #expect(coreClient.contains("func fleetBoard("))
        #expect(coreClient.contains("func fleetBoardEntry(id: Int64)"))

        // Both macOS and iOS delegate board API calls to SwarmHubCore and use SwarmHubUI views.
        for requiredCall in ["coreAPI.fleetBoard(", "coreAPI.fleetBoardEntry("] {
            #expect(macClient.contains(requiredCall), "macOS HerdrClient must delegate \(requiredCall) to SwarmHubCore")
            #expect(iosAPI.contains(requiredCall), "iOS WorkspaceAPI must delegate \(requiredCall) to SwarmHubCore")
        }
        for (path, source) in [
            ("Sources/AgentApp/Views/FleetMessageBoardView.swift", macView),
            ("Apps/iOS/SwarmHub/FleetMessageBoardView.swift", iosView),
        ] {
            for token in ["import SwarmHubUI", "SharedMessageBoardListView", "SharedMessageBoardDetailView"] {
                #expect(source.contains(token), "\(path) must use shared token '\(token)'")
            }
        }
        #expect(macSidebar.contains("SidebarMessageBoardButton"))
        #expect(iosApp.contains("FleetMessageBoardView("))

        // Strictly read-only: no mutation actions or Approve buttons in shared or platform board views.
        for (path, source) in [
            ("Packages/SwarmHubUI/Sources/SwarmHubUI/SharedMessageBoardViews.swift", sharedViews),
            ("Sources/AgentApp/Views/FleetMessageBoardView.swift", macView),
            ("Apps/iOS/SwarmHub/FleetMessageBoardView.swift", iosView),
        ] {
            for forbidden in ["onClaim", "onRelease", "onClose", "onAssign", "onApprove", "board_claim", "board_close"] {
                #expect(!source.contains(forbidden), "Message board must be read-only: found '\(forbidden)' in \(path)")
            }
        }

        // Urgent and Overdue badges must be rendered as text, not only colour.
        #expect(sharedViews.contains(#"SwarmHubL10n.tr("Urgent")"#))
        #expect(sharedViews.contains(#"SwarmHubL10n.tr("Overdue")"#))

        // Key board strings must be translated across locales.
        for key in ["Waiting", "Claimed", "Closed", "Urgent", "Overdue"] {
            #expect(SwarmHubL10n.tr(key, locale: "pl") != key, "\(key) needs a Polish translation")
        }
        #expect(L10n.tr("Message board", locale: "pl") != "Message board")
    }
}
