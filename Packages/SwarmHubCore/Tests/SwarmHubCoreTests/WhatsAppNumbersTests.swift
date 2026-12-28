import Foundation
import Testing
@testable import SwarmHubCore

// Numbers, names and codes below are made up.

private final class WhatsAppTransport: SwarmHubHTTPTransport, @unchecked Sendable {
    struct Call { let method: String; let path: String; let body: [String: Any] }
    private let lock = NSLock()
    private var recorded: [Call] = []
    private let reply: @Sendable (SwarmHubEndpoint) throws -> String

    init(_ reply: @escaping @Sendable (SwarmHubEndpoint) throws -> String) { self.reply = reply }
    var calls: [Call] { lock.withLock { recorded } }

    func execute(_ endpoint: SwarmHubEndpoint) async throws -> SwarmHubHTTPResponse {
        let body = endpoint.body.flatMap { try? JSONSerialization.jsonObject(with: $0) as? [String: Any] } ?? [:]
        lock.withLock { recorded.append(Call(method: endpoint.method.rawValue, path: endpoint.path, body: body)) }
        return SwarmHubHTTPResponse(data: Data(try reply(endpoint).utf8), statusCode: 200)
    }
}

/// As `AccountSummary` in `whatsapp_integration.rs` writes it.
private let botAccount = """
{"id":"w1","label":"Front desk","phone_number":"+48111222333","jid":"48111222333@s.whatsapp.net","status":"relink_required",
"enabled":true,"ingest_groups":true,"self_chat_drafts":false,"last_connected_ms":5,"last_error":"Link it again to go on.",
"cleanup_failed":false,"created_ms":1,"updated_ms":2,"chat_count":3,"message_count":40,"qr":null,"qr_expires_ms":null,
"pairing_code":"ABCD1234","pairing_code_expires_ms":900,"purpose":"bot","owner_bot_id":"b-1","owner_bot_name":"Reception",
"contact_policy":"approved_only","inbound_wake_enabled":false,"rate_limit_account_10m":60,"rate_limit_chat_10m":null,
"active_hours":{"start":"08:00","end":"18:00","days":[1,2,3],"timezone":"Europe/Warsaw"},"needs_relink":true,
"contact_requests":2,"grants":[{"bot_name":"Reception","access":"read_send","allow_groups":false,"updated_ms":2}],"pending_drafts":[]}
"""
/// A server without bot-owned numbers.
private let olderAccount = #"{"id":"w2","label":"Office","phone_number":null,"jid":"1","status":"connected","enabled":true,"grants":[]}"#

private func listing(_ accounts: String...) -> String {
    #"{"bridge_ready":true,"bridge_hint":null,"bridge_dir":"/x","bots":["Reception","Helper"],"accounts":["#
        + accounts.joined(separator: ",") + "]}"
}

private func contact(_ id: String, _ status: String, phone: String? = "48555666777") -> String {
    let number = phone.map { "\"\($0)\"" } ?? "null"
    return """
    {"id":"\(id)","account_id":"w1","phone":\(number),"lid":"99","label":"Sample","may_wake":true,"may_send":false,
    "active_hours":null,"status":"\(status)","created_ms":1,"updated_ms":2}
    """
}

private func pairing(_ status: String, qr: String? = nil, code: String? = nil, error: String? = nil) throws -> WhatsAppPairingStatus {
    var answer: [String: Any] = ["account_id": "w1", "status": status]
    answer["qr"] = qr
    answer["pairing_code"] = code
    answer["last_error"] = error
    return try JSONDecoder().decode(WhatsAppPairingStatus.self, from: JSONSerialization.data(withJSONObject: answer))
}

private func json(_ value: some Encodable) throws -> [String: Any] {
    let object = try JSONSerialization.jsonObject(with: JSONEncoder().encode(value))
    return try #require(object as? [String: Any])
}

struct WhatsAppNumberWireTests {
    @Test func readsABotOwnedAccount() throws {
        let account = try JSONDecoder().decode(WhatsAppAccount.self, from: Data(botAccount.utf8))
        #expect(account.isBotOwned)
        #expect(account.ownerBotID == "b-1")
        #expect(account.ownerBotName == "Reception")
        #expect(account.contactPolicy == .approvedOnly)
        #expect(!account.inboundWakeEnabled)
        #expect(account.rateLimitAccount10m == 60)
        #expect(account.rateLimitChat10m == nil)
        #expect(account.activeHours == WhatsAppActiveHours(start: "08:00", end: "18:00", days: [1, 2, 3], timezone: "Europe/Warsaw"))
        #expect(account.needsRelink)
        #expect(account.contactRequests == 2)
        #expect(account.pairingCode == "ABCD1234")
        #expect(!account.isUnlinked)
    }

    @Test func readsAnAccountOfAnOlderServerAsPersonal() throws {
        let account = try JSONDecoder().decode(WhatsAppAccount.self, from: Data(olderAccount.utf8))
        #expect(account.purpose == .personal)
        #expect(account.ownerBotName == nil)
        #expect(account.contactPolicy == .anyone)
        #expect(account.inboundWakeEnabled)
        #expect(!account.needsRelink)
        #expect(account.contactRequests == 0)
    }

    @Test func anUnknownPolicyOrStatusNeverReadsAsTheOpenOne() throws {
        let account = try JSONDecoder().decode(
            WhatsAppAccount.self, from: Data(#"{"id":"w3","purpose":"bot","contact_policy":"office_hours"}"#.utf8))
        #expect(account.contactPolicy == .approvedOnly)
        let person = try JSONDecoder().decode(WhatsAppContact.self, from: Data(contact("c1", "muted").utf8))
        #expect(person.status == .request)
    }

    /// The server refuses unknown fields: nothing that was not set may be sent.
    @Test func createRequestsCarryOnlyWhatWasSet() throws {
        let bot = try json(WhatsAppAccountCreateRequest.bot(owner: "Reception", contactPolicy: .approvedOnly, inboundWakeEnabled: true))
        #expect(Set(bot.keys) == ["label", "ingest_groups", "self_chat_drafts", "purpose", "owner_bot_id", "contact_policy", "inbound_wake_enabled"])
        #expect(bot["purpose"] as? String == "bot")
        #expect(bot["owner_bot_id"] as? String == "Reception")
        #expect(bot["contact_policy"] as? String == "approved_only")

        let personal = try json(WhatsAppAccountCreateRequest.personal(label: "Office"))
        #expect(Set(personal.keys) == ["label", "ingest_groups", "self_chat_drafts"])

        let full = try json(WhatsAppAccountCreateRequest(
            pairingPhone: "+48111222333", purpose: .shared, rateLimitAccount10m: 50, rateLimitChat10m: 5,
            activeHours: WhatsAppActiveHours(start: "08:00", end: "18:00")))
        #expect(Set(full.keys) == ["pairing_phone", "purpose", "rate_limit_account_10m", "rate_limit_chat_10m", "active_hours"])
        let hours = try #require(full["active_hours"] as? [String: Any])
        #expect(Set(hours.keys) == ["start", "end"])
    }

    @Test func updatesTellBackToDefaultFromUnchanged() throws {
        #expect(try json(WhatsAppAccountUpdate()).isEmpty)
        let change = try json(WhatsAppAccountUpdate(
            contactPolicy: .anyone, rateLimitAccount10m: .set(80), rateLimitChat10m: .useDefault, activeHours: .useDefault))
        #expect(Set(change.keys) == ["contact_policy", "rate_limit_account_10m", "rate_limit_chat_10m", "active_hours"])
        #expect(change["contact_policy"] as? String == "anyone")
        #expect(change["rate_limit_account_10m"] as? Int == 80)
        #expect(change["rate_limit_chat_10m"] is NSNull)
        #expect(change["active_hours"] is NSNull)
    }

    @Test func readsContactsAndWritesChanges() throws {
        let person = try JSONDecoder().decode(WhatsAppContact.self, from: Data(contact("c1", "request").utf8))
        #expect(person.status == .request)
        #expect(person.displayPhone == "+48555666777")
        #expect(person.mayWake)
        #expect(!person.maySend)
        let hidden = try JSONDecoder().decode(WhatsAppContact.self, from: Data(contact("c2", "approved", phone: nil).utf8))
        #expect(hidden.displayPhone == nil)

        let change = try json(WhatsAppContactChange(mayWake: false, status: .blocked))
        #expect(Set(change.keys) == ["may_wake", "status"])
        #expect(change["status"] as? String == "blocked")
    }

    @Test(arguments: [
        ("+48 123-456 (789)", "48123456789"), ("48123456789", "48123456789"), (" +1 555.010.0199 ", "15550100199"),
        ("0048123456789", nil), ("123 456", nil), ("+48 12a 456 789", nil), ("1234567890123456", nil), ("", nil),
    ] as [(String, String?)])
    func phoneNumbersAreReadAsTheServerReadsThem(_ raw: String, _ digits: String?) {
        #expect(WhatsAppPhoneNumber.digits(raw) == digits)
    }

    @Test func aBotHasOneNumber() throws {
        let accounts = try JSONDecoder().decode(WhatsAppAccountListing.self, from: Data(listing(botAccount, olderAccount).utf8)).accounts
        #expect(WhatsAppNumberOwnership.botsWithNumber(in: accounts) == ["Reception"])
        #expect(WhatsAppNumberOwnership.availableBots(["reception", "Helper"], accounts: accounts) == ["Helper"])
        #expect(WhatsAppNumberOwnership.availableBots(["Reception", "Helper"], accounts: accounts, keeping: "w1") == ["Reception", "Helper"])
    }
}

@MainActor struct WhatsAppNumberFlowTests {
    @Test func theClientCallsTheServersRoutes() async throws {
        let transport = WhatsAppTransport { endpoint in
            if endpoint.path.hasSuffix("/contacts") && endpoint.method == .get { return #"{"contacts":[\#(contact("c1", "request"))]}"# }
            if endpoint.path.contains("/contacts") { return contact("c1", "approved") }
            if endpoint.path.hasSuffix("/pairing-code") { return #"{"account_id":"w1","status":"pairing","pairing_phone":"48111222333"}"# }
            if endpoint.path.hasSuffix("/relink") { return #"{"account_id":"w1","status":"pairing"}"# }
            return botAccount
        }
        let client = SwarmHubIntegrationsClient(transport: transport)
        _ = try await client.createWhatsAppAccount(.bot(owner: "b-1", contactPolicy: .anyone, inboundWakeEnabled: true))
        _ = try await client.updateWhatsAppAccount(id: "w1", WhatsAppAccountUpdate(inboundWakeEnabled: false))
        #expect(try await client.requestWhatsAppPairingCode(id: "w1", phoneNumber: "+48111222333").pairingPhone == "48111222333")
        #expect(try await client.relinkWhatsAppAccount(id: "w1", phoneNumber: nil).pairingPhone == nil)
        #expect(try await client.whatsAppContacts(accountID: "w1").map(\.id) == ["c1"])
        _ = try await client.addWhatsAppContact(accountID: "w1", WhatsAppContactChange(phone: "+48555666777"))
        _ = try await client.updateWhatsAppContact(accountID: "w1", contactID: "c1", WhatsAppContactChange(status: .approved))
        try await client.removeWhatsAppContact(accountID: "w1", contactID: "c1")
        try await client.cancelWhatsAppPairing(id: "w1")

        let base = "/api/integrations/whatsapp/accounts"
        #expect(transport.calls.map { "\($0.method) \($0.path)" } == [
            "POST \(base)", "PATCH \(base)/w1", "POST \(base)/w1/pairing-code", "POST \(base)/w1/relink",
            "GET \(base)/w1/contacts", "POST \(base)/w1/contacts", "PATCH \(base)/w1/contacts/c1",
            "DELETE \(base)/w1/contacts/c1", "DELETE \(base)/w1?only_unlinked=1",
        ])
        #expect(transport.calls[2].body["phone_number"] as? String == "+48111222333")
        #expect(transport.calls[3].body.isEmpty)
        await #expect(throws: IntegrationsAPIError.invalidAccountID) {
            try await client.removeWhatsAppContact(accountID: "w1", contactID: "../w2")
        }
    }

    @Test func linkingByCodeShowsTheCodeUntilItExpires() async throws {
        let transport = WhatsAppTransport { _ in #"{"account_id":"w1","status":"pairing","pairing_phone":"48111222333"}"# }
        let model = WhatsAppLinkModel(backend: SwarmHubIntegrationsClient(transport: transport), accountID: "w1")
        #expect(!model.canRequestCode)
        model.phoneNumber = "+48 111 222 333"
        await model.requestCode()
        #expect(model.code == .requested)
        model.apply(try pairing("pairing", code: "ABCD1234"))
        #expect(model.code == .ready("ABCD-1234"))
        model.apply(try pairing("pairing"))
        #expect(model.code == .expired)
        model.apply(try pairing("connected"))
        #expect(model.isLinked)
        #expect(!model.isStopped)
    }

    @Test func aRefusedCodeIsReportedWithoutTheBridgesOwnWords() async throws {
        let transport = WhatsAppTransport { _ in #"{"account_id":"w1","status":"pairing","pairing_phone":"48111222333"}"# }
        let model = WhatsAppLinkModel(backend: SwarmHubIntegrationsClient(transport: transport), accountID: "w1", phoneNumber: "+48111222333")
        await model.requestCode()
        model.apply(try pairing("pairing", error: "socket 0xdead"))
        // It may be the error of an earlier try.
        #expect(model.code == .requested)
        for _ in 0..<3 { model.apply(try pairing("pairing", error: "socket 0xdead")) }
        #expect(model.code == .none)
        #expect(model.problem?.isEmpty == false)
        #expect(model.problem?.contains("0xdead") == false)
    }

    @Test func aStoppedLinkingStartsOverByQR() async throws {
        let transport = WhatsAppTransport { _ in #"{"account_id":"w1","status":"pairing"}"# }
        let model = WhatsAppLinkModel(backend: SwarmHubIntegrationsClient(transport: transport), accountID: "w1")
        model.apply(try pairing("relink_required"))
        #expect(model.isStopped)
        await model.startOver()
        #expect(!model.isStopped)
        model.apply(try pairing("pairing", qr: "sample"))
        #expect(model.qr == "sample")
        #expect(transport.calls.first?.path.hasSuffix("/relink") == true)
    }

    @Test func contactsShowWhatTheServerConfirmed() async throws {
        let transport = WhatsAppTransport { endpoint in
            if endpoint.method == .patch { throw SwarmHubTransportError.httpStatus(409, "Another contact has this number.") }
            return #"{"contacts":[\#(contact("c1", "request")),\#(contact("c2", "approved"))]}"#
        }
        let model = WhatsAppContactsModel(backend: SwarmHubIntegrationsClient(transport: transport), accountID: "w1")
        await model.load()
        let waiting = try #require(model.contacts(.request).first)
        let approved = await model.setStatus(waiting, .approved)
        #expect(!approved)
        #expect(model.contacts(.request).map(\.id) == ["c1"])
        #expect(model.problem == "Another contact has this number.")
        let added = await model.add(phone: "12", label: "")
        #expect(!added)
    }

    @Test func theAccountListCarriesTheOwnerAndAsksToLinkAgain() async throws {
        let transport = WhatsAppTransport { endpoint in
            if endpoint.method == .patch { return botAccount }
            return endpoint.path.contains("/whatsapp/") ? listing(botAccount, olderAccount) : #"{"bots":[],"accounts":[]}"#
        }
        let model = IntegrationsViewModel(backend: SwarmHubIntegrationsClient(transport: transport))
        await model.loadAll()
        let owned = try #require(model.account(provider: .whatsapp, id: "w1"))
        #expect(owned.whatsApp?.ownerBotName == "Reception")
        #expect(owned.state == .needsReconnect("Link it again to go on."))
        #expect(owned.macOnlyReconnectReasonKey == nil)
        #expect(model.account(provider: .whatsapp, id: "w2")?.isConnected == true)
        let saved = await model.updateWhatsApp(owned, WhatsAppAccountUpdate(contactPolicy: .anyone))
        #expect(saved)
        let change = try #require(transport.calls.first { $0.method == "PATCH" })
        #expect(change.path == "/api/integrations/whatsapp/accounts/w1")
        #expect(change.body["contact_policy"] as? String == "anyone")
    }

    @Test func aServerWithoutTheRouteAsksForAnUpdate() {
        let update = IntegrationsAPIError.olderServer.errorDescription
        #expect(IntegrationsViewModel.whatsAppError(SwarmHubTransportError.httpStatus(404, nil)) == update)
        #expect(IntegrationsViewModel.whatsAppError(SwarmHubTransportError.httpStatus(422, "unknown field `purpose`")) == update)
        #expect(IntegrationsViewModel.whatsAppError(SwarmHubTransportError.httpStatus(404, "WhatsApp account not found.")) == "WhatsApp account not found.")
    }
}

struct WhatsAppTextTests {
    @Test func everyTextIsInTheTable() throws {
        let packages = URL(fileURLWithPath: #filePath)
            .deletingLastPathComponent().deletingLastPathComponent().deletingLastPathComponent().deletingLastPathComponent()
        let english = try #require(SwarmHubL10n.bundle(forLocale: "en"))
        var keys = Set(WhatsAppContactPolicy.allCases.flatMap { [$0.titleKey, $0.detailKey] })
        keys.formUnion(WhatsAppLinkModel.Method.allCases.map(\.titleKey))
        for file in ["SwarmHubUI/Sources/SwarmHubUI/SharedWhatsAppViews.swift",
                     "SwarmHubUI/Sources/SwarmHubUI/SharedIntegrationsViews.swift",
                     "SwarmHubCore/Sources/SwarmHubCore/WhatsAppNumberModels.swift"] {
            let source = try String(contentsOf: packages.appendingPathComponent(file), encoding: .utf8)
            for match in source.matches(of: /(?:\.tr(?:String)?|\bnote|\bgroup|\bwhatsAppCard)\("([^"\\]+)"/) { keys.insert(String(match.1)) }
            for match in source.matches(of: /empty: "([^"\\]+)"/) { keys.insert(String(match.1)) }
        }
        keys.formUnion(["Link this number", "Link again"])
        #expect(keys.count > 50)
        for key in keys {
            #expect(english.localizedString(forKey: key, value: "\u{1}", table: nil) != "\u{1}", "Missing text: \(key)")
        }
    }
}
