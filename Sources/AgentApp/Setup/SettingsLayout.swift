import SwiftUI

/// Where every Settings control lives: exactly one home each, in one of the panes the Settings window lists in its
/// sidebar. There is one Settings, not a simple page with an "Advanced" behind it: General, Appearance and
/// Notifications are what most people open it for, and each other pane is one thing (the servers, updates, the app itself).
/// The views read the panes from here; the tests assert that nothing is listed twice or without a home.
enum SettingsLayout {
    enum Pane: String, CaseIterable, Identifiable {
        case general = "General", appearance = "Appearance", notifications = "Notifications", servers = "Servers"
        case fleetNotes = "Fleet Notes"
        // The app's version and each server's, and the one button when something is behind (`SoftwareUpdatePane`).
        case vault = "Vault"
        case updates = "Software Update"
        case whatsNew = "What’s New"
        case about = "About"
        var id: String { rawValue }
        var title: String { L10n.tr(rawValue) }
        var icon: String {
            switch self {
            case .general: "gearshape.fill"
            case .appearance: "paintbrush.fill"
            case .notifications: "bell.fill"
            case .servers: "server.rack"
            case .fleetNotes: "note.text"
            case .vault: "lock.shield.fill"
            case .updates: "arrow.down.circle.fill"
            case .whatsNew: "newspaper.fill"
            case .about: "info.circle.fill"
            }
        }
        /// The colour of the pane's tile in the sidebar.
        var colour: Color {
            switch self {
            case .general: AppColor.olive
            case .appearance: AppColor.sky
            case .notifications: AppColor.clay
            case .servers: AppColor.sage
            case .fleetNotes: AppColor.clay
            case .vault: AppColor.sky
            case .updates: AppColor.plum
            case .whatsNew: AppColor.clay
            case .about: AppColor.sky
            }
        }
    }

    enum Destination: Equatable {
        case pane(Pane)
        case serverAIs(HerdrServer)
        /// One part of Servers, as the search finds it.
        case serverPart(HerdrSettingsSection.Part)
    }

    /// The words for where something is, e.g. "Settings → Servers → Projects".
    static func path(_ pane: Pane, _ section: String? = nil) -> String {
        ([L10n.tr("Settings"), pane.title] + (section.map { [L10n.tr($0)] } ?? [])).joined(separator: " → ")
    }

    /// One setting: where it lives, and the words a search finds it by. The words are those its pane shows.
    struct Entry: Identifiable, Equatable {
        let id: String, title: String, home: Pane
        var part: HerdrSettingsSection.Part? = nil
        var destination: Destination { part.map(Destination.serverPart) ?? .pane(home) }
        var place: String { ([home.title] + (part.map { [L10n.tr($0.rawValue)] } ?? [])).joined(separator: " → ") }
    }

    /// The panes as the sidebar groups them.
    static let groups: [(title: String?, panes: [Pane])] = [
        (nil, [.general, .appearance, .notifications]),
        ("Workspace", [.servers, .fleetNotes, .vault]),
        ("App", [.updates, .whatsNew, .about]),
    ]

    static let entries: [Entry] = [
        Entry(id: "you.name", title: "Your name", home: .general),
        Entry(id: "you.about", title: "About you", home: .general),
        Entry(id: "you.timeZone", title: "Time zone", home: .general),
        Entry(id: "you.location", title: "Location", home: .general),
        Entry(id: "you.export", title: "Person profile", home: .general),
        Entry(id: "helpers.autoHide", title: "Automatically hide finished helpers", home: .general),
        Entry(id: "helpers.autoHideAfter", title: "Hide after", home: .general),
        Entry(id: "helpers.restore", title: "Restore manually removed helpers", home: .general),
        Entry(id: "turnLimits.perConnection", title: "Concurrent replies per server", home: .general),
        Entry(id: "turnLimits.total", title: "Concurrent replies, all servers combined", home: .general),
        Entry(id: "privacy.usageCounts", title: "Share anonymous daily usage counts", home: .general),
        Entry(id: "privacy.usagePreview", title: "View exact data sent", home: .general),
        Entry(id: "appearance.theme", title: "Theme", home: .appearance),
        Entry(id: "appearance.accent", title: "Accent", home: .appearance),
        Entry(id: "appearance.appIcon", title: "App icon", home: .appearance),
        Entry(id: "appearance.avatarMotion", title: "Avatar motion", home: .appearance),
        Entry(id: "appearance.dockIcon", title: "Dock icon", home: .appearance),
        Entry(id: "notifications.master", title: "Notifications", home: .notifications),
        Entry(id: "alerts.recent", title: "Recent errors", home: .notifications),
        Entry(id: "servers.herdr", title: "Server connection", home: .servers, part: .connection),
        Entry(id: "servers.change", title: "Change server", home: .servers, part: .connection),
        Entry(id: "servers.mainBot", title: "Main bot", home: .servers, part: .bots),
        Entry(id: "servers.key", title: "Server key", home: .servers, part: .connection),
        Entry(id: "servers.transport", title: "Transport", home: .servers, part: .connection),
        Entry(id: "servers.phone", title: "Connect your iPhone", home: .servers, part: .phone),
        Entry(id: "servers.browserBox", title: "Browser Box", home: .servers, part: .browser),
        Entry(id: "servers.alertAddress", title: "Alerts when SwarmHub is closed", home: .servers, part: .phone),
        Entry(id: "servers.grokBot", title: "Import from Grok Bot", home: .servers, part: .data),
        Entry(id: "servers.backups", title: "Saved store backups", home: .servers, part: .data),
        Entry(id: "servers.localService", title: "Service on this Mac", home: .servers, part: .connection),
        Entry(id: "servers.ais", title: "AIs", home: .servers, part: .ais),
        Entry(id: "servers.newBots", title: "New bots run on", home: .servers, part: .bots),
        Entry(id: "servers.allBots", title: "All bots: AI, model and permissions", home: .servers, part: .bots),
        Entry(id: "servers.helpers", title: "Helpers", home: .servers, part: .helpers),
        Entry(id: "servers.helpers.defaultModels", title: "Default models", home: .servers, part: .helpers),
        Entry(id: "servers.helpers.fallbackModels", title: "Fallback when a provider is out of quota", home: .servers, part: .helpers),
        Entry(id: "servers.helpers.quietPeriod", title: "Quiet period for chat messages", home: .servers, part: .helpers),
        Entry(id: "servers.skills", title: "Skills", home: .servers, part: .skills),
        Entry(id: "servers.projects", title: "Projects", home: .servers, part: .projects),
        Entry(id: "fleetNotes.notes", title: "Fleet notes", home: .fleetNotes),
        Entry(id: "vault.entries", title: "Saved secrets", home: .vault),
        Entry(id: "updates.app", title: "App updates", home: .updates),
        Entry(id: "updates.autoCheck", title: "Check for updates automatically", home: .updates),
        Entry(id: "updates.autoInstall", title: "Install updates automatically", home: .updates),
        Entry(id: "updates.servers", title: "Server updates", home: .updates),
        Entry(id: "releases.history", title: "Release history", home: .whatsNew),
        Entry(id: "about.version", title: "Version", home: .about),
        Entry(id: "about.checkUpdates", title: "Check for Updates", home: .about),
        Entry(id: "about.build", title: "Build", home: .about),
        Entry(id: "about.diagnostics", title: "Diagnostics log", home: .about),
        Entry(id: "about.interactionLog", title: "Log how I use the interface", home: .about),
        Entry(id: "about.acknowledgements", title: "Acknowledgements", home: .about),
    ]

    /// Each word may be in the setting's name or in the name of its pane, so "server key" and "appearance" both work.
    static func search(_ query: String) -> [Entry] {
        query.contains { !$0.isWhitespace } ? FleetTodosView.matching(query, in: entries) { [$0.title, L10n.tr($0.title), $0.place] } : []
    }

    static func home(of id: String) -> Pane? { entries.first { $0.id == id }?.home }
    static func ids(in pane: Pane) -> [String] { entries.filter { $0.home == pane }.map(\.id) }

    /// A bot's settings: the simple part, then what is folded under Advanced. What a bot runs on (AI and model) is
    /// in its Details, under Model, and nowhere else.
    static let editorSimple = ["editor.avatar", "editor.name", "editor.instructions", "editor.notification", "editor.save"]
    static let editorAdvanced = ["editor.role", "editor.mainBot", "editor.messages", "editor.helpers", "editor.herdrProjects"]
}
