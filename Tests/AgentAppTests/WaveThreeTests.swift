import AppKit
import SwiftUI
import Testing
@testable import AgentApp

@MainActor func withAccessibleBlock(_ view: some View, fixture: ServerFixture,
                                           size: CGSize = .init(width: 600, height: 480),
                                           check: @MainActor (NSView) async throws -> Void) async throws {
    let app = NSApplication.shared
    let enhanced = NSAccessibility.Attribute(rawValue: "AXEnhancedUserInterface")
    let previous = app.accessibilityAttributeValue(enhanced)
    app.accessibilitySetValue(true, forAttribute: enhanced)
    defer { app.accessibilitySetValue(previous ?? false, forAttribute: enhanced) }
    try await withMountedBlock(view.defaultAppStorage(fixture.store.defaults), fixture: fixture, size: size, check: check)
}

@MainActor func element(_ name: String, role: NSAccessibility.Role? = nil, in root: AnyObject) -> AnyObject? {
    let named = root.accessibilityIdentifier?() == name || root.accessibilityLabel?() == name || root.accessibilityTitle?() == name
    if named, role == nil || root.accessibilityRole?() == role { return root }
    for child in root.accessibilityChildren?() ?? [] {
        if let match = element(name, role: role, in: child as AnyObject) { return match }
    }
    return nil
}

@MainActor func press(_ name: String, in host: NSView) async throws {
    host.layoutSubtreeIfNeeded()
    if let button = element(name, in: host), button.accessibilityPerformPress?() == true {
        try await Task.sleep(for: .milliseconds(120))
    } else {
        try clickMountedButton(name, in: host)
    }
}

@MainActor private struct ResizingWorkspace: View {
    @Observable final class Size { var width: CGFloat = 1120 }
    let size: Size
    var body: some View { ContentView().frame(width: size.width, height: 500) }
}

@Suite(.serialized) @MainActor struct WaveThreeTests {
    private func offline() -> ServerFixture {
        let fixture = ServerFixture { _ in (404, [:]) }
        fixture.store.launchWorkEnabled = false
        return fixture
    }

    @Test func compactPanesRestoreAndNavigate() async throws {
        let fixture = offline(), store = fixture.store
        let bot = Bot(name: "Fixture chat", backend: .herdr)
        store.bots = [bot]
        store.selectedBot = bot
        store.showInfo = true
        #expect(!store.showsInfo(at: 720) && store.showsInfo(at: 980) && store.showsInfo(at: 1120))
        let size = ResizingWorkspace.Size()
        try await withAccessibleBlock(ResizingWorkspace(size: size), fixture: fixture, size: .init(width: 1120, height: 500)) { host in
            _ = try await mountedText(host)
            #expect(element("details.close", in: host) != nil)
            size.width = 720
            try await waitUntil(timeout: .seconds(5)) { element("Show sidebar", in: host) != nil && element("details.close", in: host) == nil }
            #expect(element("chat.actions", in: host) != nil)
            #expect(element("Show sidebar", in: host) != nil && element("details.close", in: host) == nil)
            AppCommand.model.performWorkspaceAction(in: store, windowWidth: 720)
            try await waitUntil(timeout: .seconds(5)) { element("details.close", in: host) != nil }
            #expect(store.infoTab == .model)
            AppCommand.toggleSidebar.performWorkspaceAction(in: store, windowWidth: 720)
            #expect(store.compactPane == .sidebar && !store.showsInfo(at: 720))
            size.width = 980
            try await waitUntil(timeout: .seconds(5)) { element("details.close", in: host) != nil && store.compactPane == nil }
            #expect(element("Hide sidebar", in: host) != nil)
            size.width = 1120
            #expect(store.showsInfo(at: 1120) && !store.sidebarHidden)
        }
    }

    @Test func unifiedInspectorPickerAtBothWidths() async throws {
        let fixture = offline(), tabs = AgentInfoTab.allCases
        for width in [190, 440] {
            try await withAccessibleBlock(InfoTabBar(tabs: tabs, selection: .skills) { _ in }
                .frame(width: CGFloat(width)), fixture: fixture) { host in
                let text = try await mountedText(host)
                #expect(text.contains("Skills"))
                #expect(text.contains("Overview") == (width == 440))
                let name = width == 190 ? "Details section" : "More Details sections"
                let picker = try #require(element(name, in: host))
                let selected: String? = picker.accessibilityValue?()
                #expect(selected == "Skills")
            }
        }
    }

    @Test func sharedScheduleNoticeRetriesIndependentEndpoints() async throws {
        let fixture = offline()
        fixture.store.setHerdrToken("", for: fixture.server)
        let bot = Bot(name: "Schedules", backend: .herdr)
        try await withAccessibleBlock(ScheduleSections(bot: bot, server: fixture.server), fixture: fixture) { host in
            let missing = try await mountedText(host)
            #expect(missing.contains("Open Server Settings") && missing.contains("Retry all"))
            #expect(!missing.contains("Routines unavailable") && !missing.contains("load triggers"))
            fixture.store.setHerdrToken(UUID().uuidString, for: fixture.server)
            try await press("Retry all", in: host)
            try await press("Triggers", in: host)
            let independent = try await mountedText(host)
            #expect(independent.contains("Routines unavailable") && independent.contains("load triggers"))
            #expect(!independent.contains("Retry all"))
        }
    }

    @Test func newBotRetainsRoleAndMutedReplies() async throws {
        let fixture = offline(), store = fixture.store
        try await withAccessibleBlock(BotEditorView(bot: nil, startExpanded: true), fixture: fixture, size: .init(width: 560, height: 720)) { host in
            _ = try await mountedText(host)
            let name = try #require(element(SimpleCopy.name, in: host))
            let role = try #require(element("Role", role: .textField, in: host))
            name.setAccessibilityValue?("Worker")
            role.setAccessibilityFocused?(true)
            try await Task.sleep(for: .milliseconds(100))
            if let editor = host.window?.firstResponder as? NSTextView {
                editor.selectAll(nil)
                editor.insertText("Reviewer", replacementRange: editor.selectedRange())
            } else {
                role.setAccessibilityValue?("Reviewer")
            }
            host.window?.makeFirstResponder(nil)
            try await press(SimpleCopy.notifyAgent, in: host)
            try await press("Main bot", in: host)
            try await press("Save", in: host)
            try await waitUntil(timeout: .seconds(3)) { store.selectedBot?.name == "Worker" }
        }
        let reopened = AppStore(storeURL: store.fileURL, autoStart: false, keyStore: store.keyStore, defaults: store.defaults)
        let bot = try #require(reopened.bots.first { $0.name == "Worker" })
        let fields = BotEditorFields(bot: bot, store: reopened)
        #expect(fields.title == "Reviewer")
        #expect(fields.canManage)
        #expect(!fields.notifications)
    }

    @Test func stagedEditorCancelAndPartialSave() async throws {
        let writes = AwaitableLog<String>()
        let fixture = ServerFixture { request in
            guard request.httpMethod == "POST", let id = request.url?.lastPathComponent else { return (404, [:]) }
            writes.append(id)
            if writes.all.count == 1 { return (409, ["error": "Retry sleep"]) }
            return (200, ["bot": sleepMember(id, sleeping: true)])
        }
        let store = fixture.store
        store.launchWorkEnabled = false
        let bot = Bot(name: "Worker", backend: .herdr)
        store.bots = [bot]
        store.applySleepingBots([], on: fixture.server)
        for cancel in [true, false] {
            try await withAccessibleBlock(BotEditorView(bot: bot, startExpanded: true), fixture: fixture, size: .init(width: 560, height: 720)) { host in
                _ = try await mountedText(host)
                try await press("Main bot", in: host)
                try await press("Sleeping", in: host)
                #expect(!store.isSleeping(bot) && !store.createsHerdrBots(bot) && fixture.paths.isEmpty)
                try await press(cancel ? "Cancel" : "Save", in: host)
                if cancel { #expect(!store.createsHerdrBots(bot) && fixture.paths.isEmpty) }
                else {
                    try await waitUntil(timeout: .seconds(5)) { !fixture.paths.isEmpty }
                    try await waitUntil(timeout: .seconds(5)) { element("Retry failed changes", in: host) != nil }
                    let receipt = try await mountedText(host)
                    #expect(element("Profile and permissions · Saved on this Mac", in: host) != nil || receipt.contains("Saved on this Mac"), Comment(rawValue: receipt))
                    #expect(store.createsHerdrBots(bot) && !store.isSleeping(bot))
                    try await press("Retry failed changes", in: host)
                    try await waitUntil(timeout: .seconds(5)) { store.sleepChanges.isEmpty && store.isSleeping(bot) }
                    #expect(writes.all.count == 2)
                }
            }
        }
        var grant = BotEditorFields(bot: bot, store: store)
        grant.permissions.projects = [.init(id: 1, name: "Example", machine: "Fixture")]
        #expect(store.herdrProjects(for: bot).isEmpty)
        await #expect(throws: (any Error).self) { try await grant.save(.projects, bot: bot, store: store, avatarTouched: false) }
        #expect(store.herdrProjects(for: bot) == grant.permissions.projects)
    }

    @Test func failedProfileWriteRestoresRolesAndPermissions() async throws {
        let fixture = offline(), store = fixture.store
        let current = Bot(name: "Current main", backend: .herdr)
        let worker = Bot(name: "Worker", backend: .herdr)
        store.bots = [current, worker]
        store.setCanManageBots(current, true)
        let committed = try Data(contentsOf: store.fileURL)
        var fields = BotEditorFields(bot: worker, store: store)
        fields.canManage = true
        fields.name = "Renamed"
        fields.permissions.messages = false
        // Model another writer changing this fixture's store after the sheet opened.
        try Data("changed".utf8).write(to: store.fileURL, options: .atomic)
        await #expect(throws: (any Error).self) { try await fields.save(.profile, bot: worker, store: store, avatarTouched: false) }
        #expect(worker.name == "Worker" && store.herdrMainBot(on: fixture.server) === current)
        #expect(store.herdrTakesMessages(worker))
        try committed.write(to: store.fileURL, options: .atomic)
        _ = try await fields.save(.profile, bot: worker, store: store, avatarTouched: false)
        #expect(worker.name == "Renamed" && store.herdrMainBot(on: fixture.server) === worker)
        #expect(!store.herdrTakesMessages(worker))
    }

    @Test func unverifiedAccountAndSkippedRoutines() async throws {
        let fixture = offline()
        let row = HerdrAIRow(id: "fixture", name: "Example program", template: "fixture", state: .unknown(canSignIn: false))
        try await withAccessibleBlock(SetupAIRowView(row: row, install: { _ in }, add: { _ in }, signIn: { _ in }), fixture: fixture) { host in
            let copy = try await mountedText(host)
            #expect(copy.contains("Sign-in not verified") && !copy.contains("Ready") && row.usable)
        }
        let offer = HerdrOffer(programs: [.init(template: "fixture", name: "Fixture", takesModel: false, models: [])])
        for status in [404, 503] {
            let service = ServerFixture { _ in (status, [:]) }
            let rows = await service.store.readServerAIs(on: service.server, key: nil, offer: offer)
            let account = try #require(rows.first)
            #expect(account.usable == (status == 404))
            #expect(WizardCopy.aiState(account.state).contains(status == 404 ? "not verified" : "try again"))
        }
        let manifest = try GrokTemplateParser.parse(Data(#"{"name":"Sample","routines":[{"name":"One","prompt":"First task"},{"name":"Two","prompt":"Second task"}]}"#.utf8))
        #expect(TemplateImportView.summary(TemplateImportMapper.makePlan(from: manifest)).contains("2 routines are skipped"))
        let empty = try GrokTemplateParser.parse(Data(#"{"name":"Sample"}"#.utf8))
        #expect(!TemplateImportView.summary(TemplateImportMapper.makePlan(from: empty)).contains("routines"))
    }

    @Test func importedDescriptionAllowsSecondEdit() async throws {
        let fixture = offline()
        let plan = GrokDestination(serverID: fixture.server.id, offer: .init(), descriptions: ["sample": "First edit"])
        let coordinator = GrokImportCoordinator(store: fixture.store, environment: .live(appVersion: "1"), destination: plan)
        coordinator.items = [.init(id: "sample", name: "Sample", isGroup: false, memberIDs: [],
                                   mark: GrokDefaultLook.mark(for: "sample"), cachedMessages: 0,
                                   newestCachedSeq: 0, hiddenInGrok: false, needsDescriptionEdit: true)]
        try await withAccessibleBlock(GrokFoundStep(coordinator: coordinator, useExportFolder: {}).frame(height: 600), fixture: fixture) { host in
            let copy = try await mountedText(host)
            #expect(copy.contains("Edit description") && copy.contains("First edit"))
            #expect(element("Edit description", in: host) != nil)
        }
        let latest = try #require(coordinator.destinationPlan?.descriptions["sample"])
        var cancelled = false
        try await withAccessibleBlock(GrokDescriptionEditor(name: "Sample", initial: latest, cancel: { cancelled = true },
                                                           save: { coordinator.destinationPlan?.descriptions["sample"] = $0 }), fixture: fixture) { host in
            #expect(try await mountedText(host).contains("First edit"))
            try await press("Cancel", in: host)
            #expect(cancelled)
            #expect(coordinator.destinationPlan?.descriptions["sample"] == "First edit")
        }
    }

    @Test func customPortAndForwardedPairing() {
        var server = offline().server
        for port in [HerdrServer.defaultPort, 12345] {
            server.kind = .local
            server.address = HerdrServer.loopback(port: port)
            #expect(PhonePairing.serveCommand(for: server).hasSuffix(":\(port)"))
            server.kind = .address
            #expect(PhonePairing.serveCommand(for: server).hasSuffix(":<server-port>"))
        }
    }

    @Test func vaultProposalSheetOnlyOffersSaveOrDeny() async throws {
        let fixture = offline()
        let request = HerdrVault.Request(id: "fixture", bot: "Bot", name: "REPORTS_PIN", label: "Value from your chat",
                                         description: "Save only", needsValue: false, canAllowPermanently: false, proposal: true)
        try await withAccessibleBlock(HerdrVaultRequestSheet(server: fixture.server, request: request, done: {}), fixture: fixture) { host in
            let text = try await mountedText(host)
            #expect(text.contains("Save to Vault") && text.contains("Deny"))
            #expect(text.contains("REPORTS_PIN") && text.contains("Value from your chat"))
            #expect(!text.contains("Secret value") && !text.contains("Allow once"))
            #expect(!text.contains("One command within 5 minutes"))
        }
    }

    @Test func vaultRepeatedGrantButton() async throws {
        let fixture = offline()
        for needsValue in [false, true] {
            let request = HerdrVault.Request(id: "fixture", bot: "Bot", name: "Example", label: "Example value",
                                             description: "Test request", needsValue: needsValue, canAllowPermanently: true)
            try await withAccessibleBlock(HerdrVaultRequestSheet(server: fixture.server, request: request, done: {}), fixture: fixture) { host in
                #expect(try await mountedText(host).contains(needsValue ? "Save and allow once" : "Allow once"))
                let options = try await mountedText(host)
                #expect(options.contains("One command within 5 minutes"))
                #expect(options.contains("Deny"))
                #expect(options.contains("sends the bot a notice"))
                try await press("Allow up to 10 commands in 30 minutes", in: host)
                #expect(try await mountedText(host).contains(needsValue ? "Save and allow repeated use" : "Allow repeated use"))
                try await press("Allow permanently for this bot", in: host)
                #expect(try await mountedText(host).contains(needsValue ? "Save and allow permanently" : "Allow permanently"))
            }
        }
    }

    @Test func vaultPermanentGrantRevoke() async throws {
        let grant = HerdrVault.Grant(id: "fixture", bot: "Research", name: "REPORT_TOKEN")
        var revoked = 0
        try await withAccessibleBlock(HerdrVaultGrantRow(grant: grant) { revoked += 1 }, fixture: offline()) { host in
            let text = try await mountedText(host)
            #expect(text.contains(grant.bot) && text.contains(grant.name))
            try await press("Revoke", in: host)
            #expect(revoked == 1)
        }
    }

    @Test func notificationDenialAndRecoveryLink() async throws {
        let fixture = offline()
        try await withAccessibleBlock(NotificationPreference(enabled: .constant(true), available: true, status: { .denied },
                                                          request: { false }), fixture: fixture) { host in
            let text = try await mountedText(host)
            #expect(text.contains("macOS is blocking notifications") && text.contains("Open macOS Notification Settings"))
        }
    }

    @Test(arguments: [false, true]) func emptyAndFailedCatalogCanRetry(forReviewer: Bool) async throws {
        let attempts = AwaitableLog<String>()
        let fixture = ServerFixture { _ in
            attempts.append("read")
            if attempts.all.count == 1 { return (500, ["error": "Unavailable"]) }
            return (200, ["models": [["id": "sample", "label": "Recovered model"]]])
        }
        let template = HerdrClient.Template(name: "fixture", description: nil, error: nil, runtime: nil,
                                            modelAgent: "fixture", discoverModels: true)
        let tier = HerdrHelperPolicy.Tier(template: "fixture", model: "")
        let policy = HerdrHelperPolicy(maxRunning: 1, stopAfterSeconds: 60,
                                       difficulties: forReviewer ? [:] : ["easy": tier],
                                       review: forReviewer ? tier : nil)
        let loaded = HerdrHelperPolicySection.Loaded(settings: .init(policy: policy), templates: [template], models: ["fixture": []])
        try await withAccessibleBlock(HerdrHelperPolicySection(server: fixture.server, preset: loaded), fixture: fixture) { host in
            let initial = try await mountedText(host)
            let emptyMessage = forReviewer ? "No reviewer models listed for this program." : "No models listed for this program."
            #expect(initial.contains(emptyMessage))
            #expect(initial.contains("Reviewer after helper") == forReviewer)
            try await press("Retry models for fixture", in: host)
            #expect(try await mountedText(host).contains("load models"))
            try await press("Retry models for fixture", in: host)
            #expect(try await mountedText(host).contains("Recovered model"))
            #expect(attempts.all.count == 2)
        }
    }

    @Test func helperKindsAreReorderedAndASaveOverANewerRevisionKeepsTheChanges() async throws {
        let posted = AwaitableLog<String>()
        let fixture = ServerFixture { request in
            posted.append((request.httpMethod ?? "") + " " + (request.url?.path ?? ""))
            return (409, ["error": "Someone saved it after you opened it. Load it again."])
        }
        let model = { (name: String) in HerdrHelperMatrix.Model(template: "fixture", model: name, weight: 1, enabled: true) }
        let matrix = HerdrHelperMatrix(v: 1, rev: 2, enabled: false, near: .init(week: 85, fiveHour: 90, paceFrom: 50),
                                       models: ["sample-a": model("sample-a"), "sample-b": model("sample-b")],
                                       kinds: ["coding": .init(difficulty: "medium", order: ["sample-a", "sample-b"])], review: .init(order: ["sample-a"]))
        try await withAccessibleBlock(HerdrHelperKindsSection(server: fixture.server, preset: .init(matrix: matrix)), fixture: fixture) { host in
            #expect(try await mountedText(host).contains("By kind of task"))
            try await press("Move sample-b up in Coding", in: host)
            try await press("Save models by kind", in: host)
            let text = try await mountedText(host)
            #expect(text.contains("Someone saved it after you opened it.") && text.contains("Load again") && text.contains("Revert"))
            #expect(posted.all == ["POST /api/helper-capabilities"])
        }
    }

    @Test func reducedMotionReadinessAndCopyFeedback() async throws {
        let fixture = offline(), store = fixture.store
        let bot = Bot(name: "Example", backend: .herdr)
        store.bots = [bot]
        store.herdrReadiness[bot.id] = .starting(program: "Fixture")
        try await withAccessibleBlock(ChatView(bot: bot).frame(height: 460), fixture: fixture) { host in
            #expect(try await mountedText(host).contains("Starting Fixture"))
            let before = try #require(element("chat.showDetails", in: host)?.accessibilityFrame?())
            store.herdrReadiness[bot.id] = .ready
            #expect(try await mountedText(host).contains("Ready"))
            #expect(element("chat.showDetails", in: host)?.accessibilityFrame?() == before)
        }
        try await withAccessibleBlock(HerdrReadinessMark(readiness: .starting(program: "Fixture"), reduceMotion: true), fixture: fixture) { host in
            let text = try await mountedText(host)
            #expect(text.contains("Starting Fixture"))
        }
        var copied: NSPasteboardItem?
        let block = CodeBlock(code: "sample", run: .init(value: .init("sample"), offset: 0))
            .environment(\.writeChatClipboard, { copied = $0; return true })
            .environment(\.showTranscriptActions, true)
        try await withAccessibleBlock(block, fixture: fixture) { host in
            _ = try await mountedText(host)
            try await press("Copy code", in: host)
            try await waitUntil(timeout: .seconds(2)) { element("Copied code", in: host) != nil }
            #expect(copied?.string(forType: .string) == "sample")
            try await waitUntil(timeout: .seconds(4)) { element("Copy code", in: host) != nil }
        }
    }

    @Test func pinnedAttentionAndBoundedFourCardTray() async throws {
        let fixture = offline(), store = fixture.store
        let bots = (1...4).map { Bot(name: "Member \($0)", backend: .herdr) }
        let group = GroupChat(name: "Review group", memberIDs: bots.map(\.id))
        store.bots = bots
        store.groups = [group]
        store.applySleepingBots([bots[0].id.uuidString.lowercased()], on: fixture.server)
        store.herdrPrompts[bots[0].id] = .init(since: .now)
        try await withAccessibleBlock(BotRow(bot: bots[0], drafts: store.drafts, pinned: true, botToDelete: .constant(nil)), fixture: fixture) { host in
            _ = try await mountedText(host)
            let tile = try #require(element("sidebar.bot.Member 1", in: host))
            let value: String? = tile.accessibilityValue?()
            #expect(value?.contains("Needs you") == true && value?.contains("Sleeping") == true)
        }
        for bot in bots {
            store.herdrPromptBook.groupSignIns[group.id, default: [:]][bot.id] = .init(program: "Fixture", needsSignIn: true, since: .now)
        }
        try await withAccessibleBlock(GroupChatView(group: group).frame(width: 980, height: 600), fixture: fixture, size: .init(width: 980, height: 600)) { host in
            let text = try await mountedText(host)
            #expect(text.contains("4 members need review"))
            let tray = try #require(element("Group reviews", in: host)?.accessibilityFrame?())
            #expect(tray.height > 60 && tray.height <= 161)
            #expect(element("Message", in: host) != nil)
        }
    }
}

extension WaveThreeTests {
    @Test func arrowKeysCompleteLongMultilingualMention() async throws {
        let prefix = String(repeating: "ę", count: 45)
        let names = [prefix + "一" + String(repeating: "語", count: 16),
                     prefix + "二" + String(repeating: "ก", count: 16) + "🧑🏽‍💻"]
        let members = names.map { GroupRouting.Member(id: UUID(), name: $0) }
        let roster = members + (2..<999).map { GroupRouting.Member(id: UUID(), name: prefix + String($0)) }
        let draft = "@" + prefix
        let menu = MentionMenu()
        let composer = ComposerView(text: .constant(draft), attachments: .constant([]), isStreaming: false,
                                    send: {}, stop: {}, mentionMembers: roster, mentionMenu: menu)
        try await withAccessibleBlock(composer, fixture: offline()) { host in
            _ = try await mountedText(host)
            #expect(element("@" + names[1], in: host) != nil)
            #expect(element("@" + roster[5].name, in: host) != nil)
            #expect(element("@" + roster[6].name, in: host) == nil)
            #expect(menu.handle(key: 125, choices: members, selected: members[0], draft: draft) == .highlight(members[1]))
            let selected = try #require(members.first { $0.id == menu.active })
            for key: UInt16 in [48, 36] {
                guard case .insert(let member) = menu.handle(key: key, choices: members, selected: selected, draft: draft) else {
                    Issue.record("The highlighted member should be inserted")
                    return
                }
                #expect(GroupRouting.complete(draft, with: member.name) == "@" + names[1] + " ")
            }
            #expect(menu.handle(key: 126, choices: members, selected: selected, draft: draft) == .highlight(members[0]))
            #expect(menu.handle(key: 53, choices: members, selected: members[0], draft: draft) == .dismiss)
            try await waitUntil(timeout: .seconds(3)) { element("@" + names[0], in: host) == nil }
        }
        #expect(!GroupRouting.hasMention(in: "post it in @#releases"))
        #expect(!GroupRouting.hasMention(in: "post it in @*"))
        for name in ["ภาษาไทย", "Żółw", "👩🏽‍💻助手", "اللغة"] {
            let member = GroupRouting.Member(id: UUID(), name: name)
            #expect(GroupRouting.audience(for: "@" + name, members: [member]) == .resolved([name]))
        }
    }

    @Test func deletingWorkflowRowsPreservesSiblingIdentity() async throws {
        let fixture = ServerFixture { _ in (404, [:]) }
        fixture.store.launchWorkEnabled = false
        let bots = ["Writer", "Reviewer"].map { Bot(name: $0) }
        let group = GroupChat(name: "Fixture", memberIDs: bots.map(\.id))
        fixture.store.bots = bots
        fixture.store.groups = [group]
        let names = ["First", "Second", "Third"]
        let workflow = TeamWorkflow(skills: names.map { .init(name: $0, instructions: "Use " + $0) },
                                    handoffs: names.map { .init(recipient: bots[1].id, condition: $0) })
        group.workflows[bots[0].id] = workflow
        try await withAccessibleBlock(TeamWorkflowEditor(group: group, bot: bots[0]), fixture: fixture) { host in
            func ids(_ prefix: String, _ root: AnyObject) -> [String] {
                let id = root.accessibilityIdentifier?() ?? ""
                return (id.hasPrefix(prefix) ? [id] : []) + (root.accessibilityChildren?() ?? []).flatMap { ids(prefix, $0 as AnyObject) }
            }
            _ = try await mountedText(host)
            let skills = ids("workflow.skill.", host), handoffs = ids("workflow.handoff.", host)
            #expect(skills.count == 3 && handoffs.count == 3)
            let last = try #require(skills.last)
            let field = try #require(element(last, in: host))
            field.setAccessibilityFocused?(true)
            try await Task.sleep(for: .milliseconds(100))
            try await press("Remove skill First", in: host)
            try await press("Remove handoff rule", in: host)
            #expect(ids("workflow.skill.", host) == Array(skills.dropFirst()))
            #expect(ids("workflow.handoff.", host) == Array(handoffs.dropFirst()))
            let survivor = try #require(element(last, in: host))
            survivor.setAccessibilityFocused?(true)
            try await Task.sleep(for: .milliseconds(100))
            let editor = try #require(host.window?.firstResponder as? NSTextView)
            editor.selectAll(nil)
            editor.insertText("Edited third", replacementRange: editor.selectedRange())
            host.window?.makeFirstResponder(nil)
            try await press("Save", in: host)
            #expect(group.workflows[bots[0].id]?.skills.map(\.name) == ["Second", "Edited third"])
            #expect(group.workflows[bots[0].id]?.skills.last?.instructions == "Use Third")
            #expect(group.workflows[bots[0].id]?.handoffs == Array(workflow.handoffs.dropFirst()))
        }
    }
}
