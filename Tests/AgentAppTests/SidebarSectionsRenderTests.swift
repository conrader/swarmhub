import AppKit
import SwiftUI
import Testing
@testable import AgentApp

/// Keep both buttons mounted across the transfer. The only magenta ink in this fixture is the role star.
@MainActor @Test func mainBotStarStandsBesideTheNameAndNeverOnTheFace() async throws {
    _ = NSApplication.shared
    let store = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
    let pinned = Bot(name: "Pinned", backend: .herdr, avatarName: .faceMint)
    let regular = Bot(name: "Regular", backend: .herdr, avatarName: .faceMint)
    let group = GroupChat(name: "Group", memberIDs: [pinned.id, regular.id])
    store.bots = [pinned, regular]
    store.groups = [group]
    store.selectedBot = nil
    store.selectedGroup = nil
    let size = CGSize(width: 300, height: 200)
    let view = VStack(spacing: 0) {
        BotRow(bot: pinned, drafts: store.drafts, selected: false, pinned: true, botToDelete: .constant(nil))
        BotRow(bot: regular, drafts: store.drafts, selected: false, botToDelete: .constant(nil))
    }
    .frame(width: size.width, height: size.height, alignment: .top)
    .environmentObject(store).tint(Color(nsColor: .magenta)).background(Color.white)
    let host = NSHostingView(rootView: view)
    let window = NSWindow(contentRect: CGRect(origin: .zero, size: size), styleMask: [.borderless], backing: .buffered, defer: true)
    window.isReleasedWhenClosed = false
    window.contentView = host
    defer { window.close() }

    func starColumns() async throws -> IndexSet {
        try await Task.sleep(for: .milliseconds(100))
        host.layoutSubtreeIfNeeded()
        let image = try #require(host.bitmapImageRepForCachingDisplay(in: host.bounds))
        host.cacheDisplay(in: host.bounds, to: image)
        let scale = CGFloat(image.pixelsWide) / size.width
        var columns = IndexSet()
        for x in 0..<image.pixelsWide {
            for y in 0..<image.pixelsHigh {
                guard let color = image.colorAt(x: x, y: y)?.usingColorSpace(.sRGB) else { continue }
                // The display profile can raise green when converting the tinted glyph to sRGB.
                let magenta = min(color.redComponent, color.blueComponent)
                if magenta > 0.8 && magenta - color.greenComponent > 0.5 {
                    columns.insert(Int(CGFloat(x) / scale))
                    break
                }
            }
        }
        return columns
    }

    store.setCanManageBots(pinned, true)
    let first = try await starColumns()
    let face = Int(SidebarMetrics.rowPadding + SidebarMetrics.mark + SidebarMetrics.markGap)
    #expect(first.count >= 5 && first.allSatisfy { $0 > face })
    store.setCanManageBots(regular, true)
    let next = try await starColumns()
    let nameWidth = (regular.name as NSString).size(withAttributes: [.font: NSFont.systemFont(ofSize: SidebarMetrics.nameSize, weight: .medium)]).width
    let nameEnd = Int(SidebarMetrics.rowPadding + SidebarMetrics.mark + SidebarMetrics.markGap + nameWidth)
    #expect(next.count >= 5 && next.allSatisfy { (nameEnd...(nameEnd + 20)).contains($0) })
    store.setCanManageBots(regular, false)
    let cleared = try await starColumns()
    #expect(cleared.isEmpty)
}

/// At the Interactive Preview's 236 pt column width, opening a parent's branch keeps its
/// entire second line available. Compare the same row with and without its disclosure.
@MainActor @Test func parentSessionControlPreservesTheFullBotSummary() async throws {
    let store = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
    store.loadSamples()
    let bot = try #require(store.bots.first(where: SampleWorkspace.isCoordinator))
    let roots = store.sidebarRoots(for: bot)
    let groups = store.sidebarSessionGroups(for: bot, roots: roots)
    try #require(!groups.isEmpty)
    store.setSessionsExpanded(false, for: bot)
    let size = CGSize(width: SidebarMetrics.width.ideal - 2 * SidebarMetrics.listInset, height: SidebarMetrics.rowHeight)
    func fragmentInk(_ groups: [SidebarSessionGroup]) async throws -> IndexSet {
        let view = SidebarBotSessions(bot: bot, groups: groups) { inset in
            BotRow(bot: bot, drafts: store.drafts, selected: false, botToDelete: .constant(nil), headerInset: inset)
        }.environmentObject(store).frame(width: size.width, height: size.height).background(AppColor.sidebar)
        let data = try #require(await SnapshotRenderer.png(view, size: size, scale: 1, scheme: .dark))
        let image = try #require(NSBitmapImageRep(data: data))
        var ink = IndexSet()
        // Right-hand end of the summary, below the title and above the next row.
        for x in 140..<image.pixelsWide {
            for y in 29..<43 {
                if let color = image.colorAt(x: x, y: y)?.usingColorSpace(.sRGB), color.greenComponent > 0.35 {
                    ink.insert(x)
                    break
                }
            }
        }
        return ink
    }
    let whole = try await fragmentInk([])
    try #require(whole.count > 12)
    let withDisclosure = try await fragmentInk(groups)
    #expect(withDisclosure == whole)
}

/// A bot with helpers is its own row and one row for each helper under it. In 0.8.258 the first helper stood on the
/// bot's row, and the line beside the helpers ran through the bot's face (#todo-6659).
@MainActor @Test func helpersStandUnderTheirBotAndNeverOnIt() async throws {
    let fixture = ServerFixture { _ in (404, [:]) }, store = fixture.store
    store.launchWorkEnabled = false
    let research = Bot(name: "Research", backend: .herdr), hub = Bot(name: "Hub", backend: .herdr)
    store.bots = [research, hub]
    store.selectedBot = nil
    func helpers(_ names: [String], parent: String) -> HerdrClient.Helpers {
        .init(core: "c", parent: .init(address: parent, createdMs: 1), helpers: names.enumerated().map { index, name in
            .init(address: "\(parent)-\(index)", createdMs: UInt64(index + 2), name: name, state: "live", status: .init(state: "working"))
        })
    }
    store.herdrHelpers[research.id] = helpers(["grants", "treasury", "policy"], parent: "t1")
    store.herdrHelpers[hub.id] = helpers(["audit"], parent: "t2")
    let size = CGSize(width: SidebarMetrics.width.ideal, height: 900)
    let view = SidebarView(selection: .constant(nil)).frame(width: size.width, height: size.height)
    try await withAccessibleBlock(view, fixture: fixture, size: size) { host in
        @MainActor func frame(_ name: String) throws -> CGRect { try #require(element(name, in: host)?.accessibilityFrame?(), "\(name)") }
        try await waitUntil(timeout: .seconds(5)) { element("Helper audit, Working", in: host) != nil && element("Helper policy, Working", in: host) != nil }
        for (bot, names) in [("Research", ["grants", "treasury", "policy"]), ("Hub", ["audit"])] {
            var above = try frame("sidebar.bot." + bot)
            // The frames are those of whole rows, not of their letters.
            #expect(above.height >= SidebarMetrics.rowHeight - 0.5)
            for name in names {
                let row = try frame("Helper \(name), Working")
                // Screen coordinates: up is larger.
                #expect(row.maxY <= above.minY + 0.5, "\(name) \(row) stands under \(above)")
                #expect(above.minY - row.maxY < 8, "\(name) follows directly")
                #expect(row.height >= HerdrHelperRow.height - 0.5)
                above = row
            }
        }
    }
}

/// The sidebar with nothing organised, then with pins, two sections and a fold, rendered offscreen for review and
/// written to `$TMPDIR/AgentAppSnapshots-sidebar/`. Synthetic bots only.
@MainActor @Test func theOrganisedSidebarRenders() async throws {
    let store = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
    func message(_ time: TimeInterval, _ text: String) -> ChatMessage {
        ChatMessage(role: .user, content: text, createdAt: Date(timeIntervalSince1970: time))
    }
    let names = ["Jarvis", "Reactor", "Infra", "Plainsay", "Builder", "Boppy", "Finance Controller", "A bot with a very long name indeed"]
    var bots: [Bot] = []
    for (index, name) in names.enumerated() {
        bots.append(Bot(name: name, messages: [message(Double(1000 - index * 10), "Latest line from \(name)")]))
    }
    let crew = GroupChat(name: "Crew", memberIDs: [bots[0].id, bots[1].id], messages: [message(500, "A line in the group")])
    store.bots = bots
    store.groups = [crew]
    store.selectedBot = bots[4]

    let folder = FileManager.default.temporaryDirectory.appending(path: "AgentAppSnapshots-sidebar", directoryHint: .isDirectory)
    try FileManager.default.createDirectory(at: folder, withIntermediateDirectories: true)
    func render(_ name: String) async throws {
        let view = SidebarView(selection: .constant(store.selectedBot)).environmentObject(store)
            .defaultAppStorage(store.defaults).frame(width: 300, height: 760).background(AppColor.sidebar)
        let data = try #require(await SnapshotRenderer.png(view, size: NSSize(width: 300, height: 760), scale: 2))
        let image = try #require(NSBitmapImageRep(data: data))
        #expect(image.pixelsWide == 600 && image.pixelsHigh == 1520, "\(name)")
        try data.write(to: folder.appending(path: "\(name).png"))
    }
    try await render("0-plain")

    store.createSidebarSection(named: "Work", adding: bots[1].id)
    store.createSidebarSection(named: "Side projects", adding: bots[5].id)
    let work = try #require(store.sidebar.sections.first { $0.name == "Work" })
    let side = try #require(store.sidebar.sections.first { $0.name == "Side projects" })
    store.moveChat(bots[2].id, toSection: work.id)
    store.moveChat(bots[3].id, toSection: work.id)
    store.moveChat(bots[6].id, toSection: side.id)
    store.setPinned(bots[0].id, true)
    store.setPinned(bots[4].id, true)
    store.setPinned(crew.id, true)
    store.setPinned(bots[7].id, true)
    let layout = store.sidebarLayout
    // Every chat is pinned or in a section, so no empty "Unsectioned" is listed.
    #expect(layout.pinned.count == 4 && layout.sections.map(\.name) == ["Work", "Side projects"])
    try await render("1-sections-and-pins")

    store.setSidebarSectionCollapsed(side.id, true)
    #expect(store.sidebarLayout.sections.first { $0.id == side.id }?.isCollapsed == true)
    try await render("2-one-section-folded")
}

@MainActor @Test func updateNoticeFitsTheNarrowSidebarInBothAppearances() async throws {
    let notice = UpdateNotice()
    notice.appVersion = "0.8.10"
    notice.serversBehind = 2
    let folder = FileManager.default.temporaryDirectory.appending(path: "AgentAppSnapshots-sidebar", directoryHint: .isDirectory)
    try FileManager.default.createDirectory(at: folder, withIntermediateDirectories: true)
    for scheme in [ColorScheme.light, .dark] {
        let view = ReviewUpdatesButton(notice: notice)
            .frame(width: SidebarMetrics.width.min).background(AppColor.sidebar)
            .tint(AppTheme.accentColor(for: AppTheme.defaultAccent))
        let host = NSHostingView(rootView: view)
        let size = host.fittingSize
        #expect(size.width == SidebarMetrics.width.min && size.height >= 24 && size.height <= 40)
        let data = try #require(await SnapshotRenderer.png(view, size: size, scheme: scheme))
        try data.write(to: folder.appending(path: "update-\(scheme == .dark ? "dark" : "light").png"))
    }
}

@MainActor @Test func compactUpdateNoticeFitsTheHeaderAndDisappearsWhenCurrent() {
    let notice = UpdateNotice()
    let button = ReviewUpdatesButton(compact: true, notice: notice)
    #expect(NSHostingView(rootView: button).fittingSize == .zero)

    notice.appVersion = "0.8.16"
    let size = NSHostingView(rootView: button).fittingSize
    #expect(size.width > 24 && size.width < 110)
    #expect(size.height == 24)
}
