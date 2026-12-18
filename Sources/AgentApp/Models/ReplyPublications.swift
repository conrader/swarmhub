import Foundation
import UniformTypeIdentifiers

extension HerdrReplyResults {
    /// The files one reply published: what its session saved after the session's previous task or reply and
    /// before this reply. Nil when the rows do not hold the reply (another session), or hold no earlier task or
    /// reply while older rows were left unread: a page that starts after an unseen task could otherwise hand an
    /// older turn's files to this reply. `reachesStart`: the rows go back to the session's first row.
    static func files(forReply id: Int, in items: [HerdrClient.Item], reachesStart: Bool) -> [HerdrPublishedResult]? {
        guard items.contains(where: { $0.id == id && $0.kind == "reply" }) else { return nil }
        let earlier = items.filter { $0.id < id && ($0.kind == "task" || $0.kind == "reply") }.map(\.id).max()
        guard let after = earlier ?? (reachesStart ? 0 : nil) else { return nil }
        return items.filter { $0.id > after && $0.id < id }.sorted { $0.id < $1.id }
            .compactMap(HerdrPublishedResult.init).filter { $0.kind == .file }
    }

    /// The publication a Markdown link in this reply names: a link to a path (`file://`, a bare absolute path, or a
    /// safe relative path) on the bot's machine whose file name is one this reply published. The newest wins when a name was published twice.
    func publication(forLink url: URL) -> HerdrPublishedResult? {
        let name: String
        if let file = ReplyMediaLink.localFileURL(url) {
            name = file.lastPathComponent
        } else if let relative = ReplyMediaLink.relativeFilePath(url) {
            name = (relative as NSString).lastPathComponent
        } else {
            return nil
        }
        guard !name.isEmpty else { return nil }
        return items.filter { $0.kind == .file && $0.title == name }.max { $0.id < $1.id }
    }

    var files: [HerdrPublishedResult] { items.filter { $0.kind == .file } }
}

extension ChatMessage {
    /// Links in this reply's prose to files on the bot's machine, of any type.
    var localFileLinks: [ReplyMediaLink] {
        guard role == .assistant, presentation == .text, content.contains("](") else { return [] }
        let prose = TranscriptText(reply: content, segments: nil).parts.flatMap { $0 }.flatMap(\.prose)
        return ReplyMediaLink.links(in: prose, anyFile: true)
    }
}

/// The journal row a saved reply came from: `herdrJournal` is "server:id", maybe followed by more rows.
struct HerdrJournalReceipt: Equatable {
    let serverID: String
    let id: Int

    init?(_ message: ChatMessage) {
        guard let first = message.metadata["herdrJournal"]?.split(separator: " ").first,
              let colon = first.lastIndex(of: ":"), let id = Int(first[first.index(after: colon)...]), id > 0 else { return nil }
        serverID = String(first[..<colon])
        guard !serverID.isEmpty else { return nil }
        self.id = id
    }
}

/// What a downloaded publication may be handed to another app for. Anything that can run, or that macOS opens
/// as an installer, an app or a script, stays inside SwarmHub's preview.
enum PublishedFileOpening {
    static func canOpenExternally(filename: String) -> Bool {
        let ext = (filename as NSString).pathExtension
        guard !ext.isEmpty, let type = UTType(filenameExtension: ext) else { return false }
        let refused: [UTType] = [.executable, .application, .applicationBundle, .script, .shellScript, .appleScript,
                                 .package, .diskImage, .archive, .bundle, .framework, .pluginBundle, .unixExecutable,
                                 .javaScript, .pythonScript, .rubyScript, .perlScript, .phpScript,
                                 .systemPreferencesPane, .appleArchive]
        if refused.contains(where: { type.conforms(to: $0) }) { return false }
        let allowed: [UTType] = [.html, .pdf, .image, .audiovisualContent, .plainText, .rtf, .json, .xml,
                                 .commaSeparatedText, .presentation, .spreadsheet, .text]
        return allowed.contains { type.conforms(to: $0) }
    }

    /// A copy that outlives the preview sheet, so the other app can still read it after the sheet closes.
    /// One folder per journal row keeps two publications with the same name apart.
    static func keptCopy(of file: URL, journalID: Int, in root: URL = keptRoot) throws -> URL {
        try keptCopy(of: file, folder: String(journalID), in: root)
    }

    static var keptRoot: URL { FileManager.default.temporaryDirectory.appending(path: "SwarmHub Opened Files", directoryHint: .isDirectory) }

    /// `folder`: one per source, so two files with the same name stay apart.
    static func keptCopy(of file: URL, folder: String, filename: String? = nil, in root: URL = keptRoot) throws -> URL {
        let fm = FileManager.default
        let directory = root.appending(path: folder, directoryHint: .isDirectory)
        try fm.createDirectory(at: directory, withIntermediateDirectories: true, attributes: [.posixPermissions: 0o700])
        let rawName = filename.map { ($0 as NSString).lastPathComponent } ?? file.lastPathComponent
        let name = rawName.isEmpty || rawName.hasPrefix(".") || rawName == "/" ? "Published file" : rawName
        let copy = directory.appending(path: name, directoryHint: .notDirectory)
        if fm.fileExists(atPath: copy.path) { try fm.removeItem(at: copy) }
        try fm.copyItem(at: file, to: copy)
        try quarantine(copy)
        return copy
    }

    /// The file came from another machine: mark it the way a browser marks a download, so macOS checks it (and
    /// warns before running anything in it) when another app opens it.
    static func quarantine(_ file: URL) throws {
        var values = URLResourceValues()
        values.quarantineProperties = [
            "LSQuarantineAgentName": "SwarmHub",
            "LSQuarantineType": "LSQuarantineTypeWebDownload",
        ]
        var target = file
        try target.setResourceValues(values)
    }
}
