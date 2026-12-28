import Foundation
import SwarmHubCore
#if canImport(FoundationNetworking)
import FoundationNetworking
#endif

enum HerdrVault {
    // The Mac snapshots outgoing rows before sending them. Filter that copy
    // and any handoff made from it, leaving the live submission intact.
    private static let chatCode = try! NSRegularExpression(
        pattern: #"(?i)\b((?:pin|pass[ ]?code|password)\b(?:[ \t]+(?:for|to|do)[ \t]+[\w.-]+)?[ \t]*(?:is\b|[:=–—-])?[ \t]*["'\x60]?)[0-9]{4,}(?=["'\x60]?[.,;!?)]?(?:\s|$))"#
    )
    private static let chatCredential = try! NSRegularExpression(
        pattern: #"(?i)\b((?:passcode|password|api[ _-]?key)\b(?:[ \t]+(?:for|to)[ \t]+[\w.-]+)?[ \t]*(?:is\b|[:=–—-])[ \t]*)(?:"[^"\r\n]+"|'[^'\r\n]+'|\x60[^\x60\r\n]+\x60|(?-i:(?=\S*[0-9])|(?=\S*[a-z])(?=\S*[A-Z]))\S{6,})"#
    )
    private static let extraTokens = try! NSRegularExpression(
        pattern: #"\b(?:glpat-[a-zA-Z0-9_-]{20,}|npm_[a-zA-Z0-9]{36,}|sbp_[a-zA-Z0-9]{20,}|rk_(?:live|test)_[a-zA-Z0-9]{16,})"#
    )
    private static let tokenPrefix = try! NSRegularExpression(
        pattern: #"(?i)\b(?:gh[pousr]_|github_pat_|glpat-|sk[-_]|rk_|AIza|npm_|sbp_|xox[bpar]-|xapp-|AKIA|eyJ)|-----BEGIN "#
    )

    static func historyContent(_ text: String) -> String {
        guard text.utf8.count >= 7 else { return text }
        var masked = text
        for expression in [chatCredential, chatCode] {
            masked = expression.stringByReplacingMatches(
                in: masked, range: NSRange(masked.startIndex..., in: masked), withTemplate: "$1[secret hidden]"
            )
        }
        let range = NSRange(masked.startIndex..., in: masked)
        guard tokenPrefix.firstMatch(in: masked, range: range) != nil else { return masked }
        masked = extraTokens.stringByReplacingMatches(in: masked, range: range, withTemplate: "[secret hidden]")
        return SecretFilter.redacted(masked, replacement: "[secret hidden]")
    }

    struct Entry: Decodable, Equatable, Identifiable, Sendable {
        let id: String
        let name: String
        let revision: Int64
        var kind: String? = nil
        var brand: String? = nil
        var last4: String? = nil
        var expMonth: Int? = nil
        var expYear: Int? = nil

        var isCard: Bool { VaultEntryKind(wire: kind) == .card }
        var card: VaultCardSummary? {
            isCard ? VaultCardSummary(brand: brand, last4: last4, expMonth: expMonth, expYear: expYear) : nil
        }
    }

    struct RevealedSecret: Decodable, Equatable, Sendable, CustomStringConvertible, CustomDebugStringConvertible {
        let name: String
        let value: String

        var description: String {
            "HerdrVault.RevealedSecret(name: \(name), value: <redacted>)"
        }

        var debugDescription: String { description }
    }

    struct Listing: Decodable, Sendable {
        let configured: Bool
        let entries: [Entry]
        let grants: [Grant]?
    }

    struct Grant: Decodable, Identifiable, Sendable {
        let id: String
        let bot: String
        let name: String
        var botId: String? = nil
        var kind: String? = nil

        /// Only lets the bot ask to use a payment card.
        var isForCard: Bool { VaultEntryKind(wire: kind) == .card }
    }

    struct BulkRevokeResult: Equatable, Sendable {
        let revoked: Int
        let failed: [String]
        let firstError: String?

        var summaryMessage: String? {
            guard !failed.isEmpty else { return nil }
            let total = revoked + failed.count
            let sample = failed.prefix(3).joined(separator: ", ")
            let suffix = failed.count > 3 ? " and \(failed.count - 3) more" : ""
            let detail = firstError.map { " (\($0))" } ?? ""
            return "Revoked \(revoked) of \(total) grants. Failed for \(sample)\(suffix)\(detail)."
        }
    }

    enum Access: String, Sendable {
        case once = "One command within 5 minutes"
        case repeated = "Allow up to 10 commands in 30 minutes"
        case permanent = "Allow permanently for this bot"
    }

    /// One purchase to approve. The amount is what the bot reported; the server read the sites.
    struct Purchase: Decodable, Sendable {
        let merchant: String
        let amount: String
        let currency: String
        let description: String
        let brand: String
        let last4: String
        let pageOrigin: String
        let frameOrigins: [String]
    }

    struct Request: Decodable, Identifiable, Sendable {
        let id: String
        let bot: String
        let name: String
        let label: String
        let description: String
        let needsValue: Bool
        var canAllowPermanently: Bool?
        var proposal: Bool?
        var purchase: Purchase?
        var isProposal: Bool { proposal == true }

        var accessOptions: [Access] {
            if isProposal || purchase != nil { return [] }
            return canAllowPermanently == true ? [.once, .repeated, .permanent] : [.once, .repeated]
        }
    }

    enum Decision: Sendable {
        case acceptProposal
        case save(String?)
        case allowRepeated(String?)
        case allowPermanently(String?)
        case approvePurchase
        case cancel

        var body: [String: Any] {
            switch self {
            case .acceptProposal: ["action": "accept_proposal"]
            case .save(let value?): ["action": "save", "value": value]
            case .save(nil): ["action": "save"]
            case .allowRepeated(let value?): ["action": "allow_repeated", "value": value]
            case .allowRepeated(nil): ["action": "allow_repeated"]
            case .allowPermanently(let value?): ["action": "allow_permanently", "value": value]
            case .allowPermanently(nil): ["action": "allow_permanently"]
            case .approvePurchase: ["action": "approve_purchase"]
            case .cancel: ["action": "cancel"]
            }
        }
    }

    static func path(_ id: String, under route: String) throws -> String {
        guard id.utf8.count == 32, id.utf8.allSatisfy({ (48...57).contains($0) || (97...102).contains($0) }) else {
            throw HerdrClient.Failure.invalidURL
        }
        return route + "/" + id
    }

    static func revealPath(name: String) throws -> String {
        let trimmed = name.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty,
              trimmed == name,
              name.utf8.count <= 80,
              name.utf8.allSatisfy({ byte in
                  (48...57).contains(byte)
                      || (65...90).contains(byte)
                      || (97...122).contains(byte)
                      || byte == 32
                      || byte == 46
                      || byte == 95
                      || byte == 45
              }),
              let encoded = name.addingPercentEncoding(
                  withAllowedCharacters: .urlPathAllowed.subtracting(CharacterSet(charactersIn: "/"))
              )
        else {
            throw HerdrClient.Failure.invalidURL
        }
        return "/api/vault/secrets/\(encoded)/reveal"
    }
}

extension HerdrClient {
    func vaultListing() async throws -> HerdrVault.Listing {
        try await get("/api/vault", timeout: 8)
    }

    func recoverVaultSession(core: String, bot: UUID, target: AgentRef) async throws {
        try await vaultWrite("/api/vault/recover-session", ["core": core, "bot": bot.uuidString.lowercased(),
            "target": ["address": target.address, "created_ms": target.createdMs] as [String: Any]])
        await readCache?.invalidate()
    }

    func vaultRequests() async throws -> [HerdrVault.Request] {
        try await get("/api/vault/requests", timeout: 5)
    }

    func vaultDecide(_ pending: HerdrVault.Request, _ decision: HerdrVault.Decision) async throws {
        if case .allowPermanently = decision, !pending.accessOptions.contains(.permanent) {
            throw Failure.http(0, "Permanent access is unavailable for this request.")
        }
        let path = try HerdrVault.path(pending.id, under: "/api/vault/requests")
        try await vaultWrite(path, decision.body)
    }

    func vaultRevoke(_ grant: HerdrVault.Grant) async throws {
        let path = try HerdrVault.path(grant.id, under: "/api/vault/grants")
        try await vaultWrite(path + "/revoke", [:])
    }

    func vaultRevokeBulk(_ grants: [HerdrVault.Grant]) async throws -> HerdrVault.BulkRevokeResult {
        guard !grants.isEmpty else {
            return HerdrVault.BulkRevokeResult(revoked: 0, failed: [], firstError: nil)
        }
        let maxConcurrency = 6
        var revokedCount = 0
        var failures: [(index: Int, label: String, error: Error)] = []
        await withTaskGroup(of: (Int, String, Error?).self) { group in
            var nextIndex = 0
            let initial = min(maxConcurrency, grants.count)
            while nextIndex < initial {
                let index = nextIndex
                let grant = grants[index]
                nextIndex += 1
                group.addTask {
                    do {
                        try await self.vaultRevoke(grant)
                        return (index, "\(grant.bot) (\(grant.name))", nil)
                    } catch {
                        return (index, "\(grant.bot) (\(grant.name))", error)
                    }
                }
            }
            for await (index, label, error) in group {
                if let error {
                    failures.append((index: index, label: label, error: error))
                } else {
                    revokedCount += 1
                }
                if nextIndex < grants.count {
                    let currentIndex = nextIndex
                    let grant = grants[currentIndex]
                    nextIndex += 1
                    group.addTask {
                        do {
                            try await self.vaultRevoke(grant)
                            return (currentIndex, "\(grant.bot) (\(grant.name))", nil)
                        } catch {
                            return (currentIndex, "\(grant.bot) (\(grant.name))", error)
                        }
                    }
                }
            }
        }
        failures.sort { $0.index < $1.index }
        if revokedCount == 0, let first = failures.first {
            throw first.error
        }
        return HerdrVault.BulkRevokeResult(
            revoked: revokedCount,
            failed: failures.map(\.label),
            firstError: failures.first?.error.localizedDescription
        )
    }

    func vaultAdd(name: String, value: String) async throws {
        try await vaultWrite("/api/vault", ["name": name, "value": value])
    }

    func vaultAddCard(name: String, card: VaultCardInput) async throws {
        try await vaultWrite("/api/vault/cards", ["name": name, "card": Self.vaultCardBody(card)])
    }

    /// Saves another card under the same entry, which turns off every bot's permission to ask for it.
    func vaultReplaceCard(_ entry: HerdrVault.Entry, card: VaultCardInput) async throws {
        let path = try HerdrVault.path(entry.id, under: "/api/vault/cards")
        try await vaultWrite(path + "/replace", ["revision": entry.revision, "card": Self.vaultCardBody(card)])
    }

    /// Whether a bot may ask the person to use this card. It never lets the bot read the card.
    func vaultSetCardGrant(_ entry: HerdrVault.Entry, bot: UUID, allowed: Bool) async throws {
        let path = try HerdrVault.path(entry.id, under: "/api/vault/cards")
        try await vaultWrite(path + "/grant", [
            "revision": entry.revision, "bot": bot.uuidString.lowercased(), "allowed": allowed,
        ])
    }

    private static func vaultCardBody(_ card: VaultCardInput) -> [String: Any] {
        var body: [String: Any] = [
            "number": card.number, "exp_month": card.expMonth, "exp_year": card.expYear, "name": card.name,
        ]
        if let cvc = card.cvc { body["cvc"] = cvc }
        return body
    }

    func vaultRename(_ entry: HerdrVault.Entry, name: String) async throws {
        let path = try HerdrVault.path(entry.id, under: "/api/vault")
        try await vaultWrite(path + "/rename", ["name": name, "revision": entry.revision])
    }

    func vaultRemove(_ entry: HerdrVault.Entry) async throws {
        let path = try HerdrVault.path(entry.id, under: "/api/vault")
        try await vaultWrite(path + "/remove", ["revision": entry.revision])
    }

    func revealVaultSecret(name: String) async throws -> HerdrVault.RevealedSecret {
        let path = try HerdrVault.revealPath(name: name)
        let data = try await vaultPost(path, [:])
        return try JSONDecoder().decode(HerdrVault.RevealedSecret.self, from: data)
    }

    var supportsVaultTransport: Bool {
        baseURL.scheme == "https" || ["127.0.0.1", "localhost"].contains(baseURL.host?.lowercased() ?? "")
    }

    /// Read only the roster fields needed for recovery. Never reuse a model reading or an in-flight poll.
    func vaultSessionRoster() async throws -> VaultSessionRoster {
        var request = try self.request("/api/workspace", method: "GET", body: nil, timeout: 12)
        request.cachePolicy = .reloadIgnoringLocalCacheData
        return try await send(request)
    }

    private func vaultWrite(_ path: String, _ body: [String: Any]) async throws {
        _ = try await vaultPost(path, body)
    }

    private func vaultPost(_ path: String, _ body: [String: Any]) async throws -> Data {
        guard supportsVaultTransport else {
            throw Failure.http(0, "Open this workspace over HTTPS or a local SSH tunnel to use the Vault.")
        }
        var request = try self.request(path, method: "POST", body: JSONSerialization.data(withJSONObject: body), timeout: 15)
        request.cachePolicy = .reloadIgnoringLocalCacheData
        let (data, response) = try await session.data(for: prepared(request), delegate: HerdrVaultNoRedirect())
        let code = (response as? HTTPURLResponse)?.statusCode ?? 0
        guard (200..<300).contains(code) else { throw Self.failure(status: code, body: data) }
        return data
    }
}

private final class HerdrVaultNoRedirect: NSObject, URLSessionTaskDelegate, Sendable {
    func urlSession(_ session: URLSession, task: URLSessionTask, willPerformHTTPRedirection response: HTTPURLResponse,
                    newRequest request: URLRequest, completionHandler: @escaping @Sendable (URLRequest?) -> Void) {
        completionHandler(nil)
    }
}
