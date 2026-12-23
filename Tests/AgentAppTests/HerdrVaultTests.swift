import Foundation
import Testing
@testable import AgentApp

@Test func vaultRequestDecodesMetadataFromBridge() throws {
    let decoder = JSONDecoder()
    decoder.keyDecodingStrategy = .convertFromSnakeCase
    let json = """
    {"id":"00112233445566778899aabbccddeeff","bot":"Research",
     "name":"FIXTURE_TOKEN","label":"Reports","description":"Read reports","needs_value":true}
    """
    let request = try decoder.decode(HerdrVault.Request.self, from: Data(json.utf8))
    #expect(request.bot == "Research")
    #expect(request.name == "FIXTURE_TOKEN")
    #expect(request.needsValue)
    #expect(!request.isProposal)
    let path = try HerdrVault.path(request.id, under: "/api/vault/requests")
    #expect(path == "/api/vault/requests/00112233445566778899aabbccddeeff")
    #expect(throws: HerdrClient.Failure.invalidURL) {
        try HerdrVault.path("../fixture", under: "/api/vault/requests")
    }
}

@Test func vaultDecisionOnlySendsAValueWhenEnteringOne() {
    let new = HerdrVault.Decision.save("synthetic-fixture").body
    #expect(new["action"] as? String == "save")
    #expect(new["value"] as? String == "synthetic-fixture")
    let existing = HerdrVault.Decision.save(nil).body
    #expect(existing["action"] as? String == "save")
    #expect(existing["value"] == nil)
    let repeated = HerdrVault.Decision.allowRepeated(nil).body
    #expect(repeated["action"] as? String == "allow_repeated")
    #expect(repeated["value"] == nil)
    let repeatedNew = HerdrVault.Decision.allowRepeated("synthetic-fixture").body
    #expect(repeatedNew["action"] as? String == "allow_repeated")
    #expect(repeatedNew["value"] as? String == "synthetic-fixture")
    let cancel = HerdrVault.Decision.cancel.body
    #expect(cancel["action"] as? String == "cancel")
    #expect(cancel["value"] == nil)
}

@Test func vaultPermanentAccessUsesMetadataOnlyForExistingEntries() throws {
    let decision = HerdrVault.Decision.allowPermanently(nil).body
    #expect(decision["action"] as? String == "allow_permanently")
    #expect(decision["value"] == nil)
    #expect(HerdrVault.Decision.allowPermanently("fixture").body["value"] as? String == "fixture")
    let json = """
    {"configured":true,"entries":[],"grants":[{"id":"00112233445566778899aabbccddeeff","bot":"Research","name":"TOKEN"}]}
    """
    let listing = try JSONDecoder().decode(HerdrVault.Listing.self, from: Data(json.utf8))
    let grant = try #require(listing.grants?.first)
    #expect(grant.bot == "Research" && grant.name == "TOKEN")
    #expect(try HerdrVault.path(grant.id, under: "/api/vault/grants") == "/api/vault/grants/00112233445566778899aabbccddeeff")
}

@Test func vaultPermanentApprovalRequiresExplicitBridgeSupport() async throws {
    let decoder = JSONDecoder()
    decoder.keyDecodingStrategy = .convertFromSnakeCase
    let client = HerdrClient(baseURL: URL(string: "http://example.invalid")!, token: "fixture")
    for capability in ["", #","can_allow_permanently":false"#, #","can_allow_permanently":true"#] {
        let json = """
        {"id":"00112233445566778899aabbccddeeff","bot":"Research","name":"TOKEN",
         "label":"Reports","description":"Read reports","needs_value":false\(capability)}
        """
        let request = try decoder.decode(HerdrVault.Request.self, from: Data(json.utf8))
        if capability.hasSuffix("true") {
            #expect(request.accessOptions == [.once, .repeated, .permanent])
        } else {
            #expect(request.accessOptions == [.once, .repeated])
            await #expect(throws: HerdrClient.Failure.http(0, "Permanent access is unavailable for this request.")) {
                try await client.vaultDecide(request, .allowPermanently(nil))
            }
        }
    }
}

@Test func vaultBrowserBoxOptionsAreOptInOnly() throws {
    var options = VaultBrowserBoxOptions()
    #expect(!options.alsoSaveToBrowserBox)
    #expect(options.canSubmitBrowserBoxFields)
    // Even if URL/username are populated, turning the toggle off never produces a Browser Box login.
    options.websiteURL = "https://example.com"
    options.username = "ada@example.com"
    #expect(try options.browserBoxLogin(password: "secret") == nil)

    options.alsoSaveToBrowserBox = true
    let row = try #require(try options.browserBoxLogin(password: "secret"))
    #expect(row == .init(url: "https://example.com", username: "ada@example.com", password: "secret"))

    options.username = "   "
    #expect(!options.canSubmitBrowserBoxFields)
    #expect(throws: BrowserBoxPasswordEntry.ValidationError.emptyUsername) {
        _ = try options.browserBoxLogin(password: "secret")
    }
}

@Test func browserBoxHolderResolutionMatchesWorkspaceState() {
    let mainBot = Bot(name: "Jarvis", backend: .herdr)
    let shopBot = Bot(name: "Shop", backend: .herdr)
    let demoBot = Bot(name: "Demo", backend: .herdr, isDemo: true)
    let bots = [mainBot, shopBot, demoBot]

    let explicit = BrowserBoxHolderTarget.resolve(
        holder: .bot(shopBot.id.uuidString.lowercased()),
        bots: bots,
        isMain: { $0.id == mainBot.id }
    )
    #expect(explicit == BrowserBoxHolderTarget(botID: shopBot.id, botName: "Shop"))

    let nobody = BrowserBoxHolderTarget.resolve(
        holder: .bot(nil),
        bots: bots,
        isMain: { $0.id == mainBot.id }
    )
    #expect(nobody == nil)

    let unloaded = BrowserBoxHolderTarget.resolve(
        holder: nil,
        bots: bots,
        isMain: { $0.id == mainBot.id }
    )
    #expect(unloaded == nil)

    let everyBotMain = BrowserBoxHolderTarget.resolve(
        holder: .everyBot,
        bots: bots,
        isMain: { $0.id == mainBot.id }
    )
    #expect(everyBotMain == BrowserBoxHolderTarget(botID: mainBot.id, botName: "Jarvis"))

    let noMain = BrowserBoxHolderTarget.resolve(
        holder: .everyBot,
        bots: [demoBot],
        isMain: { _ in true }
    )
    #expect(noMain == nil)
}

@MainActor
@Test func vaultBrowserBoxBridgeHandlesOptOutSuccessValidationAndPartialFailure() async {
    let holder = BrowserBoxHolderTarget(botID: UUID(), botName: "Jarvis")

    // 1. Default opt-out never calls Browser Box.
    var vaultCalls = 0
    var browserBoxCalls = 0
    let optOut = await VaultBrowserBoxBridge.commit(
        name: "API_TOKEN",
        value: "tok-123",
        options: VaultBrowserBoxOptions(alsoSaveToBrowserBox: false, websiteURL: "https://example.com", username: "ada"),
        browserBoxHolder: holder,
        saveVault: { _, _ in vaultCalls += 1 },
        saveBrowserBox: { _, _ in browserBoxCalls += 1; return 1 }
    )
    #expect(optOut == .saved)
    #expect(vaultCalls == 1 && browserBoxCalls == 0)

    // 2. Opt-in with invalid URL fails fast before touching Vault or Browser Box.
    vaultCalls = 0; browserBoxCalls = 0
    let invalid = await VaultBrowserBoxBridge.commit(
        name: "SITE_PW",
        value: "pw-123",
        options: VaultBrowserBoxOptions(alsoSaveToBrowserBox: true, websiteURL: "ftp://bad.test", username: "ada"),
        browserBoxHolder: holder,
        saveVault: { _, _ in vaultCalls += 1 },
        saveBrowserBox: { _, _ in browserBoxCalls += 1; return 1 }
    )
    #expect(invalid == .vaultFailed(BrowserBoxPasswordEntry.ValidationError.invalidURL.localizedDescription))
    #expect(vaultCalls == 0 && browserBoxCalls == 0)

    // 3. Opt-in happy path saves both Vault and Browser Box with normalized login.
    var savedVaultPair: (String, String)?
    var savedBoxPair: (UUID, ChromePasswordExport.Row)?
    let bothOK = await VaultBrowserBoxBridge.commit(
        name: "PORTAL_PW",
        value: "pw-456",
        options: VaultBrowserBoxOptions(alsoSaveToBrowserBox: true, websiteURL: "portal.example.com", username: " ada@example.com "),
        browserBoxHolder: holder,
        saveVault: { name, value in savedVaultPair = (name, value) },
        saveBrowserBox: { botID, row in savedBoxPair = (botID, row); return 1 }
    )
    #expect(bothOK == .saved)
    #expect(savedVaultPair?.0 == "PORTAL_PW" && savedVaultPair?.1 == "pw-456")
    #expect(savedBoxPair?.0 == holder.botID)
    #expect(savedBoxPair?.1 == .init(url: "https://portal.example.com", username: "ada@example.com", password: "pw-456"))

    // 4. Vault failure stops before Browser Box save.
    browserBoxCalls = 0
    let vaultErr = await VaultBrowserBoxBridge.commit(
        name: "PORTAL_PW",
        value: "pw-456",
        options: VaultBrowserBoxOptions(alsoSaveToBrowserBox: true, websiteURL: "https://portal.example.com", username: "ada"),
        browserBoxHolder: holder,
        saveVault: { _, _ in throw HerdrClient.Failure.http(500, "Vault unavailable") },
        saveBrowserBox: { _, _ in browserBoxCalls += 1; return 1 }
    )
    #expect(vaultErr == .vaultFailed("Vault unavailable"))
    #expect(browserBoxCalls == 0)

    // 5. Partial failure: Vault succeeds, Browser Box fails -> surfaces partial failure clearly.
    let partial = await VaultBrowserBoxBridge.commit(
        name: "PORTAL_PW",
        value: "pw-456",
        options: VaultBrowserBoxOptions(alsoSaveToBrowserBox: true, websiteURL: "https://portal.example.com", username: "ada"),
        browserBoxHolder: holder,
        saveVault: { _, _ in },
        saveBrowserBox: { _, _ in throw HerdrClient.Failure.http(409, "The browser box is off on this server.") }
    )
    #expect(partial == .browserBoxFailed(vaultSecretName: "PORTAL_PW", reason: "The browser box is off on this server."))
}

@Test func vaultProposalOffersOnlySaveWithoutAccessOrValue() throws {
    let decoder = JSONDecoder()
    decoder.keyDecodingStrategy = .convertFromSnakeCase
    let json = """
    {"id":"00112233445566778899aabbccddeeff","bot":"Research","proposal":true,
     "name":"REPORTS_PIN","label":"Reports","description":"Save only","needs_value":false,
     "can_allow_permanently":false}
    """
    let request = try decoder.decode(HerdrVault.Request.self, from: Data(json.utf8))
    #expect(request.isProposal && !request.needsValue)
    #expect(request.accessOptions.isEmpty)
    let decision = HerdrVault.Decision.acceptProposal.body
    #expect(decision.count == 1)
    #expect(decision["action"] as? String == "accept_proposal")
}

@Test @MainActor func vaultChatSnapshotAndCarryOverMaskValuesWithoutChangingLiveSubmission() throws {
    let (store, bot) = try handoffStore(HandoffBridge())
    let token = "gh" + "p_" + String(repeating: "Ab2d", count: 9)
    let text = "passcode for Revolut - 001234 remember this\nUse \(token)"
    let message = ChatMessage(role: .user, content: text, metadata: [ChoiceReply.quoteKey: "PIN: 009977"])
    bot.messages = [message, ChatMessage(role: .assistant, content: "Check Vault.")]
    let encoded = String(decoding: try Bot.Saved(bot).encodedMessages(), as: UTF8.self)
    #expect(!encoded.contains(token) && !encoded.contains("001234") && !encoded.contains("009977"))
    let carried = try #require(store.herdrCarryLines(of: bot).first?.text)
    #expect(carried.contains("Revolut") && !carried.contains("001234") && !carried.contains(token))
    #expect(message.content == text && message.modelText.contains("009977"))
    #expect(HerdrVault.historyContent("Use REVOLUT_PIN for issue 123456") == "Use REVOLUT_PIN for issue 123456")
}

@Test func vaultRevealPathValidatesNameAndRedactsResponseDescription() throws {
    #expect(try HerdrVault.revealPath(name: "OPENAI_API_KEY") == "/api/vault/secrets/OPENAI_API_KEY/reveal")
    #expect(try HerdrVault.revealPath(name: "My Key 1.2") == "/api/vault/secrets/My%20Key%201.2/reveal")
    for bad in ["", " LEADING", "TRAILING ", "bad/name", "bad!name", String(repeating: "a", count: 81)] {
        #expect(throws: HerdrClient.Failure.invalidURL) {
            try HerdrVault.revealPath(name: bad)
        }
    }
    let secret = "synthetic-revealed-token-999"
    let response = try JSONDecoder().decode(
        HerdrVault.RevealedSecret.self,
        from: Data(#"{"name":"OPENAI_API_KEY","value":"\#(secret)"}"#.utf8)
    )
    #expect(response.name == "OPENAI_API_KEY" && response.value == secret)
    #expect(!String(describing: response).contains(secret))
    #expect(!String(reflecting: response).contains(secret))
}

@Test @MainActor func vaultRevealControllerAutoHidesCopiesAndClearsOnMutation() async throws {
    let entry = HerdrVault.Entry(id: "00112233445566778899aabbccddeeff", name: "API_KEY", revision: 1)
    let controller = VaultRevealController(
        autoHideDelay: .milliseconds(80),
        copyConfirmationDelay: .milliseconds(60)
    )

    // Toggle reveal fetches and exposes value, then auto-hides.
    try await controller.toggleReveal(entry: entry) { "synthetic-secret-1" }
    #expect(controller.revealedValue(for: entry.id) == "synthetic-secret-1")

    // Copy reuses revealed value without re-fetching and shows brief Copied confirmation.
    var pasteboard: String?
    var fetchCount = 0
    try await controller.copy(
        entry: entry,
        fetch: { fetchCount += 1; return "unexpected" },
        writePasteboard: { pasteboard = $0 }
    )
    #expect(pasteboard == "synthetic-secret-1")
    #expect(fetchCount == 0)
    #expect(controller.copiedIDs.contains(entry.id))

    try await waitUntil {
        controller.revealedValue(for: entry.id) == nil && !controller.copiedIDs.contains(entry.id)
    }
    #expect(controller.revealedValue(for: entry.id) == nil)
    #expect(!controller.copiedIDs.contains(entry.id))

    // Reconcile clears revealed value if revision changes (rename/replace) or entry disappears (delete).
    let longController = VaultRevealController(autoHideDelay: .seconds(30))
    try await longController.toggleReveal(entry: entry) { "synthetic-secret-2" }
    #expect(longController.revealedValue(for: entry.id) == "synthetic-secret-2")
    longController.reconcile(entries: [HerdrVault.Entry(id: entry.id, name: "API_KEY_RENAMED", revision: 2)])
    #expect(longController.revealedValue(for: entry.id) == nil)

    // clearAll clears immediately (disappear / server switch / mutation).
    try await longController.toggleReveal(entry: entry) { "synthetic-secret-3" }
    #expect(longController.revealedValue(for: entry.id) == "synthetic-secret-3")
    longController.clearAll()
    #expect(longController.revealedValues.isEmpty)
}
