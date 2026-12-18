import Foundation

/// A local media destination explicitly linked in Markdown prose. Foundation has already resolved
/// escapes and distinguished code from links, without changing transcript offsets or card indexes.
struct ReplyMediaLink: Identifiable {
    let url: URL
    let title: String
    var id: URL { url }

    static func fileURL(_ url: URL) -> URL? {
        guard let file = localFileURL(url), ChatMediaKind(filename: file.path) != nil else { return nil }
        return file
    }

    /// Resolves `url` (absolute `file://`, bare `/path`, or safe relative path) to a media file URL.
    static func resolvedMediaFileURL(_ url: URL, relativeTo baseDirectories: [URL], checkExistence: Bool = false) -> URL? {
        guard let file = resolvedFileURL(url, relativeTo: baseDirectories, checkExistence: checkExistence),
              ChatMediaKind(filename: file.path) != nil else { return nil }
        return file
    }

    /// A link to a path on the bot's own machine, of any file type: `file://` or a bare absolute path.
    static func localFileURL(_ url: URL) -> URL? {
        guard url.scheme == nil || url.isFileURL, url.host == nil || url.host == "" || url.host == "localhost",
              url.query == nil, !url.absoluteString.hasPrefix("//") else { return nil }
        let path = url.path(percentEncoded: false)
        guard path.hasPrefix("/"), !path.hasPrefix("//"), !path.contains("\0"), !path.hasSuffix("/") else { return nil }
        // Preserve the written path as the cache key. On macOS standardization strips /private
        // from an existing temporary file but keeps it after the file disappears.
        return URL(fileURLWithPath: path, isDirectory: false)
    }

    /// Normalized relative path from a scheme-less Markdown file link (e.g. `./shot.png`, `docs/spec.md#L10-L20`,
    /// `my%20dir/file%201.png`), stripping `#...` anchors and decoding percent escapes. Returns nil for absolute paths,
    /// external schemes, pure `#anchor` links, directories, NUL bytes, or `..` traversals that would escape the base root.
    static func relativeFilePath(_ url: URL) -> String? {
        guard case .safe(let normalized) = classifyRelativePath(url) else { return nil }
        return normalized
    }

    /// True when `url` is a scheme-less relative path whose `..` segments escape above its base directory
    /// (e.g. `../other.md`, `../../etc/passwd`, `docs/../../etc/passwd`).
    static func isEscapingRelativePath(_ url: URL) -> Bool {
        if case .escapesRoot = classifyRelativePath(url) { return true }
        return false
    }

    /// True for in-document fragment links like `#section-1` that have no scheme, host, or path.
    static func isFragmentOnly(_ url: URL) -> Bool {
        url.scheme == nil && url.host == nil && url.query == nil
            && url.path(percentEncoded: false).isEmpty && url.fragment != nil
    }

    private enum RelativePathClassification {
        case notRelative
        case safe(String)
        case escapesRoot
    }

    private static func classifyRelativePath(_ url: URL) -> RelativePathClassification {
        guard url.scheme == nil, url.host == nil, url.query == nil,
              !url.absoluteString.hasPrefix("//") else { return .notRelative }
        let raw = url.path(percentEncoded: false)
        guard !raw.isEmpty, !raw.hasPrefix("/"), !raw.contains("\0"), !raw.contains("\\"), !raw.hasSuffix("/") else {
            return .notRelative
        }
        var parts: [String] = []
        for segment in raw.split(separator: "/", omittingEmptySubsequences: true) {
            if segment == "." { continue }
            if segment == ".." {
                guard !parts.isEmpty else { return .escapesRoot }
                parts.removeLast()
            } else {
                parts.append(String(segment))
            }
        }
        guard !parts.isEmpty else { return .notRelative }
        return .safe(parts.joined(separator: "/"))
    }

    /// Resolves an absolute (`file://` or `/...`) or safe relative Markdown link against candidate base directories
    /// (workspace, project, or library directories). Never escapes above a base directory.
    static func resolvedFileURL(_ url: URL, relativeTo baseDirectories: [URL], checkExistence: Bool = false) -> URL? {
        if let absolute = localFileURL(url) { return absolute }
        guard let relative = relativeFilePath(url) else { return nil }
        let candidates = baseDirectories.compactMap { resolvedCandidate(relative: relative, inside: $0) }
        guard !candidates.isEmpty else { return nil }
        if checkExistence, candidates.count > 1 {
            let fm = FileManager.default
            if let existing = candidates.first(where: { fm.fileExists(atPath: $0.path) }) {
                return existing
            }
        }
        return candidates[0]
    }

    static func resolvedFileURL(_ url: URL, relativeTo baseDirectory: URL?) -> URL? {
        guard let baseDirectory else { return localFileURL(url) }
        return resolvedFileURL(url, relativeTo: [baseDirectory])
    }

    private static func resolvedCandidate(relative: String, inside baseDirectory: URL) -> URL? {
        guard baseDirectory.isFileURL else { return nil }
        var basePath = baseDirectory.path(percentEncoded: false)
        guard basePath.hasPrefix("/"), !basePath.contains("\0") else { return nil }
        while basePath.count > 1, basePath.hasSuffix("/") { basePath.removeLast() }
        let combined = basePath == "/" ? "/\(relative)" : "\(basePath)/\(relative)"
        let resolved = URL(fileURLWithPath: combined, isDirectory: false)
        let prefix = basePath == "/" ? "/" : basePath + "/"
        guard resolved.path(percentEncoded: false).hasPrefix(prefix) else { return nil }
        return resolved
    }

    /// How clicking a link inside a skill/agent library preview should be handled.
    enum LibraryLinkAction: Equatable, Sendable {
        /// Another file in the same library item (e.g. `references/guide.md`).
        case openFile(String)
        /// An in-document `#anchor` link.
        case ignored
        /// A relative, escaping, or non-external link that cannot be opened in this library preview.
        case unavailable(name: String, reason: String)
        /// A valid external link (e.g. `https://...`) handled by the default opener.
        case external
    }

    /// Resolves a link inside a skill/agent library preview against `currentFile`'s folder,
    /// staying inside the library item's file list (`availableFiles`) and refusing traversal or missing relative links
    /// with a library-appropriate message instead of falling through to bot reply link handling.
    static func libraryLinkAction(for url: URL, currentFile: String?, availableFiles: [String]) -> LibraryLinkAction {
        if isFragmentOnly(url) { return .ignored }
        let raw = url.path(percentEncoded: false)
        let lastComponent = (raw as NSString).lastPathComponent
        let display = lastComponent.isEmpty || lastComponent == "/" ? url.absoluteString : lastComponent

        if url.scheme == nil && url.host == nil && !url.absoluteString.hasPrefix("//") {
            guard url.query == nil, !raw.isEmpty, !raw.hasPrefix("/"),
                  !raw.contains("\0"), !raw.contains("\\"), !raw.hasSuffix("/") else {
                return .unavailable(name: display, reason: "This file is not in this library item.")
            }
            var baseParts: [String] = []
            if let currentFile, !currentFile.isEmpty {
                let currentParts = currentFile.split(separator: "/", omittingEmptySubsequences: true).map(String.init)
                if currentParts.count > 1 {
                    baseParts = Array(currentParts.dropLast())
                }
            }
            for segment in raw.split(separator: "/", omittingEmptySubsequences: true) {
                if segment == "." { continue }
                if segment == ".." {
                    guard !baseParts.isEmpty else {
                        return .unavailable(name: display, reason: "This link points outside this library item, so SwarmHub will not open it.")
                    }
                    baseParts.removeLast()
                } else {
                    baseParts.append(String(segment))
                }
            }
            guard !baseParts.isEmpty else {
                return .unavailable(name: display, reason: "This file is not in this library item.")
            }
            let target = baseParts.joined(separator: "/")
            if let match = availableFiles.first(where: { $0 == target }) {
                return .openFile(match)
            }
            return .unavailable(name: display, reason: "This file is not in this library item.")
        }

        if url.isFileURL || !ExternalLink.canOpenURL(url) {
            return .unavailable(name: display, reason: "SwarmHub cannot open this link from a library preview.")
        }
        return .external
    }

    /// Resolves a relative link inside a skill/agent library preview against `currentFile`'s folder,
    /// staying inside the library item's file list (`availableFiles`) and refusing traversal outside it.
    static func resolveLibraryFile(_ url: URL, currentFile: String?, availableFiles: [String]) -> String? {
        if case .openFile(let target) = libraryLinkAction(for: url, currentFile: currentFile, availableFiles: availableFiles) {
            return target
        }
        return nil
    }

    /// The media links in the prose; `anyFile` also keeps links to other local files (pages, documents).
    static func links(in blocks: [TranscriptText.Prose], anyFile: Bool = false, relativeTo baseDirectories: [URL] = [], checkExistence: Bool = false) -> [Self] {
        var seen = Set<URL>(), result: [Self] = []
        func collect(_ run: TranscriptText.Run) {
            for span in run.value.runs {
                guard let link = span.link ?? span.imageURL else { continue }
                let resolved: URL? = if anyFile {
                    resolvedFileURL(link, relativeTo: baseDirectories, checkExistence: checkExistence)
                } else {
                    resolvedMediaFileURL(link, relativeTo: baseDirectories, checkExistence: checkExistence)
                }
                guard let url = resolved, seen.insert(url).inserted else { continue }
                let label = String(run.value[span.range].characters)
                result.append(Self(url: url, title: label.isEmpty ? url.lastPathComponent : label))
            }
        }
        func visit(_ blocks: [TranscriptText.Prose]) {
            for block in blocks {
                switch block {
                case .paragraph(let run), .heading(_, let run): collect(run)
                case .quote(let children): visit(children)
                case .list(let items): for item in items { collect(item.text) }
                case .table(let rows): for row in rows { row.forEach(collect) }
                case .rule: break
                }
            }
        }
        visit(blocks)
        return result
    }
}
