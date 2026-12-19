import Foundation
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
        #expect(decoded.trackedTodos.map(\.id) == [11, 12, 13, 14])
        #expect(decoded.openBadgeCount == 3)

        let sortedOpen = AppStore.sortedBotTodos(decoded.trackedTodos.filter(\.isOpen))
        #expect(sortedOpen.map(\.id) == [11, 12, 13])
        #expect(sortedOpen[0].parsedStatus == .failed)
        #expect(sortedOpen[1].parsedStatus == .inReview)
        #expect(sortedOpen[1].isApprovalGate)
        #expect(sortedOpen[1].isBlocked)
        #expect(sortedOpen[2].parsedStatus == .queued)
        #expect(sortedOpen[2].isReady)
    }

    @Test func iosTodosRemoveObsoletePromisesAndHandoffsUIAndMatchMacOSContract() throws {
        let iosModels = try readRepoFile("Apps/iOS/SwarmHub/TodoModels.swift")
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

        // iOS TodoModels must not carry obsolete Promise / Handoff UI models and must decode tracked FleetBotTodo items.
        for forbidden in ["struct Promise", "struct Handoff", "var promises:", "var handoffs:"] {
            #expect(!iosModels.contains(forbidden), "Obsolete model '\(forbidden)' should not exist in iOS TodoModels.swift")
        }
        for required in [
            "struct FleetBotTodo",
            "struct BotTodoEnvelope",
            "var trackedTodos: [FleetBotTodo]",
            "var openBadgeCount: Int",
            "var isBlocked: Bool",
            "var isApprovalGate: Bool",
            "var priorityRank: Int",
            "mutating func applyTodoUpdate(",
        ] {
            #expect(iosModels.contains(required), "iOS TodoModels.swift must define '\(required)' for macOS parity")
        }

        // Every snake_case key on macOS FleetBotTodo must map cleanly to iOS CodingKeys under .convertFromSnakeCase.
        let requiredCamelKeys = [
            "case id",
            "case botID = \"botId\"",
            "case botName",
            "case title",
            "case status",
            "case source",
            "case helperLaunch",
            "case helperName",
            "case eta",
            "case detail",
            "case createdMs",
            "case updatedMs",
            "case completedMs",
            "case parentID = \"parentId\"",
            "case sortOrder",
            "case dependsOn",
            "case blockedBy",
        ]
        for key in requiredCamelKeys {
            #expect(iosModels.contains(key), "iOS FleetBotTodo.CodingKeys missing '\(key)'")
        }

        // iOS FleetTodosView must have zero obsolete Promise/Handoff tabs/sections/filters and support tracked todos + 1-tap Approve.
        for forbidden in [
            "case promises",
            "case handoffs",
            "Section(\"Promises\")",
            "Section(\"Hand-offs\")",
            "PromiseRow",
            "HandoffRow",
            "enum Filter",
        ] {
            #expect(!iosView.contains(forbidden), "Obsolete Todos UI '\(forbidden)' must not exist in iOS FleetTodosView.swift")
        }
        for required in [
            "priorityRank",
            "isBlocked",
            "isApprovalGate",
            "Button(\"Approve\"",
            "store.updateTodo(",
        ] {
            #expect(iosView.contains(required), "iOS FleetTodosView.swift missing tracked-todo feature '\(required)'")
        }

        // iOS API & App wiring parity.
        #expect(iosAPI.contains("/api/bots/\\(Self.segment(botID))/todos/\\(todoID)"))
        #expect(iosAPI.contains("method: \"PATCH\""))
        #expect(iosApp.contains(".badge(store.fleetTodos.openBadgeCount)"))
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
}
