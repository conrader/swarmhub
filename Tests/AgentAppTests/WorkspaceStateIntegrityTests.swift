import AppKit
import SwiftUI
import Testing
@testable import AgentApp

@Suite(.serialized) @MainActor struct WorkspaceStateIntegrityTests {
    @Test func partialFleetReadsRecoverWithoutAnAllClear() async throws {
        let fixture = ServerFixture { _ in (503, [:]) }
        let first = fixture.server
        var second = first
        second.id = "second"
        second.name = "Second"
        let servers = [first, second]
        let inboxes = Dictionary(uniqueKeysWithValues: servers.map {
            ($0.id, WorkspaceApprovalInbox(server: $0, requests: [:], unavailable: false))
        })
        var readings = [first.id: WorkspaceAttentionReading(server: first)]
        func status(_ checking: Set<String> = []) -> WorkspaceCoverage {
            .status(required: servers, hasDeferred: false, checking: checking, approvals: inboxes, readings: readings)
        }
        #expect(status() == .checking)
        readings[second.id] = WorkspaceAttentionReading(server: second, unavailable: true)
        #expect(status() == .unavailable)
        #expect(status().badge(0) == "?" && status().accessibleCount(0).contains("unavailable"))
        try await withMountedBlock(VStack {
            SidebarAttentionButton()
            WorkspaceActivityView(attentionOnly: true)
        }.environment(\.workspaceCoverage, status()).frame(width: 580, height: 360), fixture: fixture) { host in
            let text = try await mountedText(host)
            #expect(text.contains("unavailable") && !text.contains("No pending items"))
        }
        readings[second.id] = WorkspaceAttentionReading(server: second)
        #expect(status([second.id]) == .checking)
        #expect(status() == .complete && status().badge(0) == "0")
        #expect(WorkspaceCoverage.status(required: [first], hasDeferred: true, checking: [], approvals: inboxes,
                                         readings: readings) == .deferred)
    }

    @Test func confirmedAutonomyReportsPartialWrites() async {
        let rejected = Bot(name: "Third", backend: .herdr)
        let failedID = rejected.id.uuidString.lowercased()
        let writes = AwaitableLog<String>()
        let levels = AwaitableLog<(String, String)>()
        let fixture = ServerFixture { request in
            let id = request.url!.lastPathComponent
            let prior = levels.all.last { $0.0 == id }?.1 ?? "inherit"
            var current = prior
            if request.httpMethod == "POST" {
                writes.append(id)
                if id == failedID && writes.all.count == 3 { return (503, ["error": "Offline"]) }
                guard let data = request.bodyData,
                      let body = try? JSONSerialization.jsonObject(with: data) as? [String: Any],
                      (body["expected_autonomy"] as? String ?? "inherit") == prior else { return (409, [:]) }
                current = (body["change_autonomy"] as? [String: String])?["set"] ?? "inherit"
                levels.append((id, current))
            }
            var json: [String: Any] = ["auto_mode": true, "guarded_autonomy": true]
            if current != "inherit" { json["autonomy"] = current }
            return (200, json)
        }
        let store = fixture.store
        let first = Bot(name: "One", backend: .herdr), next = Bot(name: "Two", backend: .herdr)
        let hidden = Bot(name: "Hidden", backend: .herdr), archive = Bot(name: "Archive", backend: .herdr)
        hidden.isHidden = true
        archive.archivedMembers = []
        let foreign = Bot(name: "Elsewhere", backend: .herdr)
        var other = fixture.server
        other.id = "other"
        store.addLegacyHerdrServer(other, token: nil)
        store.setHerdrServer(other.id, for: foreign)
        let fourth = Bot(name: "Fourth", backend: .herdr)
        store.bots = [first, next, rejected, fourth, hidden, archive, foreign, Bot(name: "Sample", backend: .herdr, isDemo: true)]
        let scope = store.autonomyScope(level: "full", on: fixture.server)
        #expect(scope.confirmation(includeHidden: false) == "Apply “Does not ask” to 4 locally known bots on Fixture?")
        #expect(scope.selected(includeHidden: true).map(\.id) == [first.id, next.id, rejected.id, fourth.id, hidden.id])
        #expect(fixture.paths.isEmpty)
        var updated: [UUID] = []
        let initial = AutonomyReceipt(scope, includeHidden: false)
        var receipt = await store.updateAutonomy(initial, operation: .apply) { id, _ in updated.append(id) }
        #expect(updated == [first.id, next.id])
        #expect(receipt.rows.map(\.id) == [first.id, next.id, rejected.id, fourth.id])
        #expect(receipt.rows[0].outcome == .changed && receipt.rows[1].outcome == .changed)
        if case .failed = receipt.rows[2].outcome {} else { Issue.record("Expected a failed third write") }
        #expect(receipt.rows[3].outcome == .unattempted)
        receipt = await store.updateAutonomy(receipt, operation: .retry) { id, _ in updated.append(id) }
        #expect(updated == [first.id, next.id, rejected.id] && writes.all.count == 4)
        #expect(receipt.rows[3].outcome == .unattempted)
        receipt = await store.updateAutonomy(receipt, operation: .resume) { id, _ in updated.append(id) }
        #expect(updated == [first.id, next.id, rejected.id, fourth.id] && writes.all.count == 5)
        #expect(receipt.rows.allSatisfy { $0.outcome == .changed })
        levels.append((next.id.uuidString.lowercased(), "careful"))
        receipt = await store.updateAutonomy(receipt, operation: .restore) { _, _ in }
        #expect(receipt.rows[0].outcome == .restored && receipt.rows[2].outcome == .restored)
        #expect(writes.all.count == 8 && levels.all.last?.1 == "inherit")
        if case .restoreFailed = receipt.rows[1].outcome {} else { Issue.record("A subsequent manual change must survive Undo") }
        #expect(receipt.rows[3].outcome == .restored)
    }

    @Test func stagedMainRoleKeepsPermissionLocked() async throws {
        let fixture = ServerFixture { _ in (503, [:]) }
        let store = fixture.store
        store.launchWorkEnabled = false
        let bot = Bot(name: "Worker", backend: .herdr)
        store.bots = [bot]
        var fields = BotEditorFields(bot: bot, store: store)
        fields.canManage = true
        try await withMountedBlock(BotEditorAdvancedSection(bot: bot, fields: .constant(fields)), fixture: fixture) { host in
            let text = try await mountedText(host)
            #expect(text.contains("Main bot") && text.contains("Changes take effect when you save."))
            #expect(!text.contains("Ask me before creating bots"))
        }
        #expect(!store.createsHerdrBots(bot) && !store.herdrAsksFirst(bot))
    }

    @Test func stagedKeysLeaveActiveCredentialsIntact() async throws {
        let fixture = ServerFixture { _ in (401, [:]) }
        let store = fixture.store
        for kind in [HerdrServer.Kind.local, .address] {
            var server = fixture.server
            server.kind = kind
            server.id = kind.rawValue
            let working = UUID().uuidString
            store.setHerdrToken(working, for: server)
            var draft = ServerKeyDraft(text: "partial")
            #expect(store.herdrToken(for: server) == working)
            do {
                _ = try await store.testHerdrServer(server, token: draft.replacement)
                Issue.record("The fixture rejects the staged key")
            } catch {
                #expect(store.herdrToken(for: server) == working)
            }
            draft = ServerKeyDraft()
            draft.apply(to: server, store: store)
            #expect(store.herdrToken(for: server) == working)
            let replacement = UUID().uuidString
            draft.text = replacement
            draft.apply(to: server, store: store)
            #expect(store.herdrToken(for: server) == replacement && draft.text.isEmpty)
            store.setHerdrToken("", for: server)
            #expect(store.keyStore.key(for: server.keyAccount).isEmpty)
        }
        let sent = MockHTTPProtocol.recorded(fixture.host)
        #expect(sent.count == 2)
        #expect(sent.allSatisfy { $0.value(forHTTPHeaderField: "Authorization") == "Bearer partial" })
    }

    @Test func unreadableRetryVideoSurvivesRelaunch() throws {
        let fixture = ServerFixture { _ in (503, [:]) }
        let store = fixture.store
        store.launchWorkEnabled = false
        let bot = Bot(name: "Video", backend: .herdr)
        let missing = ChatAttachment(id: UUID(), kind: .video, name: "missing.mov", mimeType: "video/quicktime",
                                     byteCount: 1, fileName: "absent.mov")
        let user = ChatMessage(role: .user, content: "Review", attachments: [missing])
        let metadata = [TurnKey.why: "offline", TurnKey.ambiguous: "1", TurnKey.retry: "confirm"]
        let reply = ChatMessage(role: .assistant, content: "", metadata: metadata, turnState: .notSent)
        bot.messages = [user, reply]
        store.bots = [bot]
        store.retry(reply)
        #expect(store.canRetry(reply) && !reply.isStreaming && reply.metadata == metadata)
        #expect(!store.anyTurnRunning && fixture.paths.isEmpty)
        #expect(bot.messages.last?.content.contains("Can’t read “missing.mov”") == true)
        let reopened = AppStore(storeURL: store.fileURL, autoStart: false, keyStore: store.keyStore, defaults: store.defaults)
        let restored = try #require(reopened.bots.first?.messages.first { $0.id == reply.id })
        #expect(restored.metadata == metadata && !restored.isStreaming && reopened.canRetry(restored))
    }

    @Test func detailsCommandsDismissDockedTerminal() {
        let fixture = ServerFixture { _ in (503, [:]) }
        let store = fixture.store
        let bot = Bot(name: "Inspector", backend: .herdr)
        store.bots = [bot]
        store.selectedBot = bot
        #expect(AppCommand.model.shortcutText == "⌥⌘6")
        for command in [AppCommand.model, .media] {
            store.inspectorTerminal = TerminalBrowserRequest(server: fixture.server)
            store.showInfo = false
            command.performWorkspaceAction(in: store)
            #expect(store.inspectorTerminal == nil && store.showInfo && store.visibleInfoTab(for: bot) == command.infoTab)
        }
    }

    @Test func newBotTemplatePreservesMultilineDraft() throws {
        let drafts = ComposerDrafts()
        let manager = UUID(), peer = UUID()
        let original = "First line\nSecond line"
        drafts.set(original, for: manager)
        let inserted = try #require(ManageBotsAction.newBot.insertingRequest(in: drafts.text(for: manager)))
        drafts.set(inserted, for: manager)
        drafts.set("Other chat", for: peer)
        #expect(drafts.text(for: manager) == original + "\n\n" + (ManageBotsAction.newBot.request ?? ""))
    }

    @Test func semanticChipsMeetContrastOnTheirWash() {
        for tone in FactChipTone.allCases {
            for dark in [false, true] {
                let colors = tone.colors(dark: dark)
                let surface = Palette.rgb(Palette.card, dark: dark)
                let wash = Palette.rgb(tone.tint, dark: dark).over(surface, opacity: tone == .neutral ? 0.07 : 0.14)
                #expect(colors.background == RGB(wash.hex))
                #expect(colors.ink.contrast(with: colors.background) >= 4.5)
            }
        }
    }
}
