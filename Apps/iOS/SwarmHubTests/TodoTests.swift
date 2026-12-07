import Foundation
import Testing
@testable import SwarmHub

@Test func fleetTodosSnapshotDecodesFullContract() throws {
    let json = """
    {
      "generated_ms": 1796644800000,
      "promises": [
        {
          "id": 12,
          "bot_id": "bot-1",
          "bot_name": "SwarmHub",
          "text": "Send release notes",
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
          "text": "Cut iOS build",
          "created_ms": 1796640000000,
          "deadline_ms": null
        }
      ],
      "goals": [
        {
          "id": 7,
          "bot_id": "bot-2",
          "bot_name": "Builder",
          "objective": "Ship Todo UI",
          "state": "running",
          "pause": null,
          "detail": "Implementing views",
          "updated_ms": 1796640000000
        }
      ],
      "checkins": [
        {
          "id": 66,
          "bot_id": "bot-1",
          "bot_name": "SwarmHub",
          "text": "Morning standup",
          "schedule": "every day at 09:05",
          "next_ms": 1796702700000
        }
      ],
      "live_checklists": [
        {
          "bot_id": "bot-2",
          "bot_name": "Builder",
          "launch_key": "core1:t1:1234",
          "steps": [
            { "title": "Add models", "status": "done" },
            { "title": "Build release", "status": "in_progress" }
          ]
        }
      ]
    }
    """

    let snapshot = try WorkspaceAPI.decoder.decode(FleetTodosSnapshot.self, from: Data(json.utf8))
    #expect(snapshot.generatedMs == 1796644800000)
    #expect(snapshot.promises.count == 1)
    #expect(snapshot.promises[0].id == 12)
    #expect(snapshot.promises[0].botId == "bot-1")
    #expect(snapshot.promises[0].botName == "SwarmHub")
    #expect(snapshot.promises[0].dueMs == 1796646000000)
    #expect(snapshot.promises[0].overdue == true)

    #expect(snapshot.handoffs.count == 1)
    #expect(snapshot.handoffs[0].id == 3406)
    #expect(snapshot.handoffs[0].senderId == "bot-1")
    #expect(snapshot.handoffs[0].receiverName == "Builder")
    #expect(snapshot.handoffs[0].deadlineMs == nil)

    #expect(snapshot.goals.count == 1)
    #expect(snapshot.goals[0].objective == "Ship Todo UI")
    #expect(snapshot.goals[0].pause == nil)
    #expect(snapshot.goals[0].detail == "Implementing views")

    #expect(snapshot.checkins.count == 1)
    #expect(snapshot.checkins[0].schedule == "every day at 09:05")
    #expect(snapshot.checkins[0].nextMs == 1796702700000)

    #expect(snapshot.liveChecklists.count == 1)
    #expect(snapshot.liveChecklists[0].id == "bot-2:core1:t1:1234")
    #expect(snapshot.liveChecklists[0].steps.count == 2)

    // Badge count sums open promises + active handoffs + active goals + live checklists (1 + 1 + 1 + 1 = 4).
    #expect(snapshot.badgeCount == 4)
    #expect(!snapshot.isEmpty)
}

@Test func fleetTodosSnapshotHandlesEmptyAndMissingSections() throws {
    let empty = try WorkspaceAPI.decoder.decode(FleetTodosSnapshot.self, from: Data("{}".utf8))
    #expect(empty.generatedMs == 0)
    #expect(empty.promises.isEmpty)
    #expect(empty.handoffs.isEmpty)
    #expect(empty.goals.isEmpty)
    #expect(empty.checkins.isEmpty)
    #expect(empty.liveChecklists.isEmpty)
    #expect(empty.badgeCount == 0)
    #expect(empty.isEmpty)
}

@Test func todoStepStatusesAndSummaryHelpers() throws {
    let json = """
    [
      { "title": "Fetch branch", "status": "done" },
      { "title": "Run tests", "status": "done" },
      { "title": "Build release", "status": "in_progress" },
      { "title": "Upload binary", "status": "pending" }
    ]
    """
    let steps = try WorkspaceAPI.decoder.decode([TodoStep].self, from: Data(json.utf8))
    #expect(steps.completedCount == 2)
    #expect(steps.hasInProgress)
    #expect(!steps.hasFailed)
    #expect(!steps.allFinished)
    #expect(steps.summaryLine == "2/4 · Build release")
    #expect(steps[0].status.isDone && steps[0].status.isTerminal)
    #expect(!steps[2].status.isDone && !steps[2].status.isTerminal)
    #expect(steps[2].status.symbolName == "circle.inset.filled")
    #expect(steps[3].status.symbolName == "circle")

    let allDone: [TodoStep] = [
        TodoStep(title: "One", status: .done),
        TodoStep(title: "Two", status: .skipped),
    ]
    #expect(allDone.allFinished)
    #expect(allDone.summaryLine == "1/2 · All done")

    let unknownStatus = try WorkspaceAPI.decoder.decode(TodoStep.self, from: Data(#"{"title":"Future","status":"mystery"}"#.utf8))
    #expect(unknownStatus.status == .pending)
}

@Test func draftPreviewDecodesWithAndWithoutSteps() throws {
    let withSteps = try WorkspaceAPI.decoder.decode(DraftPreview.self, from: Data("""
    {
      "draft": { "text": "Working on it..." },
      "tools": [{ "name": "bash", "state": "running" }],
      "steps": [
        { "title": "Inspect API", "status": "done" },
        { "title": "Write views", "status": "in_progress" }
      ]
    }
    """.utf8))
    #expect(withSteps.draft?.text == "Working on it...")
    #expect(withSteps.steps.count == 2)
    #expect(withSteps.steps.summaryLine == "1/2 · Write views")

    let withoutSteps = try WorkspaceAPI.decoder.decode(DraftPreview.self, from: Data("""
    {
      "draft": { "text": "Plain draft" },
      "tools": []
    }
    """.utf8))
    #expect(withoutSteps.draft?.text == "Plain draft")
    #expect(withoutSteps.steps.isEmpty)

    let nullSteps = try WorkspaceAPI.decoder.decode(DraftPreview.self, from: Data("""
    {
      "draft": null,
      "steps": null
    }
    """.utf8))
    #expect(nullSteps.draft == nil)
    #expect(nullSteps.steps.isEmpty)
}
