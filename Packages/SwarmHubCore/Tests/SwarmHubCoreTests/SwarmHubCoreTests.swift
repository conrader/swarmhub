import Foundation
import Testing
@testable import SwarmHubCore

struct SwarmHubCoreTests {
    // MARK: - Dual-Key Wire Decoding Parity (macOS default vs iOS convertFromSnakeCase)

    @Test func fleetTodosSnapshotDecodesIdenticallyUnderBothDecodersAndIgnoresLegacySections() throws {
        let json = Data(#"""
        {
          "generated_ms": 1796644800000,
          "promises": [
            { "id": 1, "bot_id": "b1", "bot_name": "SwarmHub", "text": "Legacy promise", "created_ms": 1 }
          ],
          "handoffs": [
            { "id": 2, "kind": "handoff", "state": "open", "sender_id": "b1", "sender_name": "A", "receiver_id": "b2", "receiver_name": "B", "text": "Legacy handoff", "created_ms": 1 }
          ],
          "todos": [
            {
              "id": 10,
              "bot_id": "bot-1",
              "bot_name": "SwarmHub",
              "title": "Internal helper",
              "status": "in_progress",
              "source": "helper",
              "helper_launch": 77,
              "helper_name": "build-check",
              "created_ms": 1000,
              "updated_ms": 2000
            },
            {
              "id": 11,
              "bot_id": "bot-1",
              "bot_name": "SwarmHub",
              "title": "Fix iOS build gate",
              "status": "failed",
              "source": "bot",
              "detail": "SDK missing",
              "created_ms": 1100,
              "updated_ms": 2100
            },
            {
              "id": 12,
              "bot_id": "bot-2",
              "bot_name": "Builder",
              "title": "Approve Phase 1A",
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
              "bot_id": "bot-2",
              "bot_name": "Builder",
              "title": "Cut build",
              "status": "queued",
              "source": "user",
              "eta": "~10m",
              "created_ms": 1300,
              "updated_ms": 1300
            },
            {
              "id": 14,
              "bot_id": "bot-1",
              "bot_name": "SwarmHub",
              "title": "Shipped",
              "status": "done",
              "source": "bot",
              "created_ms": 900,
              "updated_ms": 1200,
              "completed_ms": 1200
            }
          ]
        }
        """#.utf8)

        let macDecoded = try SwarmHubWire.makeDecoder().decode(FleetTodosSnapshot.self, from: json)
        let iosDecoded = try SwarmHubWire.makeSnakeCaseDecoder().decode(FleetTodosSnapshot.self, from: json)
        #expect(macDecoded == iosDecoded)

        #expect(macDecoded.generatedMs == 1796644800000)
        #expect(macDecoded.trackedTodos.map(\.id) == [11, 12, 13, 14])
        #expect(macDecoded.openBadgeCount == 3)
        #expect(macDecoded.openTrackedTodos.map(\.id) == [11, 12, 13])

        let review = try #require(macDecoded.trackedTodos.first { $0.id == 12 })
        #expect(review.isApprovalGate)
        #expect(review.isBlocked)
        #expect(!review.isReady)
        #expect(review.parentID == 11)
        #expect(review.sortOrder == 2)
        #expect(review.dependsOn == [11])
        #expect(review.blockedBy == [11])
        #expect(review.statusLabel == "In review")
        #expect(review.symbolName == "checkmark.shield")

        let helper = try #require(macDecoded.todos.first { $0.id == 10 })
        #expect(helper.helperLaunch == 77)
        #expect(helper.mentionToken == "#helper-build-check")
        #expect(!helper.isApprovalGate)

        // Round-trip encodes canonical snake_case wire JSON
        let reencoded = try SwarmHubWire.makeEncoder().encode(review)
        let object = try #require(JSONSerialization.jsonObject(with: reencoded) as? [String: Any])
        #expect(object["bot_id"] as? String == "bot-2")
        #expect(object["parent_id"] as? Int == 11)
        #expect(object["blocked_by"] as? [Int] == [11])
        #expect(try SwarmHubWire.makeDecoder().decode(FleetBotTodo.self, from: reencoded) == review)
    }

    @Test func waitingTodosDecodeWithTheirReasonAndStayOutOfTheBadge() throws {
        let json = Data(#"""
        {"todos":[
          {"id":1,"bot_id":"b","bot_name":"Bot","title":"Fix the login page","status":"queued","source":"bot"},
          {"id":2,"bot_id":"b","bot_name":"Bot","title":"Send the offer","status":"waiting","source":"bot",
           "external_ref":"journal:812",
           "waiting":{"for":"the customer's reply","next":"2031-05-04 09:00","next_ms":2000,"todo_id":1,"since_ms":5}},
          {"id":3,"bot_id":"b","bot_name":"Bot","title":"Renew the domain","status":"waiting","source":"bot",
           "waiting":{"for":"the invoice","next":"2031-04-01","next_ms":1000,"since_ms":5}},
          {"id":4,"bot_id":"b","bot_name":"Bot","title":"No details","status":"waiting","source":"bot","waiting":"later"},
          {"id":5,"bot_id":"b","bot_name":"Bot","title":"From a newer server","status":"on_hold","source":"bot"},
          {"id":6,"bot_id":"b","bot_name":"Bot","title":"Old idea","status":"dismissed","source":"bot","dismiss_reason":"Done elsewhere"}
        ]}
        """#.utf8)
        let snapshot = try SwarmHubWire.makeDecoder().decode(FleetTodosSnapshot.self, from: json)
        #expect(try SwarmHubWire.makeSnakeCaseDecoder().decode(FleetTodosSnapshot.self, from: json) == snapshot)

        let offer = try #require(snapshot.todos.first { $0.id == 2 })
        #expect(offer.isWaiting && !offer.isQueued && !offer.isReady && offer.isOpen && !offer.isActionable)
        #expect(offer.waiting == FleetTodoWait(
            what: "the customer's reply", next: "2031-05-04 09:00", nextMs: 2000, todoID: 1, sinceMs: 5
        ))
        #expect(offer.externalRef == "journal:812")
        #expect(offer.statusLabel == "Waiting")
        #expect(try SwarmHubWire.makeDecoder().decode(FleetBotTodo.self, from: SwarmHubWire.makeEncoder().encode(offer)) == offer)

        // The soonest check comes first; a wait of an unknown shape has no reason but still waits.
        #expect(snapshot.waitingTodos.map(\.id) == [3, 2, 4])
        #expect(snapshot.todos.first { $0.id == 4 }?.waiting == nil)

        // A status only a newer server knows is shown as such, not as queued.
        let newer = try #require(snapshot.todos.first { $0.id == 5 })
        #expect(newer.isUnknown && !newer.isQueued && !newer.isReady && newer.isOpen)
        #expect(newer.statusLabel == "Unknown")
        #expect(snapshot.todos.first { $0.id == 6 }?.dismissReason == "Done elsewhere")

        #expect(snapshot.openBadgeCount == 2, "only 1 and 5 are open work")
        #expect(snapshot.openTrackedTodos.map(\.id) == [1, 5, 3, 2, 4], "what waits is still there, last")
        #expect(snapshot.groupedOpenSections().map(\.statusLabel) == ["Queued", "Unknown"])
        #expect(BotTodoTree(snapshot.todos).standalone.count == 5, "a waiting step stays in its plan")
    }

    @Test func todosOfAnOlderServerWithoutWaitingLookAsBefore() throws {
        let todo = try JSONDecoder().decode(FleetBotTodo.self, from: Data(
            #"{"id":7,"bot_id":"b","bot_name":"Bot","title":"Accept voice"}"#.utf8
        ))
        #expect(todo.isQueued && todo.isReady && todo.isActionable)
        #expect(todo.waiting == nil && todo.dismissReason == nil && todo.externalRef == nil)
        let encoded = try #require(JSONSerialization.jsonObject(with: JSONEncoder().encode(todo)) as? [String: Any])
        #expect(encoded["waiting"] == nil && encoded["external_ref"] == nil)
    }

    @Test func nextCheckShowsTheDayTheServerSentInAnyTimeZone() {
        let english = Locale(identifier: "en_US")
        #expect(FleetTodoWait(what: "x", next: "2031-05-04").nextCheckText(locale: english) == "May 4, 2031")
        let timed = FleetTodoWait(what: "x", next: "2031-05-04 09:30").nextCheckText(locale: english)
        #expect(timed?.contains("May 4, 2031") == true && timed?.contains("9:30") == true)
        #expect(FleetTodoWait(what: "x", next: "after the release").nextCheckText(locale: english) == "after the release")
        #expect(FleetTodoWait(what: "x", next: " ").nextCheckText(locale: english) == nil)
    }

    @Test func waitingTextsAreTranslated() {
        for locale in SwarmHubL10n.supportedLocales where locale != "en" {
            for key in ["Waiting", "Unknown", "Waits for: %@", "Next check: %@", "Continue now", "Continue %@ now"] {
                #expect(SwarmHubL10n.tr(key, locale: locale) != key, "\(key) needs a translation in \(locale)")
            }
        }
    }

    @Test func aNudgeAboutAWaitingTodoIsAnAutomaticMessage() {
        #expect(TodoNudgePrompt.systemLabel(for: "[From SwarmHub] Continue #todo-12 [waiting] Send the offer")
                == "Todo nudge · #todo-12 Send the offer")
    }

    @Test func fleetTodosSnapshotApplyUpdateAndTodoTree() throws {
        let parent = FleetBotTodo(id: 1, botID: "b1", botName: "Bot", title: "Release", status: "in_progress", source: "bot", createdMs: 100, updatedMs: 100, sortOrder: 1)
        let approval = FleetBotTodo(id: 2, botID: "b1", botName: "Bot", title: "Approve", status: "in_review", source: "bot", createdMs: 110, updatedMs: 200, parentID: 1, sortOrder: 1)
        let blocked = FleetBotTodo(id: 3, botID: "b1", botName: "Bot", title: "Deploy", status: "queued", source: "bot", createdMs: 120, updatedMs: 200, parentID: 1, sortOrder: 2, dependsOn: [2], blockedBy: [2])

        var snapshot = FleetTodosSnapshot(generatedMs: 500, todos: [parent, approval, blocked])
        let tree = BotTodoTree(snapshot.todos)
        #expect(tree.groups.map(\.id) == [1])
        #expect(tree.breadcrumb(for: blocked) == "Release")
        #expect(tree.blockerTitles(for: blocked) == ["Approve"])

        // Older update must be ignored
        let staleApproval = FleetBotTodo(id: 2, botID: "b1", botName: "Bot", title: "Approve", status: "done", source: "bot", createdMs: 110, updatedMs: 150)
        snapshot.applyTodoUpdate(staleApproval, unblocked: [])
        #expect(snapshot.todos.first { $0.id == 2 }?.isInReview == true)

        // Newer update approves #2 and unblocks #3
        let approved = FleetBotTodo(id: 2, botID: "b1", botName: "Bot", title: "Approve", status: "done", source: "bot", createdMs: 110, updatedMs: 300, completedMs: 300)
        let unblocked = FleetBotTodo(id: 3, botID: "b1", botName: "Bot", title: "Deploy", status: "queued", source: "bot", createdMs: 120, updatedMs: 300, parentID: 1, sortOrder: 2, dependsOn: [2], blockedBy: [])
        snapshot.applyTodoUpdate(approved, unblocked: [unblocked])
        #expect(snapshot.openBadgeCount == 2)
        #expect(snapshot.todos.first { $0.id == 3 }?.isReady == true)

        // Dismiss removes item
        let dismissed = FleetBotTodo(id: 3, botID: "b1", botName: "Bot", title: "Deploy", status: "dismissed", source: "bot", createdMs: 120, updatedMs: 400)
        snapshot.applyTodoUpdate(dismissed, unblocked: [])
        #expect(snapshot.todos.contains { $0.id == 3 } == false)
    }

    @Test func todoStepsAndDraftPreviewDecodeGracefully() throws {
        let json = Data(#"""
        {
          "draft": { "text": "Building..." },
          "steps": [
            { "title": "Fetch", "status": "done" },
            { "title": "Compile", "status": "in_progress" },
            { "title": "Future", "status": "unknown_status" }
          ]
        }
        """#.utf8)

        let macPreview = try SwarmHubWire.makeDecoder().decode(DraftPreview.self, from: json)
        let iosPreview = try SwarmHubWire.makeSnakeCaseDecoder().decode(DraftPreview.self, from: json)
        #expect(macPreview == iosPreview)
        #expect(macPreview.draft?.text == "Building...")
        #expect(macPreview.steps.count == 3)
        #expect(macPreview.steps[2].status == .pending)
        #expect(macPreview.steps.completedCount == 1)
        #expect(macPreview.steps.summaryLine == "1/3 · Compile")

        let rawSteps = [
            HerdrTodoStep(title: "Fetch", status: "done"),
            HerdrTodoStep(title: "Compile", status: "in_progress"),
        ]
        #expect(rawSteps.doneCount == 1)
        #expect(rawSteps.totalCount == 2)
        #expect(rawSteps.activeTitle == "Compile")
    }

    // MARK: - Inter-Bot Exchanges

    @Test func botExchangeWakesAndPresentationHelpers() throws {
        let json = Data(#"""
        {
          "id": 77,
          "from": { "id": "jarvis-id", "name": "Jarvis" },
          "to": { "id": "infra-id", "name": "Infra" },
          "kind": "handoff",
          "state": "open",
          "text": "Deploy release",
          "about": 70,
          "wakes": true
        }
        """#.utf8)

        let macEx = try SwarmHubWire.makeDecoder().decode(BotExchange.self, from: json)
        let iosEx = try SwarmHubWire.makeSnakeCaseDecoder().decode(BotExchange.self, from: json)
        #expect(macEx == iosEx)
        #expect(macEx.resolvedWakes() == true)
        #expect(macEx.title == "Jarvis → Infra · Handoff")

        #expect(BotExchange.inferredWakes(kind: "ask") == true)
        #expect(BotExchange.inferredWakes(kind: "handoff") == true)
        #expect(BotExchange.inferredWakes(kind: "tell", notify: false) == false)
        #expect(BotExchange.inferredWakes(kind: "tell", notify: true) == true)
        #expect(BotExchange.inferredWakes(kind: "accept") == false)

        let legacy = BotExchangePresentation.parseLegacyTitle("Jarvis → Infra · Hand-off")
        #expect(legacy.from == "Jarvis" && legacy.to == "Infra" && legacy.kind == "hand-off")
        #expect(BotExchangePresentation.displayKind("handoff") == "Hand-off")
        #expect(BotExchangePresentation.deliveryLabel(wakes: true) == "Wakes bot")
        #expect(BotExchangePresentation.deliverySymbol(wakes: false) == "info.circle")
        #expect(BotExchangePresentation.firstSentence(of: "## Deploy\nDone cleanly.") == "Deploy")
    }

    // MARK: - Playbooks & Standing Rules

    @Test func playbookDecodesIdenticallyUnderBothDecodersAndEncodesSnakeCase() throws {
        let json = Data(#"""
        {
          "slug": "s24",
          "title": "S24 Signing",
          "triggers": { "keywords": ["Profil Zaufany"], "regex": ["T[0-9]"], "error_codes": ["E123"], "always": false },
          "priority": 83,
          "body_md": "## Steps",
          "verified_at_ms": 1765000000000,
          "stale_after_d": 28,
          "stale": true,
          "enabled": true,
          "version": 3,
          "bot_id": "*",
          "is_fleet": true
        }
        """#.utf8)

        let macPlaybook = try SwarmHubWire.makeDecoder().decode(BotPlaybook.self, from: json)
        let iosPlaybook = try SwarmHubWire.makeSnakeCaseDecoder().decode(BotPlaybook.self, from: json)
        #expect(macPlaybook == iosPlaybook)
        #expect(macPlaybook.id == "fleet:s24")
        #expect(macPlaybook.botID == "*")
        #expect(macPlaybook.botId == "*")
        #expect(macPlaybook.statusLabel == "Stale")
        #expect(macPlaybook.triggerSummary == "Profil Zaufany, E123, /T[0-9]/")

        let encoded = try SwarmHubWire.makeEncoder().encode(macPlaybook)
        let expectedDict = try #require(JSONSerialization.jsonObject(with: json) as? NSDictionary)
        let actualDict = try #require(JSONSerialization.jsonObject(with: encoded) as? NSDictionary)
        #expect(actualDict == expectedDict)

        #expect(BotPlaybookDraft.slugify("  Podpis / Zaufany — Żółć! ") == "podpis-zaufany-zolc")
        #expect(BotPlaybookTriggers.parseKeywords("A, B\nC") == ["A", "B", "C"])
        #expect(BotPlaybookTriggers.parseLines(" one \n\n two ") == ["one", "two"])

        let emptyDraft = BotPlaybookDraft()
        #expect(emptyDraft.bodyMd == "")
        let decodedEmptyDraft = try SwarmHubWire.makeDecoder().decode(BotPlaybookDraft.self, from: Data("{}".utf8))
        #expect(decodedEmptyDraft.bodyMd == "")
        #expect(BotPlaybookDraft.template.contains("## Canonical State"))
    }

    // MARK: - Workspace Summary, Missions & Email Drafts

    @Test func botDirectoryMissionAndEmailDraftModelsDecodeIdentically() throws {
        let dirJSON = Data(#"""
        {
          "main": "b1",
          "bots": [
            {
              "id": "b1",
              "name": "SwarmHub",
              "agent_name": "swarmhub",
              "main": true,
              "template": "claude",
              "model": "opus",
              "instructions": "Help",
              "projects": [1, 2],
              "unread": 3,
              "read_through": 99,
              "last": { "kind": "answer", "state": "done", "text": "Hi", "at_ms": 1234 },
              "latest_session": { "core": "c1", "address": "t1", "created_ms": 1000 },
              "sleeping": true,
              "revision": 7
            }
          ]
        }
        """#.utf8)
        let macDir = try SwarmHubWire.makeDecoder().decode(BotDirectory.self, from: dirJSON)
        let iosDir = try SwarmHubWire.makeSnakeCaseDecoder().decode(BotDirectory.self, from: dirJSON)
        #expect(macDir == iosDir)
        #expect(macDir.bots.first?.latestSession?.createdMs == 1000)
        #expect(macDir.bots.first?.sleeping == true)
        #expect(macDir.bots.first?.revision == 7)

        let missionJSON = Data(#"""
        {
          "mission": {
            "id": 7,
            "bot": "b1",
            "objective": "Keep CI green",
            "state": "active",
            "interval_seconds": 3600,
            "daily_budget_usd": 5.0,
            "spent_today_usd": 5.5,
            "cycle": 4,
            "next_ms": 2000000,
            "running": false,
            "stalls": 0,
            "detail": "Healthy",
            "next_step": "Check nightly",
            "wake_mode": "main_directed",
            "backoff_until_ms": 2000000,
            "metrics": [{ "name": "Stars", "unit": "", "first": 10, "latest": 15, "week_ago": 12, "readings": 4 }]
          },
          "journal": [
            { "id": 1, "cycle": 4, "kind": "did", "text": "Verified builds", "at_ms": 1500000 }
          ]
        }
        """#.utf8)
        let macMission = try SwarmHubWire.makeDecoder().decode(WorkspaceMissionPage.self, from: missionJSON)
        let iosMission = try SwarmHubWire.makeSnakeCaseDecoder().decode(WorkspaceMissionPage.self, from: missionJSON)
        #expect(macMission == iosMission)
        #expect(macMission.mission?.isMainDirected == true)
        #expect(macMission.mission?.isOverBudget == true)
        #expect(macMission.mission?.isBackedOff(now: Date(timeIntervalSince1970: 1000)) == true)
        #expect(macMission.mission?.isBackedOff(now: Date(timeIntervalSince1970: 3000)) == false)

        let req = EmailDraftSendRequest(revision: 2, accountId: "acct-1", to: ["a@b.com"], subject: "Hi", body: "Body")
        let reqData = try SwarmHubWire.makeEncoder().encode(req)
        let reqDict = try #require(JSONSerialization.jsonObject(with: reqData) as? [String: Any])
        #expect(reqDict["account_id"] as? String == "acct-1")
        #expect(EmailDraftPayload.parseRecipients(" a@b.com, c@d.com;\n e@f.com ") == ["a@b.com", "c@d.com", "e@f.com"])
        #expect(EmailDraftAccount(id: "1", email: "me@x.com", label: "Work").displayName == "Work (me@x.com)")
        #expect(EmailDraftAccount(id: "2", email: "me@x.com", label: "ME@X.COM").displayName == "me@x.com")

        #expect(SwarmHubWire.address("workstation.tail.ts.net:8444")?.absoluteString == "https://workstation.tail.ts.net:8444")
        #expect(SwarmHubWire.address("http://127.0.0.1:8444/")?.absoluteString == "http://127.0.0.1:8444")
        #expect(SwarmHubWire.address("http://example.com") == nil)
    }

    // MARK: - Automated Todo Nudge & Cleanup Classification

    @Test func todoNudgePromptClassifiesTaggedAndLegacyPromptsWithoutFalsePositives() {
        let taggedNudge = """
        [From SwarmHub] Continue #todo-4992 [in_progress] Fix CarMemory sync
        Parent #todo-4990 Mobile polish
        Check todo_list and execute the current ready leaf.
        """
        #expect(TodoNudgePrompt.systemLabel(for: taggedNudge) == "Todo nudge · #todo-4992 Fix CarMemory sync")
        #expect(TodoNudgePrompt.isAutomated(taggedNudge))

        let legacyNudge = """
        Continue #todo-4992 [queued] Verify iOS build
        Check todo_list and execute the current ready leaf.
        """
        #expect(TodoNudgePrompt.systemLabel(for: legacyNudge) == "Todo nudge · #todo-4992 Verify iOS build")
        #expect(TodoNudgePrompt.isAutomated(legacyNudge))

        let taggedCleanup = "[From SwarmHub] Daily Todo cleanup: audit todo_list against verified reality (repo, commits, live state)."
        #expect(TodoNudgePrompt.systemLabel(for: taggedCleanup) == "Daily Todo cleanup")
        #expect(TodoNudgePrompt.isDailyCleanupParagraph(taggedCleanup))

        let legacyCleanup = "Daily Todo cleanup: audit todo_list against verified reality (repo, commits, live state)."
        #expect(TodoNudgePrompt.systemLabel(for: legacyCleanup) == "Daily Todo cleanup")
        #expect(TodoNudgePrompt.isDailyCleanupParagraph(legacyCleanup))

        let taggedCombined = "\(taggedCleanup)\n\nContinue #todo-4992 [in_progress] Fix CarMemory sync\nCheck todo_list."
        let taggedCombinedCRLF = taggedCombined.replacingOccurrences(of: "\n", with: "\r\n")
        #expect(TodoNudgePrompt.systemLabel(for: taggedCombined) == "Daily Todo cleanup · #todo-4992 Fix CarMemory sync")
        #expect(TodoNudgePrompt.systemLabel(for: taggedCombinedCRLF) == "Daily Todo cleanup · #todo-4992 Fix CarMemory sync")
        #expect(!TodoNudgePrompt.isDailyCleanupParagraph(taggedCombined))
        #expect(!TodoNudgePrompt.isDailyCleanupParagraph(taggedCombinedCRLF))

        let legacyCombined = "\(legacyCleanup)\n\nContinue #todo-4992 [queued] Verify iOS build\nCheck todo_list."
        #expect(TodoNudgePrompt.systemLabel(for: legacyCombined) == "Daily Todo cleanup · #todo-4992 Verify iOS build")
        #expect(!TodoNudgePrompt.isDailyCleanupParagraph(legacyCombined))

        // Real user messages mentioning #todo- or cleanup must NOT be classified as automated nudges.
        for userMessage in [
            "Continue #todo-4992",
            "Please continue #todo-4992 [in_progress] Fix CarMemory sync",
            "Can you check #todo-4992 and report status?",
            "Continue #todo-4992 [custom_tag] something",
            "Daily Todo cleanup: can we change the interval to 48h?",
            "#todo-4992 looks blocked",
        ] {
            #expect(TodoNudgePrompt.systemLabel(for: userMessage) == nil, "should not match user message: \(userMessage)")
            #expect(!TodoNudgePrompt.isAutomated(userMessage))
        }
    }

    @Test func emailDraftAccountPreferredSelectionPrioritizesExplicitAndBotGrantDefaults() throws {
        let accounts = [
            EmailDraftAccount(id: "acc_primary", email: "primary@example.com", label: "Primary"),
            EmailDraftAccount(id: "acc_studio", email: "studio@example.com", label: "Example Studio"),
        ]

        // 1. Explicit preferredAccountId wins over everything else.
        #expect(
            accounts.preferredAccountID(
                preferredAccountId: "acc_studio",
                preferredFrom: "primary@example.com",
                draftFrom: "primary@example.com",
                verifiedFrom: "primary@example.com"
            ) == "acc_studio"
        )
        // 2. preferredFrom matches by email case-insensitively.
        #expect(
            accounts.preferredAccountID(
                preferredFrom: "STUDIO@EXAMPLE.COM"
            ) == "acc_studio"
        )
        // 3. draftFrom (persisted explicit 'from') matches when preferredFrom is absent.
        #expect(
            accounts.preferredAccountID(
                draftFrom: "studio@example.com"
            ) == "acc_studio"
        )
        // 4. verifiedFrom fallback, then first account.
        #expect(accounts.preferredAccountID(verifiedFrom: "studio@example.com") == "acc_studio")
        #expect(accounts.preferredAccountID() == "acc_primary")

        // EmailDraftPayload decodes optional 'from' cleanly and stays backwards-compatible.
        let withFrom = try JSONDecoder().decode(
            EmailDraftPayload.self,
            from: Data(#"{"to":"a@b.com","subject":"S","body":"B","from":"studio@example.com"}"#.utf8)
        )
        #expect(withFrom.from == "studio@example.com")

        let withoutFrom = try JSONDecoder().decode(
            EmailDraftPayload.self,
            from: Data(#"{"to":"a@b.com","subject":"S","body":"B"}"#.utf8)
        )
        #expect(withoutFrom.from == nil)
    }

    @Test func todoClosedByTheServerCanBeOpenedAgain() throws {
        func todo(_ fields: String) throws -> FleetBotTodo {
            let json = #"{"id":7,"bot_id":"b","bot_name":"Bot","title":"Which port?","source":"bot","# + fields + "}"
            return try JSONDecoder().decode(FleetBotTodo.self, from: Data(json.utf8))
        }
        let closed = try todo(#""status":"done","auto_closed_ms":1200"#)
        #expect(closed.closedByItself)
        #expect(try JSONDecoder().decode(FleetBotTodo.self, from: JSONEncoder().encode(closed)) == closed)
        #expect(try !todo(#""status":"done""#).closedByItself)
        #expect(try !todo(#""status":"in_progress","auto_closed_ms":1200"#).closedByItself)
    }
}
