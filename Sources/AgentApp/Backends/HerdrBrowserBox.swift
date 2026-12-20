import Foundation
#if canImport(FoundationNetworking)
import FoundationNetworking
#endif

/// A bot's Browser Box on its server: a private Chrome the bot's agent drives through its `browser` tool, whose screen
/// a person can watch and take over (`HerdrWorkspace/src/browser_box`). The app talks to it only through the bridge's
/// authenticated routes; the screen itself is a WebSocket opened with a single-use ticket path, which is the only
/// thing that ever reaches the viewer page (never the access token).
enum BrowserBoxState: Equatable, Sendable {
    case off, stopped, starting, running, stopping
    /// A state a newer server sends that this app does not know.
    case unknown(String)
    /// The server has no Browser Box routes (an older SwarmHub): its 404 has no body.
    case unavailable
    /// The server has the routes but not this bot: its 404 carries the bridge's JSON error.
    case unknownBot

    init(server: String) {
        switch server {
        case "off": self = .off
        case "stopped": self = .stopped
        case "starting": self = .starting
        case "running": self = .running
        case "stopping": self = .stopping
        default: self = .unknown(server)
        }
    }

    var label: String {
        switch self {
        case .off: "Off on this server"
        case .stopped: "Stopped"
        case .starting: "Starting…"
        case .running: "Running"
        case .stopping: "Stopping…"
        case .unknown(let state): state.capitalized
        case .unavailable: "Browser Box isn’t available on this server."
        case .unknownBot: "This bot isn’t set up on this server yet."
        }
    }

    /// Whether a person can start the box (or watch it) from here.
    var canOpen: Bool { [.stopped, .running, .starting].contains(self) }
}

/// The box's status returned by `GET /api/browser-boxes/{bot}`.
struct BrowserBoxStatus: Equatable, Sendable, Decodable {
    let state: BrowserBoxState
    let note: String?
    let canResume: Bool
    /// Stream protocols advertised by the server (e.g. `["vnc", "h264"]`).
    /// When omitted by older servers, treat as `["vnc"]`.
    let streams: [String]?

    private enum CodingKeys: String, CodingKey {
        case state, note, canResume, streams
    }

    init(state: BrowserBoxState, note: String? = nil, canResume: Bool = false, streams: [String]? = nil) {
        self.state = state
        self.note = note
        self.canResume = canResume
        self.streams = streams
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        let rawState = try c.decodeIfPresent(String.self, forKey: .state) ?? ""
        state = BrowserBoxState(server: rawState)
        note = try c.decodeIfPresent(String.self, forKey: .note)
        canResume = (try c.decodeIfPresent(Bool.self, forKey: .canResume)) == true
        streams = try c.decodeIfPresent([String].self, forKey: .streams)
    }

    /// Advertised stream protocols (`["vnc"]` when omitted by older servers).
    var availableStreams: [String] { streams ?? ["vnc"] }

    /// Whether the server advertises the native H.264 stream.
    var supportsH264: Bool { streams?.contains("h264") == true }
}

enum BrowserBox {
    enum Failure: LocalizedError, Equatable {
        case notOnServer, unknownBot, invalidTicket, importUnsupported, filesUnsupported, keysUnsupported, iphoneWebAuthnUnsupported
        var errorDescription: String? {
            switch self {
            case .notOnServer: BrowserBoxState.unavailable.label
            case .unknownBot: BrowserBoxState.unknownBot.label
            case .invalidTicket: "The server sent an invalid screen link."
            case .importUnsupported: "This server’s SwarmHub is too old to import passwords."
            case .filesUnsupported: "This server’s SwarmHub is too old for Browser Box files."
            case .keysUnsupported: "This server’s SwarmHub is too old for Browser Box passkeys and 2FA."
            case .iphoneWebAuthnUnsupported: "This server’s SwarmHub is too old for Sign in with iPhone."
            }
        }
    }

    /// How long a ticket request may take: it starts a stopped box, and a first start can pull the image and wait for
    /// Chrome (the bridge allows six minutes).
    static let startSeconds: TimeInterval = 420

    /// `/desktop/session/<43 URL-safe characters>`, exactly as the bridge issues it.
    static func validTicketPath(_ path: String) -> Bool {
        let prefix = "/desktop/session/"
        guard path.hasPrefix(prefix) else { return false }
        let ticket = path.dropFirst(prefix.count)
        return ticket.count == 43 && ticket.unicodeScalars.allSatisfy {
            ("A"..."Z").contains($0) || ("a"..."z").contains($0) || ("0"..."9").contains($0) || $0 == "_" || $0 == "-"
        }
    }

    /// The screen's WebSocket on the app's current connection: ws for http, wss for https.
    static func socketURL(path: String, base: URL) -> URL? {
        guard validTicketPath(path), var parts = URLComponents(url: base, resolvingAgainstBaseURL: false) else { return nil }
        parts.scheme = base.scheme == "https" ? "wss" : "ws"
        parts.path = path
        parts.query = nil; parts.fragment = nil
        return parts.url
    }

    /// WebSocket upgrade request for `/desktop/session/<ticket>` with matching `Origin` and `Host` headers
    /// required by the bridge on loopback (direct or SSH forward) and direct HTTPS (e.g. Tailscale Serve).
    static func socketRequest(path: String, base: URL) -> URLRequest? {
        guard let wsURL = socketURL(path: path, base: base),
              let host = base.host, !host.isEmpty else { return nil }
        let schemeLower = base.scheme?.lowercased() ?? "http"
        let httpScheme = (schemeLower == "https" || schemeLower == "wss") ? "https" : "http"
        let formattedHost: String
        if host.contains(":"), !(host.hasPrefix("[") && host.hasSuffix("]")) {
            formattedHost = "[\(host)]"
        } else {
            formattedHost = host
        }
        let portSuffix: String
        if let port = base.port {
            let isDefaultPort = (httpScheme == "https" && port == 443) || (httpScheme == "http" && port == 80)
            portSuffix = isDefaultPort ? "" : ":\(port)"
        } else {
            portSuffix = ""
        }
        let authority = formattedHost + portSuffix
        var request = URLRequest(url: wsURL)
        request.setValue(authority, forHTTPHeaderField: "Host")
        request.setValue("\(httpScheme)://\(authority)", forHTTPHeaderField: "Origin")
        return request
    }

    /// The bridge accepts the screen's WebSocket on its loopback address (directly or through the app's SSH
    /// forward) or over direct HTTPS (such as Tailscale Serve). Plain non-loopback HTTP is rejected.
    static func screenReachable(_ base: URL) -> Bool {
        if ["127.0.0.1", "localhost"].contains(base.host?.lowercased() ?? "") { return true }
        return base.scheme?.lowercased() == "https" && !(base.host ?? "").isEmpty
    }

    /// The vendored noVNC bundle is one ES module whose only export is its last statement, `export { RFB as default };`.
    /// The viewer injects it as a plain script, so it becomes an async function (the bundle awaits a codec check at its top
    /// level) whose promise, `window.swarmRFB`, publishes `window.RFB`. nil for anything
    /// else (another export, or any import), so a changed bundle fails loudly instead of loading half.
    static func classicScript(fromModule module: String) -> String? {
        let trimmed = module.trimmingCharacters(in: .whitespacesAndNewlines)
        guard let range = trimmed.range(of: "export {", options: .backwards) else { return nil }
        let tail = trimmed[range.upperBound...].filter { !$0.isWhitespace }
        guard tail == "RFBasdefault};" || tail == "RFBasdefault}" else { return nil }
        let body = String(trimmed[..<range.lowerBound])
        let lines = body.split(separator: "\n", omittingEmptySubsequences: false)
        if lines.contains(where: { $0.hasPrefix("import ") || $0.hasPrefix("export ") }) || body.contains("import.meta") { return nil }
        return "window.swarmRFB = (async function(){\"use strict\";\n" + body + "\nwindow.RFB = RFB;\nreturn RFB;\n})();\n"
    }

    /// Shared by all viewer instances. Read and transform the bundle off the UI actor.
    static let viewerAssets = Task.detached(priority: .userInitiated) { () -> (page: String, script: String)? in
        guard let pageURL = resource("viewer.html"), let moduleURL = resource("novnc.js"),
              let page = try? String(contentsOf: pageURL, encoding: .utf8),
              let module = try? String(contentsOf: moduleURL, encoding: .utf8),
              let script = classicScript(fromModule: module) else { return nil }
        return (page, script)
    }

    /// The bundled viewer files (`Resources/BrowserBox`), wherever this build keeps its resources.
    static func resource(_ name: String) -> URL? {
        resourceRoots().map { $0.appending(path: "BrowserBox/\(name)") }.first { FileManager.default.fileExists(atPath: $0.path) }
    }

    /// Where this build keeps its resources: the app bundle, `AgentApp.resources` beside a bare executable, or SwiftPM's.
    static func resourceRoots() -> [URL] {
        let executable = URL(fileURLWithPath: CommandLine.arguments[0]).deletingLastPathComponent()
        var roots = [Bundle.main.resourceURL, executable.appending(path: "AgentApp.resources")].compactMap { $0 }
        #if SWIFT_PACKAGE
        if Bundle.main.bundleURL.pathExtension != "app", let resources = Bundle.module.resourceURL { roots.append(resources) }
        #endif
        return roots
    }
}

/// Saved passwords exported from Chrome (Passwords → Settings → Export passwords). The file is plain text; its rows stay
/// in memory only while the person picks sites, are never written or logged, and only the ticked sites' rows are sent.
enum ChromePasswordExport {
    struct Row: Equatable, Sendable {
        let url: String, username: String, password: String
        var host: String { URL(string: url)?.host?.lowercased() ?? "" }
    }

    struct Site: Identifiable, Equatable, Sendable {
        let host: String
        let usernames: [String]
        let count: Int
        var id: String { host }
        var searchText: String { ([host] + usernames).joined(separator: " ").lowercased() }
    }

    enum Failure: LocalizedError, Equatable {
        case notChromeExport, noPasswords
        var errorDescription: String? {
            switch self {
            case .notChromeExport: "This file isn’t a passwords export from Chrome. In Chrome, open Passwords → Settings → Export passwords."
            case .noPasswords: "This export has no website passwords to import."
            }
        }
    }

    static let maxPerRequest = 5000

    /// The rows with an http(s) address and a password, in the file's order.
    static func parse(_ data: Data) throws -> [Row] {
        guard var text = String(data: data, encoding: .utf8) else { throw Failure.notChromeExport }
        if text.hasPrefix("\u{FEFF}") { text.removeFirst() }
        var records = csvRecords(text)
        guard !records.isEmpty else { throw Failure.notChromeExport }
        let header = records.removeFirst().map { $0.trimmingCharacters(in: .whitespaces).lowercased() }
        guard let url = header.firstIndex(of: "url"), let username = header.firstIndex(of: "username"),
              let password = header.firstIndex(of: "password") else { throw Failure.notChromeExport }
        return records.compactMap { fields in
            guard fields.count > max(url, username, password) else { return nil }
            let row = Row(url: fields[url].trimmingCharacters(in: .whitespaces), username: fields[username], password: fields[password])
            guard !row.password.isEmpty, let scheme = URL(string: row.url)?.scheme?.lowercased(),
                  scheme == "https" || scheme == "http", !row.host.isEmpty else { return nil }
            return row
        }
    }

    /// RFC 4180: comma-separated, double quotes around fields that hold commas, quotes ("" inside) or line breaks.
    static func csvRecords(_ text: String) -> [[String]] {
        var records: [[String]] = [], fields: [String] = [], field = ""
        var quoted = false, afterQuote = false, any = false
        var iterator = text.makeIterator()
        func endField() { fields.append(field); field = ""; afterQuote = false }
        func endRecord() {
            endField()
            if !(fields.count == 1 && fields[0].isEmpty) { records.append(fields) }
            fields = []
        }
        while let c = iterator.next() {
            any = true
            if quoted {
                if c == "\"" { quoted = false; afterQuote = true } else { field.append(c) }
                continue
            }
            switch c {
            case "\"":
                if afterQuote { field.append("\""); quoted = true; afterQuote = false }   // "" inside quotes
                else if field.isEmpty { quoted = true }
                else { field.append(c) }
            case ",": endField()
            case "\r\n", "\n", "\r": endRecord()
            default: afterQuote = false; field.append(c)
            }
        }
        if any && (!field.isEmpty || !fields.isEmpty) { endRecord() }
        return records
    }

    /// One entry per host, sorted by host, with the usernames saved for it (never the passwords).
    static func sites(_ rows: [Row]) -> [Site] {
        var order: [String] = [], users: [String: [String]] = [:], counts: [String: Int] = [:]
        for row in rows {
            if users[row.host] == nil { order.append(row.host); users[row.host] = [] }
            if !users[row.host]!.contains(row.username) { users[row.host]!.append(row.username) }
            counts[row.host, default: 0] += 1
        }
        return order.sorted().map { Site(host: $0, usernames: users[$0] ?? [], count: counts[$0] ?? 0) }
    }

    static func rows(_ rows: [Row], inSites hosts: Set<String>) -> [Row] { rows.filter { hosts.contains($0.host) } }

    /// The rows within the bridge's limits (address 2 KiB, username 1 KiB, password 4 KiB, password not empty).
    static func sendable(_ rows: [Row]) -> [Row] {
        rows.filter { $0.url.utf8.count <= 2048 && $0.username.utf8.count <= 1024 && (1...4096).contains($0.password.utf8.count) }
    }

    /// Encodes `rows` into the JSON body expected by `POST /api/browser-boxes/{bot}/passwords`.
    static func loginsRequestBody(_ rows: some Sequence<Row>) throws -> Data {
        try JSONSerialization.data(withJSONObject: [
            "logins": rows.map { ["url": $0.url, "username": $0.username, "password": $0.password] }
        ])
    }
}

/// Validation and payload construction for manually saving a single login into Browser Box Chrome.
enum BrowserBoxPasswordEntry {
    enum ValidationError: LocalizedError, Equatable {
        case emptyURL
        case invalidURL
        case urlTooLong
        case emptyUsername
        case usernameTooLong
        case emptyPassword
        case passwordTooLong

        var errorDescription: String? {
            switch self {
            case .emptyURL: "Enter a website URL (e.g. https://example.com)."
            case .invalidURL: "Enter a valid http:// or https:// website URL."
            case .urlTooLong: "Website URL is too long (max 2,048 bytes)."
            case .emptyUsername: "Enter a username or email."
            case .usernameTooLong: "Username is too long (max 1,024 bytes)."
            case .emptyPassword: "Enter a password."
            case .passwordTooLong: "Password is too long (max 4,096 bytes)."
            }
        }
    }

    /// Normalizes and validates a website URL for Chrome's `Login Data` (`http://` or `https://` with non-empty host).
    static func normalizedURL(_ raw: String) throws -> String {
        let trimmed = raw.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else { throw ValidationError.emptyURL }
        guard trimmed.rangeOfCharacter(from: .whitespacesAndNewlines) == nil else {
            throw ValidationError.invalidURL
        }
        let explicitSchemeRange = trimmed.range(of: #"^[A-Za-z][A-Za-z0-9+.-]*://"#, options: .regularExpression)
        let hasExplicitScheme = explicitSchemeRange != nil
        let candidate: String
        if let explicitSchemeRange {
            candidate = trimmed[explicitSchemeRange].lowercased() + trimmed[explicitSchemeRange.upperBound...]
        } else if let colon = trimmed.firstIndex(of: ":"),
                  !trimmed[..<colon].contains("."),
                  !trimmed[..<colon].contains("/") {
            // Reject non-authority schemes (e.g. "mailto:a@b", "javascript:...", "http:foo"),
            // while still accepting "localhost:3000" / "localhost:3000/login".
            let hostPart = trimmed[..<colon].lowercased()
            let afterColon = trimmed[trimmed.index(after: colon)...]
            let portDigits = afterColon.prefix(while: { $0.isNumber })
            if hostPart == "localhost", !portDigits.isEmpty,
               portDigits.endIndex == afterColon.endIndex || afterColon[portDigits.endIndex] == "/" {
                candidate = "https://\(trimmed)"
            } else {
                throw ValidationError.invalidURL
            }
        } else {
            candidate = "https://\(trimmed)"
        }
        guard let components = URLComponents(string: candidate),
              let scheme = components.scheme?.lowercased(),
              scheme == "http" || scheme == "https",
              let host = components.host, !host.isEmpty else {
            throw ValidationError.invalidURL
        }
        if !hasExplicitScheme {
            let loweredHost = host.lowercased()
            guard loweredHost == "localhost"
                    || (loweredHost.contains(".") && !loweredHost.hasPrefix(".") && !loweredHost.hasSuffix(".")) else {
                throw ValidationError.invalidURL
            }
        }
        guard candidate.utf8.count <= 2048 else { throw ValidationError.urlTooLong }
        return candidate
    }

    /// Validates a single website login entry before sending to `POST /api/browser-boxes/{bot}/passwords`.
    static func validatedRow(url: String, username: String, password: String) throws -> ChromePasswordExport.Row {
        let cleanURL = try normalizedURL(url)
        let cleanUsername = username.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !cleanUsername.isEmpty else { throw ValidationError.emptyUsername }
        guard cleanUsername.utf8.count <= 1024 else { throw ValidationError.usernameTooLong }
        guard !password.isEmpty else { throw ValidationError.emptyPassword }
        guard password.utf8.count <= 4096 else { throw ValidationError.passwordTooLong }
        return ChromePasswordExport.Row(url: cleanURL, username: cleanUsername, password: password)
    }
}

extension HerdrClient {
    private func boxPath(_ bot: UUID, _ tail: String = "") -> String { "/api/browser-boxes/\(bot.uuidString.lowercased())\(tail)" }

    /// One Browser Box call. A 404 without the bridge's JSON error means the route does not exist on this server.
    private func boxCall<T: Decodable>(_ request: URLRequest, missing: BrowserBox.Failure) async throws -> T {
        let (data, status) = try await raw(request)
        if status == 404 {
            throw (try? JSONDecoder().decode(BoxProblem.self, from: data)) == nil ? missing : BrowserBox.Failure.unknownBot
        }
        guard (200..<300).contains(status) else { throw Self.failure(status: status, body: data) }
        let decoder = JSONDecoder(); decoder.keyDecodingStrategy = .convertFromSnakeCase
        return try decoder.decode(T.self, from: data.isEmpty ? Data("{}".utf8) : data)
    }

    private struct BoxState: Decodable { let state: String? }
    private struct BoxProblem: Decodable { let error: String }

    func browserBoxState(bot: UUID) async throws -> BrowserBoxState { try await browserBoxStatus(bot: bot).state }

    /// The box's status: state, optional take-back note, resume capability, and advertised stream protocols.
    func browserBoxStatus(bot: UUID) async throws -> BrowserBoxStatus {
        do {
            return try await boxCall(request(boxPath(bot), method: "GET", body: nil), missing: .notOnServer)
        } catch BrowserBox.Failure.notOnServer {
            return BrowserBoxStatus(state: .unavailable)
        } catch BrowserBox.Failure.unknownBot {
            return BrowserBoxStatus(state: .unknownBot)
        }
    }

    /// A single-use ticket for the box's screen (view-only, or with keyboard and mouse). Starts a stopped box first.
    func browserBoxTicket(
        bot: UUID,
        control: Bool,
        existingOnly: Bool = false,
        protocol streamProtocol: String? = nil
    ) async throws -> String {
        struct Ticket: Decodable { let path: String? }
        var options: [String: Any] = ["control": control]
        if existingOnly { options["existing_only"] = true }
        if let streamProtocol { options["protocol"] = streamProtocol }
        let body = try JSONSerialization.data(withJSONObject: options)
        let answer: Ticket = try await boxCall(request(boxPath(bot), method: "POST", body: body, timeout: BrowserBox.startSeconds),
                                               missing: .notOnServer)
        guard let path = answer.path, BrowserBox.validTicketPath(path) else { throw BrowserBox.Failure.invalidTicket }
        return path
    }

    func stopBrowserBox(bot: UUID) async throws -> BrowserBoxState {
        let answer: BoxState = try await boxCall(request(boxPath(bot, "/stop"), method: "POST", body: Data("{}".utf8), timeout: 240),
                                                 missing: .notOnServer)
        return BrowserBoxState(server: answer.state ?? "stopped")
    }

    /// Writes the chosen logins into the box's Chrome. The server stops the box briefly to write safely (starting it
    /// once first when its profile is new, and restarting it afterwards if it was running), so this can take minutes.
    /// Sent in parts of at most `maxPerRequest`; returns how many it took.
    func importBrowserPasswords(bot: UUID, logins: [ChromePasswordExport.Row]) async throws -> Int {
        struct Imported: Decodable { let imported: Int? }
        var total = 0
        let rows = ChromePasswordExport.sendable(logins)
        for start in stride(from: 0, to: rows.count, by: ChromePasswordExport.maxPerRequest) {
            let part = rows[start..<min(rows.count, start + ChromePasswordExport.maxPerRequest)]
            let body = try ChromePasswordExport.loginsRequestBody(part)
            let answer: Imported = try await boxCall(request(boxPath(bot, "/passwords"), method: "POST", body: body, timeout: BrowserBox.startSeconds),
                                                     missing: .importUnsupported)
            total += answer.imported ?? part.count
        }
        return total
    }

    // MARK: Files

    struct BrowserBoxFile: Identifiable, Decodable, Equatable, Sendable {
        var id: String { name }
        let name: String
        let size: Int64
        let modifiedMs: Int64
        var modifiedAt: Date { Date(timeIntervalSince1970: Double(modifiedMs) / 1000) }
    }

    struct BrowserBoxFileList: Decodable, Equatable, Sendable {
        let files: [BrowserBoxFile]
        let totalBytes: Int64
        let maxFileBytes: Int64
        let maxTotalBytes: Int64
    }

    private static let boxFileSegmentAllowed = CharacterSet(
        charactersIn: "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789._-"
    )

    static func encodedBoxFileName(_ name: String) -> String {
        name.addingPercentEncoding(withAllowedCharacters: boxFileSegmentAllowed) ?? name
    }

    func browserBoxFiles(bot: UUID) async throws -> BrowserBoxFileList {
        try await boxCall(
            request(boxPath(bot, "/files"), method: "GET", body: nil, timeout: 60),
            missing: .filesUnsupported
        )
    }

    func uploadBrowserBoxFile(bot: UUID, name: String, data: Data) async throws -> BrowserBoxFile {
        let encoded = Self.encodedBoxFileName(name)
        var req = try request(boxPath(bot, "/files?name=\(encoded)"), method: "POST", body: data, timeout: 180)
        req.setValue("application/octet-stream", forHTTPHeaderField: "Content-Type")
        return try await boxCall(req, missing: .filesUnsupported)
    }

    func downloadBrowserBoxFile(bot: UUID, name: String) async throws -> Data {
        let encoded = Self.encodedBoxFileName(name)
        let (data, status) = try await raw(request(boxPath(bot, "/files/\(encoded)"), method: "GET", body: nil, timeout: 180))
        if status == 404 {
            if let problem = try? JSONDecoder().decode(BoxProblem.self, from: data) {
                throw Failure.http(404, problem.error)
            }
            throw BrowserBox.Failure.filesUnsupported
        }
        guard (200..<300).contains(status) else { throw Self.failure(status: status, body: data) }
        return data
    }

    func deleteBrowserBoxFile(bot: UUID, name: String) async throws {
        struct Deleted: Decodable { let deleted: Bool? }
        let encoded = Self.encodedBoxFileName(name)
        let (data, status) = try await raw(request(boxPath(bot, "/files/\(encoded)"), method: "DELETE", body: nil, timeout: 60))
        if status == 404 {
            if let problem = try? JSONDecoder().decode(BoxProblem.self, from: data) {
                throw Failure.http(404, problem.error)
            }
            throw BrowserBox.Failure.filesUnsupported
        }
        guard (200..<300).contains(status) else { throw Self.failure(status: status, body: data) }
        _ = try? JSONDecoder().decode(Deleted.self, from: data)
    }

    // MARK: Passkeys & 2FA (TOTP)

    enum BrowserBoxTotpAlgorithm: String, CaseIterable, Codable, Sendable {
        case sha1 = "SHA1"
        case sha256 = "SHA256"
        case sha512 = "SHA512"

        var label: String { rawValue }
    }

    struct BrowserBoxPasskey: Identifiable, Decodable, Equatable, Sendable {
        let id: String
        let rpId: String
        let userName: String?
        let signCount: Int
        let createdAtMs: Int64
        let lastUsedAtMs: Int64?

        var createdAt: Date { Date(timeIntervalSince1970: Double(createdAtMs) / 1000) }
        var lastUsedAt: Date? { lastUsedAtMs.map { Date(timeIntervalSince1970: Double($0) / 1000) } }
    }

    struct BrowserBoxTotp: Identifiable, Decodable, Equatable, Sendable {
        let id: String
        let issuer: String
        let account: String
        let digits: Int
        let period: Int
        let createdAtMs: Int64

        var createdAt: Date { Date(timeIntervalSince1970: Double(createdAtMs) / 1000) }
    }

    struct BrowserBoxKeys: Decodable, Equatable, Sendable {
        let passkeys: [BrowserBoxPasskey]
        let totp: [BrowserBoxTotp]
    }

    struct BrowserBoxTotpCode: Decodable, Equatable, Sendable {
        let id: String
        let issuer: String
        let account: String
        let code: String
        let secondsRemaining: Int
        let period: Int
        let digits: Int
    }

    private func botKeysPath(_ bot: UUID, _ tail: String = "") -> String {
        "/api/bots/\(bot.uuidString.lowercased())/browser-box\(tail)"
    }

    private func keysCall<T: Decodable>(_ request: URLRequest) async throws -> T {
        let (data, status) = try await raw(request)
        if status == 404 {
            if let problem = try? JSONDecoder().decode(BoxProblem.self, from: data) {
                throw Failure.http(404, problem.error)
            }
            throw BrowserBox.Failure.keysUnsupported
        }
        guard (200..<300).contains(status) else { throw Self.failure(status: status, body: data) }
        return try JSONDecoder().decode(T.self, from: data.isEmpty ? Data("{}".utf8) : data)
    }

    func browserBoxKeys(bot: UUID) async throws -> BrowserBoxKeys {
        try await keysCall(request(botKeysPath(bot, "/keys"), method: "GET", body: nil))
    }

    func deleteBrowserBoxPasskey(bot: UUID, credentialId: String) async throws {
        struct Deleted: Decodable { let deleted: Bool? }
        let encoded = Self.encodedBoxFileName(credentialId)
        let _: Deleted = try await keysCall(request(botKeysPath(bot, "/passkeys/\(encoded)"), method: "DELETE", body: nil))
    }

    func addBrowserBoxTotpUri(bot: UUID, uri: String) async throws -> BrowserBoxTotp {
        let body = try JSONSerialization.data(withJSONObject: ["uri": uri])
        return try await keysCall(request(botKeysPath(bot, "/totp"), method: "POST", body: body))
    }

    func addBrowserBoxTotp(
        bot: UUID,
        issuer: String,
        account: String,
        secret: String,
        digits: Int = 6,
        period: Int = 30,
        algorithm: BrowserBoxTotpAlgorithm = .sha1
    ) async throws -> BrowserBoxTotp {
        let payload: [String: Any] = [
            "issuer": issuer,
            "account": account,
            "secret": secret,
            "digits": digits,
            "period": period,
            "algorithm": algorithm.rawValue
        ]
        let body = try JSONSerialization.data(withJSONObject: payload)
        return try await keysCall(request(botKeysPath(bot, "/totp"), method: "POST", body: body))
    }

    func deleteBrowserBoxTotp(bot: UUID, totpId: String) async throws {
        struct Deleted: Decodable { let deleted: Bool? }
        let encoded = Self.encodedBoxFileName(totpId)
        let _: Deleted = try await keysCall(request(botKeysPath(bot, "/totp/\(encoded)"), method: "DELETE", body: nil))
    }

    func browserBoxTotpCode(bot: UUID, totpId: String) async throws -> BrowserBoxTotpCode {
        let encoded = Self.encodedBoxFileName(totpId)
        return try await keysCall(request(botKeysPath(bot, "/totp/\(encoded)/code"), method: "GET", body: nil))
    }

    func typeBrowserBoxTotpCode(bot: UUID, totpId: String) async throws {
        struct Typed: Decodable { let typed: Bool? }
        let encoded = Self.encodedBoxFileName(totpId)
        let _: Typed = try await keysCall(request(botKeysPath(bot, "/totp/\(encoded)/type"), method: "POST", body: Data("{}".utf8)))
    }

    // MARK: Sign in with iPhone (WebAuthn Proxy + caBLEv2)

    /// Preserves the exact JSON scalar type (`Int64` or `String`) of `request_id` when echoing back to `/complete`.
    enum WebAuthnRequestID: Equatable, Hashable, Sendable, Codable {
        case integer(Int64)
        case string(String)

        init(from decoder: Decoder) throws {
            let container = try decoder.singleValueContainer()
            if let intVal = try? container.decode(Int64.self) {
                self = .integer(intVal)
            } else if let strVal = try? container.decode(String.self) {
                self = .string(strVal)
            } else {
                throw DecodingError.typeMismatch(
                    WebAuthnRequestID.self,
                    .init(codingPath: decoder.codingPath, debugDescription: "Expected integer or string request_id")
                )
            }
        }

        func encode(to encoder: Encoder) throws {
            var container = encoder.singleValueContainer()
            switch self {
            case .integer(let v): try container.encode(v)
            case .string(let s): try container.encode(s)
            }
        }

        var jsonValue: Any {
            switch self {
            case .integer(let v): return NSNumber(value: v)
            case .string(let s): return s
            }
        }
    }

    enum IPhoneWebAuthnCeremonyState: Equatable, Sendable {
        case idle
        case armed
        case requestReady
        case completed
        case cancelled
        case expired
        case failed
        case unknown(String)

        init(server: String) {
            switch server.lowercased() {
            case "idle": self = .idle
            case "armed", "waiting", "waiting_for_request", "pending": self = .armed
            case "request_ready": self = .requestReady
            case "completed": self = .completed
            case "cancelled", "canceled": self = .cancelled
            case "expired": self = .expired
            case "failed", "error": self = .failed
            default: self = .unknown(server)
            }
        }
    }

    struct IPhoneWebAuthnError: Equatable, Sendable, Codable {
        let name: String
        let message: String
    }

    struct IPhoneWebAuthnRequest: Decodable, Equatable, Sendable {
        let requestId: WebAuthnRequestID
        let kind: String
        let requestDetailsJson: String
        let origin: String
        let rpId: String
    }

    struct IPhoneWebAuthnStartResponse: Decodable, Equatable, Sendable {
        let ceremonyId: String
        let state: IPhoneWebAuthnCeremonyState
        let expiresAtMs: Int64

        private enum CodingKeys: String, CodingKey {
            case ceremonyId, state, expiresAtMs
        }

        init(ceremonyId: String, state: IPhoneWebAuthnCeremonyState, expiresAtMs: Int64) {
            self.ceremonyId = ceremonyId
            self.state = state
            self.expiresAtMs = expiresAtMs
        }

        init(from decoder: Decoder) throws {
            let c = try decoder.container(keyedBy: CodingKeys.self)
            ceremonyId = try c.decode(String.self, forKey: .ceremonyId)
            let rawState = try c.decodeIfPresent(String.self, forKey: .state) ?? "armed"
            state = IPhoneWebAuthnCeremonyState(server: rawState)
            expiresAtMs = try c.decodeIfPresent(Int64.self, forKey: .expiresAtMs) ?? 0
        }
    }

    struct IPhoneWebAuthnStatusResponse: Decodable, Equatable, Sendable {
        let ceremonyId: String?
        let state: IPhoneWebAuthnCeremonyState
        let expiresAtMs: Int64?
        let request: IPhoneWebAuthnRequest?
        let error: String?

        private enum CodingKeys: String, CodingKey {
            case ceremonyId, state, expiresAtMs, request, error
        }

        init(
            ceremonyId: String? = nil,
            state: IPhoneWebAuthnCeremonyState,
            expiresAtMs: Int64? = nil,
            request: IPhoneWebAuthnRequest? = nil,
            error: String? = nil
        ) {
            self.ceremonyId = ceremonyId
            self.state = state
            self.expiresAtMs = expiresAtMs
            self.request = request
            self.error = error
        }

        init(from decoder: Decoder) throws {
            let c = try decoder.container(keyedBy: CodingKeys.self)
            ceremonyId = try c.decodeIfPresent(String.self, forKey: .ceremonyId)
            let rawState = try c.decodeIfPresent(String.self, forKey: .state) ?? "idle"
            state = IPhoneWebAuthnCeremonyState(server: rawState)
            expiresAtMs = try c.decodeIfPresent(Int64.self, forKey: .expiresAtMs)
            request = try c.decodeIfPresent(IPhoneWebAuthnRequest.self, forKey: .request)
            if let strErr = try? c.decodeIfPresent(String.self, forKey: .error) {
                error = strErr
            } else if let objErr = try? c.decodeIfPresent(IPhoneWebAuthnError.self, forKey: .error) {
                error = objErr.message.isEmpty ? objErr.name : objErr.message
            } else {
                error = nil
            }
        }
    }

    private struct IPhoneWebAuthnAck: Decodable {}

    func startBrowserBoxIPhoneWebAuthn(bot: UUID) async throws -> IPhoneWebAuthnStartResponse {
        try await boxCall(
            request(boxPath(bot, "/webauthn/iphone/start"), method: "POST", body: Data("{}".utf8), timeout: 30),
            missing: .iphoneWebAuthnUnsupported
        )
    }

    func browserBoxIPhoneWebAuthnStatus(bot: UUID) async throws -> IPhoneWebAuthnStatusResponse {
        try await boxCall(
            request(boxPath(bot, "/webauthn/iphone/status"), method: "GET", body: nil, timeout: 15),
            missing: .iphoneWebAuthnUnsupported
        )
    }

    func completeBrowserBoxIPhoneWebAuthn(
        bot: UUID,
        ceremonyId: String,
        requestId: WebAuthnRequestID,
        responseJson: String? = nil,
        error: IPhoneWebAuthnError? = nil
    ) async throws {
        var payload: [String: Any] = [
            "ceremony_id": ceremonyId,
            "request_id": requestId.jsonValue
        ]
        if let responseJson {
            payload["response_json"] = responseJson
        }
        if let error {
            payload["error"] = [
                "name": error.name,
                "message": error.message
            ]
        }
        let body = try JSONSerialization.data(withJSONObject: payload)
        let _: IPhoneWebAuthnAck = try await boxCall(
            request(boxPath(bot, "/webauthn/iphone/complete"), method: "POST", body: body, timeout: 30),
            missing: .iphoneWebAuthnUnsupported
        )
    }

    func cancelBrowserBoxIPhoneWebAuthn(bot: UUID, ceremonyId: String? = nil) async throws {
        var payload: [String: Any] = [:]
        if let ceremonyId {
            payload["ceremony_id"] = ceremonyId
        }
        let body = try JSONSerialization.data(withJSONObject: payload)
        let _: IPhoneWebAuthnAck = try await boxCall(
            request(boxPath(bot, "/webauthn/iphone/cancel"), method: "POST", body: body, timeout: 15),
            missing: .iphoneWebAuthnUnsupported
        )
    }
}

/// Which bot of a server has the Browser Box.
enum BrowserBoxHolder: Equatable, Sendable {
    /// This bot (its id in lowercase); nil: nobody (the server has no main bot).
    case bot(String?)
    /// An older server: every bot has its own box.
    case everyBot
}

// MARK: The server's switch

extension HerdrClient {
    /// `GET /api/browser-box`: whether the Browser Box is on for this server and what it would run on
    /// (`HerdrWorkspace/src/browser_box/setup.rs`, the same as `service browser status`).
    struct BrowserBoxServer: Decodable, Equatable, Sendable {
        enum Diagnosis: String, Decodable, Equatable, Sendable {
            case ready
            case rootfulConsentRequired = "rootful_consent_required"
            case permissionDenied = "permission_denied"
            case daemonNotRunning = "daemon_not_running"
            case notInstalled = "not_installed"
            case unsupportedRuntime = "unsupported_runtime"
            case unavailable
        }

        let enabled: Bool
        /// `docker`, `podman` or `apple-container`; nil when no container runtime was found.
        let runtime: String?
        /// nil when the runtime's daemon did not answer (or there is none).
        let rootless: Bool?
        let daemon: String?
        let dockerTarget: String?
        let workspaceData: String?
        let legacyRecovery: Bool
        /// nil when boxes are isolated; otherwise the server's reason they can't be.
        let isolationProblem: String?
        let image: String?
        /// What to install when no runtime was found, in the server's command-line words.
        let install: String?
        /// Structured diagnostic category (`permission_denied`, `daemon_not_running`, `not_installed`, `rootful_consent_required`, `ready`, etc.).
        let diagnosis: Diagnosis
        /// Workspace OS user reported by the server, when available.
        let user: String?
        /// Validated local Unix socket path probed by the server, when applicable.
        let socket: String?
        /// Host remediation command reported by the server, when applicable.
        let prepCommand: String?
        /// The id of the one bot that has the browser (nil: no main bot).
        let bot: String?
        /// Who has the browser; an older server, without `bot`, gives every bot a box.
        let holder: BrowserBoxHolder

        private enum Keys: String, CodingKey {
            case enabled, runtime, rootless, isolates, image, install, diagnosis, user, socket, bot, daemon
            case prepCommand = "prep_command"
            case dockerTarget = "docker_target"
            case workspaceData = "workspace_data"
            case legacyRecovery = "legacy_recovery"
        }

        init(from decoder: Decoder) throws {
            let c = try decoder.container(keyedBy: Keys.self)
            enabled = try c.decodeIfPresent(Bool.self, forKey: .enabled) ?? false
            runtime = try c.decodeIfPresent(String.self, forKey: .runtime)
            rootless = try c.decodeIfPresent(Bool.self, forKey: .rootless)
            daemon = try c.decodeIfPresent(String.self, forKey: .daemon)
            dockerTarget = try c.decodeIfPresent(String.self, forKey: .dockerTarget)
            workspaceData = try c.decodeIfPresent(String.self, forKey: .workspaceData)
            legacyRecovery = try c.decodeIfPresent(Bool.self, forKey: .legacyRecovery) ?? false
            image = try c.decodeIfPresent(String.self, forKey: .image)
            install = try c.decodeIfPresent(String.self, forKey: .install)
            user = try c.decodeIfPresent(String.self, forKey: .user)
            socket = try c.decodeIfPresent(String.self, forKey: .socket)
            prepCommand = try c.decodeIfPresent(String.self, forKey: .prepCommand)
            bot = try c.decodeIfPresent(String.self, forKey: .bot)
            holder = c.contains(.bot) ? .bot(bot) : .everyBot
            // `isolates` is `true`, or the sentence saying why the box can't be kept apart.
            if (try? c.decodeIfPresent(Bool.self, forKey: .isolates)) == true {
                isolationProblem = nil
            } else if let why = try? c.decodeIfPresent(String.self, forKey: .isolates) {
                isolationProblem = why
            } else {
                isolationProblem = runtime == nil ? "No container runtime is installed." : "This server can’t keep the box isolated."
            }
            if let explicit = try? c.decodeIfPresent(Diagnosis.self, forKey: .diagnosis) {
                diagnosis = explicit
            } else if runtime == nil {
                diagnosis = .notInstalled
            } else if isolationProblem == nil {
                diagnosis = rootless == false && !enabled ? .rootfulConsentRequired : .ready
            } else if runtime == "podman" || runtime == "apple-container" {
                diagnosis = .unsupportedRuntime
            } else if let problem = isolationProblem?.lowercased(),
                      problem.contains("permission denied") || problem.contains("permission") {
                diagnosis = .permissionDenied
            } else if let problem = isolationProblem?.lowercased(),
                      problem.contains("not running") || problem.contains("start docker") {
                diagnosis = .daemonNotRunning
            } else {
                diagnosis = .unavailable
            }
        }

        /// Docker or Podman running as root: turning on needs the person's yes (`allow_rootful`).
        var rootful: Bool { runtime != nil && rootless == false }
        var canTurnOn: Bool { runtime != nil && isolationProblem == nil }

        var runtimeLabel: String? {
            guard let runtime else { return nil }
            let name = switch runtime {
            case "docker": "Docker"
            case "podman": "Podman"
            case "apple-container": "Apple container"
            default: runtime
            }
            return rootful ? "\(name) (runs as root)" : name
        }

        /// The install hint in the app's words (the server's ends with "then run this again").
        var installAdvice: String? { install.map(BrowserBox.inAppWords) }
    }

    /// `GET /api/browser-box/bot`: only who has the browser. A server without the route (it answers 404, or
    /// 405 while only giving is there) is asked the full status instead; one without that either has no
    /// one-browser rule: every bot has the Desktop tab, as before.
    func browserBoxHolder() async throws -> BrowserBoxHolder {
        let (data, status) = try await raw(request("/api/browser-box/bot", method: "GET", body: nil))
        if status == 404 || status == 405 { return try await browserBoxServer()?.holder ?? .everyBot }
        guard (200..<300).contains(status) else { throw Self.failure(status: status, body: data) }
        return try JSONDecoder().decode(HolderOnly.self, from: data).holder
    }

    private struct HolderOnly: Decodable {
        let holder: BrowserBoxHolder
        private enum Keys: String, CodingKey { case bot }
        init(from decoder: Decoder) throws {
            let c = try decoder.container(keyedBy: Keys.self)
            holder = c.contains(.bot) ? .bot(try c.decodeIfPresent(String.self, forKey: .bot)) : .everyBot
        }
    }

    /// nil when the server has no such route (older than workspace server 0.2.60).
    func browserBoxServer() async throws -> BrowserBoxServer? {
        let (data, status) = try await raw(request("/api/browser-box", method: "GET", body: nil))
        if status == 404 { return nil }
        guard (200..<300).contains(status) else { throw Self.failure(status: status, body: data) }
        return try JSONDecoder().decode(BrowserBoxServer.self, from: data)
    }

    /// `POST /api/browser-box/bot`: the person chooses which bot holds the browser (`nil`: back to the main bot). The
    /// server accepts it only with the workspace token, the app's own; bots cannot move the browser.
    func setBrowserBoxHolder(bot: String?) async throws -> BrowserBoxServer {
        let body = try JSONSerialization.data(withJSONObject: ["bot": bot.map { $0 as Any } ?? NSNull()])
        let (data, status) = try await raw(request("/api/browser-box/bot", method: "POST", body: body))
        if status == 404, (try? JSONSerialization.jsonObject(with: data)) == nil { throw BrowserBox.Failure.notOnServer }
        guard (200..<300).contains(status) else { throw Self.failure(status: status, body: data) }
        return try JSONDecoder().decode(BrowserBoxServer.self, from: data)
    }

    /// Turns the box on (pulling its image can take minutes) or off (stops every running box). A refusal is a 409
    /// carrying the server's reason (`HerdrClient.Failure.http`).
    func setBrowserBox(enabled: Bool, approvedDaemon: String?) async throws -> BrowserBoxServer {
        var fields: [String: Any] = ["enabled": enabled, "allow_rootful": approvedDaemon != nil]
        if let approvedDaemon { fields["daemon"] = approvedDaemon }
        let body = try JSONSerialization.data(withJSONObject: fields)
        let (data, status) = try await raw(request("/api/browser-box", method: "POST", body: body, timeout: BrowserBox.startSeconds))
        if status == 404 { throw BrowserBox.Failure.notOnServer }
        guard (200..<300).contains(status) else { throw Self.failure(status: status, body: data) }
        return try JSONDecoder().decode(BrowserBoxServer.self, from: data)
    }
}

extension BrowserBox {
    /// The server's refusals and hints are written for `swarmhub-herdr service browser enable`; in the app the person
    /// turns the box on with the switch instead of running a command again.
    static func inAppWords(_ text: String) -> String {
        text.replacingOccurrences(of: "then run this again", with: "then turn the Browser Box on here")
    }

    /// The server's refusal of rootful Docker without `allow_rootful` (`setup.rs`, `rootful_refusal`).
    static func isRootfulRefusal(_ text: String) -> Bool { text.contains("--allow-rootful") }
}
