import Foundation

/// Where a bot's reply can have the files it links to (but did not publish) sent from: the bot's server, which
/// sends a file only from that bot's own folder (`GET /api/bots/{id}/linked-file`).
struct LinkedBotFiles: Equatable, Sendable {
    let serverID: String
    let botID: UUID

    /// The file a clicked link names on the bot's machine (`file://` or a bare absolute path), or nil for any other link.
    func file(forLink url: URL) -> LinkedBotFile? {
        guard let local = ReplyMediaLink.localFileURL(url) else { return nil }
        return LinkedBotFile(serverID: serverID, botID: botID, path: local.path(percentEncoded: false))
    }
}

/// One linked file on a bot's server, by the path the reply wrote.
struct LinkedBotFile: Identifiable, Hashable, Sendable {
    let serverID: String
    let botID: UUID
    let path: String

    var id: String { "\(serverID)|\(botID.uuidString)|\(path)" }
    var name: String { (path as NSString).lastPathComponent }
    /// Shown under the reply while the server sends the file.
    var openingLabel: String { "Opening \(name) from the bot’s server…" }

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
    /// A file on the bot's server that the reply only linked to: fetched from the bot's own folder.
    case linked(LinkedBotFile)
    /// A path on another machine with no way to fetch it; the name for the alert.
    case serverOnly(String)
    /// Not a file link: the default handling (a browser, say).
    case none

    /// Publications first, then media previews; a path on a remote bot's machine goes to its server when the reply
    /// is a Herdr bot's (`linkedFiles`), otherwise to the alert. Paths on this Mac keep the default handling.
    static func resolve(_ url: URL, published: HerdrReplyResults?, media: [URL], localMedia: Bool, linkedFiles: LinkedBotFiles?) -> Self {
        if let local = ReplyMediaLink.localFileURL(url), published?.publication(forLink: local) != nil { return .publication(local) }
        if let file = ReplyMediaLink.fileURL(url), media.contains(file) { return .media(file) }
        guard !localMedia, let local = ReplyMediaLink.localFileURL(url) else { return .none }
        return linkedFiles?.file(forLink: url).map(Self.linked) ?? .serverOnly(local.lastPathComponent)
    }
}
