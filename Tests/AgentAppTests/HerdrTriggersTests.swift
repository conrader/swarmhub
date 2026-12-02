import AppKit
import Foundation
import SwiftUI
import Testing
@testable import AgentApp

/// Server triggers in a bot's Details: decoding what the bridge actually sends (captured from the
/// branch's bridge), the wording, Vault names the bridge accepts, and rendered panel and form PNGs
/// in `$TMPDIR/AgentAppSnapshots-triggers/`.
@MainActor @Suite struct HerdrTriggersTests {
    static let owner = UUID(uuidString: "0B2801EC-1111-4222-8333-944455556666")!
    // GET /api/triggers and GET /api/triggers/1/events from a real bridge run.
    static let triggersJSON = #"{"triggers": [{"circuit_open": false, "circuit_reason": "", "config": {"text": "outage", "url": "https://status.example.com/", "watch": "text_appears"}, "consecutive_failures": 0, "cooldown_secs": 300, "created_ms": 1796193244920, "daily_action_cap": 20, "enabled": true, "id": 1, "last_checked_ms": 1796193124947, "last_fired_ms": 1796189644947, "max_consecutive_failures": 2, "name": "Status page outage", "owner_bot": "0b2801ec-1111-4222-8333-944455556666", "owner_name": "Scout", "poll_interval_secs": 600, "remediation_scope": "investigate_only", "source_kind": "page_watch", "updated_ms": 1796193244920}, {"circuit_open": true, "circuit_reason": "Mailbox sign-in failed: Invalid credentials", "config": {"from": ["*@customer.com"], "host": "imap.gmail.com", "password_entry": "imap imap.gmail.com support-ab12", "username": "support@example.com"}, "consecutive_failures": 0, "cooldown_secs": 300, "created_ms": 1796193244939, "daily_action_cap": 20, "enabled": true, "id": 2, "max_consecutive_failures": 2, "name": "Customer mail", "owner_bot": "0b2801ec-1111-4222-8333-944455556666", "owner_name": "Scout", "poll_interval_secs": 120, "remediation_scope": "investigate_only", "source_kind": "email", "updated_ms": 1796193244939}, {"circuit_open": false, "circuit_reason": "", "config": {"filters": [{"equals": "PAY", "field": "data.team.key"}]}, "consecutive_failures": 0, "cooldown_secs": 300, "created_ms": 1796193244943, "daily_action_cap": 20, "enabled": true, "id": 3, "max_consecutive_failures": 2, "name": "Linear PAY issues", "owner_bot": "0b2801ec-1111-4222-8333-944455556666", "owner_name": "Scout", "poll_interval_secs": 60, "remediation_scope": "investigate_only", "source_kind": "webhook", "updated_ms": 1796193244943}, {"circuit_open": false, "circuit_reason": "", "config": {"git_ref": "main", "repo": "acme/api", "watch": "ci_success"}, "consecutive_failures": 0, "cooldown_secs": 300, "created_ms": 1796193244945, "daily_action_cap": 20, "enabled": false, "id": 4, "max_consecutive_failures": 2, "name": "API CI", "owner_bot": "0b2801ec-1111-4222-8333-944455556666", "owner_name": "Scout", "poll_interval_secs": 60, "remediation_scope": "investigate_only", "source_kind": "github", "updated_ms": 1796193244945}]}"#
    static let eventsJSON = #"{"events": [{"created_ms": 1796189644947, "dedupe_key": "k", "id": 1, "outcome_summary": "Checked: EU region degraded, posted a brief.", "payload": {}, "severity": "normal", "state": "remediated", "summary": "\"outage\" now appears on https://status.example.com/.", "trigger_id": 1, "updated_ms": 1}]}"#

    private func decoder() -> JSONDecoder {
        let decoder = JSONDecoder(); decoder.keyDecodingStrategy = .convertFromSnakeCase
        return decoder
    }

    @Test func decodesTheBridgesTriggersAndSaysWhatEachWatches() throws {
        struct List: Decodable { let triggers: [HerdrClient.Trigger] }
        let triggers = try decoder().decode(List.self, from: Data(Self.triggersJSON.utf8)).triggers
        #expect(triggers.count == 4 && triggers.allSatisfy { $0.ownedBy(Self.owner) })
        let byName = Dictionary(uniqueKeysWithValues: triggers.map { ($0.name, $0) })
        let page = try #require(byName["Status page outage"])
        #expect(TriggerText.detail(page) == "status.example.com: “outage” appears")
        #expect(TriggerText.state(page) == "Watching" && page.lastFiredMs != nil)
        let mail = try #require(byName["Customer mail"])
        #expect(TriggerText.detail(mail) == "support@example.com · INBOX on imap.gmail.com")
        #expect(TriggerText.state(mail) == "Stopped" && mail.circuitReason.contains("Invalid credentials"))
        let hook = try #require(byName["Linear PAY issues"])
        #expect(TriggerText.detail(hook) == "Signed deliveries · 1 filter" && TriggerText.state(hook) == "Listening")
        let ci = try #require(byName["API CI"])
        #expect(TriggerText.detail(ci) == "acme/api: CI passes" && TriggerText.state(ci) == "Paused")
        #expect(!ci.ownedBy(UUID()))

        struct Events: Decodable { let events: [HerdrClient.TriggerEvent] }
        let events = try decoder().decode(Events.self, from: Data(Self.eventsJSON.utf8)).events
        #expect(events.first.map { TriggerText.eventState($0.state) } == "Handled")
    }

    @Test func vaultLabelsAreNamesTheBridgeAccepts() {
        for name in ["Customer mail", "Zażółć gęślą jaźń / refunds!", "", String(repeating: "x", count: 200)] {
            let label = TriggerText.vaultLabel(name)
            let entry = "imap imap.gmail.com \(label)"
            #expect(entry.count <= 80, "\(entry)")
            #expect(entry.allSatisfy { $0.isASCII && ($0.isLetter || $0.isNumber || " ._-".contains($0)) }, "\(entry)")
        }
        #expect(TriggerText.vaultLabel("Same") != TriggerText.vaultLabel("Same"), "a fresh suffix avoids clashing with an old entry")
    }

    @Test func thePanelAndFormRender() async throws {
        let triggers = Self.triggersJSON, events = Self.eventsJSON
        let (host, session) = MockHTTPProtocol.serve { request in
            switch request.url?.path {
            case "/api/triggers": (200, try! JSONSerialization.jsonObject(with: Data(triggers.utf8)))
            case "/api/triggers/1/events": (200, try! JSONSerialization.jsonObject(with: Data(events.utf8)))
            default: (404, ["error": "not found"])
            }
        }
        let store = AppStore(storeURL: temporaryStore(), autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
        store.saveHerdrServer(HerdrServer(id: HerdrServer.defaultID, name: "Studio", kind: .address, address: "http://\(host)"), token: "t")
        store.herdrClientSetup = { $0.session = session }
        let bot = Bot(id: Self.owner, name: "Scout", backend: .herdr)
        store.bots = [bot]
        let server = store.herdrServer(for: bot)

        let folder = FileManager.default.temporaryDirectory.appending(path: "AgentAppSnapshots-triggers", directoryHint: .isDirectory)
        try FileManager.default.createDirectory(at: folder, withIntermediateDirectories: true)
        func render(_ view: some View, _ name: String, _ size: NSSize) async throws {
            let data = try #require(await SnapshotRenderer.png(view.environmentObject(store).defaultAppStorage(store.defaults),
                                                                size: size, scale: 2, scheme: .light))
            try data.write(to: folder.appending(path: "\(name).png"))
        }
        let panel = ScrollView { HerdrTriggersPanel(bot: bot, server: server, inInspector: true).padding(16) }
            .background(Color(nsColor: .windowBackgroundColor))
        try await render(panel, "panel", NSSize(width: 380, height: 720))
        #expect(MockHTTPProtocol.recorded(host).contains { $0.url?.path == "/api/triggers" })
        try await render(HerdrTriggerEditor(botName: "Scout") { _, _ in }, "form-page", NSSize(width: 520, height: 600))
        try await render(HerdrTriggerEditor(botName: "Scout", startWith: "email") { _, _ in }, "form-email", NSSize(width: 520, height: 600))
        try await render(HerdrTriggerEditor(botName: "Scout", startWith: "webhook") { _, _ in }, "form-webhook", NSSize(width: 520, height: 600))
    }

    @Test func theFormRefusesWhatTheBridgeWouldAndNamesSecretsForTheirHost() {
        var page = TriggerDraft()
        page.name = "Tracker"
        page.url = "https://api.tracker.example/v1/issues"
        page.pageMode = .items
        #expect(page.problem == nil)
        page.scope = "auto_remediate_with_review"
        #expect(page.problem != nil, "pages cannot fix things on their own")
        page.scope = "investigate_only"
        page.needsToken = true
        #expect(page.problem == "Enter the token.")
        page.token = "tok_123"
        page.tokenPrefix = "https://api.tracker.example/v1"
        #expect(page.problem == nil)
        page.tokenPrefix = "https://api.tracker.example/v2"
        #expect(page.problem == "The page’s URL must be under the allowed URLs.")
        page.tokenPrefix = "https://other.example/v1"
        #expect(page.problem != nil)
        page.tokenPrefix = "https://api.tracker.example/v1?x=1"
        #expect(page.problem != nil)
        page.tokenPrefix = ""
        let (request, secret) = page.build()
        #expect(request.config["auth_entry"]?.stringValue == secret?.entry)
        #expect(secret?.entry.hasPrefix("watch api.tracker.example ") == true)
        #expect(secret?.value == "https://api.tracker.example/v1/issues tok_123")

        var mail = TriggerDraft()
        mail.source = .email
        mail.name = "Support"
        #expect(mail.problem != nil)
        mail.username = "support@example.com"
        mail.password = "app-password"
        #expect(mail.problem == nil)
        let (mailRequest, mailSecret) = mail.build()
        #expect(mailRequest.config["port"] == .int(993))
        #expect(mailSecret?.entry.hasPrefix("imap imap.gmail.com ") == true && mailSecret?.value == "app-password")
        #expect(mailRequest.config["password_entry"]?.stringValue == mailSecret?.entry)
    }

    /// Opt-in: sends the form's own requests through the app's client to a running bridge, the
    /// way the panel does (Vault entry first, then the trigger). Set SWARMHUB_TEST_BRIDGE_URL,
    /// SWARMHUB_TEST_BRIDGE_TOKEN and SWARMHUB_TEST_BRIDGE_OWNER (a bot ID on that bridge).
    @Test(.enabled(if: ProcessInfo.processInfo.environment["SWARMHUB_TEST_BRIDGE_URL"] != nil))
    func theFormsRequestsAreAcceptedByARealBridge() async throws {
        let env = ProcessInfo.processInfo.environment
        let client = HerdrClient(baseURL: try #require(URL(string: env["SWARMHUB_TEST_BRIDGE_URL"] ?? "")),
                                 token: env["SWARMHUB_TEST_BRIDGE_TOKEN"] ?? "")
        let owner = try #require(UUID(uuidString: env["SWARMHUB_TEST_BRIDGE_OWNER"] ?? ""))

        var mail = TriggerDraft()
        mail.source = .email; mail.name = "Support mail"; mail.username = "support@example.com"
        mail.password = "not-a-real-app-password"; mail.senders = "*@customer.com, ana@example.com"; mail.subject = "refund"
        var page = TriggerDraft()
        page.name = "Tracker API"; page.url = "https://api.tracker.example/v1/issues"; page.pageMode = .items
        page.itemsPath = "data.issues"; page.needsToken = true; page.token = "tok_123"; page.minutes = "15"
        page.onlyIf = "only payment issues"
        var hook = TriggerDraft()
        hook.source = .webhook; hook.name = "Linear PAY"; hook.signingSecret = "lin_wh_signing_secret"
        hook.filters = [.init(field: "data.team.key", equals: "PAY")]
        var ci = TriggerDraft()
        ci.source = .github; ci.name = "API passes"; ci.repo = "acme/api"; ci.githubWatch = .success

        for draft in [mail, page, hook, ci] {
            #expect(draft.problem == nil, "\(draft.name)")
            let (request, secret) = draft.build()
            let created = try await client.createTrigger(request, secret: secret, owner: owner)
            #expect(created.trigger.name == draft.name && created.trigger.ownedBy(owner))
            #expect(created.trigger.sourceKind == draft.source.rawValue)
        }
        let listed = try await client.triggers().filter { $0.ownedBy(owner) }
        let byName = Dictionary(uniqueKeysWithValues: listed.map { ($0.name, $0) })
        #expect(byName["Support mail"]?.config["from"] == .array([.string("*@customer.com"), .string("ana@example.com")]))
        #expect(byName["Tracker API"]?.pollIntervalSecs == 900)
        #expect(byName["Tracker API"]?.config["only_if"]?.stringValue == "only payment issues")
        #expect(byName["API passes"]?.config["git_ref"]?.stringValue == "main")
        let entries = try await client.vaultListing().entries.map(\.name)
        #expect(entries.contains { $0.hasPrefix("imap imap.gmail.com Support mail-") })
        #expect(entries.contains { $0.hasPrefix("watch api.tracker.example Tracker API-") })

        // A trigger the bridge refuses leaves no Vault entry behind.
        var refused = mail
        refused.name = "Refused"
        refused.scope = "auto_remediate_with_review"
        let (request, secret) = refused.build()
        await #expect(throws: (any Error).self) { try await client.createTrigger(request, secret: secret, owner: owner) }
        #expect(try await !client.vaultListing().entries.contains { $0.name == secret?.entry })

        // Pause, resume and delete through the same calls as the panel.
        let target = try #require(byName["Linear PAY"])
        #expect(try await client.setTriggerEnabled(target.id, false).enabled == false)
        #expect(try await client.setTriggerEnabled(target.id, true).enabled == true)
        try await client.deleteTrigger(target.id)
        #expect(try await !client.triggers().contains { $0.id == target.id })
    }
}
