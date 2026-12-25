import AppKit
import SwarmHubCore
import SwiftUI
import Testing
@testable import AgentApp

private let roundDirectory = ProcessInfo.processInfo.environment["SWARMHUB_ROUND_PNG_DIR"] ?? ""
private let roundPrefix = ProcessInfo.processInfo.environment["SWARMHUB_ROUND_PREFIX"] ?? "after"

/// Draws every Settings pane and the windows and sheets around the chat with sample data, light and dark.
/// Run the same file on two revisions with another prefix to get pairs. Never the running app, never a desktop capture.
@MainActor @Suite(.serialized) struct InterfaceRoundSnapshots {
    static func fixture() -> ServerFixture {
        let fixture = ServerFixture { request in
            switch request.url?.path {
            case "/api/bots/fleet-notes":
                return (200, ["notes": [["key": "garden", "text": "Label the seedlings.", "author": "person", "updated_ms": 42]]])
            case "/api/bots/settings":
                return (200, ["settings": ["default_models": [String: String](), "fallback_models": [String](), "trigger_quiet_seconds": 120] as [String: Any]])
            case "/api/workspace":
                return (200, ["agents": [], "templates": [], "remote_hosts": []] as [String: Any])
            case "/api/integrations/gmail/accounts":
                return (200, ["oauth_configured": true, "vault_configured": true, "oauth_vault_key": "google oauth client",
                              "redirect_uri": "http://127.0.0.1:8787/callback", "bots": ["Garden", "Library"],
                              "accounts": [["id": "acc01", "email": "team@example.com", "label": "Team", "scopes": "read_send",
                                            "can_send": true, "enabled": true, "created_ms": 1, "updated_ms": 1,
                                            "grants": [["bot_name": "Garden", "access": "read_draft"]]] as [String: Any]]] as [String: Any])
            default: return (404, [:])
            }
        }
        let store = fixture.store
        store.saveHerdrServers([fixture.server])
        store.defaults.set("Sample", forKey: UserIdentity.key)
        let garden = Bot(name: "Garden", description: "Plans the planting calendar.", backend: .herdr)
        let library = Bot(name: "Library", description: "Keeps the reading list.", backend: .herdr)
        store.bots = [garden, library]
        store.fleetTodosByServer[fixture.server.id] = todos(garden: garden, library: library)
        store.fleetBoardByServer[fixture.server.id] = MessageBoardTests.sampleSnapshot
        return fixture
    }

    private static func todos(garden: Bot, library: Bot) -> FleetTodosResponse {
        func todo(_ id: Int, _ bot: Bot, _ title: String, _ status: String) -> FleetBotTodo {
            FleetBotTodo(id: id, botID: bot.id.uuidString, botName: bot.name, title: title, status: status, source: "bot",
                         createdMs: 1_765_000_000_000, updatedMs: 1_765_000_100_000)
        }
        return FleetTodosResponse(todos: [
            todo(1, garden, "Order seeds for the north beds", "in_progress"), todo(2, library, "Check the overdue list", "in_progress"),
            todo(3, garden, "Write the watering plan", "queued"), todo(4, library, "Ask about opening hours", "queued"),
        ])
    }

    static func write(_ name: String, _ view: some View, _ size: NSSize, store: AppStore, schemes: [ColorScheme] = [.light, .dark]) async throws {
        let folder = URL(fileURLWithPath: roundDirectory, isDirectory: true)
        try FileManager.default.createDirectory(at: folder, withIntermediateDirectories: true)
        for scheme in schemes {
            let root = view.environmentObject(store).defaultAppStorage(store.defaults).background(AppColor.chat)
            let data = try #require(await SnapshotRenderer.png(root, size: size, scheme: scheme))
            try data.write(to: folder.appending(path: "\(roundPrefix)-\(name)-\(scheme == .dark ? "dark" : "light").png"), options: .atomic)
        }
    }

    @Test(.enabled(if: !roundDirectory.isEmpty)) func settingsPanes() async throws {
        for pane in SettingsLayout.Pane.allCases {
            let fixture = Self.fixture()
            for scheme in [ColorScheme.light, .dark] {
                fixture.store.settingsDestination = .pane(pane)
                let name = "settings-" + pane.rawValue.lowercased().replacingOccurrences(of: " ", with: "-").replacingOccurrences(of: "’", with: "")
                try await Self.write(name, SettingsView().environmentObject(AppUpdater()), NSSize(width: 860, height: 700), store: fixture.store, schemes: [scheme])
            }
        }
    }

    @Test(.enabled(if: !roundDirectory.isEmpty)) func sheets() async throws {
        let fixture = Self.fixture()
        let store = fixture.store
        try await Self.write("integrations", IntegrationsHubView(), NSSize(width: 840, height: 560), store: store)
        store.launchWorkEnabled = false
        try await Self.write("board", FleetMessageBoardView(referenceNowMs: MessageBoardTests.nowMs), NSSize(width: 620, height: 540), store: store)
        try await Self.write("todos", FleetTodosView(), NSSize(width: 620, height: 540), store: store)
        try await Self.write("activity", WorkspaceActivityView(), NSSize(width: 620, height: 540), store: store)
        try await Self.write("new-group", NewGroupSheet(preselected: []), NSSize(width: 480, height: 520), store: store)
        try await Self.write("bot-editor", BotEditorView(bot: store.bots[0]), NSSize(width: 620, height: 640), store: store)
        try await Self.write("mission", MissionSheet(bot: store.bots[0], draft: ""), NSSize(width: 560, height: 560), store: store)
        try await Self.write("shortcuts", KeyboardShortcutsView(), NSSize(width: 520, height: 600), store: store)
        try await Self.write("import-template", TemplateImportView(), NSSize(width: 560, height: 480), store: store)
    }

    /// Only what 0.8.255 did not have: places in the window, the search, and the smallest window with German text.
    @Test(.enabled(if: !roundDirectory.isEmpty)) func placesAndSearch() async throws {
        let fixture = Self.fixture()
        let store = fixture.store
        try await Self.write("settings-search", SettingsView(query: "model"), NSSize(width: 860, height: 700), store: store)
        try await Self.write("settings-smallest", SettingsView(query: "server"), NSSize(width: 760, height: 420), store: store, schemes: [.light])
        store.open(store.bots[0])
        let folder = URL(fileURLWithPath: roundDirectory, isDirectory: true)
        for place in WorkspacePlace.allCases {
            store.launchWorkEnabled = place == .integrations
            store.place = place
            for (scheme, suffix) in [(ColorScheme.light, "light"), (.dark, "dark")] {
                let data = try #require(await SnapshotRenderer.contentPNG(store: store, size: NSSize(width: 1120, height: 760), scheme: scheme))
                try data.write(to: folder.appending(path: "\(roundPrefix)-window-\(place.rawValue)-\(suffix).png"))
            }
        }
    }

    /// Every part of Servers and the sign-in to an AI at the smallest size, in English and German.
    @Test(.enabled(if: !roundDirectory.isEmpty)) func serverPartsAndSignIn() async throws {
        let fixture = Self.fixture(), server = fixture.store.theHerdrServer
        defer { L10n.renderLocale = nil }
        let start = HerdrClient.SignInStart(agent: .init(address: "t1", createdMs: 1), program: "Claude Code")
        let page = "https://example.com/sign-in"
        for language in ["en", "de"] {
            L10n.renderLocale = language
            for part in HerdrSettingsSection.Part.allCases {
                try await Self.write("servers-\(language)-\(part)", ScrollView { HerdrSettingsSection(part: part).padding(20) }, NSSize(width: 540, height: 520), store: fixture.store, schemes: [.light])
            }
            for (name, status) in [("paste", HerdrClient.SignInStatus(live: true, url: page)), ("code", .init(live: true, url: page, code: "K7QX-4NP2R")), ("waiting", .init(live: true))] {
                try await Self.write("signin-\(language)-\(name)", AISignInSheet(server: server, start: start, finished: {}, preview: status), NSSize(width: 560, height: 460), store: fixture.store, schemes: [.light])
            }
            fixture.store.open(fixture.store.bots[0]); fixture.store.place = .integrations
            let window = try #require(await SnapshotRenderer.contentPNG(store: fixture.store, size: NSSize(width: 900, height: 600), scheme: .light))
            try window.write(to: URL(fileURLWithPath: roundDirectory, isDirectory: true).appending(path: "\(roundPrefix)-sidebar-\(language).png"))
        }
    }

    @Test(.enabled(if: !roundDirectory.isEmpty)) func longGermanHeader() async throws {
        let fixture = Self.fixture()
        func text(_ key: String) -> String { L10n.tr(key, locale: "de") }
        let frame = AppFrame(title: text("Integrations"), subtitle: text("Connect your accounts once and choose which bots can use them"), symbol: "link", back: {}) {
            Button(text("Connect another account"), systemImage: "plus") {}.buttonStyle(.appleProminent)
            FrameRefreshButton(busy: false) {}
        } bar: {
            FrameSearchField(prompt: text("Search integrations"), text: .constant(""))
        } content: {
            FrameStateView(kind: .empty, symbol: "magnifyingglass", title: text("No results"), detail: L10n.tr("Nothing matches “%@”.", "Straßenbahnhaltestelle", locale: "de"),
                           actionTitle: text("Clear search")) {}
        }
        try await Self.write("frame-german-smallest", frame, NSSize(width: 560, height: 460), store: fixture.store, schemes: [.light])
    }
}
