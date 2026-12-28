import Foundation
#if canImport(FoundationNetworking)
import FoundationNetworking
#endif

/// One machine that runs Herdr Core and the SwarmHub bridge. The app keeps a list of them (`UserDefaults`, as JSON)
/// and each Herdr bot is bound to one. The access token is never part of this record: it lives in the Keychain.
/// Foundation only, like `HerdrClient`, so the list, its migration and the tunnel also build on Linux.
struct HerdrServer: Codable, Hashable, Identifiable, Sendable {
    /// How the app reaches the bridge. The bridge answers on its own machine's loopback only, so `ssh` is that same
    /// loopback port carried here by a forward the app opens itself, and `address` is a forward someone else opened.
    enum Kind: String, Codable, CaseIterable, Sendable { case local, ssh, address }

    /// Transport preference for `.ssh` servers: direct Tailscale HTTPS with automatic SSH fallback, direct HTTPS only,
    /// or SSH tunnel only.
    enum TransportMode: String, Codable, CaseIterable, Sendable {
        case auto
        case directHTTPS
        case sshTunnel

        var label: String {
            switch self {
            case .auto: "Automatic (HTTPS, SSH fallback)"
            case .directHTTPS: "Direct HTTPS only"
            case .sshTunnel: "SSH tunnel only"
            }
        }
    }

    var id: String
    var name: String
    var kind: Kind
    /// `.address`: what the person typed. `.local` and `.ssh`: always `http://127.0.0.1:<port>`.
    var address: String
    /// `.ssh` only: the machine to log in to, the login name (empty: ssh's own configuration decides) and the path
    /// of a private key file (empty: ssh's own keys and agent). Only the path is kept, never the key.
    var sshHost = "", sshUser = "", sshKeyPath = ""
    /// `.ssh` only: optional direct HTTPS endpoint (e.g. `https://host.tail.ts.net:8444`), auto-populated from
    /// `/api/workspace` `remoteHosts` or derived from `.ts.net` `sshHost`.
    var directAddress: String? = nil
    /// `.ssh` only: transport routing mode (`.auto` by default for backwards compatibility).
    var transportMode: TransportMode = .auto

    /// The server an install had before there was a list; it keeps Keychain account `herdr` and the environment token.
    static let defaultID = "default"
    static let listKey = "herdrServers", defaultPort = 8787
    static func botKey(_ botID: UUID) -> String { "herdrServer.\(botID.uuidString.lowercased())" }

    /// Keep the typed endpoint in the saved record, including its SSH port for password and workspace identity.
    var sshEndpoint: SSHEndpoint? { SSHEndpoint(sshHost) }

    /// Keychain account of this server's access token.
    var keyAccount: String { id == Self.defaultID ? HerdrServerList.legacyKeyAccount : "\(HerdrServerList.legacyKeyAccount).\(id)" }
    var port: Int { HerdrClient.validatedBaseURL(address)?.port ?? Self.defaultPort }
    static func loopback(port: Int) -> String { "http://127.0.0.1:\(port)" }

    /// Validated direct non-loopback HTTPS base URL.
    static func validatedDirectHTTPSURL(_ raw: String) -> URL? {
        guard let url = HerdrClient.validatedBaseURL(raw),
              url.scheme?.lowercased() == "https",
              !HerdrClient.isLoopback(url) else { return nil }
        return url
    }

    /// Derives a direct HTTPS URL from `/api/workspace` `remoteHosts` or a `.ts.net` SSH host (`:8444`).
    static func derivedDirectHTTPSURL(remoteHosts: [String]? = nil, sshHost: String) -> URL? {
        for raw in remoteHosts ?? [] {
            let trimmed = raw.trimmingCharacters(in: .whitespacesAndNewlines)
            guard !trimmed.isEmpty else { continue }
            let candidate = trimmed.contains("://") ? trimmed : "https://\(trimmed)"
            if let url = validatedDirectHTTPSURL(candidate) { return url }
        }
        if let endpoint = SSHEndpoint(sshHost) {
            let host = endpoint.host.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
            if host.hasSuffix(".ts.net"), let url = validatedDirectHTTPSURL("https://\(host):8444") {
                return url
            }
        }
        return nil
    }

    /// The direct HTTPS base URL candidate for this `.ssh` server: explicit `directAddress` if valid,
    /// otherwise derived `https://<sshHost>:8444` when `sshHost` ends in `.ts.net`.
    var effectiveDirectURL: URL? {
        guard kind == .ssh else { return nil }
        if let directAddress, let url = Self.validatedDirectHTTPSURL(directAddress) { return url }
        return Self.derivedDirectHTTPSURL(sshHost: sshHost)
    }

    /// True when this `.ssh` server has a direct HTTPS endpoint and is allowed to use it (zero SSH tunnel cost).
    var usesDirectHTTPS: Bool {
        kind == .ssh && effectiveDirectURL != nil && transportMode != .sshTunnel
    }

    /// True when two snapshots refer to the same server endpoint, ignoring harmless metadata changes
    /// such as renaming the server, auto-populating `directAddress`, or changing transport preference.
    func matchesServerIdentity(_ other: HerdrServer) -> Bool {
        id == other.id && kind == other.kind && address == other.address
            && sshHost == other.sshHost && sshUser == other.sshUser && sshKeyPath == other.sshKeyPath
    }

    /// True when two snapshots target the same server endpoint, ignoring only auto-populating `directAddress` from blank.
    func matchesAfterAutoPopulate(_ other: HerdrServer) -> Bool {
        if self == other { return true }
        guard id == other.id, kind == other.kind, address == other.address,
              sshHost == other.sshHost, sshUser == other.sshUser, sshKeyPath == other.sshKeyPath,
              name == other.name, transportMode == other.transportMode else { return false }
        let lhs = directAddress?.trimmingCharacters(in: .whitespacesAndNewlines) ?? ""
        let rhs = other.directAddress?.trimmingCharacters(in: .whitespacesAndNewlines) ?? ""
        return lhs.isEmpty || rhs.isEmpty
    }

    /// "This Mac", "deploy@studio.example.com" or the typed address: where it is, under the name.
    var place: String {
        switch kind {
        case .local: port == Self.defaultPort ? "This Mac" : "This Mac, port \(port)"
        case .ssh: (sshUser.isEmpty ? "" : "\(sshUser)@") + sshHost + (port == Self.defaultPort ? "" : ", port \(port)")
        case .address: address
        }
    }

    enum CodingKeys: CodingKey { case id, name, kind, address, sshHost, sshUser, sshKeyPath, directAddress, transportMode }
    init(id: String, name: String, kind: Kind, address: String, sshHost: String = "", sshUser: String = "", sshKeyPath: String = "",
         directAddress: String? = nil, transportMode: TransportMode = .auto) {
        self.id = id; self.name = name; self.kind = kind; self.address = address
        self.sshHost = sshHost; self.sshUser = sshUser; self.sshKeyPath = sshKeyPath
        let trimmedDirect = directAddress?.trimmingCharacters(in: .whitespacesAndNewlines) ?? ""
        self.directAddress = trimmedDirect.isEmpty ? nil : trimmedDirect
        self.transportMode = transportMode
    }
    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        id = try c.decode(String.self, forKey: .id); name = try c.decode(String.self, forKey: .name)
        address = try c.decode(String.self, forKey: .address)
        // A kind written by a newer build reads as a plain address rather than losing the whole list.
        kind = (try? c.decode(Kind.self, forKey: .kind)) ?? .address
        sshHost = try c.decodeIfPresent(String.self, forKey: .sshHost) ?? ""; sshUser = try c.decodeIfPresent(String.self, forKey: .sshUser) ?? ""
        sshKeyPath = try c.decodeIfPresent(String.self, forKey: .sshKeyPath) ?? ""
        directAddress = try c.decodeIfPresent(String.self, forKey: .directAddress).flatMap {
            let trimmed = $0.trimmingCharacters(in: .whitespacesAndNewlines)
            return trimmed.isEmpty ? nil : trimmed
        }
        transportMode = (try? c.decodeIfPresent(TransportMode.self, forKey: .transportMode)) ?? .auto
    }
}

/// The saved list and what stands in for it before one is saved.
enum HerdrServerList {
    /// `UserDefaults` key of the single bridge address an install had before the list, and its Keychain account.
    static let legacyAddressKey = "herdrBaseURL", legacyKeyAccount = "herdr"

    /// The saved servers. With none saved there is still one: the address this install used before the list (so its
    /// bots keep working without a visible migration), or this Mac's own bridge on a fresh install.
    static func servers(json: String?, legacyAddress: String?) -> [HerdrServer] {
        if let data = json?.data(using: .utf8), let saved = try? JSONDecoder().decode([HerdrServer].self, from: data), !saved.isEmpty { return saved }
        if let legacyAddress, !legacyAddress.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
            return [HerdrServer(id: HerdrServer.defaultID, name: "Herdr", kind: .address, address: legacyAddress)]
        }
        return [HerdrServer(id: HerdrServer.defaultID, name: "This Mac", kind: .local, address: HerdrServer.loopback(port: HerdrServer.defaultPort))]
    }

    static func json(_ servers: [HerdrServer]) -> String {
        let encoder = JSONEncoder(); encoder.outputFormatting = [.sortedKeys]
        return (try? encoder.encode(servers)).flatMap { String(data: $0, encoding: .utf8) } ?? "[]"
    }

    /// The server a bot is bound to: its saved choice while that server exists, otherwise the first one.
    static func server(bound id: String?, in servers: [HerdrServer]) -> HerdrServer? { servers.first { $0.id == id } ?? servers.first }

    /// A short id for a new server; it becomes part of a Keychain account name and a `UserDefaults` value.
    static func newID() -> String { String(UUID().uuidString.replacingOccurrences(of: "-", with: "").lowercased().prefix(12)) }

    /// Where the bridge's own start script keeps its token (`HerdrWorkspace/dev/start-local.sh`), under a home folder.
    static let tokenFile = ".config/swarmhub-herdr/token"
    /// The same file as a remote shell finds it.
    static let remoteTokenCommand = "cat \"${XDG_CONFIG_HOME:-$HOME/.config}/swarmhub-herdr/token\""

    /// This machine's bridge token, read from the file its start script wrote, when the bridge runs here.
    static func localToken(homes: [String]) -> String {
        for home in homes {
            let path = (home as NSString).appendingPathComponent(tokenFile)
            if let text = try? String(contentsOfFile: path, encoding: .utf8) {
                let token = text.trimmingCharacters(in: .whitespacesAndNewlines)
                if !token.isEmpty { return token }
            }
        }
        return ""
    }
}

/// What the setup window and Settings collect for one server before anything is saved.
struct HerdrServerDraft: Equatable, Sendable {
    var kind = HerdrServer.Kind.local
    var name = ""
    /// `.address` only.
    var address = ""
    /// `.local` and `.ssh`: the port on the bridge’s machine.
    var port = String(HerdrServer.defaultPort)
    var sshDestination = "", sshKeyPath = ""
    /// `.ssh` only: optional direct HTTPS URL and transport mode.
    var directAddress = ""
    var transportMode = HerdrServer.TransportMode.auto
    /// The access token; empty reads it from the bridge's own file (this Mac, or the server over ssh).
    var key = ""

    init(kind: HerdrServer.Kind = .local) { self.kind = kind }
    init(server: HerdrServer) {
        kind = server.kind; name = server.name; address = server.address; port = String(server.port)
        sshDestination = server.sshUser.isEmpty ? server.sshHost : "\(server.sshUser)@\(server.sshHost)"
        sshKeyPath = server.sshKeyPath
        directAddress = server.directAddress ?? ""
        transportMode = server.transportMode
    }

    var typedKey: String { key.trimmingCharacters(in: .whitespacesAndNewlines) }
    private var portNumber: Int? { Int(port.trimmingCharacters(in: .whitespaces)).flatMap { (1...65535).contains($0) ? $0 : nil } }

    /// Accept the usual Terminal spelling when pasted, but only extract a single SSH destination.
    private var sshLogin: (host: String, user: String)? {
        var target = sshDestination.trimmingCharacters(in: .whitespacesAndNewlines)
        if target.hasPrefix("ssh ") { target = String(target.dropFirst(4)).trimmingCharacters(in: .whitespaces) }
        let parts = target.components(separatedBy: "@")
        guard parts.count <= 2, let host = parts.last, SSHEndpoint(host) != nil else { return nil }
        if parts.count == 1 { return (host, "") }
        let user = parts[0]
        guard !user.isEmpty, HerdrTunnel.isSafe(user: user) else { return nil }
        return (host, user)
    }

    /// One plain line for the first thing that is missing or wrong; nil when Test can run.
    var problem: String? {
        switch kind {
        case .local: return portNumber == nil ? "The port is a number from 1 to 65535. It is 8787 unless you changed it." : nil
        case .ssh:
            guard let login = sshLogin else { return "Enter a server name, IP address, or user@server." }
            guard portNumber != nil else { return "The port is a number from 1 to 65535. It is 8787 unless you changed it." }
            let trimmedDirect = directAddress.trimmingCharacters(in: .whitespacesAndNewlines)
            if !trimmedDirect.isEmpty && HerdrServer.validatedDirectHTTPSURL(trimmedDirect) == nil {
                return "Enter a direct HTTPS address, for example https://my-server.ts.net:8444."
            }
            if transportMode == .directHTTPS,
               trimmedDirect.isEmpty && HerdrServer.derivedDirectHTTPSURL(sshHost: login.host) == nil {
                return "Direct HTTPS requires a direct HTTPS address or a .ts.net server."
            }
            return nil
        case .address:
            if address.trimmingCharacters(in: .whitespaces).isEmpty { return "Enter the address, for example http://127.0.0.1:8787." }
            return HerdrClient.validatedBaseURL(address) == nil ? HerdrClient.Failure.invalidURL.errorDescription : nil
        }
    }

    /// The record this draft saves as; nil while `problem` is set.
    func server(id: String) -> HerdrServer? {
        guard problem == nil else { return nil }
        let typed = name.trimmingCharacters(in: .whitespacesAndNewlines)
        switch kind {
        case .local:
            return HerdrServer(id: id, name: typed.isEmpty ? "This Mac" : typed, kind: .local, address: HerdrServer.loopback(port: portNumber ?? HerdrServer.defaultPort))
        case .ssh:
            guard let login = sshLogin else { return nil }
            let trimmedDirect = directAddress.trimmingCharacters(in: .whitespacesAndNewlines)
            let normalizedDirect = trimmedDirect.isEmpty ? nil : HerdrServer.validatedDirectHTTPSURL(trimmedDirect)?.absoluteString
            return HerdrServer(id: id, name: typed.isEmpty ? login.host : typed, kind: .ssh, address: HerdrServer.loopback(port: portNumber ?? HerdrServer.defaultPort),
                               sshHost: login.host, sshUser: login.user, sshKeyPath: sshKeyPath.trimmingCharacters(in: .whitespaces),
                               directAddress: normalizedDirect, transportMode: transportMode)
        case .address:
            guard let url = HerdrClient.validatedBaseURL(address) else { return nil }
            return HerdrServer(id: id, name: typed.isEmpty ? (url.host ?? "Herdr") : typed, kind: .address, address: url.absoluteString)
        }
    }
}

/// Which machine a server is, however its place was typed: an ssh alias and the user@address it stands for resolve
/// alike through ssh's own configuration (`ssh -G` with the tunnel's own options; it reads the config and connects
/// nowhere). A different jump host, proxy command or host-key alias counts as a different machine.
struct HerdrMachineIdentity: Equatable, Sendable {
    let kind: HerdrServer.Kind
    let host: String, user: String, sshPort: Int
    let bridgePort: Int
    var proxyJump = "", proxyCommand = "", hostKeyAlias = ""

    /// How long `ssh -G` may take (a `Match exec` or canonicalisation can hang): past it, the machines count as different.
    static let timeout: Duration = .seconds(3)

    static func resolve(_ server: HerdrServer) -> HerdrMachineIdentity? {
        switch server.kind {
        case .local: return .init(kind: .local, host: "", user: "", sshPort: 0, bridgePort: server.port)
        case .address:
            guard let url = HerdrClient.validatedBaseURL(server.address) else { return nil }
            return .init(kind: .address, host: (url.host ?? "").lowercased(), user: "", sshPort: 0, bridgePort: server.port)
        case .ssh:
            guard let endpoint = server.sshEndpoint, let options = HerdrTunnel.options(for: server) else { return nil }
            guard let config = run(HerdrTunnel.program, ["-G"] + options + ["--", endpoint.host], timeout: timeout) else { return nil }
            return parse(config, bridgePort: server.port)
        }
    }

    /// The `hostname`, `user`, `port`, `proxyjump`, `proxycommand` and `hostkeyalias` lines of `ssh -G`.
    static func parse(_ config: String, bridgePort: Int) -> HerdrMachineIdentity? {
        let wanted: Set<String> = ["hostname", "user", "port", "proxyjump", "proxycommand", "hostkeyalias"]
        var values: [String: String] = [:]
        for line in config.split(whereSeparator: \.isNewline) {
            let parts = line.split(separator: " ", maxSplits: 1).map(String.init)
            if parts.count == 2, wanted.contains(parts[0]), values[parts[0]] == nil { values[parts[0]] = parts[1] }
        }
        guard let host = values["hostname"], !host.isEmpty else { return nil }
        return .init(kind: .ssh, host: host.lowercased(), user: values["user"] ?? "", sshPort: Int(values["port"] ?? "") ?? 22, bridgePort: bridgePort,
                     proxyJump: values["proxyjump"] ?? "", proxyCommand: values["proxycommand"] ?? "", hostKeyAlias: values["hostkeyalias"] ?? "")
    }

    /// Both servers' identities, resolved off the caller's thread; nil when that takes longer than `timeout`.
    static func resolve(_ servers: [HerdrServer], with resolve: @escaping @Sendable (HerdrServer) -> HerdrMachineIdentity?,
                        timeout: Duration = timeout) async -> [HerdrMachineIdentity?]? {
        final class Once: @unchecked Sendable {
            private let lock = NSLock(); private var done = false
            func take() -> Bool { lock.lock(); defer { lock.unlock() }; if done { return false }; done = true; return true }
        }
        let seconds = Double(timeout.components.seconds) + Double(timeout.components.attoseconds) / 1e18
        return await withCheckedContinuation { continuation in
            let once = Once()
            DispatchQueue.global(qos: .userInitiated).async {
                let found = servers.map(resolve)
                if once.take() { continuation.resume(returning: found) }
            }
            DispatchQueue.global().asyncAfter(deadline: .now() + seconds) { if once.take() { continuation.resume(returning: nil) } }
        }
    }

    private static func run(_ program: String, _ arguments: [String], timeout: Duration) -> String? {
        let process = Process(), out = Pipe()
        process.executableURL = URL(fileURLWithPath: program); process.arguments = arguments
        process.standardOutput = out; process.standardError = FileHandle.nullDevice; process.standardInput = FileHandle.nullDevice
        do { try process.run() } catch { return nil }
        let seconds = Double(timeout.components.seconds) + Double(timeout.components.attoseconds) / 1e18
        DispatchQueue.global().asyncAfter(deadline: .now() + seconds) { if process.isRunning { process.terminate() } }
        let data = out.fileHandleForReading.readDataToEndOfFile()
        process.waitUntilExit()
        return process.terminationStatus == 0 ? String(data: data, encoding: .utf8) : nil
    }
}

/// The SSH endpoint and the workspace's HTTP port are independent. Bare IPv6 addresses have no port suffix.
struct SSHEndpoint {
    let host: String
    let port: UInt16?

    init?(_ text: String) {
        guard HerdrTunnel.isSafe(host: text) else { return nil }
        let suffix: Substring
        if text.hasPrefix("[") {
            guard let close = text.firstIndex(of: "]") else { return nil }
            let enclosed = text[text.index(after: text.startIndex)..<close]
            guard enclosed.contains(":"), !enclosed.contains("[") else { return nil }
            host = String(enclosed)
            suffix = text.suffix(from: text.index(after: close))
        } else {
            guard !text.contains("["), !text.contains("]") else { return nil }
            if let colon = text.firstIndex(of: ":"), colon == text.lastIndex(of: ":") {
                host = String(text[..<colon])
                suffix = text[colon...]
            } else {
                host = text
                suffix = ""
            }
        }
        guard HerdrTunnel.isSafe(host: host) else { return nil }
        if suffix.isEmpty {
            port = nil
        } else {
            let digits = suffix.dropFirst()
            guard suffix.first == ":", digits.allSatisfy({ $0.isASCII && $0.isNumber }),
                  let number = UInt16(digits), number > 0 else { return nil }
            port = number
        }
    }
}

/// The port forward to an `.ssh` server: `ssh -N -L 127.0.0.1:<port>:127.0.0.1:<port>`, a child process of the app.
/// ssh is the system's own, so the person's `~/.ssh/config`, agent and known hosts all apply; the app adds nothing
/// to them and never reads a key. Batch mode: a key that needs a passphrase must already be in the agent, because a
/// background process has nowhere to ask for one.
enum HerdrTunnel {
    static let program = "/usr/bin/ssh"
    static let forwardReady = "SWARMHUB_SSH_FORWARD_READY"
    /// The person's own home folder, where ssh itself looks, whatever folder a development launch calls home.
    static var realHome: String { getpwuid(getuid()).flatMap { $0.pointee.pw_dir.map { String(cString: $0) } } ?? NSHomeDirectory() }

    /// A host or login that cannot be mistaken for an ssh option or carry a second argument.
    static func isSafe(host: String) -> Bool {
        !host.isEmpty && !host.hasPrefix("-") && host.unicodeScalars.allSatisfy { $0.isASCII && (CharacterSet.alphanumerics.contains($0) || ".-_:[]%".unicodeScalars.contains($0)) }
    }
    static func isSafe(user: String) -> Bool {
        user.isEmpty || (!user.hasPrefix("-") && user.unicodeScalars.allSatisfy { $0.isASCII && (CharacterSet.alphanumerics.contains($0) || ".-_".unicodeScalars.contains($0)) })
    }

    /// The options every ssh call of the app shares. A server seen for the first time is trusted once and remembered
    /// (as answering "yes" would); a server whose key later changes is refused.
    static func options(for server: HerdrServer, home: String = HerdrTunnel.realHome) -> [String]? {
        guard server.kind == .ssh, let endpoint = server.sshEndpoint, isSafe(user: server.sshUser) else { return nil }
        var arguments = ["-o", "BatchMode=yes", "-o", "StrictHostKeyChecking=accept-new", "-o", "ConnectTimeout=15",
                         "-o", "ServerAliveInterval=15", "-o", "ServerAliveCountMax=2", "-o", "TCPKeepAlive=yes"]
        if let port = endpoint.port { arguments += ["-p", String(port)] }
        if !server.sshKeyPath.isEmpty {
            let path = server.sshKeyPath.hasPrefix("~/") ? (home as NSString).appendingPathComponent(String(server.sshKeyPath.dropFirst(2))) : server.sshKeyPath
            arguments += ["-i", path, "-o", "IdentitiesOnly=yes"]
        }
        if !server.sshUser.isEmpty { arguments += ["-l", server.sshUser] }
        return arguments
    }

    /// `ssh -N -L …` binds to loopback here and exits when it cannot bind the requested port.
    static func forwardArguments(for server: HerdrServer, localPort: Int? = nil, home: String = HerdrTunnel.realHome) -> [String]? {
        guard let endpoint = server.sshEndpoint, let options = options(for: server, home: home) else { return nil }
        let port = server.port
        // Keep the listener on this process, and get an acknowledgement from ssh after it binds the port.
        return ["-N", "-L", "127.0.0.1:\(localPort ?? port):127.0.0.1:\(port)", "-o", "ExitOnForwardFailure=yes",
                "-S", "none", "-o", "PermitLocalCommand=yes", "-o", "LocalCommand=/bin/echo \(forwardReady)"]
            + options + ["--", endpoint.host]
    }

    /// One command on the server (reading the bridge's token file), its output trimmed.
    static func commandArguments(for server: HerdrServer, command: String, home: String = HerdrTunnel.realHome) -> [String]? {
        guard let endpoint = server.sshEndpoint, let options = options(for: server, home: home) else { return nil }
        return options + ["--", endpoint.host, command]
    }

    /// The last line ssh wrote before it gave up, without the "Warning: Permanently added" notice.
    static func reason(_ stderr: String) -> String {
        let lines = stderr.split(whereSeparator: \.isNewline).map { $0.trimmingCharacters(in: .whitespaces) }
            .filter { !$0.isEmpty && !$0.hasPrefix("Warning: Permanently added") }
        return lines.last ?? "ssh ended without saying why."
    }

    static func cannotBind(_ port: Int, stderr: String) -> Bool {
        let message = "cannot listen to port: \(port)"
        return stderr.split(whereSeparator: \.isNewline).contains { $0 == message || $0.hasSuffix(": " + message) }
    }

    enum Failure: LocalizedError, Equatable {
        case notSSH, ended(String), timedOut
        var errorDescription: String? {
            switch self {
            case .notSSH: "This server is not reached over SSH."
            case .ended(let line): "The SSH connection did not open: \(line)"
            case .timedOut: "The SSH connection did not open in time."
            }
        }
    }

    /// Only OpenSSH authentication failures that permit a password should open the sign-in form.
    static func offersPassword(_ error: Error) -> Bool {
        guard case .ended(let line) = error as? Failure,
              let methods = line.range(of: #"Permission denied \(([a-zA-Z0-9@.,_-]+)\)\.?$"#, options: .regularExpression) else { return false }
        let offered = line[methods].split(whereSeparator: { "(),. ".contains($0) })
        return offered.contains("password") || offered.contains("keyboard-interactive")
    }

    /// Runs a setup command on the server. A file on stdin can carry a verified service binary.
    static func run(_ command: String, on server: HerdrServer, password: String? = nil, timeout: Duration = .seconds(30),
                    standardInput: FileHandle = .nullDevice) async throws -> String {
        guard let arguments = commandArguments(for: server, command: command) else { throw Failure.notSSH }
        final class Running: @unchecked Sendable { let process = Process() }
        let running = Running(), out = Pipe(), err = Pipe()
        running.process.executableURL = URL(fileURLWithPath: program); running.process.arguments = arguments
        let input = try password.map(SSHPasswordInput.init(password:))
        input?.configure(running.process, arguments: arguments)
        defer { withExtendedLifetime(input) {} }
        running.process.standardInput = standardInput; running.process.standardOutput = out; running.process.standardError = err
        let limit = Task { try await Task.sleep(for: timeout); if running.process.isRunning { kill(running.process.processIdentifier, SIGKILL) } }
        defer { limit.cancel() }
        return try await withCheckedThrowingContinuation { continuation in
            running.process.terminationHandler = { finished in
                let text = String(data: out.fileHandleForReading.readDataToEndOfFile(), encoding: .utf8) ?? ""
                let problem = String(data: err.fileHandleForReading.readDataToEndOfFile(), encoding: .utf8) ?? ""
                if finished.terminationStatus == 0 { continuation.resume(returning: text.trimmingCharacters(in: .whitespacesAndNewlines)) }
                else { continuation.resume(throwing: Failure.ended(reason(problem))) }
            }
            do { try running.process.run() } catch { running.process.terminationHandler = nil; continuation.resume(throwing: Failure.ended(error.localizedDescription)) }
        }
    }
}

/// Process-wide PID tracker so child `ssh -N -L` forwards are reaped on `atexit` even if
/// `NSApplication.willTerminateNotification` is bypassed (CLI exit, test teardown, or `deinit`).
private final class HerdrTunnelPIDRegistry: @unchecked Sendable {
    static let shared = HerdrTunnelPIDRegistry()
    private let lock = NSLock()
    private var pids: Set<pid_t> = []
    private var registeredExitHook = false

    func register(_ pid: pid_t) {
        guard pid > 0 else { return }
        let shouldInstall: Bool = lock.withLock {
            pids.insert(pid)
            if !registeredExitHook {
                registeredExitHook = true
                return true
            }
            return false
        }
        if shouldInstall {
            atexit { HerdrTunnelPIDRegistry.shared.killAll() }
        }
    }

    func unregister(_ pid: pid_t) {
        guard pid > 0 else { return }
        lock.withLock { _ = pids.remove(pid) }
    }

    func killAll() {
        let active = lock.withLock { () -> [pid_t] in
            let current = Array(pids)
            pids.removeAll()
            return current
        }
        for pid in active where pid > 0 {
            kill(pid, SIGKILL)
        }
    }
}

/// Counts failures for one listener. An HTTP response means the forward is reachable.
struct HerdrTunnelHealth {
    private var consecutiveStalls = 0
    private var lastRecycle: ContinuousClock.Instant?

    mutating func answered() { consecutiveStalls = 0 }

    mutating func stalled(at now: ContinuousClock.Instant) -> Bool {
        consecutiveStalls = min(consecutiveStalls + 1, 2)
        return consecutiveStalls == 2 && lastRecycle.map { now - $0 >= .seconds(15) } != false
    }

    mutating func recycled(at now: ContinuousClock.Instant) {
        consecutiveStalls = 0
        lastRecycle = now
    }
}

/// The app's open forwards, one per `.ssh` server. `ensure` is called before every request to such a server
/// (`HerdrClient.prepare`): it returns at once while the forward is up, and opens it again when ssh has ended (the
/// Mac slept, the network changed). Nothing here is saved; closing the app closes its forwards.
final class HerdrTunnels: @unchecked Sendable {
    struct PortBindFailure: Error { let line: String }

    /// What ssh last wrote, kept short.
    private final class Tail: @unchecked Sendable {
        private let lock = NSLock(); private var text = ""
        func add(_ data: Data) {
            lock.withLock { text = String((text + String(decoding: data, as: UTF8.self)).suffix(2_000)) }
        }
        func watch(_ pipe: Pipe) {
            pipe.fileHandleForReading.readabilityHandler = { handle in
                let data = handle.availableData
                if data.isEmpty { handle.readabilityHandler = nil } else { self.add(data) }
            }
        }
        var value: String { lock.withLock { text } }
    }
    private struct Entry { var process: Process; var arguments: [String]; var ready: Bool }
    private let lock = NSLock()
    private var entries: [String: Entry] = [:]
    /// One opening at a time per server: several requests may ask at once.
    private var opening: [String: Task<Int, Error>] = [:]
    /// One recovery at a time per server so concurrent connection drops don't thrash a fresh tunnel.
    private var recovering: [String: (id: UUID, task: Task<Int, Error>)] = [:]
    private var health: [String: HerdrTunnelHealth] = [:]
    private let isPortFree: @Sendable (Int) -> Bool

    init(isPortFree: @escaping @Sendable (Int) -> Bool = HerdrTunnels.isFree) {
        self.isPortFree = isPortFree
    }

    deinit {
        closeAll()
    }
    private struct Login: Hashable {
        let host: String
        let user: String
        init(_ server: HerdrServer) { host = server.sshHost; user = server.sshUser }
    }
    private var passwords: [Login: String] = [:]

    func password(for server: HerdrServer) -> String? { lock.withLock { passwords[Login(server)] } }

    func forgetPassword(for server: HerdrServer) { lock.withLock { passwords[Login(server)] = nil } }

    func signIn(to server: HerdrServer, password: String) async throws {
        _ = try await HerdrTunnel.run("true", on: server, password: password)
        try Task.checkCancellation()
        lock.withLock { passwords[Login(server)] = password }
    }

    private func discardRejected(_ attempted: String?, for server: HerdrServer, error: Error) {
        guard let attempted, HerdrTunnel.offersPassword(error) else { return }
        lock.withLock {
            if passwords[Login(server)] == attempted { passwords[Login(server)] = nil }
        }
    }

    func readToken(on server: HerdrServer) async throws -> String {
        let attempted = password(for: server)
        do { return try await HerdrTunnel.run(HerdrServerList.remoteTokenCommand, on: server, password: attempted) }
        catch { discardRejected(attempted, for: server, error: error); throw error }
    }

    private var forwardPorts: [String: Int] = [:]

    /// Each SSH server gets its own local listener, including when several bridges use 8787.
    func forwardPort(for server: HerdrServer, avoiding configuredPorts: Set<Int>) throws -> Int {
        try lock.withLock {
            try forwardPorts[server.id] ?? pickPort(for: server, avoiding: configuredPorts)
        }
    }

    // Call while holding the lock. SSH claims the actual listener, so a retry must probe a different port.
    private func pickPort(for server: HerdrServer, avoiding configuredPorts: Set<Int>, replacing failedPort: Int? = nil) throws -> Int {
        let used = configuredPorts.union(forwardPorts.values)
        let candidates = (49152...65535).lazy.filter { $0 != failedPort && !used.contains($0) }
        let preferred = server.port != failedPort && !used.contains(server.port) ? server.port : nil
        let port = preferred.flatMap { isPortFree($0) ? $0 : nil }
            ?? (failedPort == nil ? candidates.prefix(20).first(where: isPortFree) : candidates.first(where: isPortFree))
            ?? (failedPort == nil ? preferred ?? candidates.first : nil)
        guard let port else { throw HerdrTunnel.Failure.ended("No local port is available for the SSH connection.") }
        forwardPorts[server.id] = port
        return port
    }

    /// True while this server's forward is the app's own running ssh.
    func isOpen(_ id: String) -> Bool { lock.withLock { entries[id].map { $0.process.isRunning && $0.ready } ?? false } }

    /// True when `ensure` has nothing to wait for: the forward is open and is not being replaced.
    func isConnected(_ id: String) -> Bool {
        lock.withLock {
            guard opening[id] == nil, recovering[id] == nil, let entry = entries[id] else { return false }
            return entry.ready && entry.process.isRunning
        }
    }

    func ensure(_ server: HerdrServer, avoiding configuredPorts: Set<Int>) async throws -> Int {
        try await ensure(server, avoiding: configuredPorts, joiningRecovery: true)
    }

    private func ensure(_ server: HerdrServer, avoiding configuredPorts: Set<Int>, joiningRecovery: Bool) async throws -> Int {
        let (port, pending): (Int, Task<Int, Error>?) = try lock.withLock {
            let port = try forwardPorts[server.id] ?? pickPort(for: server, avoiding: configuredPorts)
            guard let arguments = HerdrTunnel.forwardArguments(for: server, localPort: port) else { throw HerdrTunnel.Failure.notSSH }
            if joiningRecovery, let recovery = recovering[server.id] { return (port, recovery.task) }
            if let running = opening[server.id] { return (port, running) }
            if let entry = entries[server.id], entry.process.isRunning, entry.ready, entry.arguments == arguments { return (port, nil) }
            let task = Task {
                try await self.startForward(server, avoiding: configuredPorts) { port, arguments in
                    try await self.open(server, port: port, arguments: arguments)
                }
            }
            opening[server.id] = task
            return (port, task)
        }
        guard let pending else { return port }
        defer { lock.withLock { if opening[server.id] == pending { opening[server.id] = nil } } }
        return try await pending.value
    }

    func answered(_ server: HerdrServer, on port: Int) {
        lock.withLock {
            guard forwardPorts[server.id] == port else { return }
            health[server.id, default: HerdrTunnelHealth()].answered()
        }
    }

    /// A failed request and a failed independent HTTP probe are two indications of a wedged forward.
    /// The replacement uses a new authority, so every URLSession opens fresh TCP connections.
    func recover(_ server: HerdrServer, avoiding configuredPorts: Set<Int>, failedPort: Int) async throws -> Int {
        try await recover(
            server,
            avoiding: configuredPorts,
            isAlive: { self.isOpen(server.id) },
            probe: { port in
                guard port == failedPort else { return true }
                self.lock.withLock {
                    _ = self.health[server.id, default: HerdrTunnelHealth()].stalled(at: .now)
                }
                if await Self.answers(port: port) {
                    self.answered(server, on: port)
                    return true
                }
                return !self.lock.withLock {
                    self.health[server.id, default: HerdrTunnelHealth()].stalled(at: .now)
                }
            },
            reopen: {
                try self.lock.withLock {
                    guard let current = self.forwardPorts[server.id] else { throw CancellationError() }
                    guard current == failedPort else { return }
                    // A process that already exited can be reopened even during the healthy-process backoff.
                    _ = try self.pickPort(for: server, avoiding: configuredPorts, replacing: failedPort)
                    self.health[server.id, default: HerdrTunnelHealth()].recycled(at: .now)
                    if let entry = self.entries.removeValue(forKey: server.id) { Self.killForward(entry) }
                }
                return try await self.ensure(server, avoiding: configuredPorts, joiningRecovery: false)
            }
        )
    }

    func recover(
        _ server: HerdrServer,
        avoiding configuredPorts: Set<Int>,
        isAlive: @escaping @Sendable () -> Bool,
        probe: @escaping @Sendable (Int) async -> Bool,
        reopen: @escaping @Sendable () async throws -> Int
    ) async throws -> Int {
        guard HerdrTunnel.forwardArguments(for: server, localPort: server.port) != nil else {
            throw HerdrTunnel.Failure.notSSH
        }
        let pending: Task<Int, Error> = lock.withLock {
            if let running = recovering[server.id] { return running.task }
            let id = UUID()
            let task = Task<Int, Error> {
                defer {
                    self.lock.withLock {
                        if self.recovering[server.id]?.id == id { self.recovering[server.id] = nil }
                    }
                }
                if let existingOpen = self.lock.withLock({ self.opening[server.id] }) {
                    return try await existingOpen.value
                }
                if isAlive(), let port = self.lock.withLock({ self.forwardPorts[server.id] }), await probe(port) {
                    return port
                }
                try Task.checkCancellation()
                return try await reopen()
            }
            recovering[server.id] = (id, task)
            return task
        }
        return try await pending.value
    }

    func startForward(_ server: HerdrServer, avoiding configuredPorts: Set<Int>,
                      open: (Int, [String]) async throws -> Void) async throws -> Int {
        func openPort(_ port: Int) async throws {
            guard let arguments = HerdrTunnel.forwardArguments(for: server, localPort: port) else { throw HerdrTunnel.Failure.notSSH }
            try await open(port, arguments)
        }
        let port = try forwardPort(for: server, avoiding: configuredPorts)
        do {
            try await openPort(port)
            return port
        } catch is PortBindFailure {
            let replacement = try lock.withLock {
                forwardPorts[server.id] = nil
                return try pickPort(for: server, avoiding: configuredPorts, replacing: port)
            }
            do {
                try await openPort(replacement)
                return replacement
            } catch let failure as PortBindFailure {
                lock.withLock { if forwardPorts[server.id] == replacement { forwardPorts[server.id] = nil } }
                throw HerdrTunnel.Failure.ended(failure.line)
            }
        }
    }

    /// Ends the forward. ssh holds nothing worth a clean exit, and a child started from a thread that blocks signals
    /// would never see a polite one, so it is killed outright.
    func close(_ id: String) {
        let entry = lock.withLock { entries.removeValue(forKey: id) }
        if let entry { Self.killForward(entry) }
    }

    private static func killForward(_ entry: Entry) {
        let pid = entry.process.processIdentifier
        if entry.process.isRunning { kill(pid, SIGKILL) }
        HerdrTunnelPIDRegistry.shared.unregister(pid)
    }

    func release(_ id: String) {
        close(id)
        lock.withLock { forwardPorts[id] = nil; health[id] = nil }
    }

    func closeAll() {
        let tasksToCancel: [Task<Int, Error>] = lock.withLock {
            passwords.removeAll()
            let tasks = Array(opening.values) + recovering.values.map(\.task)
            opening.removeAll()
            recovering.removeAll()
            return tasks
        }
        for task in tasksToCancel { task.cancel() }
        for id in lock.withLock({ Array(entries.keys) }) { close(id) }
    }

    private func open(_ server: HerdrServer, port: Int, arguments: [String]) async throws {
        close(server.id)
        let process = Process(), out = Pipe(), err = Pipe(), status = Tail(), tail = Tail()
        process.executableURL = URL(fileURLWithPath: HerdrTunnel.program); process.arguments = arguments
        let attempted = password(for: server)
        let input = try attempted.map(SSHPasswordInput.init(password:))
        input?.configure(process, arguments: arguments)
        defer { withExtendedLifetime(input) {} }
        process.standardInput = FileHandle.nullDevice; process.standardOutput = out; process.standardError = err
        status.watch(out)
        tail.watch(err)
        process.terminationHandler = { finished in
            HerdrTunnelPIDRegistry.shared.unregister(finished.processIdentifier)
        }
        do { try process.run() } catch {
            process.terminationHandler = nil
            throw HerdrTunnel.Failure.ended(error.localizedDescription)
        }
        HerdrTunnelPIDRegistry.shared.register(process.processIdentifier)
        lock.withLock { entries[server.id] = Entry(process: process, arguments: arguments, ready: false) }
        let clock = ContinuousClock(), deadline = clock.now + .seconds(25)
        do {
            while clock.now < deadline {
                if !process.isRunning {
                    lock.withLock { if entries[server.id]?.process === process { entries[server.id] = nil } }
                    HerdrTunnelPIDRegistry.shared.unregister(process.processIdentifier)
                    try? await Task.sleep(for: .milliseconds(100)) // the last line may still be on its way through the pipe
                    let stderr = tail.value
                    let line = HerdrTunnel.reason(stderr)
                    if HerdrTunnel.cannotBind(port, stderr: stderr) { throw PortBindFailure(line: line) }
                    let error = HerdrTunnel.Failure.ended(line)
                    discardRejected(attempted, for: server, error: error)
                    throw error
                }
                if status.value.split(whereSeparator: \.isNewline).contains(where: { $0 == HerdrTunnel.forwardReady }),
                   await Self.answers(port: port), process.isRunning {
                    lock.withLock { if entries[server.id]?.process === process { entries[server.id]?.ready = true } }
                    return
                }
                try await Task.sleep(for: .milliseconds(300))
            }
        } catch {
            let shouldKill = lock.withLock { () -> Bool in
                if entries[server.id]?.process === process {
                    entries[server.id] = nil
                    return true
                }
                return false
            }
            if shouldKill || process.isRunning {
                let pid = process.processIdentifier
                if process.isRunning { kill(pid, SIGKILL) }
                HerdrTunnelPIDRegistry.shared.unregister(pid)
            }
            throw error
        }
        close(server.id)
        throw HerdrTunnel.Failure.timedOut
    }

    /// Whether no program on this machine listens on the loopback port, found the way the service finds it: by binding it.
    nonisolated static func isFree(port: Int) -> Bool {
        guard (1...65535).contains(port) else { return false }
        let handle = socket(AF_INET, SOCK_STREAM, 0)
        guard handle >= 0 else { return false }
        defer { Darwin.close(handle) }
        var address = sockaddr_in()
        address.sin_len = UInt8(MemoryLayout<sockaddr_in>.size); address.sin_family = sa_family_t(AF_INET)
        address.sin_port = in_port_t(port).bigEndian; address.sin_addr = in_addr(s_addr: inet_addr("127.0.0.1"))
        return withUnsafePointer(to: &address) { $0.withMemoryRebound(to: sockaddr.self, capacity: 1) { bind(handle, $0, socklen_t(MemoryLayout<sockaddr_in>.size)) == 0 } }
    }

    /// The first port after `port` that no program listens on, within the next twenty.
    nonisolated static func freePort(after port: Int, isFree: (Int) -> Bool = HerdrTunnels.isFree) -> Int? {
        (port + 1...port + 20).first { $0 <= 65535 && isFree($0) }
    }

    private static let probeSession: URLSession = {
        let config = URLSessionConfiguration.ephemeral
        config.timeoutIntervalForRequest = 3
        config.timeoutIntervalForResource = 3
        return URLSession(configuration: TestRunGuard.guarded(config))
    }()

    /// Whether anything speaks HTTP on this machine's loopback port (the bridge's own page needs no token).
    static func answers(port: Int) async -> Bool {
        guard let url = URL(string: "\(HerdrServer.loopback(port: port))/") else { return false }
        var request = URLRequest(url: url, timeoutInterval: 3); request.httpMethod = "GET"
        request.setValue("close", forHTTPHeaderField: "Connection")
        return (try? await probeSession.data(for: request)) != nil
    }
}

/// Live transport state for an `.ssh` server routed through `HerdrTransportRouter`.
enum HerdrActiveTransport: Equatable, Sendable {
    case directHTTPS(URL)
    case sshTunnelFallback(port: Int)
    case sshTunnelOnly(port: Int)

    var isDirectHTTPS: Bool {
        if case .directHTTPS = self { return true }
        return false
    }

    var badgeLabel: String {
        switch self {
        case .directHTTPS: "Direct HTTPS"
        case .sshTunnelFallback: "SSH tunnel fallback"
        case .sshTunnelOnly: "SSH tunnel"
        }
    }

    var isSSHTunnel: Bool {
        switch self {
        case .directHTTPS: false
        case .sshTunnelFallback, .sshTunnelOnly: true
        }
    }
}

/// Routes `.ssh` servers over direct Tailscale HTTPS (`GET /api/health` 3s probe) with zero `ssh -L`,
/// automatically falling back to `HerdrTunnels` on probe failure or transport error, and periodically
/// re-probing direct HTTPS every 60s when on fallback to recover and close idle SSH tunnels.
final class HerdrTransportRouter: @unchecked Sendable {
    typealias HealthProbe = @Sendable (URL, String) async -> Bool
    typealias TunnelOpener = @Sendable (HerdrServer, Set<Int>) async throws -> Int
    typealias TunnelRecoverer = @Sendable (HerdrServer, Set<Int>, Int) async throws -> Int
    typealias TunnelCloser = @Sendable (String) -> Void
    typealias TunnelAnswered = @Sendable (HerdrServer, Int) -> Void
    typealias Sleeper = @Sendable (Duration) async throws -> Void
    typealias Now = @Sendable () -> ContinuousClock.Instant

    static let defaultProbeTimeout: TimeInterval = 3
    static let defaultReprobeInterval: Duration = .seconds(60)

    private struct Generation: Equatable {
        let router: UInt64
        let server: UInt64
    }

    private struct Entry {
        var directURL: URL?
        var mode: HerdrServer.TransportMode
        var token: String
        var state: HerdrActiveTransport?
        var lastProbeAt: ContinuousClock.Instant?
        var probing: Task<Bool, Never>?
        var reprobeTask: Task<Void, Never>?
    }

    private let lock = NSLock()
    private var entries: [String: Entry] = [:]
    private var sshHoldUntil: [String: ContinuousClock.Instant] = [:]
    private var routerGeneration: UInt64 = 0
    private var serverGenerations: [String: UInt64] = [:]
    private let probe: HealthProbe
    private let openTunnel: TunnelOpener
    private let recoverTunnel: TunnelRecoverer
    private let closeTunnel: TunnelCloser
    private let tunnelAnswered: TunnelAnswered
    private let reprobeInterval: Duration
    private let sleep: Sleeper
    private let now: Now
    private var _onStateChange: (@Sendable (String, HerdrActiveTransport?) -> Void)?
    var onStateChange: (@Sendable (String, HerdrActiveTransport?) -> Void)? {
        get { lock.withLock { _onStateChange } }
        set { lock.withLock { _onStateChange = newValue } }
    }

    private static let directProbeSession: URLSession = {
        let config = URLSessionConfiguration.ephemeral
        config.timeoutIntervalForRequest = defaultProbeTimeout
        config.timeoutIntervalForResource = defaultProbeTimeout
        config.requestCachePolicy = .reloadIgnoringLocalCacheData
        return URLSession(configuration: TestRunGuard.guarded(config))
    }()

    /// Default 3-second `GET /api/health` probe against direct HTTPS (with Bearer token, omitting `Origin`).
    static func probeDirectHealth(baseURL: URL, token: String, session: URLSession = directProbeSession) async -> Bool {
        guard !token.isEmpty,
              let url = URL(string: baseURL.absoluteString + "/api/health") else { return false }
        var request = URLRequest(url: url, timeoutInterval: defaultProbeTimeout)
        request.httpMethod = "GET"
        request.setValue("Bearer \(token)", forHTTPHeaderField: "Authorization")
        request.setValue("close", forHTTPHeaderField: "Connection")
        do {
            let (_, response) = try await session.data(for: request)
            guard let http = response as? HTTPURLResponse else { return false }
            return (200..<300).contains(http.statusCode)
        } catch {
            return false
        }
    }

    convenience init(tunnels: HerdrTunnels,
                     probe: HealthProbe? = nil,
                     reprobeInterval: Duration = defaultReprobeInterval) {
        self.init(
            probe: probe ?? { url, token in await Self.probeDirectHealth(baseURL: url, token: token) },
            openTunnel: { server, reserved in try await tunnels.ensure(server, avoiding: reserved) },
            recoverTunnel: { server, reserved, failedPort in try await tunnels.recover(server, avoiding: reserved, failedPort: failedPort) },
            closeTunnel: { id in tunnels.close(id) },
            tunnelAnswered: { server, port in tunnels.answered(server, on: port) },
            reprobeInterval: reprobeInterval
        )
    }

    init(probe: @escaping HealthProbe,
         openTunnel: @escaping TunnelOpener,
         recoverTunnel: @escaping TunnelRecoverer,
         closeTunnel: @escaping TunnelCloser,
         tunnelAnswered: @escaping TunnelAnswered = { _, _ in },
         reprobeInterval: Duration = defaultReprobeInterval,
         sleep: @escaping Sleeper = { try await Task.sleep(for: $0) },
         now: @escaping Now = { ContinuousClock.now }) {
        self.probe = probe
        self.openTunnel = openTunnel
        self.recoverTunnel = recoverTunnel
        self.closeTunnel = closeTunnel
        self.tunnelAnswered = tunnelAnswered
        self.reprobeInterval = reprobeInterval
        self.sleep = sleep
        self.now = now
    }

    deinit {
        closeAll()
    }

    func activeTransport(for serverID: String) -> HerdrActiveTransport? {
        lock.withLock { entries[serverID]?.state }
    }

    /// True when `resolve` has a route that is already up. `isTunnelOpen` answers for the SSH forward.
    func isConnected(_ server: HerdrServer, isTunnelOpen: () -> Bool) -> Bool {
        switch activeTransport(for: server.id) {
        case .directHTTPS(let url): server.transportMode != .sshTunnel && url == server.effectiveDirectURL
        case .sshTunnelFallback, .sshTunnelOnly: server.transportMode != .directHTTPS && isTunnelOpen()
        case nil: false
        }
    }

    func isDirectHTTPS(_ serverID: String) -> Bool {
        activeTransport(for: serverID)?.isDirectHTTPS == true
    }

    /// Keeps an on-demand SSH tunnel (such as Google OAuth loopback callback) from being closed by a direct-HTTPS recovery.
    func holdSSHTunnel(for serverID: String, duration: Duration = .seconds(300)) {
        let deadline = now() + duration
        lock.withLock {
            if let existing = sshHoldUntil[serverID], existing > deadline { return }
            sshHoldUntil[serverID] = deadline
        }
    }

    private func generationLocked(for serverID: String) -> Generation {
        Generation(router: routerGeneration, server: serverGenerations[serverID] ?? 0)
    }

    private func notifyStateChange(_ serverID: String, _ state: HerdrActiveTransport?) {
        let handler = lock.withLock { _onStateChange }
        handler?(serverID, state)
    }

    func reset(_ serverID: String) {
        let (probing, reprobe): (Task<Bool, Never>?, Task<Void, Never>?) = lock.withLock {
            serverGenerations[serverID, default: 0] &+= 1
            sshHoldUntil[serverID] = nil
            guard let old = entries.removeValue(forKey: serverID) else { return (nil, nil) }
            return (old.probing, old.reprobeTask)
        }
        probing?.cancel()
        reprobe?.cancel()
        notifyStateChange(serverID, nil)
    }

    func closeAll() {
        let removed: [Entry] = lock.withLock {
            routerGeneration &+= 1
            sshHoldUntil.removeAll()
            let all = Array(entries.values)
            entries.removeAll()
            return all
        }
        for entry in removed {
            entry.probing?.cancel()
            entry.reprobeTask?.cancel()
        }
    }

    static func isDirectTransportError(_ error: Error) -> Bool {
        if error is CancellationError { return false }
        if let urlError = error as? URLError { return urlError.code != .cancelled }
        let nsError = error as NSError
        if nsError.domain == NSURLErrorDomain { return nsError.code != URLError.cancelled.rawValue }
        return TransientNetwork.isTransient(error)
    }

    /// Resolves the active route for an `.ssh` server (direct HTTPS or SSH loopback fallback).
    func resolve(for server: HerdrServer, token: String, avoiding reserved: Set<Int>) async throws -> HerdrClient.ResolvedTransport {
        let gen = lock.withLock { generationLocked(for: server.id) }
        switch server.transportMode {
        case .sshTunnel:
            let port = try await openTunnel(server, reserved)
            guard updateState(for: server, directURL: nil, token: token, to: .sshTunnelOnly(port: port),
                              cancelReprobe: true, expectedGeneration: gen) else {
                closeTunnelIfStale(server.id)
                throw CancellationError()
            }
            return try sshRoute(port: port, server: server)

        case .directHTTPS:
            guard let directURL = server.effectiveDirectURL else { throw HerdrClient.Failure.invalidURL }
            guard updateState(for: server, directURL: directURL, token: token, to: .directHTTPS(directURL),
                              cancelReprobe: true, expectedGeneration: gen) else {
                throw CancellationError()
            }
            return HerdrClient.ResolvedTransport(baseURL: directURL, forwardedHost: nil)

        case .auto:
            guard let directURL = server.effectiveDirectURL, !token.isEmpty else {
                let port = try await openTunnel(server, reserved)
                guard updateState(for: server, directURL: nil, token: token, to: .sshTunnelOnly(port: port),
                                  cancelReprobe: true, expectedGeneration: gen) else {
                    closeTunnelIfStale(server.id)
                    throw CancellationError()
                }
                return try sshRoute(port: port, server: server)
            }

            enum Decision {
                case direct(HerdrClient.ResolvedTransport)
                case fallback
                case probe(Task<Bool, Never>)
            }

            let (decision, cancelledProbes, cancelledReprobes): (Decision, [Task<Bool, Never>], [Task<Void, Never>]) = lock.withLock {
                var probesToCancel: [Task<Bool, Never>] = []
                var reprobesToCancel: [Task<Void, Never>] = []
                var entry = entries[server.id] ?? Entry(directURL: directURL, mode: .auto, token: token)
                let configChanged = entry.directURL != directURL || entry.mode != .auto
                let tokenChanged = entry.token != token

                if configChanged {
                    if let p = entry.probing { probesToCancel.append(p) }
                    if let r = entry.reprobeTask { reprobesToCancel.append(r) }
                    entry.directURL = directURL
                    entry.mode = .auto
                    entry.token = token
                    entry.lastProbeAt = nil
                    entry.probing = nil
                    entry.reprobeTask = nil
                } else if tokenChanged {
                    entry.token = token
                    if let p = entry.probing {
                        probesToCancel.append(p)
                        entry.probing = nil
                    }
                    if case .sshTunnelFallback = entry.state {
                        if let r = entry.reprobeTask { reprobesToCancel.append(r) }
                        entry.reprobeTask = nil
                        entry.lastProbeAt = nil
                    }
                }

                if case .directHTTPS(let active) = entry.state, active == directURL {
                    entries[server.id] = entry
                    return (.direct(HerdrClient.ResolvedTransport(baseURL: directURL, forwardedHost: nil)), probesToCancel, reprobesToCancel)
                }
                if case .sshTunnelFallback = entry.state,
                   entry.reprobeTask != nil {
                    entries[server.id] = entry
                    return (.fallback, probesToCancel, reprobesToCancel)
                }
                if let existing = entry.probing {
                    entries[server.id] = entry
                    return (.probe(existing), probesToCancel, reprobesToCancel)
                }
                let probeFn = self.probe
                let task = Task<Bool, Never> { await probeFn(directURL, token) }
                entry.probing = task
                entries[server.id] = entry
                return (.probe(task), probesToCancel, reprobesToCancel)
            }
            for task in cancelledProbes { task.cancel() }
            for task in cancelledReprobes { task.cancel() }

            switch decision {
            case .direct(let route):
                return route

            case .fallback:
                let port = try await openTunnel(server, reserved)
                enum FallbackApply { case applied(Bool), alreadyDirect(URL), stale }
                let outcome: FallbackApply = lock.withLock {
                    guard generationLocked(for: server.id) == gen else { return .stale }
                    if case .directHTTPS(let active) = entries[server.id]?.state, active == directURL {
                        return .alreadyDirect(active)
                    }
                    var entry = entries[server.id] ?? Entry(directURL: directURL, mode: .auto, token: token)
                    let newState = HerdrActiveTransport.sshTunnelFallback(port: port)
                    let changed = entry.state != newState
                    entry.directURL = directURL
                    entry.mode = .auto
                    entry.token = token
                    entry.state = newState
                    if entry.reprobeTask == nil {
                        entry.reprobeTask = makeReprobeTask(serverID: server.id, directURL: directURL, generation: gen)
                    }
                    entries[server.id] = entry
                    return .applied(changed)
                }
                switch outcome {
                case .stale:
                    closeTunnelIfStale(server.id)
                    throw CancellationError()
                case .alreadyDirect(let activeURL):
                    closeTunnelIfUnused(server.id)
                    return HerdrClient.ResolvedTransport(baseURL: activeURL, forwardedHost: nil)
                case .applied(let changed):
                    if changed { notifyStateChange(server.id, .sshTunnelFallback(port: port)) }
                    return try sshRoute(port: port, server: server)
                }

            case .probe(let probeTask):
                let ok = await probeTask.value
                let isCurrent: Bool = lock.withLock {
                    guard generationLocked(for: server.id) == gen,
                          !probeTask.isCancelled,
                          let current = entries[server.id],
                          current.directURL == directURL,
                          current.mode == .auto,
                          current.token == token else { return false }
                    if current.probing == probeTask {
                        entries[server.id]?.probing = nil
                    }
                    return true
                }
                guard isCurrent else { throw CancellationError() }

                if ok {
                    guard updateState(for: server, directURL: directURL, token: token, to: .directHTTPS(directURL),
                                      cancelReprobe: true, expectedGeneration: gen) else {
                        throw CancellationError()
                    }
                    return HerdrClient.ResolvedTransport(baseURL: directURL, forwardedHost: nil)
                } else {
                    let port = try await openTunnel(server, reserved)
                    let outcome = enterFallback(for: server, directURL: directURL, token: token, port: port,
                                                expectedGeneration: gen, allowFromDirect: false)
                    switch outcome {
                    case .applied:
                        return try sshRoute(port: port, server: server)
                    case .alreadyDirect(let activeURL):
                        closeTunnelIfUnused(server.id)
                        return HerdrClient.ResolvedTransport(baseURL: activeURL, forwardedHost: nil)
                    case .stale:
                        closeTunnelIfStale(server.id)
                        throw CancellationError()
                    }
                }
            }
        }
    }

    func answered(for server: HerdrServer, route: HerdrClient.ResolvedTransport) {
        if !route.isDirectHTTPS, let port = route.baseURL.port {
            tunnelAnswered(server, port)
        }
    }

    /// Handles a runtime transport error: direct HTTPS in `.auto` falls back to SSH tunnel and schedules
    /// periodic 60s re-probing; SSH tunnel attempts standard tunnel recovery.
    func handleFailure(for server: HerdrServer, token: String, avoiding reserved: Set<Int>,
                       failedRoute: HerdrClient.ResolvedTransport, error: Error) async throws -> HerdrClient.ResolvedTransport? {
        let gen = lock.withLock { generationLocked(for: server.id) }
        if failedRoute.isDirectHTTPS {
            guard server.transportMode == .auto, Self.isDirectTransportError(error) else { return nil }
            let port = try await openTunnel(server, reserved)
            let outcome = enterFallback(for: server, directURL: failedRoute.baseURL, token: token, port: port,
                                        expectedGeneration: gen, allowFromDirect: true)
            guard case .applied = outcome else {
                closeTunnelIfStale(server.id)
                return nil
            }
            return try sshRoute(port: port, server: server)
        }
        guard let failedPort = failedRoute.baseURL.port,
              !Task.isCancelled,
              Self.isRetryableSSHDrop(error) else { return nil }
        let replacementPort = try await recoverTunnel(server, reserved, failedPort)
        let applied: Bool = lock.withLock {
            guard generationLocked(for: server.id) == gen else { return false }
            if var entry = entries[server.id] {
                if !token.isEmpty { entry.token = token }
                switch entry.state {
                case .sshTunnelFallback: entry.state = .sshTunnelFallback(port: replacementPort)
                case .sshTunnelOnly: entry.state = .sshTunnelOnly(port: replacementPort)
                default: break
                }
                entries[server.id] = entry
            }
            return true
        }
        guard applied else {
            closeTunnelIfStale(server.id)
            return nil
        }
        return try sshRoute(port: replacementPort, server: server)
    }

    private static func isRetryableSSHDrop(_ error: Error) -> Bool {
        if let urlError = error as? URLError {
            return urlError.code == .networkConnectionLost || urlError.code == .cannotConnectToHost || urlError.code == .timedOut
        }
        let nsError = error as NSError
        return nsError.domain == NSURLErrorDomain
            && (nsError.code == URLError.networkConnectionLost.rawValue
                || nsError.code == URLError.cannotConnectToHost.rawValue
                || nsError.code == URLError.timedOut.rawValue)
    }

    private func sshRoute(port: Int, server: HerdrServer) throws -> HerdrClient.ResolvedTransport {
        guard let url = URL(string: HerdrServer.loopback(port: port)) else { throw HerdrClient.Failure.invalidURL }
        return HerdrClient.ResolvedTransport(baseURL: url, forwardedHost: "127.0.0.1:\(server.port)")
    }

    private enum FallbackOutcome {
        case applied
        case alreadyDirect(URL)
        case stale
    }

    private func updateState(for server: HerdrServer, directURL: URL?, token: String, to state: HerdrActiveTransport,
                             cancelReprobe: Bool, expectedGeneration: Generation) -> Bool {
        let result: (applied: Bool, changed: Bool, shouldCloseTunnel: Bool, toCancel: Task<Void, Never>?) = lock.withLock {
            guard generationLocked(for: server.id) == expectedGeneration else {
                return (false, false, false, nil)
            }
            var entry = entries[server.id] ?? Entry(directURL: directURL, mode: server.transportMode, token: token)
            let previous = entry.state
            entry.directURL = directURL
            entry.mode = server.transportMode
            if !token.isEmpty { entry.token = token }
            entry.state = state
            var cancelled: Task<Void, Never>?
            if cancelReprobe {
                entry.lastProbeAt = nil
                cancelled = entry.reprobeTask
                entry.reprobeTask = nil
            }
            entries[server.id] = entry
            let shouldClose = previous?.isSSHTunnel == true && state.isDirectHTTPS
            return (true, previous != state, shouldClose, cancelled)
        }
        guard result.applied else { return false }
        result.toCancel?.cancel()
        if result.shouldCloseTunnel { closeTunnelIfUnused(server.id) }
        if result.changed { notifyStateChange(server.id, state) }
        return true
    }

    private func enterFallback(for server: HerdrServer, directURL: URL, token: String, port: Int,
                               expectedGeneration: Generation, allowFromDirect: Bool) -> FallbackOutcome {
        let newState = HerdrActiveTransport.sshTunnelFallback(port: port)
        let result: (outcome: FallbackOutcome, changed: Bool) = lock.withLock {
            guard generationLocked(for: server.id) == expectedGeneration else { return (.stale, false) }
            if !allowFromDirect, case .directHTTPS(let active) = entries[server.id]?.state, active == directURL {
                return (.alreadyDirect(active), false)
            }
            var entry = entries[server.id] ?? Entry(directURL: directURL, mode: .auto, token: token)
            let previous = entry.state
            entry.directURL = directURL
            entry.mode = .auto
            if !token.isEmpty { entry.token = token }
            entry.state = newState
            entry.lastProbeAt = now()
            if entry.reprobeTask == nil {
                entry.reprobeTask = makeReprobeTask(serverID: server.id, directURL: directURL, generation: expectedGeneration)
            }
            entries[server.id] = entry
            return (.applied, previous != newState)
        }
        if case .applied = result.outcome, result.changed {
            notifyStateChange(server.id, newState)
        }
        return result.outcome
    }

    private func makeReprobeTask(serverID: String, directURL: URL, generation expectedGen: Generation) -> Task<Void, Never> {
        Task { [weak self] in
            guard let self else { return }
            while !Task.isCancelled {
                do { try await self.sleep(self.reprobeInterval) }
                catch { return }
                guard !Task.isCancelled else { return }
                let probeToken: String? = self.lock.withLock {
                    guard self.generationLocked(for: serverID) == expectedGen,
                          let current = self.entries[serverID],
                          current.directURL == directURL,
                          case .sshTunnelFallback = current.state,
                          !current.token.isEmpty else { return nil }
                    return current.token
                }
                guard let probeToken else { return }
                let ok = await self.probe(directURL, probeToken)
                guard !Task.isCancelled else { return }
                enum ReprobeOutcome { case recovered, keepProbing, stop }
                let outcome: ReprobeOutcome = self.lock.withLock {
                    guard self.generationLocked(for: serverID) == expectedGen,
                          var current = self.entries[serverID],
                          current.directURL == directURL,
                          case .sshTunnelFallback = current.state else { return .stop }
                    if ok {
                        current.state = .directHTTPS(directURL)
                        current.lastProbeAt = nil
                        current.reprobeTask = nil
                        self.entries[serverID] = current
                        return .recovered
                    } else {
                        current.lastProbeAt = self.now()
                        self.entries[serverID] = current
                        return .keepProbing
                    }
                }
                switch outcome {
                case .recovered:
                    self.closeTunnelIfUnused(serverID)
                    self.notifyStateChange(serverID, .directHTTPS(directURL))
                    return
                case .keepProbing:
                    continue
                case .stop:
                    return
                }
            }
        }
    }

    private func closeTunnelIfStale(_ serverID: String) {
        let shouldClose: Bool = lock.withLock {
            guard let state = entries[serverID]?.state else { return true }
            return !state.isSSHTunnel
        }
        if shouldClose { closeTunnelIfUnused(serverID) }
    }

    private func closeTunnelIfUnused(_ serverID: String) {
        let held: Bool = lock.withLock {
            guard let until = sshHoldUntil[serverID] else { return false }
            if now() < until { return true }
            sshHoldUntil[serverID] = nil
            return false
        }
        if !held { closeTunnel(serverID) }
    }
}
