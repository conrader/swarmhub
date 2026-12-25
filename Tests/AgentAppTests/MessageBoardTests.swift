import AppKit
import Foundation
import SwarmHubCore
import SwarmHubUI
import SwiftUI
import Testing
@testable import AgentApp

@MainActor @Suite(.serialized) struct MessageBoardTests {
    private nonisolated static let nowMs: Int64 = 1_798_010_000_000

    private static var sampleSnapshot: FleetBoardSnapshot {
        FleetBoardSnapshot(
            generatedMs: nowMs,
            counts: FleetBoardCounts(open: 2, claimed: 1, closed: 1),
            entries: [
                FleetBoardEntry(
                    id: 101,
                    createdMs: nowMs - 22 * 60 * 1_000,
                    updatedMs: nowMs - 7 * 60 * 1_000,
                    channel: "email",
                    account: "desk@example.test",
                    messageRef: "msg-101",
                    threadID: "thr-101",
                    sender: "Northwind Supply",
                    subject: "Sample shipment customs hold",
                    summary: "Broker requested commercial invoice before afternoon cutoff.",
                    link: "https://mail.example.test/messages/101",
                    urgency: "urgent",
                    suggestedBots: ["Logistics", "Operations"],
                    state: "open",
                    postedBy: "bot-router",
                    postedByName: "Router",
                    escalatedMs: nowMs - 7 * 60 * 1_000
                ),
                FleetBoardEntry(
                    id: 102,
                    createdMs: nowMs - 45 * 60 * 1_000,
                    updatedMs: nowMs - 45 * 60 * 1_000,
                    channel: "whatsapp",
                    account: "+1-555-0100",
                    sender: "Harbor Packaging",
                    subject: "",
                    summary: "Asked whether pallet label proof is approved.",
                    urgency: "normal",
                    suggestedBots: ["Fulfillment"],
                    state: "open",
                    postedBy: "bot-router",
                    postedByName: "Router"
                ),
                FleetBoardEntry(
                    id: 103,
                    createdMs: nowMs - 3 * 3_600 * 1_000,
                    updatedMs: nowMs - 2 * 3_600 * 1_000,
                    channel: "email",
                    account: "billing@example.test",
                    sender: "Cloud Render Labs",
                    subject: "Monthly compute invoice #408",
                    summary: "Invoice PDF ready for December batch jobs.",
                    link: "https://billing.example.test/invoices/408",
                    urgency: "normal",
                    suggestedBots: ["Studio"],
                    state: "claimed",
                    postedBy: "bot-router",
                    postedByName: "Router",
                    claimedBy: "bot-studio",
                    claimedByName: "Studio",
                    claimedMs: nowMs - 2 * 3_600 * 1_000 - 40 * 60 * 1_000
                ),
                FleetBoardEntry(
                    id: 104,
                    createdMs: nowMs - 5 * 3_600 * 1_000,
                    updatedMs: nowMs - 4 * 3_600 * 1_000,
                    channel: "telegram",
                    sender: "Maple Courier",
                    subject: "Holiday dispatch hours",
                    summary: "Warehouse closes at 15:00 on Friday.",
                    urgency: "normal",
                    state: "closed",
                    postedBy: "bot-router",
                    postedByName: "Router",
                    claimedBy: "bot-logistics",
                    claimedByName: "Logistics",
                    claimedMs: nowMs - 4 * 3_600 * 1_000 - 30 * 60 * 1_000,
                    closedBy: "bot-logistics",
                    closedByName: "Logistics",
                    closedMs: nowMs - 4 * 3_600 * 1_000,
                    closeReason: "Noted in delivery schedule"
                ),
            ]
        )
    }

    private static var sampleHistory: [FleetBoardHistoryItem] {
        [
            FleetBoardHistoryItem(
                id: 1,
                entryID: 101,
                action: "posted",
                actor: "bot-router",
                actorName: "Router",
                detail: "urgent",
                atMs: nowMs - 22 * 60 * 1_000
            ),
            FleetBoardHistoryItem(
                id: 2,
                entryID: 101,
                action: "escalated",
                actor: "system",
                actorName: "SwarmHub",
                detail: "unclaimed after 15m (urgent)",
                atMs: nowMs - 7 * 60 * 1_000
            ),
            FleetBoardHistoryItem(
                id: 3,
                entryID: 101,
                action: "claimed",
                actor: "bot-logistics",
                actorName: "Logistics",
                detail: "",
                atMs: nowMs - 3 * 60 * 1_000
            ),
        ]
    }

    @Test func refreshFleetBoardLoadsSnapshotAndDetailHistory() async throws {
        let fixture = ServerFixture { request in
            switch request.url?.path {
            case "/api/fleet/board":
                return (200, [
                    "generated_ms": Self.nowMs,
                    "counts": ["open": 1, "claimed": 0, "closed": 0],
                    "entries": [[
                        "id": 101,
                        "created_ms": Self.nowMs - 1_200_000,
                        "updated_ms": Self.nowMs - 1_200_000,
                        "channel": "email",
                        "account": "desk@example.test",
                        "message_ref": "msg-101",
                        "thread_id": "thr-101",
                        "sender": "Northwind Supply",
                        "subject": "Sample shipment customs hold",
                        "summary": "Broker requested commercial invoice.",
                        "link": "https://mail.example.test/messages/101",
                        "urgency": "urgent",
                        "suggested_bots": ["Logistics"],
                        "state": "open",
                        "posted_by": "bot-router",
                        "posted_by_name": "Router",
                    ]],
                ])
            case "/api/fleet/board/101":
                return (200, [
                    "entry": [
                        "id": 101,
                        "created_ms": Self.nowMs - 1_200_000,
                        "updated_ms": Self.nowMs - 1_200_000,
                        "channel": "email",
                        "sender": "Northwind Supply",
                        "subject": "Sample shipment customs hold",
                        "summary": "Broker requested commercial invoice.",
                        "urgency": "urgent",
                        "suggested_bots": ["Logistics"],
                        "state": "open",
                        "posted_by": "bot-router",
                        "posted_by_name": "Router",
                    ],
                    "history": [[
                        "id": 1,
                        "entry_id": 101,
                        "action": "posted",
                        "actor": "bot-router",
                        "actor_name": "Router",
                        "detail": "urgent",
                        "at_ms": Self.nowMs - 1_200_000,
                    ]],
                ])
            default:
                return (404, [:])
            }
        }
        let store = fixture.store
        store.launchWorkEnabled = false
        store.saveHerdrServers([fixture.server])

        let ok = await store.refreshFleetBoard(for: fixture.server)
        #expect(ok)
        #expect(!store.fleetBoardUnsupported.contains(fixture.server.id))
        #expect(store.fleetBoardErrors[fixture.server.id] == nil)
        #expect(store.fleetBoardByServer[fixture.server.id]?.entries.map(\.id) == [101])

        let detail = try await store.fetchFleetBoardEntry(id: 101, on: fixture.server)
        #expect(detail.entry.id == 101)
        #expect(detail.history.count == 1)
        #expect(detail.history[0].parsedAction == .posted)
    }

    @Test func refreshFleetBoardMarks404OldServerUnsupportedAndHandlesOffline() async {
        let oldServerFixture = ServerFixture { request in
            if request.url?.path == "/api/fleet/board" { return (404, [:]) }
            return (404, [:])
        }
        oldServerFixture.store.launchWorkEnabled = false
        oldServerFixture.store.saveHerdrServers([oldServerFixture.server])

        let ok404 = await oldServerFixture.store.refreshFleetBoard(for: oldServerFixture.server)
        #expect(!ok404)
        #expect(oldServerFixture.store.fleetBoardUnsupported.contains(oldServerFixture.server.id))
        #expect(oldServerFixture.store.fleetBoardErrors[oldServerFixture.server.id] == nil)

        let offlineFixture = ServerFixture { request in
            if request.url?.path == "/api/fleet/board" { return (503, ["error": "Server offline"]) }
            return (404, [:])
        }
        offlineFixture.store.launchWorkEnabled = false
        offlineFixture.store.saveHerdrServers([offlineFixture.server])

        let okOffline = await offlineFixture.store.refreshFleetBoard(for: offlineFixture.server)
        #expect(!okOffline)
        #expect(!offlineFixture.store.fleetBoardUnsupported.contains(offlineFixture.server.id))
        #expect(offlineFixture.store.fleetBoardErrors[offlineFixture.server.id] != nil)
    }

    @Test func rendersListAndDetailOffscreenInLightAndDark() async throws {
        let fixture = ServerFixture { _ in (404, [:]) }
        let store = fixture.store
        store.launchWorkEnabled = false
        store.saveHerdrServers([fixture.server])
        store.fleetBoardByServer[fixture.server.id] = Self.sampleSnapshot

        let folder = FileManager.default.temporaryDirectory.appending(path: "AgentAppSnapshots-board", directoryHint: .isDirectory)
        try FileManager.default.createDirectory(at: folder, withIntermediateDirectories: true)

        let size = NSSize(width: 640, height: 560)
        for scheme in [ColorScheme.light, .dark] {
            let suffix = scheme == .dark ? "dark" : "light"
            let listView = FleetMessageBoardView(referenceNowMs: Self.nowMs)
                .environmentObject(store)
                .defaultAppStorage(store.defaults)
            let listData = try #require(await SnapshotRenderer.png(listView, size: size, scale: 2, scheme: scheme))
            let listImage = try #require(NSBitmapImageRep(data: listData))
            #expect(listImage.pixelsWide == 1280 && listImage.pixelsHigh == 1120)
            try listData.write(to: folder.appending(path: "board-list-\(suffix).png"))

            let detailSelection = FleetMessageBoardView.ScopedEntry(
                server: fixture.server,
                entry: Self.sampleSnapshot.entries[0]
            )
            let detailView = FleetMessageBoardView(
                initialSelection: detailSelection,
                initialHistoryState: .loaded(Self.sampleHistory),
                referenceNowMs: Self.nowMs
            )
            .environmentObject(store)
            .defaultAppStorage(store.defaults)
            let detailData = try #require(await SnapshotRenderer.png(detailView, size: size, scale: 2, scheme: scheme))
            let detailImage = try #require(NSBitmapImageRep(data: detailData))
            #expect(detailImage.pixelsWide == 1280 && detailImage.pixelsHigh == 1120)
            try detailData.write(to: folder.appending(path: "board-detail-\(suffix).png"))
        }

        // Hidden view check: with launchWorkEnabled = false, rendering did not fire any background network request.
        #expect(!fixture.paths.contains("/api/fleet/board"))
    }
}
