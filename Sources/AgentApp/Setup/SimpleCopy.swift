import Foundation

/// Every visible string of Settings' General pane, the simple part of a bot's settings and the empty state.
/// Plain words only, and "bots", as everywhere else in the app.
enum SimpleCopy {
    // Settings, simple page
    static var connection: String { L10n.tr("Connection") }
    static var notConnected: String { L10n.tr("Not connected yet.") }
    static func connected(to place: String, agents count: Int) -> String {
        count == 1 ? L10n.tr("Connected to %@ · 1 bot", place) : L10n.tr("Connected to %@ · %lld bots", place, count)
    }
    static var testConnection: String { L10n.tr("Check connection") }
    static var testingConnection: String { L10n.tr("Checking…") }
    static var setUp: String { L10n.tr("Set up…") }
    static func connectedServers(_ servers: Int, agents count: Int) -> String {
        count == 1 ? L10n.tr("Connected to %lld servers · 1 bot", servers) : L10n.tr("Connected to %lld servers · %lld bots", servers, count)
    }
    static var addServer: String { L10n.tr("Add a server…") }
    static var herdrCaption: String { L10n.tr("Where your bots run.") }
    static func serverSaid(_ name: String, _ line: String) -> String { "\(name): \(line)" }

    static var you: String { L10n.tr("You") }
    static var yourName: String { L10n.tr("Your name") }
    static var yourNameCaption: String { L10n.tr("What your bots and group chats call you.") }

    static var appearance: String { L10n.tr("Appearance") }
    static var theme: String { L10n.tr("Theme") }
    static var appIcon: String { L10n.tr("App icon") }
    static var dark: String { L10n.tr("Dark") }
    static var light: String { L10n.tr("Light") }
    static var system: String { L10n.tr("System") }
    static var accent: String { L10n.tr("Accent") }
    static var accentCaption: String { L10n.tr("The colour of buttons and selections.") }
    static var appIconCaption: String { L10n.tr("Dark shows while the app itself is dark.") }

    static var notifications: String { L10n.tr("Notifications") }
    static var notifyMaster: String { L10n.tr("Notify about new messages") }
    static var notifyCaption: String { L10n.tr("When a reply arrives while %@ is in the background.", AppConstants.name) }
    static var notifyNeedsApp: String { L10n.tr("Notifications need %@ to run as an installed app.", AppConstants.name) }

    static var about: String { L10n.tr("About") }
    static var version: String { L10n.tr("Version") }
    static var autoCheck: String { L10n.tr("Automatically check for updates") }
    static var checkForUpdates: String { L10n.tr("Check for Updates…") }
    static var checkNow: String { L10n.tr("Check for updates") }
    static var showUpdates: String { L10n.tr("Show Updates…") }
    static var autoCheckCaption: String { L10n.tr("Checked once a day, quietly. You can install an update now or when you quit.") }
    static func openRelease(_ name: String) -> String { L10n.tr("Open %@", name) }

    static var previewOff: String { L10n.tr("Settings are off in preview.") }

    // Agent settings, simple part
    static var newAgent: String { L10n.tr("New bot") }
    static var agentSettings: String { L10n.tr("Bot settings") }
    static var avatar: String { L10n.tr("Avatar") }
    static var name: String { L10n.tr("Name") }
    static var changeNameOrAvatar: String { L10n.tr("Change name or avatar") }
    static var instructions: String { L10n.tr("Instructions") }
    static var herdrInstructionsCaption: String { L10n.tr("What it should know, and how it should work.") }
    static var herdrEditorAdvancedCaption: String { L10n.tr("Its role, and what it may do with other bots, helpers and projects.") }
    static var notifyAgent: String { L10n.tr("Notify me when it replies") }
    static var cancel: String { L10n.tr("Cancel") }
    static var save: String { L10n.tr("Save") }
    static var editorAdvanced: String { L10n.tr("Advanced") }

    // Empty state
    static var emptyTitle: String { L10n.tr("Meet your first bot") }
    static var herdrEmptyDetail: String { L10n.tr("Set up your own bots, or look around with sample bots first.") }
    static var emptySetUp: String { L10n.tr("Set up") }
    static var chooseTitle: String { L10n.tr("Who do you want to talk to?") }
    static var chooseDetail: String { L10n.tr("Pick a bot on the left.") }
    static var sampleLabel: String { L10n.tr("Sample bot") }

    /// Static strings plus the functions with sample arguments; checked by the tests.
    static var all: [String] {
        [connection, notConnected, connected(to: SetupCopy.thisMac, agents: 3), testConnection, testingConnection, setUp,
         connectedServers(2, agents: 3), addServer, herdrCaption, serverSaid("This Mac", "Connected."), you,
         yourName, yourNameCaption, appearance, theme, appIcon, dark, light, system, accent, accentCaption, appIconCaption, notifications, notifyMaster,
         notifyCaption, notifyNeedsApp, about, version, autoCheck, checkForUpdates, checkNow, showUpdates, autoCheckCaption, openRelease("1.0"),
         previewOff, newAgent, agentSettings, avatar, name, changeNameOrAvatar, instructions,
         herdrInstructionsCaption, herdrEditorAdvancedCaption, herdrEmptyDetail, notifyAgent, cancel, save, editorAdvanced,
         emptyTitle, emptySetUp, chooseTitle, chooseDetail, sampleLabel]
    }
}
