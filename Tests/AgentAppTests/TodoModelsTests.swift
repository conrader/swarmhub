import Foundation
import Testing
@testable import AgentApp

@Test func previewDecodesWithSteps() throws {
    let json = #"""
    {
      "draft": { "text": "Working on release..." },
      "tools": [{ "seq": 1, "tool": "TodoWrite", "detail": "update", "finished": true, "failed": false }],
      "steps": [
        { "title": "Update models", "status": "done" },
        { "title": "Build release", "status": "in_progress" },
        { "title": "Run tests", "status": "pending" }
      ]
    }
    """#
    let decoder = JSONDecoder()
    decoder.keyDecodingStrategy = .convertFromSnakeCase
    let preview = try decoder.decode(HerdrClient.Preview.self, from: Data(json.utf8))
    #expect(preview.draft?.text == "Working on release...")
    #expect(preview.tools?.count == 1)
    #expect(preview.steps == [
        HerdrTodoStep(title: "Update models", status: "done"),
        HerdrTodoStep(title: "Build release", status: "in_progress"),
        HerdrTodoStep(title: "Run tests", status: "pending")
    ])
}

@Test func previewDecodesWithoutStepsOnOlderServers() throws {
    let json = #"""
    {
      "draft": { "text": "Partial answer" },
      "tools": []
    }
    """#
    let decoder = JSONDecoder()
    decoder.keyDecodingStrategy = .convertFromSnakeCase
    let preview = try decoder.decode(HerdrClient.Preview.self, from: Data(json.utf8))
    #expect(preview.draft?.text == "Partial answer")
    #expect(preview.tools?.isEmpty == true)
    #expect(preview.steps == nil)
}

@Test func fleetTodosResponseDecodesFullPayload() throws {
    let json = #"""
    {
      "generated_ms": 1796644800000,
      "promises": [
        {
          "id": 12,
          "bot_id": "11111111-1111-1111-1111-111111111111",
          "bot_name": "SwarmHub",
          "text": "Send nightly report",
          "due_ms": 1796646000000,
          "created_ms": 1796640000000,
          "overdue": false
        }
      ],
      "handoffs": [
        {
          "id": 3406,
          "kind": "handoff",
          "state": "accepted",
          "sender_id": "11111111-1111-1111-1111-111111111111",
          "sender_name": "SwarmHub",
          "receiver_id": "22222222-2222-2222-2222-222222222222",
          "receiver_name": "Builder",
          "text": "Verify macOS build",
          "created_ms": 1796640000000,
          "deadline_ms": null
        }
      ],
      "goals": [
        {
          "id": 7,
          "bot_id": "22222222-2222-2222-2222-222222222222",
          "bot_name": "Builder",
          "objective": "Ship Wave 3",
          "state": "running",
          "pause": null,
          "detail": "Waiting on checks",
          "updated_ms": 1796640000000
        }
      ],
      "checkins": [
        {
          "id": 66,
          "bot_id": "11111111-1111-1111-1111-111111111111",
          "bot_name": "SwarmHub",
          "text": "Morning triage",
          "schedule": "every day at 09:05",
          "next_ms": 1796702700000
        }
      ],
      "live_checklists": [
        {
          "bot_id": "22222222-2222-2222-2222-222222222222",
          "bot_name": "Builder",
          "launch_key": "t1:1796640000000",
          "steps": [
            { "title": "Compile app", "status": "done" },
            { "title": "Run test suite", "status": "in_progress" }
          ]
        }
      ]
    }
    """#
    let response = try JSONDecoder().decode(FleetTodosResponse.self, from: Data(json.utf8))
    #expect(response.generatedMs == 1796644800000)
    #expect(response.promises.count == 1)
    #expect(response.promises[0].id == 12)
    #expect(response.promises[0].botName == "SwarmHub")
    #expect(response.promises[0].dueMs == 1796646000000)
    #expect(response.promises[0].overdue == false)

    #expect(response.handoffs.count == 1)
    #expect(response.handoffs[0].id == 3406)
    #expect(response.handoffs[0].senderName == "SwarmHub")
    #expect(response.handoffs[0].receiverName == "Builder")
    #expect(response.handoffs[0].deadlineMs == nil)

    #expect(response.goals.count == 1)
    #expect(response.goals[0].objective == "Ship Wave 3")
    #expect(response.goals[0].pause == nil)

    #expect(response.checkins.count == 1)
    #expect(response.checkins[0].schedule == "every day at 09:05")
    #expect(response.checkins[0].nextMs == 1796702700000)

    #expect(response.liveChecklists.count == 1)
    #expect(response.liveChecklists[0].launchKey == "t1:1796640000000")
    #expect(response.liveChecklists[0].doneCount == 1)
    #expect(response.liveChecklists[0].totalCount == 2)
    #expect(response.liveChecklists[0].activeTitle == "Run test suite")

    // openBadgeCount = 1 promise + 1 handoff + 1 goal + 1 non-empty live checklist (checkins excluded).
    #expect(response.openBadgeCount == 4)
    #expect(response.isEmpty == false)
}

@Test func todoChecklistProgressAndOpenBadgeCountHelpers() throws {
    let steps: [HerdrTodoStep] = [
        .init(title: "Step 1", status: "done"),
        .init(title: "Step 2", status: "done"),
        .init(title: "Step 3", status: "in_progress"),
        .init(title: "Step 4", status: "skipped"),
        .init(title: "Step 5", status: "failed"),
        .init(title: "Step 6", status: "pending")
    ]
    #expect(steps.doneCount == 2)
    #expect(steps.totalCount == 6)
    #expect(steps.activeTitle == "Step 3")
    #expect(steps[0].parsedStatus == .done)
    #expect(steps[2].parsedStatus == .inProgress)
    #expect(steps[3].parsedStatus == .skipped)
    #expect(steps[4].parsedStatus == .failed)
    #expect(steps[5].parsedStatus == .pending)

    let finishedSteps: [HerdrTodoStep] = [
        .init(title: "Done 1", status: "done"),
        .init(title: "Done 2", status: "done")
    ]
    #expect(finishedSteps.doneCount == 2)
    #expect(finishedSteps.totalCount == 2)
    #expect(finishedSteps.activeTitle == nil)

    let emptyChecklist = FleetLiveChecklist(botID: "b1", botName: "Bot", launchKey: "k1", steps: [])
    let response = FleetTodosResponse(
        generatedMs: 1,
        promises: [],
        handoffs: [],
        goals: [],
        checkins: [
            FleetCheckinTodo(id: 1, botID: "b1", botName: "Bot", text: "Ping", schedule: "daily", nextMs: nil)
        ],
        liveChecklists: [emptyChecklist]
    )
    #expect(response.openBadgeCount == 0)
    #expect(response.isEmpty == false)

    let emptyResponse = try JSONDecoder().decode(FleetTodosResponse.self, from: Data("{}".utf8))
    #expect(emptyResponse.openBadgeCount == 0)
    #expect(emptyResponse.isEmpty == true)
}

@Test func turnFollowerDeduplicatesChecklistSteps() {
    var follower = HerdrTurnFollower(after: 0)
    let first = [HerdrTodoStep(title: "Build", status: "in_progress")]
    follower.take(steps: first)
    follower.take(steps: first)
    #expect(follower.drain() == [.checklist(first)])

    let second = [
        HerdrTodoStep(title: "Build", status: "done"),
        HerdrTodoStep(title: "Test", status: "in_progress")
    ]
    follower.take(steps: second)
    #expect(follower.drain() == [.checklist(second)])

    let decoded = HerdrEvent.decode(
        name: "steps",
        data: #"[{"title":"Build","status":"done"},{"title":"Test","status":"in_progress"}]"#
    )
    #expect(decoded == .steps(second))
}

@Test func fleetTodosResponseDecodesTodosAndStaysBackwardCompatible() throws {
    // 1. Legacy payload omitting `todos` decodes cleanly with `todos == []`.
    let legacyJSON = #"""
    {
      "generated_ms": 1796644800000,
      "promises": [],
      "handoffs": [],
      "goals": [],
      "checkins": [],
      "live_checklists": []
    }
    """#
    let legacy = try JSONDecoder().decode(FleetTodosResponse.self, from: Data(legacyJSON.utf8))
    #expect(legacy.todos.isEmpty)
    #expect(legacy.openBadgeCount == 0)
    #expect(legacy.isEmpty)

    // 2. New payload with failed, in_progress, queued, and done todos.
    let fullJSON = #"""
    {
      "generated_ms": 1796644800000,
      "promises": [],
      "handoffs": [],
      "goals": [],
      "checkins": [],
      "live_checklists": [],
      "todos": [
        {
          "id": 10,
          "bot_id": "11111111-1111-1111-1111-111111111111",
          "bot_name": "SwarmHub",
          "title": "Fix flaky build",
          "status": "failed",
          "source": "helper",
          "helper_launch": 77,
          "helper_name": "flaky-build",
          "eta": null,
          "detail": "Timed out after 30m without answering",
          "created_ms": 1000,
          "updated_ms": 2000,
          "completed_ms": null
        },
        {
          "id": 11,
          "bot_id": "11111111-1111-1111-1111-111111111111",
          "bot_name": "SwarmHub",
          "title": "Verify review sign-off",
          "status": "in_review",
          "source": "helper",
          "helper_launch": 79,
          "helper_name": "review-gate",
          "eta": null,
          "detail": "Awaiting review",
          "created_ms": 1400,
          "updated_ms": 1550,
          "completed_ms": null
        },
        {
          "id": 12,
          "bot_id": "11111111-1111-1111-1111-111111111111",
          "bot_name": "SwarmHub",
          "title": "Smooth scroll buffer",
          "status": "in_progress",
          "source": "helper",
          "helper_launch": 78,
          "helper_name": "smooth-scroll",
          "eta": null,
          "detail": null,
          "created_ms": 1500,
          "updated_ms": 1500,
          "completed_ms": null
        },
        {
          "id": 13,
          "bot_id": "11111111-1111-1111-1111-111111111111",
          "bot_name": "SwarmHub",
          "title": "Cut v0.8.166",
          "status": "queued",
          "source": "user",
          "helper_launch": null,
          "helper_name": null,
          "eta": "~10m",
          "detail": null,
          "created_ms": 1600,
          "updated_ms": 1600,
          "completed_ms": null
        },
        {
          "id": 14,
          "bot_id": "11111111-1111-1111-1111-111111111111",
          "bot_name": "SwarmHub",
          "title": "Already shipped",
          "status": "done",
          "source": "bot",
          "helper_launch": null,
          "helper_name": null,
          "eta": null,
          "detail": "Verified by review (PASS)",
          "created_ms": 900,
          "updated_ms": 1200,
          "completed_ms": 1200
        }
      ]
    }
    """#
    let response = try JSONDecoder().decode(FleetTodosResponse.self, from: Data(fullJSON.utf8))
    #expect(response.todos.count == 5)
    #expect(response.todos[0].parsedStatus == .failed)
    #expect(response.todos[0].parsedSource == .helper)
    #expect(response.todos[0].helperName == "flaky-build")
    #expect(response.todos[0].mentionToken == "#helper-flaky-build")
    #expect(response.todos[0].detail == "Timed out after 30m without answering")
    #expect(response.todos[1].parsedStatus == .inReview)
    #expect(response.todos[1].isInReview)
    #expect(response.todos[1].isOpen)
    #expect(response.todos[1].mentionToken == "#helper-review-gate")
    #expect(response.todos[1].detail == "Awaiting review")
    #expect(response.todos[0].priorityRank < response.todos[1].priorityRank)
    #expect(response.todos[1].priorityRank < response.todos[2].priorityRank)
    #expect(response.todos[2].mentionToken == "#helper-smooth-scroll")
    #expect(response.todos[3].mentionToken == "#todo-13")
    #expect(response.todos[3].eta == "~10m")
    #expect(response.todos[4].isDone)
    #expect(!response.todos[4].isOpen)
    // openBadgeCount includes failed + in_review + in_progress + queued (4), excluding done!
    #expect(response.openBadgeCount == 4)
    #expect(!response.isEmpty)
}
