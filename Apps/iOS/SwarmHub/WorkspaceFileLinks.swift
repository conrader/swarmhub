import Foundation
import UniformTypeIdentifiers

/// Classification for workspace / bot-linked files previewed on iOS.
enum WorkspaceFileKind: Equatable, Sendable {
    case image(isSVG: Bool)
    case video(nativelyPlayable: Bool)
    case html
    case text
    case document

    private static let rasterImageExtensions: Set<String> = [
        "png", "jpg", "jpeg", "gif", "webp", "heic", "heif", "bmp", "tif", "tiff", "ico",
    ]

    private static let nativeVideoExtensions: Set<String> = [
        "mp4", "mov", "m4v",
    ]

    private static let fallbackVideoExtensions: Set<String> = [
        "webm", "mkv", "avi", "ogv",
    ]

    private static let htmlExtensions: Set<String> = [
        "html", "htm",
    ]

    private static let knownTextExtensions: Set<String> = [
        "txt", "text", "md", "markdown", "mdown", "mkd",
        "json", "jsonl", "ndjson", "jsonc", "json5",
        "yaml", "yml", "toml", "csv", "tsv", "log",
        "xml", "xhtml", "css", "scss", "sass", "less",
        "ini", "cfg", "conf", "config", "env", "properties", "plist",
        "sh", "bash", "zsh", "fish", "ksh", "csh", "ps1", "bat", "cmd",
        "swift", "rs", "py", "pyi", "rb", "go",
        "js", "mjs", "cjs", "jsx", "ts", "mts", "cts", "tsx",
        "java", "kt", "kts", "scala", "groovy",
        "c", "h", "cc", "cpp", "cxx", "hh", "hpp", "hxx", "m", "mm",
        "cs", "fs", "fsx", "php", "pl", "pm", "lua", "r",
        "zig", "nim", "ex", "exs", "erl", "hrl", "hs", "ml", "mli", "clj", "cljs", "edn", "dart",
        "vue", "svelte", "astro",
        "sql", "graphql", "gql", "proto",
        "tf", "tfvars", "hcl", "nix",
        "dockerfile", "makefile", "mk", "cmake", "gradle",
        "diff", "patch", "tex", "bib", "rst", "adoc", "org", "lock",
        "gitignore", "gitattributes", "editorconfig", "npmrc", "yarnrc", "eslintrc", "prettierrc", "babelrc",
    ]

    /// Matches HerdrWorkspace's supported linked-video containers (`media_http::is_linked_video`).
    /// Intentionally excludes `.ts` (TypeScript source code).
    static func supportsLinkedVideo(_ filename: String) -> Bool {
        let ext = (filename as NSString).pathExtension.lowercased()
        return nativeVideoExtensions.contains(ext) || fallbackVideoExtensions.contains(ext)
    }

    static func classify(filename: String) -> WorkspaceFileKind {
        let ext = (filename as NSString).pathExtension.lowercased()
        if ext == "svg" { return .image(isSVG: true) }
        if rasterImageExtensions.contains(ext) { return .image(isSVG: false) }
        if nativeVideoExtensions.contains(ext) { return .video(nativelyPlayable: true) }
        if fallbackVideoExtensions.contains(ext) { return .video(nativelyPlayable: false) }
        if htmlExtensions.contains(ext) { return .html }
        if knownTextExtensions.contains(ext) { return .text }
        let lowerName = (filename as NSString).lastPathComponent.lowercased()
        if ["readme", "license", "makefile", "dockerfile", "procfile"].contains(lowerName) {
            return .text
        }
        if !ext.isEmpty, let type = UTType(filenameExtension: ext) {
            if type.conforms(to: .svg) { return .image(isSVG: true) }
            if type.conforms(to: .image) { return .image(isSVG: false) }
            if type.conforms(to: .html) { return .html }
            if type.conforms(to: .plainText) || type.conforms(to: .sourceCode)
                || type.conforms(to: .json) || type.conforms(to: .xml) || type.conforms(to: .yaml)
            {
                return .text
            }
        }
        return .document
    }

    var isVideo: Bool {
        if case .video = self { return true }
        return false
    }
}

/// An authenticated file on the connected workspace server.
enum WorkspaceFileTarget: Equatable, Hashable, Sendable {
    /// A file inside a bot's folder (`GET /api/bots/{id}/linked-file?path=...`).
    /// `path` is either an absolute server path or a safe workspace-relative path awaiting `workspaceRoot`.
    case linkedBotFile(botID: String, path: String)
    /// A published artifact in the workspace library (`GET /api/library/files/{id}/download`).
    case libraryFile(id: Int, filename: String)
    /// A direct authenticated workspace API file route (e.g. `/api/files/...`).
    case workspaceAPIFile(route: String, filename: String)

    var filename: String {
        switch self {
        case .linkedBotFile(_, let path):
            let name = (path as NSString).lastPathComponent
            return name.isEmpty || name == "/" ? "file" : name
        case .libraryFile(_, let filename), .workspaceAPIFile(_, let filename):
            let name = (filename as NSString).lastPathComponent
            return name.isEmpty || name == "/" ? "file" : name
        }
    }

    var isRelative: Bool {
        if case .linkedBotFile(_, let path) = self {
            return !path.hasPrefix("/")
        }
        return false
    }

    var isMutableLinkedFile: Bool {
        if case .linkedBotFile = self { return true }
        return false
    }

    /// Resolves a relative linked-bot-file path against the server's `workspace_root`.
    func resolved(workspaceRoot: String) -> WorkspaceFileTarget? {
        guard case .linkedBotFile(let botID, let path) = self else { return self }
        guard !path.hasPrefix("/") else { return self }
        var root = workspaceRoot.trimmingCharacters(in: .whitespacesAndNewlines)
        guard root.hasPrefix("/"), !root.contains("\0"), !path.isEmpty, !path.contains("\0") else { return nil }
        let parts = path.split(separator: "/", omittingEmptySubsequences: false)
        guard !parts.contains(".."), !parts.contains("."), !parts.contains("") else { return nil }
        while root.count > 1, root.hasSuffix("/") { root.removeLast() }
        let folder = botID.lowercased()
        let botDir = root == "/" ? "/\(folder)" : "\(root)/\(folder)"
        return .linkedBotFile(botID: botID, path: "\(botDir)/\(path)")
    }

    private static let linkedPathAllowed = CharacterSet(
        charactersIn: "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789-._~/"
    )

    var downloadRoute: String {
        switch self {
        case .linkedBotFile(let botID, let path):
            let encoded = path.addingPercentEncoding(withAllowedCharacters: Self.linkedPathAllowed) ?? ""
            return "/api/bots/\(WorkspaceAPI.segment(botID.lowercased()))/linked-file?path=\(encoded)"
        case .libraryFile(let id, _):
            return "/api/library/files/\(id)/download"
        case .workspaceAPIFile(let route, _):
            return route
        }
    }

    var streamRoute: String {
        switch self {
        case .linkedBotFile:
            return downloadRoute + "&inline=1"
        case .libraryFile(let id, _):
            return "/api/library/files/\(id)/download?inline=1"
        case .workspaceAPIFile(let route, _):
            if route.contains("inline=1") { return route }
            return route.contains("?") ? route + "&inline=1" : route + "?inline=1"
        }
    }
}

/// Resolution result for tapping a link inside an iOS chat message.
enum ChatLinkAction: Equatable, Sendable {
    case openFile(WorkspaceFileTarget, kind: WorkspaceFileKind)
    case external(URL)
    case ignored
    case refused(name: String, reason: String)
}

/// Pure classifier & resolver for chat message links (`file://`, workspace paths, API routes, and external URLs).
enum ChatLinkResolver {
    private static let externalSchemes: Set<String> = ["http", "https", "mailto", "tel", "sms"]

    static func resolve(
        _ url: URL,
        botID: String,
        workspaceRoot: String? = nil,
        serverBaseURL: URL? = nil
    ) -> ChatLinkAction {
        if isFragmentOnly(url) {
            return .ignored
        }

        if let apiTarget = workspaceAPITarget(for: url, serverBaseURL: serverBaseURL) {
            let kind = WorkspaceFileKind.classify(filename: apiTarget.filename)
            return .openFile(apiTarget, kind: kind)
        }

        if let scheme = url.scheme?.lowercased(), externalSchemes.contains(scheme) {
            return .external(url)
        }

        if isEscapingRelativePath(url) {
            let raw = url.path(percentEncoded: false)
            let name = (raw as NSString).lastPathComponent
            return .refused(
                name: name.isEmpty ? raw : name,
                reason: "This link points outside the workspace folder, so SwarmHub will not open it."
            )
        }

        if let absolutePath = absoluteFilePath(from: url) {
            let target = WorkspaceFileTarget.linkedBotFile(botID: botID, path: absolutePath)
            let kind = WorkspaceFileKind.classify(filename: target.filename)
            return .openFile(target, kind: kind)
        }

        if let relativePath = safeRelativeFilePath(from: url) {
            let rawTarget = WorkspaceFileTarget.linkedBotFile(botID: botID, path: relativePath)
            let resolved = workspaceRoot.flatMap { rawTarget.resolved(workspaceRoot: $0) } ?? rawTarget
            let kind = WorkspaceFileKind.classify(filename: resolved.filename)
            return .openFile(resolved, kind: kind)
        }

        let raw = url.path(percentEncoded: false)
        let last = (raw as NSString).lastPathComponent
        let display = last.isEmpty || last == "/" ? url.absoluteString : last
        let reason = url.isFileURL
            ? "SwarmHub cannot open this file link."
            : "SwarmHub cannot open this link."
        return .refused(name: display, reason: reason)
    }

    static func isFragmentOnly(_ url: URL) -> Bool {
        url.scheme == nil && url.host == nil && url.query == nil
            && url.path(percentEncoded: false).isEmpty && url.fragment != nil
    }

    static func absoluteFilePath(from url: URL) -> String? {
        guard url.scheme == nil || url.isFileURL,
              url.host == nil || url.host == "" || url.host == "localhost",
              url.query == nil,
              !url.absoluteString.hasPrefix("//")
        else { return nil }
        let path = url.path(percentEncoded: false)
        guard path.hasPrefix("/"), !path.hasPrefix("//"), !path.contains("\0"), !path.hasSuffix("/") else {
            return nil
        }
        return path
    }

    private enum RelativeClassification {
        case notRelative
        case safe(String)
        case escapesRoot
    }

    static func safeRelativeFilePath(from url: URL) -> String? {
        if case .safe(let normalized) = classifyRelativePath(url) { return normalized }
        return nil
    }

    static func isEscapingRelativePath(_ url: URL) -> Bool {
        if case .escapesRoot = classifyRelativePath(url) { return true }
        return false
    }

    private static func classifyRelativePath(_ url: URL) -> RelativeClassification {
        guard url.scheme == nil, url.host == nil, url.query == nil,
              !url.absoluteString.hasPrefix("//")
        else { return .notRelative }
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

    private static func workspaceAPITarget(for url: URL, serverBaseURL: URL?) -> WorkspaceFileTarget? {
        let isRootRelativeAPI = url.scheme == nil && url.host == nil && !url.absoluteString.hasPrefix("//")
            && url.path(percentEncoded: false).hasPrefix("/api/")
        let isSameOriginAPI: Bool = {
            guard let base = serverBaseURL,
                  let urlScheme = url.scheme?.lowercased(),
                  let baseScheme = base.scheme?.lowercased(),
                  urlScheme == baseScheme,
                  let urlHost = url.host?.lowercased(),
                  let baseHost = base.host?.lowercased(),
                  urlHost == baseHost,
                  effectivePort(url) == effectivePort(base)
            else { return false }
            return url.path(percentEncoded: false).hasPrefix("/api/")
        }()
        guard isRootRelativeAPI || isSameOriginAPI else { return nil }

        guard let components = URLComponents(url: url, resolvingAgainstBaseURL: false) else { return nil }
        let path = components.path
        let segments = path.split(separator: "/").map(String.init)

        // `/api/bots/{botID}/linked-file?path=...`
        if segments.count == 4, segments[0] == "api", segments[1] == "bots", segments[3] == "linked-file",
           let filePath = components.queryItems?.first(where: { $0.name == "path" })?.value,
           !filePath.isEmpty
        {
            return .linkedBotFile(botID: segments[2], path: filePath)
        }

        // `/api/library/files/{id}/download` or `/api/library/files/{id}/image`
        if segments.count >= 4, segments[0] == "api", segments[1] == "library", segments[2] == "files",
           let fileID = Int(segments[3])
        {
            let tail = segments.count >= 5 ? segments[4] : "download"
            guard tail == "download" || tail == "image" else { return nil }
            let hint = components.queryItems?.first(where: { $0.name == "name" || $0.name == "filename" })?.value
            let filename = (hint?.isEmpty == false ? hint! : (tail == "image" ? "image-\(fileID).png" : "file-\(fileID)"))
            return .libraryFile(id: fileID, filename: filename)
        }

        // `/api/files/...`
        if segments.count >= 3, segments[0] == "api", segments[1] == "files" {
            let route: String
            if let query = components.percentEncodedQuery, !query.isEmpty {
                route = "\(components.percentEncodedPath)?\(query)"
            } else {
                route = components.percentEncodedPath
            }
            let filename = segments.last ?? "file"
            return .workspaceAPIFile(route: route, filename: filename)
        }

        return nil
    }

    private static func effectivePort(_ url: URL) -> Int? {
        if let port = url.port { return port }
        switch url.scheme?.lowercased() {
        case "https": return 443
        case "http": return 80
        default: return nil
        }
    }
}

/// Downloaded bytes and HTTP metadata for a non-streaming workspace file preview.
struct WorkspaceFileData: Sendable {
    let data: Data
    let contentType: String?
    let filename: String
}

/// Verified streaming video metadata obtained from an authenticated `Range: bytes=0-1` probe.
struct ProbedWorkspaceVideo: Equatable, Sendable {
    let target: WorkspaceFileTarget
    let filename: String
    let length: Int64
    let etag: String?
    let contentType: String?
    let nativelyPlayable: Bool
}

extension WorkspaceAPI {
    /// Dedicated media/file URLSession isolated from `WorkspaceAPI.defaultSession` so large transfers
    /// never starve chat polling or SSE connections.
    static let mediaSession: URLSession = {
        let config = URLSessionConfiguration.default
        config.waitsForConnectivity = false
        config.httpMaximumConnectionsPerHost = 6
        config.requestCachePolicy = .reloadIgnoringLocalCacheData
        config.urlCache = nil
        config.timeoutIntervalForRequest = 30
        config.timeoutIntervalForResource = 600
        return URLSession(configuration: config)
    }()

    /// Uses injected test `session` when non-default, otherwise the dedicated `mediaSession`.
    var effectiveMediaSession: URLSession {
        (session === Self.defaultSession || session === URLSession.shared) ? Self.mediaSession : session
    }

    static let linkedFilesUnsupportedMessage =
        "This bot’s server cannot send files a reply links to yet. Update SwarmHub on that server, or ask the bot to publish the file."

    private final class NoRedirectDelegate: NSObject, URLSessionTaskDelegate, Sendable {
        func urlSession(
            _ session: URLSession,
            task: URLSessionTask,
            willPerformHTTPRedirection response: HTTPURLResponse,
            newRequest request: URLRequest,
            completionHandler: @escaping @Sendable (URLRequest?) -> Void
        ) {
            completionHandler(nil)
        }
    }

    func fileRequest(_ route: String, method: String = "GET", timeout: TimeInterval = 30) -> URLRequest {
        var req = URLRequest(url: URL(string: route, relativeTo: base)!.absoluteURL, timeoutInterval: timeout)
        req.httpMethod = method
        req.setValue("Bearer \(token)", forHTTPHeaderField: "Authorization")
        req.setValue("*/*", forHTTPHeaderField: "Accept")
        req.setValue("ios", forHTTPHeaderField: "X-SwarmHub-App")
        return req
    }

    func videoRangeRequest(
        for target: WorkspaceFileTarget,
        start: Int64,
        end: Int64?,
        timeout: TimeInterval = 30
    ) -> URLRequest {
        var req = fileRequest(target.streamRoute, method: "GET", timeout: timeout)
        req.setValue("bytes=\(start)-\(end.map(String.init) ?? "")", forHTTPHeaderField: "Range")
        req.setValue("identity", forHTTPHeaderField: "Accept-Encoding")
        return req
    }

    static func parseContentRange(_ header: String?) -> (start: Int64, end: Int64, total: Int64)? {
        guard let header = header?.trimmingCharacters(in: .whitespaces),
              header.lowercased().hasPrefix("bytes ")
        else { return nil }
        let spec = header.dropFirst(6).trimmingCharacters(in: .whitespaces)
        let parts = spec.split(separator: "/", maxSplits: 1)
        guard parts.count == 2, let total = Int64(parts[1]) else { return nil }
        let bounds = parts[0].split(separator: "-", maxSplits: 1)
        guard bounds.count == 2,
              let start = Int64(bounds[0]),
              let end = Int64(bounds[1]),
              start <= end
        else { return nil }
        return (start, end, total)
    }

    static func checkedRange(
        _ response: HTTPURLResponse,
        start: Int64,
        end: Int64?
    ) throws -> (start: Int64, end: Int64, total: Int64) {
        guard let range = parseContentRange(response.value(forHTTPHeaderField: "Content-Range")),
              range.start == start,
              start >= 0,
              range.end < range.total,
              range.end == min(end ?? (range.total - 1), range.total - 1),
              response.expectedContentLength < 0 || response.expectedContentLength == range.end - start + 1
        else {
            throw Failure.http(206, "The server returned an invalid partial media response.")
        }
        return range
    }

    static func fileFailure(status: Int, body: Data, isLinkedFile: Bool) -> Failure {
        if status == 401 { return .unauthorized }
        if status == 403 { return .forbidden }
        let reason = (try? JSONSerialization.jsonObject(with: body) as? [String: Any])?["error"] as? String
        if isLinkedFile, status == 404, reason == nil {
            return .http(404, linkedFilesUnsupportedMessage)
        }
        return .http(status, reason ?? "The server answered with status \(status).")
    }

    /// Resolves a relative linked-bot-file target using cached `workspaceRoot` or a live `/api/workspace` fetch.
    func resolveTarget(
        _ target: WorkspaceFileTarget,
        cachedWorkspaceRoot: String?
    ) async throws -> WorkspaceFileTarget {
        guard target.isRelative else { return target }
        if let root = cachedWorkspaceRoot, let resolved = target.resolved(workspaceRoot: root) {
            return resolved
        }
        let info = try await workspace()
        guard let root = info.workspaceRoot, let resolved = target.resolved(workspaceRoot: root) else {
            throw Failure.http(
                422,
                "This server keeps no folders for bots, so SwarmHub cannot open relative file links. Ask the bot to publish the file."
            )
        }
        return resolved
    }

    /// Downloads an authenticated workspace file (images, HTML, text, PDFs <= 8 MB).
    func fileData(for target: WorkspaceFileTarget) async throws -> WorkspaceFileData {
        let req = fileRequest(target.downloadRoute, timeout: 60)
        let (data, response): (Data, URLResponse)
        do {
            (data, response) = try await effectiveMediaSession.data(for: req, delegate: NoRedirectDelegate())
        } catch {
            throw Self.classifyTransportError(error)
        }
        guard let http = response as? HTTPURLResponse else { throw Failure.undecodable }
        guard (200..<300).contains(http.statusCode) else {
            throw Self.fileFailure(status: http.statusCode, body: data, isLinkedFile: target.isMutableLinkedFile)
        }
        let resolvedName = Self.dispositionFilename(http.value(forHTTPHeaderField: "Content-Disposition"))
            ?? target.filename
        return WorkspaceFileData(
            data: data,
            contentType: http.value(forHTTPHeaderField: "Content-Type"),
            filename: resolvedName
        )
    }

    /// Streams an authenticated byte range from the workspace server without buffering the whole file.
    func videoRangeBytes(
        for target: WorkspaceFileTarget,
        start: Int64,
        end: Int64?
    ) async throws -> (URLSession.AsyncBytes, HTTPURLResponse) {
        let req = videoRangeRequest(for: target, start: start, end: end)
        let (bytes, response): (URLSession.AsyncBytes, URLResponse)
        do {
            (bytes, response) = try await effectiveMediaSession.bytes(for: req, delegate: NoRedirectDelegate())
        } catch {
            throw Self.classifyTransportError(error)
        }
        guard let http = response as? HTTPURLResponse,
              http.statusCode == 200 || http.statusCode == 206
        else {
            defer { bytes.task.cancel() }
            let status = (response as? HTTPURLResponse)?.statusCode ?? 0
            var errorBody = Data()
            for try await byte in bytes.prefix(4096) {
                errorBody.append(byte)
            }
            throw Self.fileFailure(status: status, body: errorBody, isLinkedFile: target.isMutableLinkedFile)
        }
        if target.isMutableLinkedFile, http.statusCode != 206 {
            bytes.task.cancel()
            throw Failure.http(http.statusCode, "Update SwarmHub on the bot’s server to stream this video.")
        }
        return (bytes, http)
    }

    /// Probes a video with `Range: bytes=0-1` so refusals, file size, and ETag are known before playback starts.
    func probeVideo(for target: WorkspaceFileTarget) async throws -> ProbedWorkspaceVideo {
        let (bytes, response) = try await videoRangeBytes(for: target, start: 0, end: 1)
        defer { bytes.task.cancel() }
        let totalLength: Int64
        if response.statusCode == 206 {
            let range = try Self.checkedRange(response, start: 0, end: 1)
            totalLength = range.total
        } else {
            let len = response.value(forHTTPHeaderField: "Content-Length").flatMap(Int64.init)
                ?? response.expectedContentLength
            guard len > 0 else { throw Failure.undecodable }
            totalLength = len
        }
        let filename = Self.dispositionFilename(response.value(forHTTPHeaderField: "Content-Disposition"))
            ?? target.filename
        let kind = WorkspaceFileKind.classify(filename: filename)
        let nativelyPlayable: Bool
        if case .video(let native) = kind {
            nativelyPlayable = native
        } else {
            let mime = response.value(forHTTPHeaderField: "Content-Type")?.lowercased() ?? ""
            nativelyPlayable = mime.contains("video/mp4") || mime.contains("video/quicktime")
        }
        return ProbedWorkspaceVideo(
            target: target,
            filename: filename,
            length: totalLength,
            etag: response.value(forHTTPHeaderField: "ETag"),
            contentType: response.value(forHTTPHeaderField: "Content-Type"),
            nativelyPlayable: nativelyPlayable
        )
    }

    /// Streams a video directly to a private temporary file using sequential byte ranges (never buffering in RAM).
    func downloadVideoToTemporaryFile(
        _ video: ProbedWorkspaceVideo,
        chunkSize: Int64 = 512 * 1024,
        onProgress: (@Sendable (Double) -> Void)? = nil
    ) async throws -> TemporaryPreviewFile {
        let tempFile = try TemporaryPreviewFile(emptyFilename: video.filename)
        let handle = try FileHandle(forWritingTo: tempFile.url)
        defer { try? handle.close() }

        var offset: Int64 = 0
        let total = video.length
        while offset < total {
            try Task.checkCancellation()
            let chunkStart = offset
            let end = min(total - 1, offset + chunkSize - 1)
            let (bytes, response) = try await videoRangeBytes(for: video.target, start: offset, end: end)
            defer { bytes.task.cancel() }
            if response.statusCode == 206 {
                let range = try Self.checkedRange(response, start: offset, end: end)
                if video.target.isMutableLinkedFile,
                   range.total != video.length || response.value(forHTTPHeaderField: "ETag") != video.etag
                {
                    throw Failure.http(206, "The video changed on the server while downloading. Try again.")
                }
            }
            var chunk = Data(capacity: Int(end - offset + 1))
            for try await byte in bytes {
                chunk.append(byte)
                if chunk.count >= 65_536 {
                    try Task.checkCancellation()
                    try handle.write(contentsOf: chunk)
                    offset += Int64(chunk.count)
                    chunk.removeAll(keepingCapacity: true)
                    if total > 0 { onProgress?(min(1, Double(offset) / Double(total))) }
                }
            }
            if !chunk.isEmpty {
                try Task.checkCancellation()
                try handle.write(contentsOf: chunk)
                offset += Int64(chunk.count)
                if total > 0 { onProgress?(min(1, Double(offset) / Double(total))) }
            }
            let received = offset - chunkStart
            if received <= 0 {
                throw Failure.http(response.statusCode, "The server returned an empty video chunk before the download finished.")
            }
            if response.statusCode == 200 { break }
        }
        guard offset == total else {
            throw Failure.http(200, "The video download ended early (\(offset) of \(total) bytes).")
        }
        onProgress?(1)
        return tempFile
    }

    private static func dispositionFilename(_ header: String?) -> String? {
        guard let header else { return nil }
        for rawPart in header.split(separator: ";") {
            let part = rawPart.trimmingCharacters(in: .whitespaces)
            if part.lowercased().hasPrefix("filename*=") {
                let value = String(part.dropFirst("filename*=".count))
                if let range = value.range(of: "''") {
                    let encoded = String(value[range.upperBound...])
                    if let decoded = encoded.removingPercentEncoding, !decoded.isEmpty {
                        return (decoded as NSString).lastPathComponent
                    }
                }
            } else if part.lowercased().hasPrefix("filename=") {
                let value = String(part.dropFirst("filename=".count))
                    .trimmingCharacters(in: CharacterSet(charactersIn: "\""))
                if !value.isEmpty {
                    return (value as NSString).lastPathComponent
                }
            }
        }
        return nil
    }
}
