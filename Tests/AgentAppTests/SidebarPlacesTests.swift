import AppKit
import SwiftUI
import Testing
@testable import AgentApp

/// The places of the list as the person arranges them: sleeping bots stand apart (#todo-6675), every place but Needs you
/// folds under its title (#todo-6676, #todo-6678), and the main bot stands over all of them (#todo-6679).
@MainActor @Suite struct SidebarPlacesTests {
    private func order(_ pairs: [(UUID, ListPlace)]) -> ListOrder {
        var order = ListOrder()
        order.take(pairs.map { .init(id: $0.0, place: $0.1) })
        return order
    }

    private func store(at url: URL = temporaryStore()) -> AppStore {
        let store = AppStore(storeURL: url, autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
        store.launchWorkEnabled = false
        return store
    }

    private func sleep(_ bots: [Bot], in store: AppStore) {
        store.applySleepingBots(bots.map { $0.id.uuidString.lowercased() }, on: store.theHerdrServer)
    }

    // MARK: Sleeping

    @Test func aSleepingBotStandsApartUnlessThereIsSomethingToSee() {
        #expect(ChatStanding.place(need: false, works: false, unread: false, sleeping: true) == .sleeping)
        #expect(ChatStanding.place(need: true, works: false, unread: false, sleeping: true) == .needsYou)
        #expect(ChatStanding.place(need: false, works: true, unread: false, sleeping: true) == .working)
        #expect(ChatStanding.place(need: false, works: false, unread: true, sleeping: true) == .finished)
        let standing = ChatStanding(ChatFacts(sleeping: true, lastLine: "Good night"))
        #expect(standing.place == .sleeping && standing.sentence == "Good night" && standing.action == nil)
        #expect(standing.status(of: "Fern", sleeping: true) == L10n.tr("%@ is asleep and wakes when you write", "Fern"))
        #expect(SidebarRowState.accessibilityValue(place: .sleeping, sleeping: true, unread: false) == L10n.tr("Sleeping"), "said once")
    }

    @Test func sleepingBotsAreTheLastSectionAndLeaveTheirFolders() {
        let rests = UUID(), sleeps = UUID(), pinned = UUID(), inFolder = UUID(), sleepsInFolder = UUID()
        var organisation = SidebarOrganisation()
        let garden = organisation.createSection(named: "Garden")!
        organisation.moveChat(inFolder, toSection: garden); organisation.moveChat(sleepsInFolder, toSection: garden)
        organisation.pin(pinned)
        let states: [(UUID, ListPlace)] = [(rests, .resting), (sleeps, .sleeping), (pinned, .sleeping), (inFolder, .resting), (sleepsInFolder, .sleeping)]
        let plan = SidebarPlan(order: order(states), organisation: organisation)
        #expect(plan[.resting] == [rests])
        #expect(plan[.sleeping] == [pinned, sleeps, sleepsInFolder], "a pinned one stands first there too")
        #expect(plan.folders[0].chats == [inFolder] && plan.folders[0].members == 2)
        #expect(plan.visible == [rests, inFolder, pinned, sleeps, sleepsInFolder])
        // Awake again: back in the folder, and nobody is left to have a section for.
        let awake = SidebarPlan(order: order(states.map { ($0.0, .resting) }), organisation: organisation)
        #expect(awake[.sleeping].isEmpty && awake.count(.sleeping) == 0 && awake.folders[0].chats == [inFolder, sleepsInFolder])
    }

    @Test func theStoreMovesABotToSleepingAndBack() {
        let store = store(), awake = Bot(name: "Awake", backend: .herdr), sleeper = Bot(name: "Sleeper", backend: .herdr)
        store.bots = [awake, sleeper]
        sleep([], in: store)
        #expect(store.sidebarPlan[.sleeping].isEmpty && Set(store.sidebarPlan[.resting]) == [awake.id, sleeper.id])
        sleep([sleeper], in: store)
        #expect(store.isSleeping(sleeper))
        #expect(store.sidebarPlan[.sleeping] == [sleeper.id] && store.sidebarPlan[.resting] == [awake.id])
        // Its unread answer is not hidden among the sleeping ones.
        store.markUnread(sleeper)
        #expect(store.sidebarPlan[.finished] == [sleeper.id] && store.sidebarPlan[.sleeping].isEmpty)
        store.markRead(.bot(sleeper))
        #expect(store.sidebarPlan[.sleeping] == [sleeper.id])
        sleep([], in: store)
        #expect(store.sidebarPlan[.sleeping].isEmpty && store.sidebarPlan[.resting].contains(sleeper.id))
    }

    // MARK: Folding

    @Test(arguments: [ListPlace.working, .finished, .resting, .sleeping]) func everyPlaceFoldsAlone(place: ListPlace) {
        let ids = ListPlace.allCases.map { ($0, UUID()) }, all = order(ids.map { ($0.1, $0.0) })
        let hidden = ids.first { $0.0 == place }!.1
        var organisation = SidebarOrganisation()
        organisation.setFolded(place, true)
        #expect(organisation.isFolded(place) && !organisation.isEmpty)
        let plan = SidebarPlan(order: all, organisation: organisation)
        #expect(plan.folded == [place] && plan.shown(place).isEmpty && plan.foldedPlace(of: hidden) == place)
        #expect(plan.count(place) == 1, "the title still says how many are in it")
        #expect(plan.visible == ids.map(\.1).filter { $0 != hidden })
        organisation.setFolded(place, false)
        #expect(organisation.isEmpty && SidebarPlan(order: all, organisation: organisation).visible == ids.map(\.1))
    }

    @Test func whatNeedsThePersonNeverFolds() {
        var organisation = SidebarOrganisation(); let id = UUID()
        organisation.setFolded(.needsYou, true)
        #expect(organisation.isEmpty && SidebarPlan(order: order([(id, .needsYou)]), organisation: organisation).visible == [id])
    }

    @Test func foldsAreKeptWithTheSidebar() throws {
        let url = temporaryStore(), first = store(at: url)
        first.bots = [Bot(name: "Ada", backend: .herdr)]
        for place in [ListPlace.working, .resting, .sleeping] { first.setSidebarPlaceFolded(place, true) }
        first.setSidebarPlaceFolded(.working, false)
        first.save()
        let again = store(at: url)
        #expect(again.sidebar.isFolded(.resting) && again.sidebar.isFolded(.sleeping))
        #expect(!again.sidebar.isFolded(.working) && !again.sidebar.isFolded(.finished))
    }

    @Test func aFoldNobodyKnowsCostsNothingElse() throws {
        let pin = UUID()
        func read(_ folds: String) throws -> SidebarOrganisation {
            try JSONDecoder().decode(SidebarOrganisation.self, from: Data(#"{"pinned":["\#(pin)"],"sections":[],"unsectionedCollapsed":true\#(folds)}"#.utf8))
        }
        let older = try read(""), newer = try read(#","foldedPlaces":["sleeping","later"]"#), broken = try read(#","foldedPlaces":7"#)
        #expect(older.pinned == [pin] && older.isFolded(.resting) && !older.isFolded(.sleeping))
        #expect(newer.foldedPlaces == [.sleeping])
        #expect(broken == older)
    }

    /// The workspace keeps the fold of Resting only; its copy must not open the others on this Mac.
    @Test func theWorkspacesLayoutLeavesTheOtherFoldsAlone() {
        var organisation = SidebarOrganisation()
        organisation.setFolded(.sleeping, true); organisation.setFolded(.resting, true)
        let adopted = SidebarLayoutSync.adopt(ServerSidebarLayout(), into: organisation, ids: [:])
        #expect(adopted.isFolded(.sleeping) && !adopted.isFolded(.resting))
    }

    @Test func searchFindsAndOpensWhatIsFoldedAway() throws {
        let store = store(), bot = Bot(name: "Quartz", backend: .herdr), other = Bot(name: "Basalt", backend: .herdr)
        store.bots = [bot, other]
        sleep([bot], in: store)
        for place in ListPlace.allCases { store.setSidebarPlaceFolded(place, true) }
        #expect(store.sidebarPlan.visible.isEmpty)
        let found = QuickSwitcherModel.items(in: store, query: "quar").map(\.target)
        #expect(found.contains(.bot(bot.id)) && !found.contains(.bot(other.id)))
        store.open(bot)
        #expect(store.selectedBot === bot && store.sidebar.isFolded(.sleeping), "looking is not unfolding")
    }

    // MARK: The main bot

    @Test(arguments: ListPlace.allCases) func theMainBotStandsOnTopAndNowhereElse(place: ListPlace) {
        let main = UUID(), other = UUID()
        var organisation = SidebarOrganisation()
        let folder = organisation.createSection(named: "Garden", adding: main)
        organisation.moveChat(other, toSection: folder)
        organisation.pin(main); organisation.pin(other)
        let plan = SidebarPlan(order: order([(other, place), (main, place)]), organisation: organisation, main: main)
        #expect(plan.visible == [main, other], "first, and once")
        #expect(plan.main == SidebarPlan.Main(id: main, place: place))
        #expect(plan.folders[0].chats.isEmpty)
        if place == .needsYou {
            #expect(plan.top == nil && plan[.needsYou] == [main, other], "its card is the first one")
        } else {
            #expect(plan.top?.id == main && ListPlace.allCases.allSatisfy { !plan[$0].contains(main) })
            #expect(plan.count(place) == 1, "it is not counted under the titles")
            organisation.setFolded(place, true)
            #expect(SidebarPlan(order: order([(other, place), (main, place)]), organisation: organisation, main: main).visible == [main], "no fold hides it")
        }
        #expect(SidebarPlan(order: order([(other, .resting)]), organisation: organisation, main: main).main == nil, "hidden or gone")
    }

    @Test func theRoleMakesTheMainBotNotTheName() {
        let store = store(), first = Bot(name: "Jarvis", backend: .herdr), second = Bot(name: "Kestrel", backend: .herdr)
        store.bots = [first, second]
        #expect(store.sidebarPlan.top == nil && store.sidebarPlan.visible.count == 2)
        store.setCanManageBots(second, true)
        #expect(store.sidebarPlan.top?.id == second.id && store.visibleChat(number: 1)?.id == second.id)
        #expect(store.sidebarPlan[.resting] == [first.id])
        store.setCanManageBots(first, true)
        #expect(store.sidebarPlan.top?.id == first.id && store.sidebarPlan[.resting] == [second.id])
        // Asleep it keeps its place; its question makes it the first card.
        sleep([first, second], in: store)
        #expect(store.sidebarPlan.top == SidebarPlan.Main(id: first.id, place: .sleeping) && store.sidebarPlan[.sleeping] == [second.id])
        store.herdrPrompts[first.id] = .init(since: .now)
        #expect(store.sidebarPlan.top == nil && store.sidebarPlan[.needsYou] == [first.id])
        store.herdrPrompts[first.id] = nil
        store.setHidden(first, true)
        #expect(store.sidebarPlan.main == nil && !store.sidebarPlan.visible.contains(first.id))
    }

    // MARK: Drawn

    /// Every frame at which something with this name stands, each once.
    private func frames(_ name: String, in root: AnyObject) -> [CGRect] {
        var found: [CGRect] = []
        func walk(_ node: AnyObject) {
            if node.accessibilityIdentifier?() == name, let frame = node.accessibilityFrame?(), !found.contains(frame) { found.append(frame) }
            for child in node.accessibilityChildren?() ?? [] { walk(child as AnyObject) }
        }
        walk(root)
        return found
    }

    @Test func theMainBotLeadsWithABigAvatarAndEveryTitleFolds() async throws {
        let fixture = ServerFixture { _ in (404, [:]) }, store = fixture.store
        store.launchWorkEnabled = false
        let main = Bot(name: "Kestrel", backend: .herdr), works = Bot(name: "Worker", backend: .herdr), news = Bot(name: "Courier", backend: .herdr)
        let rests = Bot(name: "Idler", backend: .herdr), sleeps = Bot(name: "Sleeper", backend: .herdr)
        store.bots = [rests, sleeps, news, main, works]
        store.selectedBot = nil
        store.setCanManageBots(main, true)
        store.markUnread(news)
        store.applySleepingBots([sleeps.id.uuidString.lowercased()], on: fixture.server)
        store.herdrHelpers[works.id] = .init(core: "c", parent: .init(address: "t1", createdMs: 1),
                                             helpers: [.init(address: "t1-0", createdMs: 2, name: "audit", state: "live", status: .init(state: "working"))])
        let places: [(place: ListPlace, bot: Bot)] = [(.working, works), (.finished, news), (.resting, rests), (.sleeping, sleeps)]
        for (place, bot) in places { try #require(store.sidebarPlan[place] == [bot.id], "\(place)") }
        func title(_ place: ListPlace) -> String { L10n.tr("%@, 1 chat", place.title) }
        func row(_ bot: Bot) -> String { "sidebar.bot." + bot.name }

        let size = CGSize(width: SidebarMetrics.width.ideal, height: 900)
        let view = SidebarView(selection: .constant(nil)).frame(width: size.width, height: size.height)
        try await withAccessibleBlock(view, fixture: fixture, size: size) { host in
            try await waitUntil(timeout: .seconds(5)) { places.allSatisfy { element(title($0.place), in: host) != nil } && element(row(sleeps), in: host) != nil }
            let tiles = frames(row(main), in: host), tile = try #require(tiles.first)
            #expect(tiles.count == 1, "the main bot is drawn once: \(tiles)")
            #expect(tile.height >= SidebarMetrics.mainTopInset + SidebarMetrics.mainMark, "\(tile)")
            // Screen coordinates: up is larger.
            var above = tile
            for (place, bot) in places {
                let header = try #require(element(title(place), in: host)?.accessibilityFrame?()), under = try #require(frames(row(bot), in: host).first)
                #expect(header.maxY <= above.minY + 0.5 && under.maxY <= header.minY + 0.5, "\(place): \(header) stands under \(above), \(under) under it")
                #expect(abs(under.height - SidebarMetrics.rowHeight) < 1 && under.height < tile.height)
                above = under
            }

            @MainActor func press(_ place: ListPlace) throws {
                let header = try #require(element(title(place), in: host))
                if header.accessibilityPerformPress?() != true { try clickMountedButton(place.title, in: host) }
            }
            for (place, bot) in places {
                try press(place)
                try await waitUntil(timeout: .seconds(5)) { element(row(bot), in: host) == nil }
                #expect(store.sidebar.isFolded(place))
                let header = try #require(element(title(place), in: host), "the title keeps its count")
                let value: String? = header.accessibilityValue?()
                #expect(value == L10n.tr("Folded"))
            }
            #expect(frames(row(main), in: host).count == 1, "no fold hides the main bot")
            try press(.sleeping)
            try await waitUntil(timeout: .seconds(5)) { element(row(sleeps), in: host) != nil }
            #expect(!store.sidebar.isFolded(.sleeping) && store.sidebar.isFolded(.resting))

            // Nobody sleeps: no title.
            store.applySleepingBots([], on: fixture.server)
            try await waitUntil(timeout: .seconds(5)) { element(title(.sleeping), in: host) == nil }

            // The main bot asks: it is the first card, still with the big avatar and still once.
            store.herdrPrompts[main.id] = .init(since: .now)
            try await waitUntil(timeout: .seconds(5)) { element(title(.needsYou), in: host) != nil && frames(row(main), in: host).count == 1 }
            let card = try #require(frames(row(main), in: host).first)
            #expect(card.height >= SidebarMetrics.mainTopInset + SidebarMetrics.mainMark, "\(card)")
        }
    }
}
