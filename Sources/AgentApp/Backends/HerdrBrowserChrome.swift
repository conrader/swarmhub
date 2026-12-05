import Foundation
#if canImport(FoundationNetworking)
import FoundationNetworking
#endif

/// The holder bot's browser: the server's Browser Box, or Konrad's own Chrome on this Mac through the SwarmHub extension
/// (`HerdrWorkspace/src/browser_box/chrome`). Only the app (the workspace token) switches the mode, issues pairing codes
/// and answers a pairing; bots cannot.
enum BrowserMode: String, Sendable, Equatable {
    case box, chrome
}

extension BrowserMode: Decodable {
    /// A mode this app does not know reads as the box, as the server reads a missing or unknown one.
    init(from decoder: Decoder) throws {
        self = BrowserMode(rawValue: (try? decoder.singleValueContainer().decode(String.self)) ?? "") ?? .box
    }
}

/// `GET /api/browser-chrome` (`routes.rs`, `status_of`).
struct BrowserChromeStatus: Decodable, Equatable, Sendable {
    struct Paired: Decodable, Equatable, Sendable {
        let mac: String
        let pairedMs: Int64
    }

    /// A pairing waiting for the person's Allow or Deny in the app.
    struct PairingRequest: Decodable, Equatable, Sendable {
        let id: String
        let mac: String
        /// The holder bot's name.
        let bot: String
        var question: String { "Pair Chrome on \(mac) with \(bot)?" }
    }

    let mode: BrowserMode
    /// The holder bot's id (nil: no bot holds the browser).
    let bot: String?
    let botName: String?
    let scopedPairing: Bool
    let paired: Paired?
    let connected: Bool
    let paused: Bool
    /// How many tabs of the bot's group the extension has attached.
    let attached: Int
    let pairingRequest: PairingRequest?
    /// "ana asks you to switch Pause off in Chrome."
    let unpauseAsked: String?
    /// The server's HTTPS names (`tailscale serve`), as `https://<host>`.
    let addresses: [String]
    let extensionId: String

    private enum CodingKeys: String, CodingKey {
        case mode, bot, botName, scopedPairing, paired, connected, paused, attached, pairingRequest, unpauseAsked, addresses, extensionId
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        mode = try c.decodeIfPresent(BrowserMode.self, forKey: .mode) ?? .box
        bot = try c.decodeIfPresent(String.self, forKey: .bot)
        botName = try c.decodeIfPresent(String.self, forKey: .botName)
        scopedPairing = try c.decodeIfPresent(Bool.self, forKey: .scopedPairing) ?? false
        paired = try c.decodeIfPresent(Paired.self, forKey: .paired)
        connected = try c.decodeIfPresent(Bool.self, forKey: .connected) ?? false
        paused = try c.decodeIfPresent(Bool.self, forKey: .paused) ?? false
        attached = try c.decodeIfPresent(Int.self, forKey: .attached) ?? 0
        pairingRequest = try c.decodeIfPresent(PairingRequest.self, forKey: .pairingRequest)
        unpauseAsked = try c.decodeIfPresent(String.self, forKey: .unpauseAsked)
        addresses = try c.decodeIfPresent([String].self, forKey: .addresses) ?? []
        extensionId = try c.decodeIfPresent(String.self, forKey: .extensionId) ?? ""
    }

    /// One line for the Browser section in Chrome mode.
    var stateLine: String {
        guard connected else { return "Chrome isn’t connected" }
        if paused { return "Paused in Chrome" }
        if attached > 0 { return "Connected · in control of \(attached) \(attached == 1 ? "tab" : "tabs")" }
        return "Connected"
    }
}

/// What the extension's popup asks for when pairing.
enum ChromePairing {
    enum Address: Equatable, Sendable {
        case address(String)
        /// Neither the server nor the app's connection has an HTTPS name; the extension refuses plain http.
        case noHTTPS

        var text: String {
            switch self {
            case .address(let address): address
            case .noHTTPS: "This server has no HTTPS address. Set up tailscale serve first."
            }
        }
    }

    /// The server's own HTTPS name first; else the app's connection when it is https; else nothing to pair with.
    static func serverAddress(addresses: [String], base: URL) -> Address {
        if let first = addresses.first { return .address(first) }
        guard base.scheme?.lowercased() == "https", let host = base.host, !host.isEmpty else { return .noHTTPS }
        return .address("https://\(host)\(base.port.map { ":\($0)" } ?? "")")
    }
}

/// The extension the app carries (`Resources/ChromeExtension`) and the copy Chrome loads unpacked. The copy lives in
/// Application Support, so an app update or a moved app never pulls the folder from under Chrome.
enum ChromeExtensionFolder {
    enum Failure: LocalizedError, Equatable {
        case notBundled
        case missingManifest

        var errorDescription: String? {
            switch self {
            case .notBundled: "This copy of SwarmHub doesn’t include the Chrome extension."
            case .missingManifest: "The Chrome extension folder is missing manifest.json. Try installing it again."
            }
        }
    }

    static var destination: URL {
        FileManager.default.urls(for: .applicationSupportDirectory, in: .userDomainMask)[0]
            .appending(path: "SwarmHub/ChromeExtension", directoryHint: .isDirectory)
    }

    static func hasManifest(in folder: URL) -> Bool {
        var isDirectory: ObjCBool = false
        return FileManager.default.fileExists(atPath: folder.appending(path: "manifest.json").path,
                                              isDirectory: &isDirectory) && !isDirectory.boolValue
    }

    /// The bundled folder, found the way `BrowserBox.resource` finds the viewer files.
    static func bundled() -> URL? {
        BrowserBox.resourceRoots().map { $0.appending(path: "ChromeExtension", directoryHint: .isDirectory) }
            .first { hasManifest(in: $0) }
    }

    /// Copies the bundled extension to Application Support (replacing an older copy) and returns that folder.
    @discardableResult static func install(to target: URL = destination) throws -> URL {
        guard let source = bundled() else { throw Failure.notBundled }
        return try install(from: source, to: target)
    }

    static func install(from source: URL, to target: URL) throws -> URL {
        let files = FileManager.default
        try files.createDirectory(at: target.deletingLastPathComponent(), withIntermediateDirectories: true)
        let fresh = target.deletingLastPathComponent().appending(path: ".ChromeExtension-\(UUID().uuidString)")
        try files.copyItem(at: source, to: fresh)
        do {
            if files.fileExists(atPath: target.path) {
                _ = try files.replaceItemAt(target, withItemAt: fresh)
            } else {
                try files.moveItem(at: fresh, to: target)
            }
        } catch {
            try? files.removeItem(at: fresh)
            throw error
        }
        return target
    }

    /// Use the app's instructions even when an older copy of the extension is already on disk.
    static let bundledSteps = bundled().flatMap { steps(in: $0) }

    /// The steps from the folder's `INSTALL.txt`, without its title line.
    static func steps(in folder: URL) -> String? {
        guard let text = try? String(contentsOf: folder.appending(path: "INSTALL.txt"), encoding: .utf8) else { return nil }
        var lines = text.components(separatedBy: "\n")
        if lines.first?.hasPrefix("SwarmHub extension") == true { lines.removeFirst() }
        return lines.joined(separator: "\n").trimmingCharacters(in: .whitespacesAndNewlines)
    }
}

extension HerdrClient {
    private func chromeCall<T: Decodable>(_ request: URLRequest) async throws -> T {
        let (data, status) = try await raw(request)
        if status == 404, (try? JSONSerialization.jsonObject(with: data)) == nil { throw BrowserBox.Failure.notOnServer }
        guard (200..<300).contains(status) else { throw Self.failure(status: status, body: data) }
        let decoder = JSONDecoder(); decoder.keyDecodingStrategy = .convertFromSnakeCase
        return try decoder.decode(T.self, from: data.isEmpty ? Data("{}".utf8) : data)
    }

    /// nil when the server has no Chrome routes (an older SwarmHub): the app then hides the option.
    func browserChromeStatus() async throws -> BrowserChromeStatus? {
        do {
            return try await chromeCall(request("/api/browser-chrome", method: "GET", body: nil))
        } catch BrowserBox.Failure.notOnServer {
            return nil
        }
    }

    /// The holder bot's browser. A 409 carries the server's reason (no bot holds the browser).
    func setBrowserMode(_ mode: BrowserMode) async throws -> BrowserChromeStatus {
        let body = try JSONSerialization.data(withJSONObject: ["mode": mode.rawValue])
        return try await chromeCall(request("/api/browser-chrome/mode", method: "POST", body: body))
    }

    /// A one-time code scoped to the current holder, with the expected holder on newer servers.
    func browserChromeCode(bot: String? = nil) async throws -> (code: String, expires: Date) {
        struct Code: Decodable { let code: String; let expiresMs: Int64 }
        let fields = bot.map { ["bot": $0] } ?? [:]
        let body = try JSONSerialization.data(withJSONObject: fields)
        let answer: Code = try await chromeCall(request("/api/browser-chrome/code", method: "POST", body: body))
        return (answer.code, Date(timeIntervalSince1970: TimeInterval(answer.expiresMs) / 1000))
    }

    /// The person's Allow or Deny on the card `Pair Chrome on <Mac> with <bot>?`.
    func answerChromePairing(id: String, allow: Bool) async throws {
        let path = "/api/browser-chrome/pairing/\(id.addingPercentEncoding(withAllowedCharacters: .alphanumerics) ?? "")"
        let body = try JSONSerialization.data(withJSONObject: ["allow": allow])
        let (data, status) = try await raw(request(path, method: "POST", body: body))
        if status == 404, (try? JSONSerialization.jsonObject(with: data)) == nil { throw BrowserBox.Failure.notOnServer }
        guard (200..<300).contains(status) else { throw Self.failure(status: status, body: data) }
    }

    /// Revokes the extension's token and closes its socket.
    func unpairChrome() async throws -> BrowserChromeStatus {
        try await chromeCall(request("/api/browser-chrome/unpair", method: "POST", body: Data("{}".utf8)))
    }
}
