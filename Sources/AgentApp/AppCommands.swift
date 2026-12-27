import AppKit
import SwiftUI

/// The agent panel's tabs in bar order. Members are at the bottom of Overview; `AppCommand.members` (⌥⌘5) opens
/// Overview so the old shortcut still lands on them.
enum AgentInfoTab: String, CaseIterable {
    case overview = "Overview", todos = "Todos", approvals = "Approvals", model = "Model", team = "Team", skills = "Skills", media = "Media", routines = "Routines", desktop = "Desktop"

    static func fromPersisted(_ rawValue: String) -> AgentInfoTab? {
        return AgentInfoTab(rawValue: rawValue)
    }
}

/// Menu items, the quick switcher and the shortcut reference share the same actions and bindings.
enum AppCommand: String, CaseIterable, Identifiable {
    case settings, integrations, newAgent, newGroup, importTemplate, quickSwitcher, activity, usage, recordings
    case toggleSidebar, toggleInfo, hiddenChats, liveTerminals
    case overview, todos, media, members, model, team, routines, skills
    case previousChat, nextChat, agentSettings, voiceMessage, stopResponse, keyboardShortcuts

    var id: Self { self }
    var title: String {
        switch self {
        case .settings: L10n.tr("Settings…")
        case .integrations: L10n.tr("Integrations…")
        case .newAgent: L10n.tr("New Bot…")
        case .newGroup: L10n.tr("New Group…")
        case .importTemplate: L10n.tr("Import Template…")
        case .quickSwitcher: L10n.tr("Quick Switcher…")
        case .activity: L10n.tr("Activity")
        case .usage: L10n.tr("Usage")
        case .recordings: L10n.tr("Meeting & Recordings…")
        case .toggleSidebar: L10n.tr("Show or Hide Sidebar")
        case .toggleInfo: L10n.tr("Show or Hide Details")
        case .hiddenChats: L10n.tr("Show or Hide Hidden Chats")
        case .liveTerminals: L10n.tr("Live Terminals…")
        case .overview: L10n.tr("Overview")
        case .todos: L10n.tr("Todos")
        case .media: L10n.tr("Media")
        case .members: L10n.tr("Members")
        case .team: L10n.tr("Team")
        case .model: L10n.tr("Model")
        case .routines: L10n.tr("Routines")
        case .skills: L10n.tr("Skills")
        case .previousChat: L10n.tr("Previous Chat")
        case .nextChat: L10n.tr("Next Chat")
        case .agentSettings: L10n.tr("Bot Settings…")
        case .voiceMessage: L10n.tr("Voice Message")
        case .stopResponse: L10n.tr("Stop Answer")
        case .keyboardShortcuts: L10n.tr("Keyboard Shortcuts…")
        }
    }
    var icon: String {
        switch self {
        case .settings, .agentSettings: "gearshape"
        case .integrations: "puzzlepiece.extension"
        case .newAgent: "plus"
        case .newGroup, .members: "person.3"
        case .importTemplate: "square.and.arrow.down"
        case .quickSwitcher: "magnifyingglass"
        case .activity: "list.bullet.rectangle"
        case .usage: "chart.bar"
        case .recordings: "waveform"
        case .toggleSidebar: "sidebar.left"
        case .toggleInfo, .overview: "info.circle"
        case .todos: AgentInfoTab.todos.symbol
        case .hiddenChats: "eye.slash"
        case .liveTerminals: "terminal"
        case .media: "photo.on.rectangle"
        case .team: AgentInfoTab.team.symbol
        case .model: AgentInfoTab.model.symbol
        case .routines: AgentInfoTab.routines.symbol
        case .skills: AgentInfoTab.skills.symbol
        case .previousChat: "arrow.up"
        case .nextChat: "arrow.down"
        case .voiceMessage: "mic"
        case .stopResponse: "stop.circle"
        case .keyboardShortcuts: "keyboard"
        }
    }
    var section: String {
        switch self {
        case .settings, .integrations, .keyboardShortcuts: "App"
        case .newAgent, .newGroup, .importTemplate: "File"
        case .toggleSidebar, .toggleInfo, .hiddenChats, .liveTerminals, .overview, .todos, .media, .members, .model, .team, .routines, .skills: "View"
        case .quickSwitcher, .activity, .usage, .recordings, .previousChat, .nextChat: "Navigate"
        case .agentSettings, .voiceMessage, .stopResponse: "Chat"
        }
    }
    var key: KeyEquivalent {
        switch self {
        case .settings, .agentSettings: ","
        case .integrations: "j"
        case .newAgent, .newGroup: "n"
        case .importTemplate: "o"
        case .quickSwitcher: "k"
        case .activity: "a"
        case .usage: "u"
        case .recordings: "r"
        case .toggleSidebar: "s"
        case .toggleInfo: "i"
        case .hiddenChats: "h"
        case .liveTerminals: "t"
        case .overview: "1"
        case .todos: "4"
        case .media: "3"
        case .members: "5"
        case .team: "2"
        case .model: "6"
        case .routines: "8"
        case .skills: "7"
        case .previousChat: .upArrow
        case .nextChat: .downArrow
        case .voiceMessage: "m"
        case .stopResponse: "."
        case .keyboardShortcuts: "/"
        }
    }
    var modifiers: EventModifiers {
        switch self {
        case .activity, .usage, .recordings, .integrations, .newGroup, .importTemplate, .toggleInfo, .hiddenChats, .voiceMessage: [.command, .shift]
        case .toggleSidebar: [.command, .control]
        case .previousChat, .nextChat, .agentSettings, .liveTerminals: [.command, .option]
        // ⌘1 to ⌘9 open the chats of the list; the tabs of Details have the same digits with Option.
        case .overview, .todos, .media, .members, .team, .model, .routines, .skills: [.command, .option]
        default: .command
        }
    }
    var shortcutText: String {
        let symbol: String
        switch self {
        case .previousChat: symbol = "↑"
        case .nextChat: symbol = "↓"
        default: symbol = String(key.character).uppercased()
        }
        return (modifiers.contains(.control) ? "⌃" : "") + (modifiers.contains(.option) ? "⌥" : "")
            + (modifiers.contains(.shift) ? "⇧" : "") + "⌘" + symbol
    }
    var infoTab: AgentInfoTab? {
        switch self {
        case .overview: .overview
        case .todos: .todos
        case .media: .media
        case .members: .overview
        case .team: .team
        case .model: .model
        case .routines: .routines
        case .skills: .skills
        default: nil
        }
    }

    @MainActor func isEnabled(in store: AppStore) -> Bool {
        if self == .settings || self == .keyboardShortcuts { return true }
        guard !store.showingNewBot, !store.showingNewGroup, !store.showingTemplateImport, !store.showingGrokImport,
              store.editingBot == nil, store.modalErrorMessage == nil else { return false }
        // Details belong to a chat; a place has none beside it.
        if store.place != nil, infoTab != nil { return false }
        switch self {
        case .agentSettings: return store.selectedGroup == nil && store.selectedBot != nil
        case .todos:
            if let group = store.selectedGroup {
                return store.members(of: group).contains { $0.backend == .herdr }
            }
            guard let bot = store.selectedBot else { return false }
            return store.infoTabs(for: bot).contains(.todos)
        case .overview, .media, .model, .team, .routines, .skills:
            guard store.selectedGroup == nil, let bot = store.selectedBot, let tab = infoTab else { return false }
            return store.infoTabs(for: bot).contains(tab)
        // A group has members to show; a chat with one bot has only the two of you.
        case .members: return store.selectedGroup != nil
        case .toggleInfo: return store.place == nil && (store.selectedGroup != nil || store.selectedBot != nil)
        case .liveTerminals: return store.selectedBot != nil || !store.herdrServers.isEmpty
        case .voiceMessage:
            return store.voiceMessage.isRecording
                || store.voiceMessage.hasPendingRecording
                || (!store.voiceMessage.isBusy && store.currentVoiceMessageTarget() != nil)
        case .stopResponse: return store.openConversation.map(store.canStop(in:)) == true
        case .previousChat, .nextChat: return store.visibleChatCount > 1
        default: return true
        }
    }

    @MainActor func perform(in store: AppStore, openSettings: OpenSettingsAction, openWindow: OpenWindowAction) {
        guard isEnabled(in: store) else { return }
        switch self {
        case .settings: openSettings()
        case .keyboardShortcuts: openWindow(id: KeyboardShortcutsView.windowID)
        case .liveTerminals:
            if let server = store.selectedBot.map({ store.herdrServer(for: $0) }) ?? store.herdrServers.first {
                openWindow(value: TerminalBrowserRequest(server: server))
            }
        default:
            // Workspace commands stay useful from Settings too.
            let window = NSApp.orderedWindows.first { $0.title == AppConstants.name }
            if let window {
                window.makeKeyAndOrderFront(nil)
            } else {
                openWindow(id: ContentView.windowID)
            }
            performWorkspaceAction(in: store, windowWidth: window?.contentView?.bounds.width)
        }
    }

    @MainActor func performWorkspaceAction(in store: AppStore, windowWidth: CGFloat? = nil) {
        guard isEnabled(in: store) else { return }
        if let infoTab {
            store.openInfoTab(infoTab, at: windowWidth)
            return
        }
        let compact = windowWidth.map(ChromeMetrics.usesCompactPanes) == true
        switch self {
        case .newAgent: store.showingNewBot = true
        case .newGroup: store.showingNewGroup = true
        case .importTemplate: store.showingTemplateImport = true
        case .quickSwitcher: store.showingCommandPalette = true
        case .integrations: store.place = .integrations
        case .activity: store.place = .activity
        case .usage, .recordings:
            // Both open beside the list, so the list comes back first.
            if compact { store.compactPane = .sidebar } else if store.sidebarHidden { store.sidebarHidden = false }
            store.sidebarPanel = self == .usage ? .usage : .recordings
        case .toggleSidebar:
            if compact { store.compactPane = store.compactPane == .sidebar ? nil : .sidebar }
            else { store.sidebarHidden.toggle() }
        case .toggleInfo:
            store.toggleDetails(source: "app_command", windowWidth: windowWidth, fallbackCompact: compact)
        case .hiddenChats:
            if compact { store.compactPane = .sidebar } else { store.sidebarHidden = false }
            store.showingHiddenBots.toggle()
        case .previousChat: store.moveChatSelection(by: -1)
        case .nextChat: store.moveChatSelection(by: 1)
        case .agentSettings: store.editingBot = store.selectedBot
        case .voiceMessage: Task { @MainActor in await store.toggleVoiceMessageFromShortcut() }
        case .stopResponse: store.stop()
        default: break
        }
    }
}

struct AppCommands: Commands {
    @ObservedObject var store: AppStore
    let updater: AppUpdater
    @Environment(\.openSettings) private var openSettings
    @Environment(\.openWindow) private var openWindow

    var body: some Commands {
        // The Settings scene supplies the native Settings… item and ⌘, binding.
        // About with the icon AppIconAppearance picks: the standard item shows the bundle's icon, which macOS redraws dark.
        CommandGroup(replacing: .appInfo) {
            Button(L10n.tr("About %@", AppConstants.name)) { AppIconAppearance.showAboutPanel() }
            // SwiftUI can keep the menu's initial state while Sparkle runs its startup check.
            Button(updater.manualCheckQueued ? L10n.tr("Update Check Queued…") : L10n.tr("Check for Updates…"), action: updater.checkForUpdates)
                .disabled(updater.unavailableReason != nil || updater.manualCheckQueued || updater.isInstalling)
            if MoveToApplicationsModel.shared.available {
                Button(L10n.tr("Move to Applications")) { if !store.localServiceSetupInProgress { MoveToApplicationsModel.shared.move() } }
            }
        }
        // Replace the default New Window binding so ⌘N creates exactly one agent.
        CommandGroup(replacing: .newItem) {
            command(.newAgent)
            command(.newGroup)
            Divider()
            command(.importTemplate)
        }
        CommandGroup(replacing: .sidebar) {
            command(.toggleSidebar)
            command(.toggleInfo)
            command(.hiddenChats)
            Divider()
            command(.liveTerminals)
            Menu(L10n.tr("Details")) {
                command(.overview)
                command(.todos)
                command(.model)
                command(.team)
                command(.routines)
                command(.skills)
                command(.media)
                command(.members)
            }
        }
        CommandGroup(after: .appSettings) {
            command(.integrations)
        }
        CommandMenu(L10n.tr("Navigate")) {
            command(.quickSwitcher)
            command(.activity)
            command(.usage)
            command(.recordings)
            Divider()
            command(.previousChat)
            command(.nextChat)
            Divider()
            ForEach(1..<10, id: \.self) { number in
                Button(L10n.tr("Chat %lld in the list", number)) {
                    if let chat = store.visibleChat(number: number) { store.openAndFocusComposer(chat) }
                }.keyboardShortcut(KeyEquivalent(Character("\(number)")), modifiers: .command).disabled(store.showingCommandPalette)
            }
        }
        CommandMenu(L10n.tr("Chat")) {
            command(.agentSettings)
            Divider()
            command(.voiceMessage)
            command(.stopResponse)
        }
        CommandGroup(replacing: .help) {
            command(.keyboardShortcuts)
            Divider()
            Button(L10n.tr("Reveal UI Diagnostics Log")) {
                UIClickDiagnostics.shared.revealLogInFinder()
            }
        }
    }

    private func command(_ command: AppCommand) -> some View {
        Button(command.title) { command.perform(in: store, openSettings: openSettings, openWindow: openWindow) }
            .keyboardShortcut(command.key, modifiers: command.modifiers)
            .disabled(!command.isEnabled(in: store) || (command != .keyboardShortcuts && store.showingCommandPalette))
    }
}

struct KeyboardShortcutsView: View {
    static let windowID = "keyboard-shortcuts"
    var body: some View {
        Form {
            ForEach(["App", "File", "View", "Navigate", "Chat"], id: \.self) { section in
                Section(L10n.tr(section)) {
                    ForEach(AppCommand.allCases.filter { $0.section == section }) { command in
                        LabeledContent(command.title.replacingOccurrences(of: "…", with: "")) {
                            Text(command.shortcutText).monospaced().foregroundStyle(.secondary)
                        }
                    }
                }
            }
            Section(L10n.tr("Writing messages")) {
                LabeledContent(L10n.tr("Send message"), value: L10n.tr("Return"))
                LabeledContent(L10n.tr("Insert a new line"), value: L10n.tr("⇧Return"))
            }
        }.formStyle(.grouped).frame(width: 460, height: 650)
    }
}
