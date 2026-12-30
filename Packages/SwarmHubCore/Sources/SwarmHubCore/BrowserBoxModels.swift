import Foundation
#if canImport(FoundationNetworking)
import FoundationNetworking
#endif

/// State of a bot's Browser Box container on the workspace server.
public enum BrowserBoxState: Equatable, Sendable {
    case off, stopped, starting, running, stopping
    /// A state a newer server sends that this app does not know.
    case unknown(String)
    /// The server has no Browser Box routes (an older SwarmHub): its 404 has no body.
    case unavailable
    /// The server has the routes but not this bot: its 404 carries the bridge's JSON error.
    case unknownBot

    public init(server: String) {
        switch server {
        case "off": self = .off
        case "stopped": self = .stopped
        case "starting": self = .starting
        case "running": self = .running
        case "stopping": self = .stopping
        default: self = .unknown(server)
        }
    }

    public var label: String {
        switch self {
        case .off: SwarmHubL10n.tr("Off on this server")
        case .stopped: SwarmHubL10n.tr("Stopped")
        case .starting: SwarmHubL10n.tr("Starting…")
        case .running: SwarmHubL10n.tr("Running")
        case .stopping: SwarmHubL10n.tr("Stopping…")
        case .unknown(let state): state.capitalized
        case .unavailable: SwarmHubL10n.tr("Browser Box isn’t available on this server.")
        case .unknownBot: SwarmHubL10n.tr("This bot isn’t set up on this server yet.")
        }
    }

    /// Whether a person can start the box (or watch it) from here.
    public var canOpen: Bool { [.stopped, .running, .starting].contains(self) }
}

/// The box's status returned by `GET /api/browser-boxes/{bot}`.
public struct BrowserBoxStatus: Equatable, Sendable, Decodable {
    public let state: BrowserBoxState
    public let note: String?
    public let canResume: Bool
    /// Stream protocols advertised by the server (e.g. `["vnc", "h264"]`).
    /// When omitted by older servers, treat as `["vnc"]`.
    public let streams: [String]?

    public init(state: BrowserBoxState, note: String? = nil, canResume: Bool = false, streams: [String]? = nil) {
        self.state = state
        self.note = note
        self.canResume = canResume
        self.streams = streams
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: WireKey.self)
        let rawState = try c.decodeWireIfPresent(String.self, "state") ?? ""
        state = BrowserBoxState(server: rawState)
        note = try c.decodeWireIfPresent(String.self, "note")
        canResume = (try c.decodeWireIfPresent(Bool.self, "can_resume", camel: "canResume")) == true
        streams = try c.decodeWireIfPresent([String].self, "streams")
    }

    /// Advertised stream protocols (`["vnc"]` when omitted by older servers).
    public var availableStreams: [String] { streams ?? ["vnc"] }

    /// Whether the server advertises the native H.264 stream.
    public var supportsH264: Bool { streams?.contains("h264") == true }
}

/// Request body for `POST /api/browser-boxes/{bot}`.
public struct BrowserBoxTicketRequest: Codable, Sendable, Equatable {
    public let control: Bool
    public let existingOnly: Bool?
    public let streamProtocol: String?

    public enum CodingKeys: String, CodingKey {
        case control
        case existingOnly = "existing_only"
        case streamProtocol = "protocol"
    }

    public init(control: Bool, existingOnly: Bool = false, protocol streamProtocol: String? = nil) {
        self.control = control
        self.existingOnly = existingOnly ? true : nil
        self.streamProtocol = streamProtocol
    }
}

/// Response body from `POST /api/browser-boxes/{bot}`.
public struct BrowserBoxTicketResponse: Codable, Sendable, Equatable {
    public let path: String?

    public init(path: String?) {
        self.path = path
    }
}

/// Response body from `POST /api/browser-boxes/{bot}/stop`.
public struct BrowserBoxStopResponse: Codable, Sendable, Equatable {
    public let state: String?

    public init(state: String?) {
        self.state = state
    }

    public var resolvedState: BrowserBoxState {
        BrowserBoxState(server: state ?? "stopped")
    }
}

/// Active handoff summary when the browser bot is waiting for a person to take over (e.g. CAPTCHA / login).
public struct BrowserBoxWaitingForPerson: Codable, Sendable, Equatable {
    public let sinceMs: Int64
    public let expiresAtMs: Int64?
    public let reason: String?
    public let tabIndex: Int?

    public enum CodingKeys: String, CodingKey {
        case sinceMs = "since_ms"
        case expiresAtMs = "expires_at_ms"
        case reason
        case tabIndex = "tab_index"
    }

    public init(sinceMs: Int64, expiresAtMs: Int64? = nil, reason: String? = nil, tabIndex: Int? = nil) {
        self.sinceMs = sinceMs
        self.expiresAtMs = expiresAtMs
        self.reason = reason
        self.tabIndex = tabIndex
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: WireKey.self)
        sinceMs = try c.decodeWireIfPresent(Int64.self, "since_ms", camel: "sinceMs") ?? 0
        expiresAtMs = try c.decodeWireIfPresent(Int64.self, "expires_at_ms", camel: "expiresAtMs")
        reason = try c.decodeWireIfPresent(String.self, "reason")
        tabIndex = try c.decodeWireIfPresent(Int.self, "tab_index", camel: "tabIndex")
    }

    public func encode(to encoder: Encoder) throws {
        var c = encoder.container(keyedBy: CodingKeys.self)
        try c.encode(sinceMs, forKey: .sinceMs)
        try c.encodeIfPresent(expiresAtMs, forKey: .expiresAtMs)
        try c.encodeIfPresent(reason, forKey: .reason)
        try c.encodeIfPresent(tabIndex, forKey: .tabIndex)
    }
}

/// Server-level Browser Box status returned by `GET /api/browser-box`.
public struct BrowserBoxServerStatus: Decodable, Sendable, Equatable {
    public let enabled: Bool
    public let bot: String?
    public let mode: String?
    public let runtime: String?
    public let rootless: Bool?
    public let waitingForPerson: BrowserBoxWaitingForPerson?

    public init(
        enabled: Bool = false,
        bot: String? = nil,
        mode: String? = nil,
        runtime: String? = nil,
        rootless: Bool? = nil,
        waitingForPerson: BrowserBoxWaitingForPerson? = nil
    ) {
        self.enabled = enabled
        self.bot = bot
        self.mode = mode
        self.runtime = runtime
        self.rootless = rootless
        self.waitingForPerson = waitingForPerson
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: WireKey.self)
        enabled = try c.decodeWireIfPresent(Bool.self, "enabled") ?? false
        bot = try c.decodeWireIfPresent(String.self, "bot")
        mode = try c.decodeWireIfPresent(String.self, "mode")
        runtime = try c.decodeWireIfPresent(String.self, "runtime")
        rootless = try c.decodeWireIfPresent(Bool.self, "rootless")
        waitingForPerson = try c.decodeWireIfPresent(
            BrowserBoxWaitingForPerson.self,
            "waiting_for_person",
            camel: "waitingForPerson"
        )
    }
}

/// Platform-agnostic URL, ticket validation, WebSocket header, and noVNC bundle helpers for Browser Box.
public enum BrowserBoxURL {
    /// How long a ticket request may take: it starts a stopped box, and a first start can pull the image and wait for
    /// Chrome (the bridge allows six minutes).
    public static let startSeconds: TimeInterval = 420

    /// The same for a box that already runs (`existing_only`): the bridge answers at once and starts nothing, so a longer
    /// silence is a dead connection and the screen asks again.
    public static let resumeSeconds: TimeInterval = 20

    /// How long stopping a running Browser Box container may take.
    public static let stopSeconds: TimeInterval = 240

    /// `/desktop/session/<43 URL-safe characters>`, exactly as the bridge issues it.
    public static func validTicketPath(_ path: String) -> Bool {
        let prefix = "/desktop/session/"
        guard path.hasPrefix(prefix) else { return false }
        let ticket = path.dropFirst(prefix.count)
        return ticket.count == 43 && ticket.unicodeScalars.allSatisfy {
            ("A"..."Z").contains($0) || ("a"..."z").contains($0) || ("0"..."9").contains($0) || $0 == "_" || $0 == "-"
        }
    }

    /// The screen's WebSocket on the app's current connection: ws for http, wss for https.
    public static func socketURL(path: String, base: URL) -> URL? {
        guard validTicketPath(path), var parts = URLComponents(url: base, resolvingAgainstBaseURL: false) else { return nil }
        parts.scheme = base.scheme?.lowercased() == "https" ? "wss" : "ws"
        parts.path = path
        parts.query = nil
        parts.fragment = nil
        return parts.url
    }

    /// WebSocket upgrade request for `/desktop/session/<ticket>` with matching `Origin` and `Host` headers
    /// required by the bridge on loopback (direct or SSH forward) and direct HTTPS (e.g. Tailscale Serve).
    public static func socketRequest(path: String, base: URL) -> URLRequest? {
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

    /// The bridge accepts the screen's WebSocket on its loopback address (directly or through an SSH forward)
    /// or over direct HTTPS (such as Tailscale Serve). Plain non-loopback HTTP is rejected.
    public static func screenReachable(_ base: URL) -> Bool {
        if ["127.0.0.1", "localhost"].contains(base.host?.lowercased() ?? "") { return true }
        return base.scheme?.lowercased() == "https" && !(base.host ?? "").isEmpty
    }

    /// Transforms the vendored noVNC ES module into a classic script publishing `window.swarmRFB` and `window.RFB`.
    public static func classicScript(fromModule module: String) -> String? {
        let trimmed = module.trimmingCharacters(in: .whitespacesAndNewlines)
        guard let range = trimmed.range(of: "export {", options: .backwards) else { return nil }
        let tail = trimmed[range.upperBound...].filter { !$0.isWhitespace }
        guard tail == "RFBasdefault};" || tail == "RFBasdefault}" else { return nil }
        let body = String(trimmed[..<range.lowerBound])
        let lines = body.split(separator: "\n", omittingEmptySubsequences: false)
        if lines.contains(where: { $0.hasPrefix("import ") || $0.hasPrefix("export ") }) || body.contains("import.meta") { return nil }
        return "window.swarmRFB = (async function(){\"use strict\";\n" + body + "\nwindow.RFB = RFB;\nreturn RFB;\n})();\n"
    }
}
