import Foundation
import Testing
@testable import AgentApp

@MainActor struct WorkspacePlaceTests {
    private func makeStore() -> (AppStore, Bot, Bot) {
        let store = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
        let first = Bot(name: "Garden", backend: .herdr), second = Bot(name: "Library", backend: .herdr)
        store.bots = [first, second]
        store.open(first)
        return (store, first, second)
    }

    @Test func aPlaceTakesTheChatsRoomAndClosingItBringsTheChatBack() {
        let (store, first, _) = makeStore()
        for place in WorkspacePlace.allCases {
            store.place = place
            #expect(store.coversChat && store.workspaceSelection.hasDetail && !store.workspaceSelection.hasDirectBot && !store.workspaceSelection.hasInspector)
            #expect(store.openConversation == nil && !store.workspaceSelection.isDirectBotSelected(first.id))
            store.closePlace()
            #expect(store.place == nil && store.selectedBot === first && store.workspaceSelection.hasDirectBot && store.workspaceSelection.hasInspector)
        }
    }

    @Test func choosingAChatOrTheInboxLeavesAPlace() {
        let (store, first, second) = makeStore()
        store.place = .todos
        store.open(first)
        #expect(store.place == nil, "the chat that was already selected")
        store.place = .messageBoard
        store.open(second)
        #expect(store.place == nil && store.selectedBot === second)
        store.place = .integrations
        store.showOnlyAttention = true
        #expect(store.place == nil)
        store.place = .todos
        #expect(!store.showOnlyAttention, "one of them at a time")
    }

    @Test func activityIsAPlaceAndOpeningItLeavesTheInbox() {
        let (store, _, second) = makeStore()
        store.showOnlyAttention = true
        AppCommand.activity.performWorkspaceAction(in: store)
        #expect(store.place == .activity && !store.showOnlyAttention)
        store.open(second)
        #expect(store.place == nil && store.selectedBot === second)
    }

    /// Integrations has one home in the sidebar: its own row, not an entry of the Workspace menu too.
    @Test func integrationsHasItsOwnRowInTheSidebar() throws {
        let root = URL(fileURLWithPath: #filePath).deletingLastPathComponent().deletingLastPathComponent().deletingLastPathComponent()
        let sidebar = try String(contentsOf: root.appending(path: "Sources/AgentApp/Views/SidebarView.swift"), encoding: .utf8)
        #expect(sidebar.components(separatedBy: "SidebarIntegrationsButton(store: store, low: low)").count == 2)
        let row = try #require(sidebar.range(of: "SidebarIntegrationsButton(store: store, low: low)"))
        let places = try #require(sidebar.range(of: "@ViewBuilder private var places: some View {"))
        #expect(places.upperBound < row.lowerBound)
    }

    @Test func commandsWorkFromAPlaceExceptDetails() {
        let (store, _, _) = makeStore()
        AppCommand.integrations.performWorkspaceAction(in: store)
        #expect(store.place == .integrations)
        #expect(AppCommand.newAgent.isEnabled(in: store) && AppCommand.quickSwitcher.isEnabled(in: store))
        #expect(!AppCommand.toggleInfo.isEnabled(in: store) && !AppCommand.overview.isEnabled(in: store))
    }

    /// The places were sheets that switched the shortcut off; as places they must not record for a chat nobody sees.
    @Test func aVoiceMessageNeedsAChatThatCanBeSeen() {
        let (store, first, _) = makeStore()
        #expect(store.currentVoiceMessageTarget() == .bot(first.id))
        for place in WorkspacePlace.allCases {
            store.place = place
            #expect(store.currentVoiceMessageTarget() == nil)
        }
        store.closePlace()
        #expect(store.currentVoiceMessageTarget() == .bot(first.id))
    }

    @Test func searchIgnoresCaseAccentsAndWordOrder() {
        let items = ["Order seeds", "Café plan", "Watering plan"]
        #expect(FleetTodosView.matching("", in: items) { [$0] } == items)
        #expect(FleetTodosView.matching("PLAN water", in: items) { [$0] } == ["Watering plan"])
        #expect(FleetTodosView.matching("cafe", in: items) { [$0] } == ["Café plan"])
    }
}
