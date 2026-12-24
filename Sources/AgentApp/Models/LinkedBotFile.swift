import Foundation

/// Where a bot's reply can have the files it links to (but did not publish) sent from: the bot's server, which
/// sends a file only from that bot's own folder (`GET /api/bots/{id}/linked-file`).
struct LinkedBotFiles: Equatable, Sendable {
    let serverID: String
    let botID: UUID
    /// The server's `workspace_root` (e.g. `/Users/example/swarmhub-agents`), when known from `/api/workspace`.
    var workspaceRoot: String? = nil
    /// Optional granted project directories on the server for local/project resolution.
    var projectDirectories: [String] = []
    /// Optional skillshare library directory on the server.
    var libraryDirectory: String? = nil

    /// The bot's own workspace folder on the server (`<workspaceRoot>/<botID>`), when `workspaceRoot` is known.
    var botWorkspaceDirectory: URL? {
        guard var root = workspaceRoot?.trimmingCharacters(in: .whitespacesAndNewlines),
              root.hasPrefix("/"), !root.contains("\0") else { return nil }
        while root.count > 1, root.hasSuffix("/") { root.removeLast() }
        let path = root == "/" ? "/\(botID.uuidString.lowercased())" : "\(root)/\(botID.uuidString.lowercased())"
        return URL(fileURLWithPath: path, isDirectory: true)
    }

    /// Ordered base directories for resolving relative links (bot workspace first, then projects, then library).
    var resolutionDirectories: [URL] {
        var dirs: [URL] = []
        if let workspace = botWorkspaceDirectory { dirs.append(workspace) }
        for project in projectDirectories where project.hasPrefix("/") && !project.contains("\0") {
            dirs.append(URL(fileURLWithPath: project, isDirectory: true))
        }
        if let library = libraryDirectory, library.hasPrefix("/"), !library.contains("\0") {
            dirs.append(URL(fileURLWithPath: library, isDirectory: true))
        }
        return dirs
    }

    /// The file a clicked link names on the bot's machine (`file://`, bare absolute path, or safe relative path),
    /// or nil for external links and unsafe path-traversal links.
    func file(forLink url: URL) -> LinkedBotFile? {
        if let local = ReplyMediaLink.localFileURL(url) {
            return LinkedBotFile(serverID: serverID, botID: botID, path: local.path(percentEncoded: false))
        }
        guard let relative = ReplyMediaLink.relativeFilePath(url) else { return nil }
        if let workspace = botWorkspaceDirectory,
           let resolved = ReplyMediaLink.resolvedFileURL(url, relativeTo: workspace) {
            return LinkedBotFile(serverID: serverID, botID: botID, path: resolved.path(percentEncoded: false))
        }
        return LinkedBotFile(serverID: serverID, botID: botID, path: relative)
    }
}

/// One linked file on a bot's server, by the path the reply wrote (or a safe bot-workspace-relative path awaiting `workspaceRoot`).
struct LinkedBotFile: Identifiable, Hashable, Sendable {
    let serverID: String
    let botID: UUID
    let path: String

    var id: String { "\(serverID)|\(botID.uuidString)|\(path)" }
    var name: String { (path as NSString).lastPathComponent }
    var isRelative: Bool { !path.hasPrefix("/") }
    /// Shown under the reply while the server sends the file.
    var openingLabel: String { "Opening \(name) from the bot’s server…" }

    /// Resolves a relative path against the server's `workspaceRoot` into `<workspaceRoot>/<botID>/<path>`.
    func resolved(workspaceRoot: String) -> LinkedBotFile? {
        guard isRelative else { return self }
        var root = workspaceRoot.trimmingCharacters(in: .whitespacesAndNewlines)
        guard root.hasPrefix("/"), !root.contains("\0"), !path.isEmpty, !path.contains("\0") else { return nil }
        let parts = path.split(separator: "/", omittingEmptySubsequences: false)
        guard !parts.contains(".."), !parts.contains("."), !parts.contains("") else { return nil }
        while root.count > 1, root.hasSuffix("/") { root.removeLast() }
        let botDir = root == "/" ? "/\(botID.uuidString.lowercased())" : "\(root)/\(botID.uuidString.lowercased())"
        return LinkedBotFile(serverID: serverID, botID: botID, path: "\(botDir)/\(path)")
    }

    /// The bridge route for this file. The path travels as a query value, with everything but unreserved
    /// characters and `/` percent-encoded (`&`, `=`, `+`, `#` and `%` included).
    var route: String {
        let allowed = CharacterSet(charactersIn: "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789-._~/")
        let encoded = path.addingPercentEncoding(withAllowedCharacters: allowed) ?? ""
        return "/api/bots/\(botID.uuidString.lowercased())/linked-file?path=\(encoded)"
    }

    /// A folder name for kept copies opened in another app, distinct per file and stable across opens.
    var keptFolder: String {
        let digest = path.utf8.reduce(UInt64(14_695_981_039_346_656_037)) { ($0 ^ UInt64($1)) &* 1_099_511_628_211 }
        return "linked-\(botID.uuidString.lowercased().prefix(8))-\(String(digest, radix: 16))"
    }
}

/// What clicking a link in a bot's reply opens.
enum ReplyLinkAction: Equatable {
    /// A file this reply published, by the link's local path.
    case publication(URL)
    /// An image or video link the reply's media previews already show.
    case media(URL)
    /// A relative link resolved to a local file inside the bot's workspace, project, or library on this Mac.
    case localFile(URL)
    /// A file on the bot's server that the reply only linked to: fetched from the bot's own folder.
    case linked(LinkedBotFile)
    /// A path on another machine with no way to fetch it; the name for the alert.
    case serverOnly(String)
    /// A link refused for safety (such as a `../` path traversal escaping the workspace) or unopenable relative path.
    case refused(name: String, reason: String)
    /// A benign non-external link (such as an in-page `#anchor`) handled without leaving the app.
    case ignored
    /// Not a file link: the default handling (a browser, say).
    case none

    /// Publications first, then media previews; relative links resolve against the active bot's workspace / project /
    /// library directories and NEVER fall through to `NSWorkspace.shared.open` with a scheme-less URL.
    static func resolve(_ url: URL, published: HerdrReplyResults?, media: [URL], localMedia: Bool,
                        linkedFiles: LinkedBotFiles?, baseDirectories: [URL] = [], checkExistence: Bool = false) -> Self {
        if ReplyMediaLink.isEscapingRelativePath(url) {
            let raw = url.path(percentEncoded: false)
            let name = (raw as NSString).lastPathComponent
            return .refused(name: name.isEmpty ? raw : name,
                            reason: "This link points outside the workspace folder, so SwarmHub will not open it.")
        }
        if ReplyMediaLink.isFragmentOnly(url) {
            return .ignored
        }
        let resolvedBases = baseDirectories.isEmpty
            ? (localMedia ? (linkedFiles?.resolutionDirectories ?? []) : (linkedFiles?.botWorkspaceDirectory.map { [$0] } ?? []))
            : baseDirectories
        if let item = published?.publication(forLink: url) {
            let local = ReplyMediaLink.resolvedFileURL(url, relativeTo: resolvedBases, checkExistence: checkExistence)
                ?? URL(fileURLWithPath: "/" + (ReplyMediaLink.relativeFilePath(url) ?? item.title), isDirectory: false)
            return .publication(local)
        }
        if let file = ReplyMediaLink.resolvedMediaFileURL(url, relativeTo: resolvedBases, checkExistence: checkExistence),
           media.contains(file) {
            return .media(file)
        }
        if let relative = ReplyMediaLink.relativeFilePath(url) {
            let name = (relative as NSString).lastPathComponent
            if localMedia {
                if let resolved = ReplyMediaLink.resolvedFileURL(url, relativeTo: resolvedBases, checkExistence: checkExistence) {
                    return .localFile(resolved)
                }
                return .refused(name: name.isEmpty ? relative : name,
                                reason: "SwarmHub could not locate this relative file because the bot’s workspace folder is unknown.")
            }
            return linkedFiles?.file(forLink: url).map(Self.linked) ?? .serverOnly(name.isEmpty ? relative : name)
        }
        guard !localMedia, let local = ReplyMediaLink.localFileURL(url) else {
            if ReplyMediaLink.localFileURL(url) == nil && (url.isFileURL || !ExternalLink.canOpenURL(url)) {
                let raw = url.path(percentEncoded: false)
                let name = (raw as NSString).lastPathComponent
                let display = name.isEmpty || name == "/" ? url.absoluteString : name
                let reason = url.isFileURL
                    ? "SwarmHub cannot open this file link."
                    : "SwarmHub cannot open this relative link."
                return .refused(name: display, reason: reason)
            }
            return .none
        }
        return linkedFiles?.file(forLink: url).map(Self.linked) ?? .serverOnly(local.lastPathComponent)
    }
}
