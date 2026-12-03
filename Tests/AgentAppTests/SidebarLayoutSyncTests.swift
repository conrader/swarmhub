import Foundation
import Testing
@testable import AgentApp

// The sidebar layout the Mac keeps on a workspace for the iPhone: what is written, how a server copy is taken in,
// how a local change made over an older copy is applied again, and what a sync round decides.

@Suite struct SidebarLayoutSyncTests {
    typealias Layout = ServerSidebarLayout
    let a = UUID(), b = UUID(), c = UUID(), group = UUID(), elsewhere = UUID()
    var server: Set<UUID> { [a, b, c] }
    func key(_ id: UUID) -> String { id.uuidString.lowercased() }
    let look = Layout.Look(avatarName: "faceSky", avatarMark: AvatarMark(shape: "blob", colour: "green"), colour: nil)

    @Test func theExportHoldsOnlyThisServersBotsKeyedByTheirServerIds() {
        var org = SidebarOrganisation()
        org.pin(group); org.pin(b); org.pin(elsewhere); org.pin(a)
        let infra = org.createSection(named: "Infra", adding: c)!
        org.moveChat(group, toSection: infra)
        org.setCollapsed(infra, true)
        org.setCollapsed(nil, true)
        let layout = SidebarLayoutSync.export(org, server: server, looks: [a: look])
        #expect(layout.pinned == [key(b), key(a)])
        #expect(layout.sections == [.init(id: infra.uuidString, name: "Infra", collapsed: true, bots: [key(c)])])
        #expect(layout.unsectionedCollapsed && layout.bots == [key(a): look])
    }

    @Test func botsOnlyAnotherMacKnowsKeepTheirPinsPlacesAndLooks() {
        var org = SidebarOrganisation()
        org.pin(a)
        let work = org.createSection(named: "Work", adding: b)!
        let theirs = Layout(pinned: ["other-mac-bot", key(c)],
                            sections: [.init(id: work.uuidString, name: "Work", collapsed: false, bots: ["other-mac-bot-2", key(b)])],
                            bots: ["other-mac-bot": look])
        let layout = SidebarLayoutSync.export(org, server: server, looks: [:], foreign: theirs)
        #expect(layout.pinned == [key(a), "other-mac-bot"], "c was unpinned here; the other Mac's bot keeps its pin")
        #expect(layout.sections.first?.bots == [key(b), "other-mac-bot-2"])
        #expect(layout.bots == ["other-mac-bot": look])
    }

    @Test func theWireFormatIsSnakeCaseAndKeepsFieldsALaterMacAdded() throws {
        let raw = Data(##"{"pinned":["x"],"sections":[{"id":"s","name":"N","collapsed":false,"bots":["y"],"colour":"red"}],"unsectioned_collapsed":true,"bots":{"y":{"avatar_name":"robot","avatar_mark":null,"colour":"#FF0000"}},"later":{"a":1}}"##.utf8)
        let layout = try JSONDecoder().decode(Layout.self, from: raw)
        #expect(layout.pinned == ["x"] && layout.unsectionedCollapsed && layout.bots["y"]?.avatarName == "robot" && layout.bots["y"]?.colour == "#FF0000")
        var changed = layout
        changed.pinned = []
        let written = try #require(try JSONSerialization.jsonObject(with: SidebarLayoutSync.body(changed, keeping: raw)) as? [String: Any])
        #expect((written["later"] as? [String: Int]) == ["a": 1], "unknown fields go back as they came")
        #expect((written["pinned"] as? [String]) == [] && written["unsectioned_collapsed"] as? Bool == true)
        #expect(((written["sections"] as? [[String: Any]])?.first?["bots"] as? [String]) == ["y"])
    }

    @Test func takingTheServerCopyKeepsWhatOnlyThisMacHas() {
        var org = SidebarOrganisation()
        org.pin(a); org.pin(group); org.pin(b)
        let work = org.createSection(named: "Work", adding: a)!
        org.moveChat(group, toSection: work)
        let mine = org.createSection(named: "Mine only", adding: elsewhere)!
        org.createSection(named: "Gone elsewhere", adding: b)
        let ops = UUID()
        let layout = Layout(pinned: [key(c), key(a)],
                            sections: [.init(id: ops.uuidString, name: "Ops", collapsed: true, bots: [key(b)]),
                                       .init(id: work.uuidString, name: "Work!", collapsed: false, bots: [key(c), "not-a-bot-here"])],
                            unsectionedCollapsed: true)
        let ids = Dictionary(uniqueKeysWithValues: server.map { (key($0), $0) })
        let adopted = SidebarLayoutSync.adopt(layout, into: org, ids: ids)
        #expect(adopted.pinned == [c, group, a], "server pins take the server bots' slots; the group keeps its place")
        #expect(adopted.sections.map(\.name) == ["Ops", "Work!", "Mine only"], "server order, then a section that holds only this Mac's chats")
        #expect(adopted.sections[0].id == ops && adopted.sections[0].collapsed && adopted.sections[0].chats == [b])
        #expect(adopted.sections[1].id == work && adopted.sections[1].chats == [group, c], "the group stays in its section")
        #expect(adopted.sections[2].id == mine && adopted.sections[2].chats == [elsewhere])
        #expect(adopted.unsectionedCollapsed)
    }

    @Test func aLocalChangeOverAnOlderCopyIsAppliedAgainOnTheNewerOne() {
        let s1 = UUID().uuidString, s2 = UUID().uuidString, s3 = UUID().uuidString
        let base = Layout(pinned: [key(a)], sections: [.init(id: s1, name: "One", collapsed: false, bots: [key(a)]),
                                                      .init(id: s2, name: "Two", collapsed: false, bots: [key(b)])],
                          bots: [key(a): look])
        // This Mac: pinned b too, folded One, moved b into One.
        var mine = base
        mine.pinned = [key(a), key(b)]
        mine.sections[0].collapsed = true
        mine.sections[0].bots = [key(a), key(b)]
        mine.sections[1].bots = []
        // Another Mac: renamed Two, added Three with c, changed a's look.
        var theirs = base
        theirs.sections[1].name = "Second"
        theirs.sections.append(.init(id: s3, name: "Three", collapsed: false, bots: [key(c)]))
        let other = Layout.Look(avatarName: "robot", avatarMark: nil, colour: "#112233")
        theirs.bots[key(a)] = other
        let merged = SidebarLayoutSync.rebase(mine: mine, base: base, theirs: theirs)
        #expect(merged.pinned == [key(a), key(b)])
        #expect(merged.sections.map(\.name) == ["One", "Second", "Three"])
        #expect(merged.sections[0].collapsed && merged.sections[0].bots == [key(a), key(b)] && merged.sections[1].bots.isEmpty)
        #expect(merged.sections[2].bots == [key(c)] && merged.bots[key(a)] == other)
        // A section this Mac deleted stays deleted; one the other Mac deleted is gone.
        var dropped = base
        dropped.sections.removeFirst()
        var removedThere = base
        removedThere.sections.removeLast()
        let both = SidebarLayoutSync.rebase(mine: dropped, base: base, theirs: removedThere)
        #expect(both.sections.isEmpty)
    }

    @Test func aSyncRoundAdoptsPushesOrRebases() {
        let empty = Layout()
        var local = Layout(pinned: [key(a)])
        // A Mac with a layout and an empty server writes it once.
        #expect(SidebarLayoutSync.decide(local: local, synced: nil, server: .init(revision: 0, layout: nil)) == .push(local, base: 0))
        // A first sync against a server that has a layout takes the server's.
        let stored = Layout(pinned: [key(b)])
        #expect(SidebarLayoutSync.decide(local: local, synced: nil, server: .init(revision: 4, layout: stored)) == .adopt(stored, revision: 4))
        // Nothing changed anywhere.
        let synced = SidebarLayoutSync.Synced(revision: 4, layout: stored)
        #expect(SidebarLayoutSync.decide(local: stored, synced: synced, server: .init(revision: 4, layout: stored)) == .none)
        // A local change is written on the revision it was based on.
        local = Layout(pinned: [key(b), key(c)])
        #expect(SidebarLayoutSync.decide(local: local, synced: synced, server: .init(revision: 4, layout: stored)) == .push(local, base: 4))
        // A newer server copy with no local change is taken.
        let newer = Layout(pinned: [key(c)])
        #expect(SidebarLayoutSync.decide(local: stored, synced: synced, server: .init(revision: 6, layout: newer)) == .adopt(newer, revision: 6))
        // A newer server copy and a local change: the change is applied to the newer copy and written on it.
        let rebased = SidebarLayoutSync.rebase(mine: local, base: stored, theirs: newer)
        #expect(SidebarLayoutSync.decide(local: local, synced: synced, server: .init(revision: 6, layout: newer)) == .rebase(rebased, base: 6))
        // A server that lost its layout (revision went back) is treated as empty and gets this Mac's.
        #expect(SidebarLayoutSync.decide(local: stored, synced: synced, server: .init(revision: 0, layout: nil)) == .push(stored, base: 0))
        _ = empty
    }
}

/// A workspace's layout route: one stored copy with a revision, refusing a write based on another one.
private final class LayoutServer: @unchecked Sendable {
    private let lock = NSLock()
    private var revision = 0, layout: [String: Any]? = nil, supported = true
    private(set) var writes = 0

    var current: (Int, [String: Any]?) { lock.withLock { (revision, layout) } }
    func store(_ next: [String: Any]) { lock.withLock { revision += 1; layout = next } }
    func retire() { lock.withLock { supported = false } }

    func session() -> (address: String, session: URLSession) {
        let (host, session) = MockHTTPProtocol.serve { [self] in answer($0) }
        return ("http://\(host)", session)
    }

    private func answer(_ request: URLRequest) -> (Int, Any) {
        lock.withLock { () -> (Int, Any) in
            guard supported, request.url?.path == "/api/app/layout" else { return (404, ["error": "no route"]) }
            if request.httpMethod == "GET" { return (200, ["revision": revision, "layout": (layout as Any?) ?? NSNull()]) }
            guard let body = request.bodyData, let object = try? JSONSerialization.jsonObject(with: body) as? [String: Any],
                  let base = object["base_revision"] as? Int, let next = object["layout"] as? [String: Any] else { return (422, ["error": "shape"]) }
            guard base == revision else {
                return (409, ["kind": "revision_conflict", "revision": revision, "layout": (layout as Any?) ?? NSNull(), "error": "changed"])
            }
            writes += 1; revision += 1; layout = next
            return (200, ["revision": revision, "layout": next])
        }
    }
}

@MainActor struct SidebarLayoutStoreSyncTests {
    private func makeStore(_ server: LayoutServer) -> AppStore {
        let store = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
        let served = server.session()
        store.saveHerdrServer(HerdrServer(id: HerdrServer.defaultID, name: "Studio", kind: .address, address: served.address), token: "t")
        store.herdrClientSetup = { made in made.session = served.session }
        return store
    }

    private func key(_ bot: Bot) -> String { bot.id.uuidString.lowercased() }

    @Test func aMacWritesItsLayoutOnceTakesAnotherMacsAndReappliesItsOwnChangeOnANewerCopy() async throws {
        let workspace = LayoutServer(), store = makeStore(workspace)
        let a = Bot(name: "A", backend: .herdr), b = Bot(name: "B", backend: .herdr), c = Bot(name: "C", backend: .herdr)
        store.bots = [a, b, c]
        let server = store.herdrServer(for: a)
        store.sidebar.pin(a.id)
        await store.syncSidebarLayout(server)
        #expect(workspace.current.0 == 1 && workspace.current.1?["pinned"] as? [String] == [key(a)], "an empty server gets this Mac's layout")
        await store.syncSidebarLayout(server)
        #expect(workspace.writes == 1, "nothing changed, nothing written")

        // Another Mac pins c and gives b a section.
        var other = workspace.current.1 ?? [:]
        other["pinned"] = [key(c)]
        other["sections"] = [["id": UUID().uuidString, "name": "Ops", "collapsed": true, "bots": [key(b)]]]
        workspace.store(other)
        await store.syncSidebarLayout(server)
        #expect(store.sidebar.pinned == [c.id] && store.sidebar.sections.first?.name == "Ops" && store.sidebar.sections.first?.chats == [b.id])
        #expect((workspace.current.1?["bots"] as? [String: Any])?.keys.sorted() == [a, b, c].map(key).sorted(), "this Mac's looks stay on the server")

        // This Mac folds Ops while a third copy (renaming it) lands first: both changes survive.
        store.sidebar.setCollapsed(store.sidebar.sections[0].id, false)
        var renamed = workspace.current.1 ?? [:]
        var sections = renamed["sections"] as? [[String: Any]] ?? []
        sections[0]["name"] = "Operations"
        renamed["sections"] = sections
        workspace.store(renamed)
        await store.syncSidebarLayout(server)
        let saved = workspace.current.1?["sections"] as? [[String: Any]]
        #expect(saved?.first?["name"] as? String == "Operations" && saved?.first?["collapsed"] as? Bool == false)
        #expect(store.sidebar.sections.first?.name == "Operations" && store.sidebar.sections.first?.collapsed == false)
    }

    @Test func aServerWithoutTheRouteLeavesTheSidebarAsItIs() async {
        let workspace = LayoutServer(), store = makeStore(workspace)
        workspace.retire()
        let a = Bot(name: "A", backend: .herdr)
        store.bots = [a]
        store.sidebar.pin(a.id)
        await store.syncSidebarLayout(store.herdrServer(for: a))
        #expect(store.sidebar.pinned == [a.id] && store.errorMessage == nil && store.teamErrors.isEmpty)
        #expect(store.sidebarLayoutSynced(on: store.herdrServer(for: a)) == nil)
    }

    @Test func aBotsLookFromTheServerIsTakenIn() async {
        let workspace = LayoutServer(), store = makeStore(workspace)
        let a = Bot(name: "A", backend: .herdr)
        store.bots = [a]
        workspace.store(["bots": [key(a): ["avatar_name": "robot", "avatar_mark": ["shape": "star", "colour": "violet"], "colour": "#112233"]]])
        await store.syncSidebarLayout(store.herdrServer(for: a))
        #expect(a.avatarName == .robot && a.avatarMark == AvatarMark(shape: "star", colour: "violet") && a.accentColor == "#112233")
    }
}
