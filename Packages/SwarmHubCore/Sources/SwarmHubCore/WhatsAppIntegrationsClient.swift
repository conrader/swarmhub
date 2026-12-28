import Foundation

/// WhatsApp numbers: adding, linking and the contacts of a bot's own number.
/// Implemented by `SwarmHubIntegrationsClient` for iOS and macOS.
public protocol WhatsAppIntegrationsBackend: Sendable {
    func createWhatsAppAccount(_ request: WhatsAppAccountCreateRequest) async throws -> WhatsAppAccount
    func updateWhatsAppAccount(id: String, _ change: WhatsAppAccountUpdate) async throws -> WhatsAppAccount
    func whatsAppPairingStatus(id: String) async throws -> WhatsAppPairingStatus
    func requestWhatsAppPairingCode(id: String, phoneNumber: String) async throws -> WhatsAppLinkStarted
    /// Links an account again, or starts a stopped linking over. Without a number by QR.
    func relinkWhatsAppAccount(id: String, phoneNumber: String?) async throws -> WhatsAppLinkStarted
    /// Drops an account that was never linked. A linked one stays.
    func cancelWhatsAppPairing(id: String) async throws
    func whatsAppContacts(accountID: String) async throws -> [WhatsAppContact]
    func addWhatsAppContact(accountID: String, _ contact: WhatsAppContactChange) async throws -> WhatsAppContact
    func updateWhatsAppContact(accountID: String, contactID: String, _ change: WhatsAppContactChange) async throws -> WhatsAppContact
    func removeWhatsAppContact(accountID: String, contactID: String) async throws
}

extension SwarmHubIntegrationsClient: WhatsAppIntegrationsBackend {
    private static var whatsAppAccountsPath: String { "/api/integrations/whatsapp/accounts" }

    private func whatsAppPath(_ accountID: String, _ suffix: String = "") throws -> String {
        let id = try Self.validatedAccountID(accountID)
        return "\(Self.whatsAppAccountsPath)/\(id)\(suffix)"
    }

    private func whatsAppReply<Reply: Decodable>(
        _ method: SwarmHubHTTPMethod, _ path: String, body: Data? = nil, timeout: TimeInterval = 15
    ) async throws -> Reply {
        let response = try await transport.execute(
            SwarmHubEndpoint(method: method, path: path, body: body, timeout: timeout)
        )
        return try JSONDecoder().decode(Reply.self, from: response.data)
    }

    public func createWhatsAppAccount(_ request: WhatsAppAccountCreateRequest) async throws -> WhatsAppAccount {
        try await whatsAppReply(.post, Self.whatsAppAccountsPath, body: JSONEncoder().encode(request))
    }

    public func updateWhatsAppAccount(id: String, _ change: WhatsAppAccountUpdate) async throws -> WhatsAppAccount {
        try await whatsAppReply(.patch, whatsAppPath(id), body: JSONEncoder().encode(change))
    }

    public func whatsAppPairingStatus(id: String) async throws -> WhatsAppPairingStatus {
        try await whatsAppReply(.get, whatsAppPath(id, "/qr"), timeout: 10)
    }

    public func requestWhatsAppPairingCode(id: String, phoneNumber: String) async throws -> WhatsAppLinkStarted {
        let body = try JSONEncoder().encode(WhatsAppLinkRequest(phoneNumber: phoneNumber))
        return try await whatsAppReply(.post, whatsAppPath(id, "/pairing-code"), body: body)
    }

    public func relinkWhatsAppAccount(id: String, phoneNumber: String?) async throws -> WhatsAppLinkStarted {
        let body = try JSONEncoder().encode(WhatsAppLinkRequest(phoneNumber: phoneNumber))
        return try await whatsAppReply(.post, whatsAppPath(id, "/relink"), body: body)
    }

    public func cancelWhatsAppPairing(id: String) async throws {
        _ = try await transport.execute(
            SwarmHubEndpoint(method: .delete, path: whatsAppPath(id, "?only_unlinked=1"), timeout: 15)
        )
    }

    public func whatsAppContacts(accountID: String) async throws -> [WhatsAppContact] {
        let listing: WhatsAppContactListing = try await whatsAppReply(.get, whatsAppPath(accountID, "/contacts"))
        return listing.contacts
    }

    public func addWhatsAppContact(accountID: String, _ contact: WhatsAppContactChange) async throws -> WhatsAppContact {
        try await whatsAppReply(.post, whatsAppPath(accountID, "/contacts"), body: JSONEncoder().encode(contact))
    }

    public func updateWhatsAppContact(
        accountID: String, contactID: String, _ change: WhatsAppContactChange
    ) async throws -> WhatsAppContact {
        let contact = try Self.validatedAccountID(contactID)
        return try await whatsAppReply(
            .patch, whatsAppPath(accountID, "/contacts/\(contact)"), body: JSONEncoder().encode(change)
        )
    }

    public func removeWhatsAppContact(accountID: String, contactID: String) async throws {
        let contact = try Self.validatedAccountID(contactID)
        _ = try await transport.execute(
            SwarmHubEndpoint(method: .delete, path: whatsAppPath(accountID, "/contacts/\(contact)"), timeout: 15)
        )
    }
}
