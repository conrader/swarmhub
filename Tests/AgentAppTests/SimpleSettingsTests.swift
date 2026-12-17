import Foundation
import Testing
@testable import AgentApp

// Settings: the layout table (one home for every control), and your name wherever the app says it.

@Test @MainActor func everySettingHasOneHomeInOnePane() {
    // One Settings: General is what most people open it for, and each other pane is one thing. No "Advanced" behind it.
    #expect(SettingsLayout.Pane.allCases == [.general, .servers, .fleetNotes, .vault, .updates, .whatsNew, .about])
    #expect(HerdrSettingsSection.Part.allCases == [.connection, .ais, .helpers, .skills, .projects])
    #expect(SettingsLayout.home(of: "servers.ais") == .servers && SettingsLayout.home(of: "ais.localPrograms") == nil)
    #expect(SettingsLayout.path(.servers, HerdrSettingsSection.Part.ais.rawValue) == "Settings → Servers → AIs")
    #expect(SettingsLayout.path(.servers, HerdrSettingsSection.Part.helpers.rawValue) == "Settings → Servers → Helpers")
    #expect(SettingsLayout.path(.fleetNotes) == "Settings → Fleet Notes")
    #expect(SettingsLayout.ids(in: .general) == [
        "you.name", "you.about", "you.timeZone", "you.location", "appearance.theme", "appearance.accent", "appearance.appIcon",
        "appearance.avatarMotion", "turnLimits.perConnection", "turnLimits.total", "notifications.master",
    ])
    #expect(SettingsLayout.ids(in: .servers) == [
        "servers.herdr", "servers.ais", "servers.helpers", "servers.skills", "servers.projects", "servers.grokBot",
        "servers.helpers.defaultModels", "servers.helpers.fallbackModels", "servers.helpers.quietPeriod",
    ])
    #expect(SettingsLayout.ids(in: .fleetNotes) == ["fleetNotes.notes"])
    #expect(SettingsLayout.Pane(rawValue: "Integrations") == nil)
    #expect(SettingsLayout.home(of: "integrations.gmail") == nil)
    for pane in SettingsLayout.Pane.allCases { #expect(!SettingsLayout.ids(in: pane).isEmpty, "\(pane.rawValue) is reachable and not empty") }
    #expect(SettingsLayout.home(of: "servers.herdr") == .servers && SettingsLayout.home(of: "servers.projects") == .servers && SettingsLayout.home(of: "servers.grokBot") == .servers)
    #expect(Set(SettingsLayout.entries.map(\.id)).count == SettingsLayout.entries.count, "every control has exactly one home")
    #expect(SettingsLayout.home(of: "updates.autoInstall") == .updates && SettingsLayout.home(of: "updates.servers") == .updates, "everything about updates is in Software Update")
    #expect(SettingsLayout.home(of: "about.version") == .about && SettingsLayout.home(of: "about.checkUpdates") == .about && SettingsLayout.home(of: "nothing") == nil)
    // Where something is, in the words the app's own sentences use.
    #expect(SettingsLayout.path(.servers, "Projects") == "Settings → Servers → Projects" && SettingsLayout.path(.updates) == "Settings → Software Update")
    // What a bot runs on has one home, its Details; the editor's Advanced part no longer repeats it.
    #expect(!SettingsLayout.editorAdvanced.contains("editor.herdrAgent") && SettingsLayout.editorAdvanced.contains("editor.herdrProjects"))
}

/// Fails the test the moment a key is decrypted; attributes (`hasKey`) are fine.
private final class AttributesOnlyKeyStore: KeyStore, @unchecked Sendable {
    let lock = NSLock(); var armed = false; var reads = 0
    func key(for account: String) -> String { lock.withLock { if armed { reads += 1 } }; return "" }
    func setKey(_ value: String, for account: String) {}
    func hasKey(for account: String) -> Bool { account == "herdr" }
}

@MainActor @Test func groupNamesUseYourName() {
    let defaults = namedDefaults("Ola")
    let store = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: defaults)
    let a = Bot(name: "A", backend: .herdr), b = Bot(name: "B", backend: .herdr)
    store.bots = [a, b]
    #expect(store.userName == "Ola" && store.defaultGroupName([a.id, b.id]) == "Ola, A, B")
    let context = GroupRouting.context(for: .init(id: a.id, name: "A"), groupName: "G", members: [.init(id: a.id, name: "A")],
                                       messages: [ChatMessage(role: .user, content: "hi")], userName: store.userName)
    #expect(context.hasSuffix("\nOla: hi"))
    #expect(GroupRouting.context(for: .init(id: a.id, name: "A"), groupName: "G", members: [], messages: [ChatMessage(role: .user, content: "hi")]).hasSuffix("\nKonrad: hi"))
    #expect(UserIdentity.name(defaults: isolatedDefaults(), fullName: "Grace Hopper") == "Grace")
    #expect(UserIdentity.initial(of: "", fullName: "grace hopper") == "G" && UserIdentity.initial(of: " ola ") == "O")
}

@Test func releaseHistoryIncludesPackagedNotesInVersionOrder() throws {
    let notes = ReleaseNote.bundled
    #expect(notes.contains { $0.id == "0.8.6" && $0.body.contains("Updates") })
    #expect(notes.contains { $0.id == "0.4.1" })
    #expect(notes.contains { $0.id == "0.8.18" })
    #expect(!notes.contains { $0.id == "0.8.17" }) // Superseded before publication.
    #expect(notes.map(\.version) == notes.map(\.version).sorted(by: >))
    #expect(notes.allSatisfy { !$0.body.isEmpty })
}

@Test func herdrGmailListingDecodesBackendPayload() throws {
    let payload = Data("""
    {
      "oauth_configured": true,
      "vault_configured": true,
      "oauth_vault_key": "google oauth client",
      "redirect_uri": "http://127.0.0.1:8787/api/integrations/google/oauth/callback",
      "accounts": [
        {
          "id": "acc01",
          "email": "ops@example.com",
          "label": "Ops",
          "scopes": "read_send",
          "can_send": true,
          "enabled": true,
          "last_history_id": "12345",
          "last_sync_ms": 1700000000000,
          "last_error": null,
          "created_ms": 1700000000000,
          "updated_ms": 1700000000000,
          "grants": [
            { "bot_name": "Chief", "access": "read_draft" },
            { "bot_name": "Scout", "access": "read" }
          ]
        },
        {
          "id": "acc_02",
          "email": "readonly@example.com",
          "label": "Archive",
          "scopes": "readonly",
          "can_send": false,
          "enabled": true,
          "last_history_id": null,
          "last_sync_ms": null,
          "last_error": null,
          "created_ms": 1700000000000,
          "updated_ms": 1700000000000,
          "grants": []
        }
      ]
    }
    """.utf8)
    let decoder = JSONDecoder()
    decoder.keyDecodingStrategy = .convertFromSnakeCase
    let listing = try decoder.decode(HerdrGmail.Listing.self, from: payload)
    #expect(listing.oauthConfigured)
    #expect(listing.vaultConfigured)
    #expect(listing.oauthVaultKey == "google oauth client")
    #expect(listing.redirectUri == "http://127.0.0.1:8787/api/integrations/google/oauth/callback")
    #expect(listing.accounts.count == 2)
    let account = listing.accounts[0]
    #expect(account.email == "ops@example.com")
    #expect(account.scopeBadge == "Read & Send")
    #expect(account.access(for: "chief") == .readDraft)
    #expect(account.access(for: "Scout") == .read)
    #expect(account.access(for: "Other") == .none)
    #expect(listing.accounts[1].scopeBadge == "Read-only")
    #expect(HerdrGmail.Access.none.label == "Off")
    #expect(HerdrGmail.Access.read.label == "Read")
    #expect(HerdrGmail.Access.draftOnly.label == "Draft only")
    #expect(HerdrGmail.Access.sendOnly.label == "Send only")
    #expect(HerdrGmail.Access.readDraft.label == "Read & Draft")
    #expect(HerdrGmail.Access.readSend.label == "Read & Send")
    #expect((try? HerdrGmail.validatedAccountId("acc_01-ok")) == "acc_01-ok")
    #expect((try? HerdrGmail.validatedAccountId("../bad")) == nil)
}
