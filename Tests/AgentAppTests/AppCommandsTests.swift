import SwiftUI
import Testing
@testable import AgentApp

@Suite @MainActor struct AppCommandsTests {
    private func store() -> AppStore {
        let store = AppStore(storeURL: temporaryStore(), autoStart: false,
                             keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
        store.bots = []; store.groups = []; store.selectedBot = nil; store.selectedGroup = nil
        return store
    }

    @Test func navigationRecoversFromAMissingSelectionAndHandlesEmptyLists() {
        let store = store()
        store.moveChatSelection(by: 1)
        #expect(store.selectedBot == nil && store.selectedGroup == nil)
        let a = Bot(name: "A"), group = GroupChat(name: "Crew", memberIDs: [a.id])
        store.bots = [a]; store.groups = [group]
        store.moveChatSelection(by: -1)
        #expect(store.selectedGroup === group)
        store.selectedGroup = nil; store.selectedBot = Bot(name: "Removed")
        store.moveChatSelection(by: 1)
        #expect(store.selectedBot === a)
    }

    @Test func commandsDoNotOpenAnotherSheetOrNavigateBehindADialog() {
        let store = store(), bot = Bot(name: "A")
        store.bots = [bot]; store.open(bot)
        AppCommand.newAgent.performWorkspaceAction(in: store)
        #expect(store.showingNewBot)
        #expect(!AppCommand.newGroup.isEnabled(in: store))
        #expect(!AppCommand.agentSettings.isEnabled(in: store))
        AppCommand.newGroup.performWorkspaceAction(in: store)
        #expect(!store.showingNewGroup)
        #expect(AppCommand.settings.isEnabled(in: store))
        store.showingNewBot = false
        AppCommand.agentSettings.performWorkspaceAction(in: store)
        #expect(store.editingBot === bot)
        #expect(!AppCommand.quickSwitcher.isEnabled(in: store))
    }

    @Test func connectionBannerLeavesWorkspaceCommandsAvailableUntilAModalOpens() {
        let store = store()
        let first = Bot(name: "Build"), second = Bot(name: "Review")
        store.bots = [first, second]
        store.open(first)
        store.sidebarHidden = true
        store.presentError("Could not connect to the server.", reason: .connection)
        #expect(store.connectionNotice != nil)
        AppCommand.activity.performWorkspaceAction(in: store)
        #expect(store.place == .activity && AppCommand.nextChat.isEnabled(in: store), "Activity is beside the chats, not over them")
        AppCommand.nextChat.performWorkspaceAction(in: store)
        #expect(store.selectedBot === second)
        AppCommand.quickSwitcher.performWorkspaceAction(in: store)
        #expect(store.showingCommandPalette && store.connectionNotice != nil)
        store.showingCommandPalette = false
        store.presentError("Could not save your chats.", reason: .storage)
        #expect(store.modalErrorMessage != nil && !AppCommand.activity.isEnabled(in: store))
        #expect(!AppCommand.nextChat.isEnabled(in: store))
    }

    @Test func detailsCommandTogglesTheLayoutOfItsDestinationWindow() {
        let store = store(), bot = Bot(name: "Build")
        store.bots = [bot]
        store.open(bot)
        #expect(!store.showsInfo(at: 984))
        for width: CGFloat in [720, 899, 900, 980, 1000, 1120, 1440] {
            #expect(!store.showsInfo(at: width))
        }

        AppCommand.toggleInfo.performWorkspaceAction(in: store, windowWidth: 984)
        #expect(store.showsInfo(at: 984))
        AppCommand.toggleInfo.performWorkspaceAction(in: store, windowWidth: 1120)
        #expect(!store.showsInfo(at: 1120))
        #expect(!store.showsInfo(at: 984))
    }

    /// The Workspace menu is gone: each of its entries is a command, so it stands in the menu bar and in the quick switcher.
    @Test func everythingFromTheWorkspaceMenuIsReachable() {
        let store = store()
        store.bots = [Bot(name: "Atlas", backend: .herdr)]
        for command in [AppCommand.settings, .activity, .usage, .recordings] {
            #expect(command.isEnabled(in: store))
            #expect(QuickSwitcherModel.items(in: store, query: command.title).contains { $0.target == .command(command) }, "\(command)")
        }
        store.sidebarHidden = true
        AppCommand.usage.performWorkspaceAction(in: store, windowWidth: 1_280)
        #expect(store.sidebarPanel == .usage && !store.sidebarHidden, "It opens beside the list, so the list comes back")
        AppCommand.recordings.performWorkspaceAction(in: store, windowWidth: 1_280)
        #expect(store.sidebarPanel == .recordings)
        #expect(SettingsLayout.Pane.updates.rawValue == "Software Update", "Updates stand in Settings")
    }

    @Test func appShortcutsDoNotCollide() {
        let bindings = AppCommand.allCases.map { "\($0.modifiers.rawValue):\($0.key.character)" }
        #expect(Set(bindings).count == bindings.count)
    }

    @Test func liveTerminalsCommandUsesOptionCommandTAndAppearsInQuickSwitcher() {
        let store = store()
        let bot = Bot(name: "Atlas", backend: .herdr)
        store.bots = [bot]
        store.open(bot)
        #expect(AppCommand.liveTerminals.shortcutText == "⌥⌘T")
        #expect(AppCommand.liveTerminals.section == "View")
        #expect(AppCommand.liveTerminals.isEnabled(in: store))
        let matches = QuickSwitcherModel.items(in: store, query: "Live Terminals")
        #expect(matches.contains { $0.target == .command(.liveTerminals) && $0.shortcut == "⌥⌘T" })
    }
}

@Suite @MainActor struct WorkspaceActivityTests {
    @Test func activityLinksWorkToItsOwnChat() throws {
        let store = AppStore(storeURL: temporaryStore(), autoStart: false,
                             keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
        let coder = Bot(name: "Coder", backend: .mock), reader = Bot(name: "Reader", backend: .mock)
        let hidden = Bot(name: "Hidden", backend: .mock)
        let group = GroupChat(name: "Release", memberIDs: [coder.id])
        store.bots = [coder, reader, hidden]
        store.groups = [group]
        store.open(reader)
        let turn = store.beginTurn(in: group, bot: coder, assistant: nil)
        let queued = ChatMessage(role: .user, content: "Compile")
        store.turns.nextMessages = [QueuedNextMessage(conversation: reader, bubble: queued)]
        hidden.isHidden = true
        hidden.manualUnread = true
        reader.unreadCount = 1

        func item(_ id: UUID) -> WorkspaceActivityItem? { store.workspaceActivity().first { $0.id == id } }
        #expect(item(group.id)?.section == .working)
        #expect(item(reader.id)?.section == .queued)
        #expect(item(coder.id) == nil && item(hidden.id) == nil)
        store.herdrPromptBook.turnWaits[group.id] = (coder.id, "Codex")
        store.herdrPrompts[group.id] = HerdrPrompt(program: "Codex", since: .now)
        #expect(item(group.id)?.section == .attention)
        #expect(item(group.id)?.detail.contains(coder.name) == true)
        store.herdrPrompts[group.id] = nil
        store.herdrPromptBook.turnWaits[group.id] = nil
        store.endTurn(turn.token)
        store.turns.nextMessages = []
        #expect(item(reader.id)?.section == .unread)
        #expect(item(group.id) == nil)
        let reply = ChatMessage(role: .assistant, content: "Interrupted")
        reply.turnState = .incomplete
        group.messages = [reply]
        #expect(item(group.id)?.section == .attention)
        reply.checkingSavedReply = true
        #expect(item(group.id)?.section == .working)
        reply.checkingSavedReply = false
        reply.turnState = .finished
        store.open(try #require(item(reader.id)).chat)
        #expect(store.workspaceActivity().isEmpty)
    }
}
