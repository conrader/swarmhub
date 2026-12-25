import Foundation
import Testing
@testable import SwarmHubCore

struct MessageBoardTests {
    private static let sampleListPayload = #"""
    {
      "generated_ms": 1798010000000,
      "counts": {
        "open": 2,
        "claimed": 1,
        "closed": 1
      },
      "entries": [
        {
          "id": 101,
          "created_ms": 1798008800000,
          "updated_ms": 1798008800000,
          "channel": "email",
          "account": "desk@example.test",
          "message_ref": "msg-101",
          "thread_id": "thr-101",
          "sender": "Northwind Supply",
          "subject": "Sample shipment customs hold",
          "summary": "Broker requested commercial invoice before afternoon cutoff.",
          "link": "https://mail.example.test/messages/101",
          "urgency": "urgent",
          "suggested_bots": ["Logistics", "Operations"],
          "state": "open",
          "posted_by": "bot-router",
          "posted_by_name": "Router",
          "claimed_by": null,
          "claimed_by_name": null,
          "claimed_ms": null,
          "closed_by": null,
          "closed_by_name": null,
          "closed_ms": null,
          "close_reason": null,
          "escalated_ms": null
        },
        {
          "id": 102,
          "created_ms": 1798001000000,
          "updated_ms": 1798009000000,
          "channel": "whatsapp",
          "account": "+1-555-0100",
          "message_ref": "wa-102",
          "thread_id": "",
          "sender": "Harbor Packaging",
          "subject": "",
          "summary": "Asked whether pallet label proof is approved.",
          "link": "",
          "urgency": "normal",
          "suggested_bots": ["Fulfillment"],
          "state": "open",
          "posted_by": "bot-router",
          "posted_by_name": "Router",
          "claimed_by": null,
          "claimed_by_name": null,
          "claimed_ms": null,
          "closed_by": null,
          "closed_by_name": null,
          "closed_ms": null,
          "close_reason": null,
          "escalated_ms": 1798009000000
        },
        {
          "id": 103,
          "created_ms": 1798004000000,
          "updated_ms": 1798005200000,
          "channel": "email",
          "account": "billing@example.test",
          "message_ref": "msg-103",
          "thread_id": "thr-103",
          "sender": "Cloud Render Labs",
          "subject": "Monthly compute invoice #408",
          "summary": "Invoice PDF ready for December batch jobs.",
          "link": "https://billing.example.test/invoices/408",
          "urgency": "normal",
          "suggested_bots": ["Studio"],
          "state": "claimed",
          "posted_by": "bot-router",
          "posted_by_name": "Router",
          "claimed_by": "bot-studio",
          "claimed_by_name": "Studio",
          "claimed_ms": 1798005200000,
          "closed_by": null,
          "closed_by_name": null,
          "closed_ms": null,
          "close_reason": null,
          "escalated_ms": null
        },
        {
          "id": 104,
          "created_ms": 1797990000000,
          "updated_ms": 1797993600000,
          "channel": "telegram",
          "account": "",
          "message_ref": "tg-104",
          "thread_id": "",
          "sender": "Maple Courier",
          "subject": "Holiday dispatch hours",
          "summary": "Warehouse closes at 15:00 on Friday.",
          "link": "",
          "urgency": "normal",
          "suggested_bots": [],
          "state": "closed",
          "posted_by": "bot-router",
          "posted_by_name": "Router",
          "claimed_by": "bot-logistics",
          "claimed_by_name": "Logistics",
          "claimed_ms": 1797991800000,
          "closed_by": "bot-logistics",
          "closed_by_name": "Logistics",
          "closed_ms": 1797993600000,
          "close_reason": "Noted in delivery schedule",
          "escalated_ms": null
        }
      ]
    }
    """#

    private static let sampleDetailPayload = #"""
    {
      "entry": {
        "id": 104,
        "created_ms": 1797990000000,
        "updated_ms": 1797993600000,
        "channel": "telegram",
        "account": "",
        "message_ref": "tg-104",
        "thread_id": "",
        "sender": "Maple Courier",
        "subject": "Holiday dispatch hours",
        "summary": "Warehouse closes at 15:00 on Friday.",
        "link": "",
        "urgency": "normal",
        "suggested_bots": ["Logistics"],
        "state": "closed",
        "posted_by": "bot-router",
        "posted_by_name": "Router",
        "claimed_by": "bot-logistics",
        "claimed_by_name": "Logistics",
        "claimed_ms": 1797991800000,
        "closed_by": "bot-logistics",
        "closed_by_name": "Logistics",
        "closed_ms": 1797993600000,
        "close_reason": "Noted in delivery schedule",
        "escalated_ms": null
      },
      "history": [
        {
          "id": 1,
          "entry_id": 104,
          "action": "posted",
          "actor": "bot-router",
          "actor_name": "Router",
          "detail": "normal",
          "at_ms": 1797990000000
        },
        {
          "id": 2,
          "entry_id": 104,
          "action": "claimed",
          "actor": "bot-logistics",
          "actor_name": "Logistics",
          "detail": "",
          "at_ms": 1797991800000
        },
        {
          "id": 3,
          "entry_id": 104,
          "action": "closed",
          "actor": "bot-logistics",
          "actor_name": "Logistics",
          "detail": "Noted in delivery schedule",
          "at_ms": 1797993600000
        }
      ]
    }
    """#

    @Test func decodesIdenticallyUnderRawAndSnakeCaseDecodersAndRoundTrips() throws {
        let data = Data(Self.sampleListPayload.utf8)
        let raw = try SwarmHubWire.makeDecoder().decode(FleetBoardSnapshot.self, from: data)
        let snake = try SwarmHubWire.makeSnakeCaseDecoder().decode(FleetBoardSnapshot.self, from: data)
        #expect(raw == snake)
        #expect(raw.generatedMs == 1_798_010_000_000)
        #expect(raw.counts == FleetBoardCounts(open: 2, claimed: 1, closed: 1))
        #expect(raw.entries.count == 4)
        #expect(raw.entries[0].headline == "Sample shipment customs hold")
        #expect(raw.entries[0].secondarySummary == "Broker requested commercial invoice before afternoon cutoff.")
        #expect(raw.entries[1].headline == "Asked whether pallet label proof is approved.")
        #expect(raw.entries[1].secondarySummary == nil)

        let reencoded = try SwarmHubWire.makeEncoder().encode(raw)
        let decodedAgain = try SwarmHubWire.makeDecoder().decode(FleetBoardSnapshot.self, from: reencoded)
        #expect(decodedAgain == raw)

        let detailData = Data(Self.sampleDetailPayload.utf8)
        let detailRaw = try SwarmHubWire.makeDecoder().decode(FleetBoardEntryDetail.self, from: detailData)
        let detailSnake = try SwarmHubWire.makeSnakeCaseDecoder().decode(FleetBoardEntryDetail.self, from: detailData)
        #expect(detailRaw == detailSnake)
        #expect(detailRaw.history.map(\.parsedAction) == [.posted, .claimed, .closed])
        #expect(FleetBoardPresentation.historyDetailText(for: detailRaw.history[0], locale: "en") == nil)
        #expect(FleetBoardPresentation.historyDetailText(for: detailRaw.history[2], locale: "en") == "Noted in delivery schedule")
    }

    @Test func groupsWaitingClaimedClosedWithClosedCollapsedByDefault() throws {
        let snapshot = try SwarmHubWire.makeDecoder().decode(
            FleetBoardSnapshot.self,
            from: Data(Self.sampleListPayload.utf8)
        )
        let groups = snapshot.groupedSections()
        #expect(groups.map(\.section) == [.waiting, .claimed, .closed])
        #expect(groups[0].collapsedByDefault == false)
        #expect(groups[1].collapsedByDefault == false)
        #expect(groups[2].collapsedByDefault == true)
        #expect(groups[0].items.map(\.id) == [101, 102])
        #expect(groups[1].items.map(\.id) == [103])
        #expect(groups[2].items.map(\.id) == [104])

        // Empty sections are omitted.
        let waitingOnly = FleetBoardSnapshot(entries: [snapshot.entries[0]]).groupedSections()
        #expect(waitingOnly.map(\.section) == [.waiting])
    }

    @Test func waitingTimeAndOverdueThresholdsMatchServerRules() {
        let t0: Int64 = 1_798_000_000_000
        let urgentOpen = FleetBoardEntry(
            id: 1, createdMs: t0, channel: "email", sender: "Sender A", summary: "Urgent note", urgency: "urgent", state: "open"
        )
        let normalOpen = FleetBoardEntry(
            id: 2, createdMs: t0, channel: "email", sender: "Sender B", summary: "Normal note", urgency: "normal", state: "open"
        )
        let claimed = FleetBoardEntry(
            id: 3, createdMs: t0, channel: "email", sender: "Sender C", summary: "Claimed note", urgency: "urgent", state: "claimed",
            claimedBy: "bot-1", claimedByName: "Ops", claimedMs: t0 + 12 * 60 * 1_000
        )

        #expect(FleetBoardPresentation.formatDuration(ms: 25_000, locale: "en") == "< 1 min")
        #expect(FleetBoardPresentation.formatDuration(ms: 14 * 60 * 1_000, locale: "en") == "14 min")
        #expect(FleetBoardPresentation.formatDuration(ms: 2 * 3_600 * 1_000, locale: "en") == "2 h")
        #expect(FleetBoardPresentation.formatDuration(ms: (2 * 60 + 15) * 60 * 1_000, locale: "en") == "2 h 15 min")
        #expect(FleetBoardPresentation.formatDuration(ms: 26 * 3_600 * 1_000, locale: "en") == "1 d 2 h")

        // Urgent overdue at 15 min, not at 14 min.
        #expect(!urgentOpen.isOverdue(nowMs: t0 + 14 * 60 * 1_000))
        #expect(urgentOpen.isOverdue(nowMs: t0 + 15 * 60 * 1_000))
        #expect(FleetBoardPresentation.waitingLabel(for: urgentOpen, nowMs: t0 + 20 * 60 * 1_000, locale: "en") == "Waiting 20 min")

        // Normal overdue at 2 h, not at 1 h 59 min.
        #expect(!normalOpen.isOverdue(nowMs: t0 + 119 * 60 * 1_000))
        #expect(normalOpen.isOverdue(nowMs: t0 + 120 * 60 * 1_000))

        // Claimed entries are never overdue and freeze wait time at claim time.
        #expect(!claimed.isOverdue(nowMs: t0 + 10 * 3_600 * 1_000))
        #expect(claimed.waitingDurationMs(nowMs: t0 + 10 * 3_600 * 1_000) == 12 * 60 * 1_000)
        #expect(FleetBoardPresentation.waitingLabel(for: claimed, nowMs: t0 + 10 * 3_600 * 1_000, locale: "en") == "Waited 12 min")

        // Accessibility label explicitly names Urgent and Overdue in text.
        let a11y = FleetBoardPresentation.rowAccessibilityLabel(for: urgentOpen, nowMs: t0 + 20 * 60 * 1_000, locale: "en")
        #expect(a11y.contains("Urgent"))
        #expect(a11y.contains("Overdue"))
        #expect(a11y.contains("Sender A"))
    }

    @Test func endpointsValidateParametersAndClientHandles404OldServer() async throws {
        let all = SwarmHubEndpoint.fleetBoard()
        #expect(all.method == .get)
        #expect(all.path == "/api/fleet/board")

        let filtered = SwarmHubEndpoint.fleetBoard(state: "open", channel: "email", bot: "Ops", limit: 25)
        #expect(filtered.path == "/api/fleet/board?state=open&channel=email&bot=Ops&limit=25")

        let entryEndpoint = try SwarmHubEndpoint.fleetBoardEntry(id: 42)
        #expect(entryEndpoint.method == .get)
        #expect(entryEndpoint.path == "/api/fleet/board/42")

        #expect(throws: SwarmHubEndpointError.invalidPathComponent("0")) {
            _ = try SwarmHubEndpoint.fleetBoardEntry(id: 0)
        }
        #expect(throws: SwarmHubEndpointError.invalidPathComponent("-5")) {
            _ = try SwarmHubEndpoint.fleetBoardEntry(id: -5)
        }

        struct StubTransport: SwarmHubHTTPTransport {
            let status: Int
            let body: Data
            func execute(_ endpoint: SwarmHubEndpoint) async throws -> SwarmHubHTTPResponse {
                if status == 404 {
                    throw SwarmHubTransportError.httpStatus(404, "Not Found")
                }
                return SwarmHubHTTPResponse(data: body, statusCode: status)
            }
        }

        let oldServerClient = SwarmHubAPIClient(transport: StubTransport(status: 404, body: Data()))
        do {
            _ = try await oldServerClient.fleetBoard()
            Issue.record("Expected 404 from old server")
        } catch let error as SwarmHubTransportError {
            #expect(error == .httpStatus(404, "Not Found"))
        }

        let okClient = SwarmHubAPIClient(transport: StubTransport(status: 200, body: Data(Self.sampleDetailPayload.utf8)))
        let detail = try await okClient.fleetBoardEntry(id: 104)
        #expect(detail.entry.id == 104)
        #expect(detail.history.count == 3)
    }

    @Test func boardTranslationsExistInAllTwelveLocales() {
        let keys = [
            "Waiting", "Claimed", "Closed", "Urgent", "Overdue",
            "Message board is empty", "Message board not available on this workspace yet",
            "Message board unavailable", "History", "Unclaimed",
        ]
        for locale in SwarmHubL10n.supportedLocales {
            for key in keys {
                let value = SwarmHubL10n.tr(key, locale: locale)
                #expect(!value.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty, "Missing \(key) in \(locale)")
            }
        }
        #expect(SwarmHubL10n.tr("Waiting", locale: "pl") != "Waiting")
        #expect(SwarmHubL10n.tr("Overdue", locale: "de") != "Overdue")
        #expect(SwarmHubL10n.tr("Urgent", locale: "ja") != "Urgent")
    }
}
