import Foundation
import Testing
@testable import SwarmHub

@Test func fleetTodosSnapshotDecodesTrackedTodosAndIgnoresLegacySections() throws {
    // Matches the exact `/api/fleet/todos` server contract decoded by macOS `FleetTodosResponse`.
    // Legacy keys (`promises`, `handoffs`, `goals`, `checkins`, `live_checklists`) are ignored
    // and never contribute to `openBadgeCount` or `trackedTodos`.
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
          "eta": null,
          "detail": "Should be excluded from trackedTodos",
          "created_ms": 1000,
          "updated_ms": 2000,
          "completed_ms": null
        },
        {
          "id": 11,
          "bot_id": "11111111-1111-1111-1111-111111111111",
          "bot_name": "SwarmHub",
          "title": "Fix iOS build gate",
          "status": "failed",
          "source": "bot",
          "helper_launch": null,
          "helper_name": null,
          "eta": null,
          "detail": "Xcode simulator SDK missing",
          "created_ms": 1100,
          "updated_ms": 2100,
          "completed_ms": null
        },
        {
          "id": 12,
          "bot_id": "22222222-2222-2222-2222-222222222222",
          "bot_name": "Builder",
          "title": "Approve Phase 0 parity",
          "status": "in_review",
          "source": "bot",
          "helper_launch": null,
          "helper_name": null,
          "eta": null,
          "detail": "Ready for 1-tap sign-off",
          "created_ms": 1200,
          "updated_ms": 2200,
          "completed_ms": null,
          "parent_id": 11,
          "sort_order": 2,
          "depends_on": [11],
          "blocked_by": [11]
        },
        {
          "id": 13,
          "bot_id": "22222222-2222-2222-2222-222222222222",
          "bot_name": "Builder",
          "title": "Cut v0.8.239",
          "status": "queued",
          "source": "user",
          "helper_launch": null,
          "helper_name": null,
          "eta": "~10m",
          "detail": null,
          "created_ms": 1300,
          "updated_ms": 1300,
          "completed_ms": null,
          "depends_on": [12],
          "blocked_by": []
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
          "detail": "Verified",
          "created_ms": 900,
          "updated_ms": 1200,
          "completed_ms": 1200
        }
      ]
    }
    """

    let snapshot = try WorkspaceAPI.decoder.decode(FleetTodosSnapshot.self, from: Data(json.utf8))
    #expect(snapshot.generatedMs == 1796644800000)
    #expect(snapshot.todos.count == 5)
    // Helper todo (#10) is excluded from trackedTodos.
    #expect(snapshot.trackedTodos.map(\.id) == [11, 12, 13, 14])
    // Open tracked todos: #11 (failed), #12 (in_review), #13 (queued). #14 is done, #10 is helper.
    #expect(snapshot.openBadgeCount == 3)
    #expect(snapshot.openTrackedTodos.map(\.id) == [11, 12, 13])
    #expect(!snapshot.isEmpty)

    let failed = try #require(snapshot.trackedTodos.first { $0.id == 11 })
    #expect(failed.parsedStatus == .failed)
    #expect(failed.botID == "11111111-1111-1111-1111-111111111111")
    #expect(failed.statusLabel == "Failed")
    #expect(failed.symbolName == "exclamationmark.triangle.fill")
    #expect(failed.mentionToken == "#todo-11")
    #expect(!failed.isApprovalGate)

    let review = try #require(snapshot.trackedTodos.first { $0.id == 12 })
    #expect(review.parsedStatus == .inReview)
    #expect(review.isApprovalGate)
    #expect(review.parentID == 11)
    #expect(review.sortOrder == 2)
    #expect(review.dependsOn == [11])
    #expect(review.blockedBy == [11])
    #expect(review.isBlocked)
    #expect(!review.isReady)
    #expect(review.statusLabel == "In review")
    #expect(review.symbolName == "checkmark.shield")

    let queued = try #require(snapshot.trackedTodos.first { $0.id == 13 })
    #expect(queued.isQueued)
    #expect(queued.isReady)
    #expect(!queued.isBlocked)
    #expect(queued.eta == "~10m")

    let helper = try #require(snapshot.todos.first { $0.id == 10 })
    #expect(helper.parsedSource == .helper)
    #expect(helper.helperLaunch == 77)
    #expect(helper.helperName == "flaky-build")
    #expect(helper.mentionToken == "#helper-flaky-build")
    #expect(!helper.isApprovalGate)
}

@Test func waitingTodosHaveTheirOwnSectionAndDoNotCountInTheBadge() throws {
    let snapshot = try WorkspaceAPI.decoder.decode(FleetTodosSnapshot.self, from: Data(#"""
    {"todos":[
      {"id":1,"bot_id":"b","bot_name":"Bot","title":"Fix the login page","status":"in_progress","source":"bot"},
      {"id":2,"bot_id":"b","bot_name":"Bot","title":"Send the offer","status":"waiting","source":"bot",
       "waiting":{"for":"the customer's reply","next":"2031-05-04","next_ms":1000,"since_ms":5}}
    ]}
    """#.utf8))
    #expect(snapshot.openBadgeCount == 1)
    #expect(snapshot.groupedOpenSections().flatMap(\.items).map(\.id) == [1])
    #expect(snapshot.waitingTodos.map(\.id) == [2])
    #expect(snapshot.waitingTodos.first?.waiting?.what == "the customer's reply")
    #expect(snapshot.waitingTodos.first?.isQueued == false)
}

@Test func fleetTodosSnapshotHandlesEmptyAndLegacyPayloads() throws {
    let empty = try WorkspaceAPI.decoder.decode(FleetTodosSnapshot.self, from: Data("{}".utf8))
    #expect(empty.generatedMs == 0)
    #expect(empty.todos.isEmpty)
    #expect(empty.trackedTodos.isEmpty)
    #expect(empty.openBadgeCount == 0)
    #expect(empty.isEmpty)

    let legacyOnlyPromises = try WorkspaceAPI.decoder.decode(FleetTodosSnapshot.self, from: Data("""
    {
      "generated_ms": 1796644800000,
      "promises": [{ "id": 1, "bot_id": "b1", "bot_name": "Bot", "text": "Legacy", "created_ms": 1 }],
      "handoffs": [{ "id": 2, "kind": "handoff", "state": "open", "sender_id": "b1", "sender_name": "A", "receiver_id": "b2", "receiver_name": "B", "text": "Legacy", "created_ms": 1 }]
    }
    """.utf8))
    #expect(legacyOnlyPromises.todos.isEmpty)
    #expect(legacyOnlyPromises.openBadgeCount == 0)
    #expect(legacyOnlyPromises.isEmpty)
}

@Test func fleetBotTodoPrioritySortingAndOptimisticUpdate() throws {
    let queuedOld = FleetBotTodo(id: 1, botID: "b", botName: "Bot", title: "Queued old", status: "queued", source: "user", createdMs: 100, updatedMs: 100)
    let queuedNew = FleetBotTodo(id: 2, botID: "b", botName: "Bot", title: "Queued new", status: "queued", source: "user", createdMs: 200, updatedMs: 200)
    let inProgress = FleetBotTodo(id: 3, botID: "b", botName: "Bot", title: "Working", status: "in_progress", source: "bot", createdMs: 300, updatedMs: 300)
    let inReview = FleetBotTodo(id: 4, botID: "b", botName: "Bot", title: "Needs approval", status: "in_review", source: "bot", createdMs: 150, updatedMs: 400)
    let failed = FleetBotTodo(id: 5, botID: "b", botName: "Bot", title: "Broken", status: "failed", source: "bot", createdMs: 500, updatedMs: 500)
    let blockedChild = FleetBotTodo(id: 6, botID: "b", botName: "Bot", title: "After approval", status: "queued", source: "bot", createdMs: 250, updatedMs: 250, dependsOn: [4], blockedBy: [4])

    var snapshot = FleetTodosSnapshot(generatedMs: 10, todos: [queuedNew, inProgress, blockedChild, queuedOld, inReview, failed])
    #expect(snapshot.openTrackedTodos.map(\.id) == [5, 4, 3, 1, 2, 6])
    #expect(snapshot.openBadgeCount == 6)

    // Approving #4 marks it done and unblocks #6.
    let approved = FleetBotTodo(id: 4, botID: "b", botName: "Bot", title: "Needs approval", status: "done", source: "bot", createdMs: 150, updatedMs: 600, completedMs: 600)
    let unblocked = FleetBotTodo(id: 6, botID: "b", botName: "Bot", title: "After approval", status: "queued", source: "bot", createdMs: 250, updatedMs: 600, dependsOn: [4], blockedBy: [])
    snapshot.applyTodoUpdate(approved, unblocked: [unblocked])

    #expect(snapshot.openBadgeCount == 5)
    #expect(snapshot.trackedTodos.first { $0.id == 4 }?.isDone == true)
    #expect(snapshot.trackedTodos.first { $0.id == 6 }?.isBlocked == false)
    #expect(snapshot.trackedTodos.first { $0.id == 6 }?.isReady == true)

    // Dismissing #1 removes it from the snapshot.
    let dismissed = FleetBotTodo(id: 1, botID: "b", botName: "Bot", title: "Queued old", status: "dismissed", source: "user", createdMs: 100, updatedMs: 700)
    snapshot.applyTodoUpdate(dismissed, unblocked: [])
    #expect(snapshot.todos.contains { $0.id == 1 } == false)
    #expect(snapshot.openBadgeCount == 4)

    let sameItemsDifferentTick = FleetTodosSnapshot(generatedMs: 999, todos: snapshot.todos)
    #expect(snapshot.contentEquals(sameItemsDifferentTick))
}

@MainActor
@Test func mobileStoreTodoUpdatesCallPatchEndpointAndUpdateSnapshot() async throws {
    let fixture = TodoStoreFixture()
    let initialTodosJSON = """
    {
      "generated_ms": 1000,
      "todos": [
        {
          "id": 42,
          "bot_id": "bot-1",
          "bot_name": "SwarmHub",
          "title": "Ship Phase 0",
          "status": "in_review",
          "source": "bot",
          "detail": "Waiting for approval",
          "created_ms": 100,
          "updated_ms": 200
        },
        {
          "id": 43,
          "bot_id": "bot-1",
          "bot_name": "SwarmHub",
          "title": "Start Phase 1",
          "status": "queued",
          "source": "bot",
          "created_ms": 150,
          "updated_ms": 200,
          "depends_on": [42],
          "blocked_by": [42]
        }
      ]
    }
    """

    let refreshTask = Task { await fixture.store.refreshFleetTodos(in: fixture.connection) }
    try await fixture.next("/api/fleet/todos", method: "GET").finish(initialTodosJSON)
    await refreshTask.value

    #expect(fixture.store.fleetTodos.openBadgeCount == 2)
    let target = try #require(fixture.store.fleetTodos.openTrackedTodos.first { $0.id == 42 })
    #expect(target.isApprovalGate)

    let reopenTask = Task { await fixture.store.updateTodo(target, status: "in_progress", in: fixture.connection) }
    let reopenRequest = try await fixture.next("/api/bots/bot-1/todos/42", method: "PATCH")
    let reopenBody = try #require(JSONSerialization.jsonObject(with: reopenRequest.requestBodyData) as? [String: Any])
    #expect(reopenBody["status"] as? String == "in_progress")
    reopenRequest.finish("""
    {
      "todo": {
        "id": 42,
        "bot_id": "bot-1",
        "bot_name": "SwarmHub",
        "title": "Ship Phase 0",
        "status": "in_progress",
        "source": "bot",
        "created_ms": 100,
        "updated_ms": 250
      }
    }
    """)
    // The store reloads the list after every change.
    try await fixture.next("/api/fleet/todos", method: "GET").finish(
        initialTodosJSON.replacingOccurrences(of: "\"in_review\"", with: "\"in_progress\"")
    )
    await reopenTask.value
    #expect(fixture.store.fleetTodos.openTrackedTodos.first { $0.id == 42 }?.status == "in_progress")

    let closeTask = Task { await fixture.store.updateTodo(target, status: "done", in: fixture.connection) }
    let patchRequest = try await fixture.next("/api/bots/bot-1/todos/42", method: "PATCH")
    let patchBodyData = patchRequest.requestBodyData
    let patchBody = try #require(JSONSerialization.jsonObject(with: patchBodyData) as? [String: Any])
    #expect(patchBody["status"] as? String == "done")
    patchRequest.finish("""
    {
      "todo": {
        "id": 42,
        "bot_id": "bot-1",
        "bot_name": "SwarmHub",
        "title": "Ship Phase 0",
        "status": "done",
        "source": "bot",
        "created_ms": 100,
        "updated_ms": 300,
        "completed_ms": 300
      },
      "unblocked": [
        {
          "id": 43,
          "bot_id": "bot-1",
          "bot_name": "SwarmHub",
          "title": "Start Phase 1",
          "status": "queued",
          "source": "bot",
          "created_ms": 150,
          "updated_ms": 300,
          "depends_on": [42],
          "blocked_by": []
        }
      ]
    }
    """)

    // Follow-up refresh after mutation
    try await fixture.next("/api/fleet/todos", method: "GET").finish("""
    {
      "generated_ms": 2000,
      "todos": [
        {
          "id": 42,
          "bot_id": "bot-1",
          "bot_name": "SwarmHub",
          "title": "Ship Phase 0",
          "status": "done",
          "source": "bot",
          "created_ms": 100,
          "updated_ms": 300,
          "completed_ms": 300
        },
        {
          "id": 43,
          "bot_id": "bot-1",
          "bot_name": "SwarmHub",
          "title": "Start Phase 1",
          "status": "queued",
          "source": "bot",
          "created_ms": 150,
          "updated_ms": 300,
          "depends_on": [42],
          "blocked_by": []
        }
      ]
    }
    """)
    await closeTask.value

    #expect(fixture.store.fleetTodosProblem == nil)
    #expect(fixture.store.fleetTodos.openBadgeCount == 1)
    #expect(fixture.store.fleetTodos.openTrackedTodos.map(\.id) == [43])
    #expect(fixture.store.fleetTodos.openTrackedTodos.first?.isBlocked == false)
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

private final class TodoRequests: URLProtocol, @unchecked Sendable {
    private static let lock = NSLock()
    nonisolated(unsafe) private static var pending: [TodoRequests] = []

    override class func canInit(with request: URLRequest) -> Bool { true }
    override class func canonicalRequest(for request: URLRequest) -> URLRequest { request }
    override func startLoading() {
        Self.lock.withLock { Self.pending.append(self) }
    }
    override func stopLoading() {
        Self.lock.withLock { Self.pending.removeAll { $0 === self } }
    }

    var requestBodyData: Data {
        if let body = request.httpBody { return body }
        guard let stream = request.httpBodyStream else { return Data() }
        stream.open()
        defer { stream.close() }
        var data = Data()
        var buffer = [UInt8](repeating: 0, count: 4096)
        while stream.hasBytesAvailable {
            let count = stream.read(&buffer, maxLength: buffer.count)
            if count <= 0 { break }
            data.append(buffer, count: count)
        }
        return data
    }

    static func next(_ path: String, method: String? = nil, host: String) async throws -> TodoRequests {
        for _ in 0..<500 {
            if let found = lock.withLock({
                pending.firstIndex {
                    $0.request.url?.path == path
                        && $0.request.url?.host == host
                        && (method == nil || $0.request.httpMethod == method)
                }.map { pending.remove(at: $0) }
            }) {
                return found
            }
            try await Task.sleep(for: .milliseconds(10))
        }
        throw NSError(domain: "Expected TodoRequests fixture for \(method ?? "ANY") \(path)", code: 1)
    }

    func finish(_ json: String, status: Int = 200) {
        let response = HTTPURLResponse(url: request.url!, statusCode: status, httpVersion: nil, headerFields: nil)!
        client?.urlProtocol(self, didReceive: response, cacheStoragePolicy: .notAllowed)
        client?.urlProtocol(self, didLoad: Data(json.utf8))
        client?.urlProtocolDidFinishLoading(self)
    }
}

@MainActor private struct TodoStoreFixture {
    let host = UUID().uuidString.lowercased() + ".todos.test"
    let store: MobileStore
    let connection: UUID
    let directory = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)

    init() {
        let config = URLSessionConfiguration.ephemeral
        config.protocolClasses = [TodoRequests.self]
        var api = WorkspaceAPI(base: URL(string: "https://" + host)!, token: "fixture")
        api.session = URLSession(configuration: config)
        store = MobileStore(api: api, journalDirectory: directory)
        connection = store.connectionID
    }

    func next(_ path: String, method: String? = nil) async throws -> TodoRequests {
        try await TodoRequests.next(path, method: method, host: host)
    }
}

@Test func planEventsAndSavedPlansReachTheChat() throws {
    let json = #"{"intro":"You get a comparison.","steps":[{"title":"Collect the offers","status":"done"},{"title":"Compare them","status":"unfinished"}],"state":"ended"}"#
    #expect(AgentSSEEvent.decode(name: "plan", data: "null") == .plan(nil))
    guard case .plan(let plan?)? = AgentSSEEvent.decode(name: "plan", data: json) else { Issue.record("no plan"); return }
    #expect(plan.intro == "You get a comparison." && !plan.isShownLive)

    let saved = #"{"id":12,"kind":"reply","state":"received","text":"Here it is.","at_ms":5,"plan":\#(json)}"#
    let item = try WorkspaceAPI.decoder.decode(HistoryPage.Item.self, from: Data(saved.utf8))
    #expect(Transcript.lines(from: item).first?.plan == plan)
}
