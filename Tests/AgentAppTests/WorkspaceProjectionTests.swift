import AppKit
import SwiftUI
import Testing
@testable import AgentApp

@Suite(.serialized) @MainActor struct WorkspaceProjectionTests {
    @Test func modelProposalsAndCIShareOneCount() throws {
        let fixture = ServerFixture { _ in (503, [:]) }
        let store = fixture.store
        let manager = Bot(name: "Manager", backend: .herdr)
        store.bots = [manager]
        store.setCanManageBots(manager, true)
        let proposals = ["First", "Second", "Third"].map { model in
            "```swarmhub\n{\"op\":\"set_model\",\"decision\":\"ask\",\"bots\":\"all\",\"runtime\":\"Codex\",\"model\":\"\(model)\"}\n```"
        }
        manager.messages = [ChatMessage(role: .assistant, content: proposals.joined(separator: "\n\n"))]
        let cache = store.attentionCache
        let inbox = cache.snapshot([:])
        #expect(inbox.attention.flatMap(\.models).count == 3 && cache.snapshot([:]).count == 3)
        #expect(cache.builds == 1)
        store.dismissHerdrModel(try #require(inbox.attention.first?.models.first))
        #expect(cache.snapshot([:]).count == 2)
        manager.isHidden = true
        #expect(cache.snapshot([:]).count == 0)
        let failure = HerdrClient.CIFailure(id: 1, bot: "Writer", pullRequest: "1", checkRun: "")
        let reading = WorkspaceAttentionReading(server: fixture.server, failures: [failure])
        let readings = [fixture.server.id: reading]
        #expect(store.pendingCI(on: fixture.server, readings: readings) == [failure])
        store.dismiss(.ci(failure, on: fixture.server))
        store.reconcileCI(reading)
        #expect(store.pendingCI(on: fixture.server, readings: readings).isEmpty)
        store.reconcileCI(.init(server: fixture.server))
        #expect(store.dismissedAttention.isEmpty)
    }

    @Test func disposalLabelsInChatAndInbox() async throws {
        let fixture = ServerFixture { _ in (503, [:]) }
        let store = fixture.store
        let manager = Bot(name: "Manager", backend: .herdr), peer = Bot(name: "Reader", backend: .herdr)
        store.bots = [manager, peer]
        store.setCanManageBots(manager, true)
        store.applySleepingBots([], on: fixture.server)
        let commands = [
            #"{"op":"create_bot","decision":"ask","name":"Writer"}"#,
            #"{"op":"set_model","decision":"ask","bots":"all","runtime":"Codex","model":"First"}"#,
            #"{"op":"set_sleep","bot":"Reader","sleeping":true}"#
        ]
        for (index, command) in commands.enumerated() {
            manager.messages = [ChatMessage(role: .assistant, content: "```swarmhub\n" + command + "\n```")]
            let chatCard: AnyView = switch index {
            case 0: AnyView(HerdrBotRequestCard(manager: manager))
            case 1: AnyView(HerdrModelChangeCard(manager: manager))
            default: AnyView(HerdrSleepRequestCard(manager: manager))
            }
            for view in [chatCard, AnyView(WorkspaceActivityView(attentionOnly: true).frame(height: 440))] {
                try await withMountedBlock(view, fixture: fixture) { host in
                    let visible = try await mountedText(host)
                    #expect(visible.contains("Dismiss"))
                }
            }
        }
    }

    @Test func streamingEditsOnlyReindexOneMessage() {
        let rows = (0..<10_000).map { index in
            ChatMessage(role: .user, content: index.isMultiple(of: 100) ? "https://example.test/\(index)" : "Text")
        }
        let stream = ChatMessage(role: .assistant, content: "Starting")
        let bot = Bot(name: "Reader", messages: rows + [stream])
        let index = bot.mediaIndex
        #expect(index.items(in: bot).count == 100)
        let cache = bot.transcriptCache
        let queue = cache.projection(bot.messages, revision: bot.historyRevision)
        let viewport = ChatViewport(), scroll = ChatScrollModel()
        viewport.show(bot.id, order: queue.order, model: scroll)
        viewport.jump(to: rows[500].id)
        #expect(viewport.range.contains(500))
        let selection = TranscriptSelection()
        selection.show(bot.id, rows: queue.order) { queue.transcript[$0].content }
        selection.selectAll()
        viewport.later()
        #expect(selection.copiedText.hasPrefix(rows[0].content) && selection.copiedText.hasSuffix("Starting"))
        let readingPage = viewport.range
        #expect(viewport.range.count == ChatViewport.pageSize + ChatViewport.loadBatch)
        for _ in 0..<4 {
            stream.content += " token"
            #expect(index.items(in: bot).count == 100)
            let updated = cache.projection(bot.messages, revision: bot.historyRevision)
            viewport.show(bot.id, order: updated.order, model: scroll)
            #expect(updated.order == queue.order && viewport.range == readingPage)
        }
        #expect(index.extracted == 10_005 && cache.builds == 1)
        rows[0].metadata[TurnWaitCopy.key] = "waiting"
        #expect(cache.projection(bot.messages, revision: bot.historyRevision).waiting.map(\.id) == [rows[0].id])
        stream.content = "[SILENT]"
        #expect(cache.projection(bot.messages, revision: bot.historyRevision).order.last == rows.last?.id)
        rows[0].content = "Removed"
        #expect(index.items(in: bot).count == 99)
    }

    @Test func localAndEmbeddedThumbnailsAreScaled() async throws {
        let bitmap = try #require(NSBitmapImageRep(bitmapDataPlanes: nil, pixelsWide: 180, pixelsHigh: 90,
            bitsPerSample: 8, samplesPerPixel: 4, hasAlpha: true, isPlanar: false, colorSpaceName: .deviceRGB, bytesPerRow: 0, bitsPerPixel: 0))
        let data = try #require(bitmap.representation(using: .png, properties: [:]))
        let file = FileManager.default.temporaryDirectory.appending(path: UUID().uuidString + ".png")
        try data.write(to: file)
        defer { try? FileManager.default.removeItem(at: file) }
        let cache = PreparedImageCache()
        for source in [ImageSource.file(file), .embedded("data:image/png;base64," + data.base64EncodedString())] {
            let thumb = try #require(await cache.image(source, pixels: 40))
            #expect(thumb.width == 40 && thumb.height == 20)
            #expect(await cache.image(source, pixels: 40) === thumb)
            #expect(await cache.image(source, pixels: 0)?.width == 180)
        }
    }

    @Test func coveredTeamPausesAndResumes() async throws {
        let fixture = ServerFixture { request in
            if request.url?.lastPathComponent == "promises" { return (200, ["promises": []]) }
            if request.url?.lastPathComponent == "checkins" { return (200, ["checkins": []]) }
            return (200, ["exchanges": []])
        }
        let bot = Bot(name: "Worker", backend: .herdr)
        fixture.store.bots = [bot]
        let cover = TeamCover()
        try await withMountedBlock(TeamHarness(cover: cover, bot: bot), fixture: fixture) { _ in
            try await Task.sleep(for: .milliseconds(150))
            #expect(fixture.paths.isEmpty)
            cover.covered = false
            try await waitUntil { fixture.paths.count == 4 }
            cover.covered = true
            try await Task.sleep(for: .seconds(10.2))
            #expect(fixture.paths.count == 4)
            cover.covered = false
            try await waitUntil { fixture.paths.count == 8 }
        }
    }

    @Test func missingArchiveRetriesWithoutCachingEmptyRows() async throws {
        let fixture = ServerFixture { _ in (503, [:]) }
        let id = UUID(), archive = fixture.store.grokHistory
        try await withMountedBlock(GrokHistoryView(archiveID: id, count: 1, ownerName: "Reader", expanded: true), fixture: fixture) { host in
            let error = try await mountedText(host)
            #expect(error.contains("Retry") && !error.contains("No imported messages"))
            #expect(!archive.isLoaded(id))
            let row = ArchivedMessage(id: "line", seq: 1, role: "user", text: "Recovered archive line", hidden: false, channel: "chat")
            _ = try GrokHistoryStore.mergeOnDisk([row], sourceID: "source", url: archive.fileURL(for: id), directory: archive.directory)
            try clickMountedButton("Retry", in: host)
            try await waitUntil { archive.loaded[id] == [row] }
            #expect(try await mountedText(host).contains(row.text))
            var revised = row
            revised.text = "Recovered archive line with a revision"
            _ = try archive.merge([revised], sourceID: "source", for: id)
            #expect(archive.loaded[id] == [revised])
            #expect(try await mountedText(host).contains(revised.text))
        }
    }
}

private final class TeamCover: ObservableObject { @Published var covered = true }
private struct TeamHarness: View {
    @ObservedObject var cover: TeamCover
    let bot: Bot
    var body: some View { HerdrTeamActivity(bot: bot).environment(\.inspectorVisible, !cover.covered) }
}
