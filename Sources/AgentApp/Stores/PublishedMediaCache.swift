import CryptoKit
import Foundation

/// Helper replies have journal or thread identities instead of a persisted ChatMessage UUID.
struct HelperReplyMedia {
    let server: HerdrServer
    let core: String
    let agent: HerdrClient.AgentRef
    let entry: [String]

    var published: HerdrReplyResults?

    var replyID: UUID { cacheID(entry) }
    // Downloaded results are also keyed by their immutable workspace journal ID.
    var publicationID: UUID { cacheID(["publications"]) }

    private func cacheID(_ entry: [String]) -> UUID {
        let fields = ["helper-reply", server.id, server.kind.rawValue, server.address,
                      core, agent.address, String(agent.createdMs)] + entry
        // Length prefixes keep paths, thread identifiers and arbitrary text unambiguous.
        var hash = SHA256()
        for field in fields {
            var length = UInt64(field.utf8.count).bigEndian
            withUnsafeBytes(of: &length) { hash.update(bufferPointer: $0) }
            hash.update(data: Data(field.utf8))
        }
        return hash.finalize().withUnsafeBytes { UUID(uuid: $0.loadUnaligned(as: uuid_t.self)) }
    }
}

/// A bounded persistent disk + in-memory cache of media shown in chat.
/// Files are stored with their sanitized extension so AVPlayer, PreparedImage and Quick Look can open
/// cached files directly without copying multi-MB blobs into temporary directories on every mount.
actor PublishedMediaCache {
    static let shared = PublishedMediaCache()
    private let directory: URL
    private let byteLimit: Int
    private let fileLimit: Int
    private let videoRanges = NSCache<NSString, CachedVideoRange>()
    private var videoRangesInFlight: [String: VideoRangeTransfer] = [:]

    private struct VideoRangeTransfer {
        let id: UUID
        let task: Task<Void, Never>
        var waiters: [UUID: CheckedContinuation<HerdrClient.MediaSliceResponse, Error>]
    }

    private final class CachedVideoRange: NSObject {
        let response: HerdrClient.MediaSliceResponse
        init(_ response: HerdrClient.MediaSliceResponse) { self.response = response }
    }
    private var memoryIndex: [String: URL] = [:]
    private var inFlight: [String: Task<URL, Error>] = [:]
    private var postersInFlight: [String: Task<HerdrClient.VideoPoster?, Error>] = [:]
    private var trackedBytes = 0
    private var trackedCount = 0
    private var hasScannedDirectory = false

    init(directory: URL? = nil, byteLimit: Int = 256 * 1024 * 1024, fileLimit: Int = 512) {
        self.directory = directory ?? FileManager.default.urls(for: .cachesDirectory, in: .userDomainMask)[0]
            .appending(path: Bundle.main.bundleIdentifier ?? "SwarmHub")
            .appending(path: "ChatMedia", directoryHint: .isDirectory)
        self.byteLimit = byteLimit
        self.fileLimit = fileLimit
        videoRanges.totalCostLimit = 16 * 1024 * 1024
        videoRanges.countLimit = 512
    }

    static func sanitizedExtension(for filename: String) -> String {
        let ext = (filename as NSString).pathExtension.lowercased()
        guard !ext.isEmpty, ext.count <= 10, ext.allSatisfy({ $0.isASCII && ($0.isLetter || $0.isNumber) }) else {
            return ""
        }
        return ext
    }

    /// Stable cache key scoped to workspace store, server identity, credential, immutable artifact ID, title and variant.
    static func cacheKey(for item: HerdrPublishedResult, storeURL: URL, server: HerdrServer,
                         token: String, variant: String = "full") -> String {
        // The local port of an SSH forward can change between launches. Key on the configured
        // workspace and credential instead. Only the hash is written to the cache directory.
        let identity = [storeURL.standardizedFileURL.path, server.id, server.kind.rawValue,
                        server.address, server.sshHost, server.sshUser, token, String(item.id), item.title, variant]
        let encoded = (try? JSONEncoder().encode(identity)) ?? Data(identity.joined(separator: "\0").utf8)
        return SHA256.hash(data: encoded).map { String(format: "%02x", $0) }.joined()
    }

    private func fileLocation(hash: String, filename: String) -> URL {
        let ext = Self.sanitizedExtension(for: filename)
        let base = directory.appending(path: hash)
        return ext.isEmpty ? base : base.appendingPathExtension(ext)
    }

    /// Returns the on-disk cached URL if already present, without touching the network.
    func cachedFileURL(for item: HerdrPublishedResult, storeURL: URL, server: HerdrServer,
                       token: String, variant: String = "full") -> URL? {
        let hash = Self.cacheKey(for: item, storeURL: storeURL, server: server, token: token, variant: variant)
        return existingURL(hash: hash, filename: item.title)
    }

    private func existingURL(hash: String, filename: String) -> URL? {
        let fm = FileManager.default
        if let hit = memoryIndex[hash] {
            if fm.fileExists(atPath: hit.path) {
                touchLazily(hit)
                return hit
            }
            memoryIndex.removeValue(forKey: hash)
        }
        let target = fileLocation(hash: hash, filename: filename)
        if fm.fileExists(atPath: target.path) {
            memoryIndex[hash] = target
            touchLazily(target)
            return target
        }
        // Backwards compatibility with previously cached extensionless entries.
        let legacy = directory.appending(path: hash)
        if legacy != target, fm.fileExists(atPath: legacy.path) {
            if (try? fm.moveItem(at: legacy, to: target)) != nil {
                memoryIndex[hash] = target
                touchLazily(target)
                return target
            }
            memoryIndex[hash] = legacy
            touchLazily(legacy)
            return legacy
        }
        return nil
    }

    private func touchLazily(_ url: URL) {
        if let vals = try? url.resourceValues(forKeys: [.contentModificationDateKey]),
           let modified = vals.contentModificationDate,
           Date().timeIntervalSince(modified) < 60 {
            return
        }
        try? FileManager.default.setAttributes([.modificationDate: Date()], ofItemAtPath: url.path)
    }

    /// Remember partial playback reads across player mounts without treating them as a complete file.
    func videoSlice(cacheKey: String, id: Int, range: ClosedRange<Int64>,
                    client: HerdrClient) async throws -> HerdrClient.MediaSliceResponse {
        try Task.checkCancellation()
        let key = "\(cacheKey)|\(range.lowerBound)-\(range.upperBound)"
        if let hit = videoRanges.object(forKey: key as NSString) { return hit.response }

        let waiterID = UUID()
        let response = try await withTaskCancellationHandler {
            try await withCheckedThrowingContinuation { continuation in
                if videoRangesInFlight[key] != nil {
                    videoRangesInFlight[key]?.waiters[waiterID] = continuation
                    return
                }

                let transferID = UUID()
                let task = Task {
                    let result: Result<HerdrClient.MediaSliceResponse, Error>
                    do {
                        result = .success(try await client.publishedFileSlice(id: id, range: range))
                    } catch {
                        result = .failure(error)
                    }
                    finishVideoRange(key: key, transferID: transferID, result: result)
                }
                videoRangesInFlight[key] = VideoRangeTransfer(id: transferID, task: task, waiters: [waiterID: continuation])
            }
        } onCancel: {
            Task { await self.cancelVideoRangeWaiter(key: key, waiterID: waiterID) }
        }
        try Task.checkCancellation()
        return response
    }

    private func cancelVideoRangeWaiter(key: String, waiterID: UUID) {
        guard let waiter = videoRangesInFlight[key]?.waiters.removeValue(forKey: waiterID) else { return }
        if videoRangesInFlight[key]?.waiters.isEmpty == true {
            videoRangesInFlight.removeValue(forKey: key)?.task.cancel()
        }
        waiter.resume(throwing: CancellationError())
    }

    private func finishVideoRange(key: String, transferID: UUID, result: Result<HerdrClient.MediaSliceResponse, Error>) {
        guard videoRangesInFlight[key]?.id == transferID,
              let transfer = videoRangesInFlight.removeValue(forKey: key) else { return }
        if case .success(let response) = result, response.isPartial {
            videoRanges.setObject(CachedVideoRange(response), forKey: key as NSString, cost: response.data.count)
        }
        for waiter in transfer.waiters.values {
            waiter.resume(with: result)
        }
    }

    /// Publishes a completed staging file without allocating a video-sized Data buffer.
    func storeVideo(at stagingURL: URL, length: Int64, for item: HerdrPublishedResult, storeURL: URL,
                    server: HerdrServer, token: String) {
        guard length > 0, length <= Int64(byteLimit) else { return }
        let hash = Self.cacheKey(for: item, storeURL: storeURL, server: server, token: token)
        guard existingURL(hash: hash, filename: item.title) == nil else { return }
        let url = fileLocation(hash: hash, filename: item.title)
        let fm = FileManager.default
        do {
            try fm.createDirectory(at: directory, withIntermediateDirectories: true, attributes: [.posixPermissions: 0o700])
            // Publish atomically even if the system temp directory is on another volume.
            let localStaging = directory.appending(path: ".video-\(UUID().uuidString)")
            defer { try? fm.removeItem(at: localStaging) }
            try fm.moveItem(at: stagingURL, to: localStaging)
            try fm.moveItem(at: localStaging, to: url)
            try recordSavedFile(at: url, length: Int(length), hash: hash)
        } catch {
            // Playback has already received the bytes. A cache failure is harmless.
        }
    }

    func videoPoster(for item: HerdrPublishedResult, maxPixels: Int = 840, storeURL: URL,
                    server: HerdrServer, client: HerdrClient) async throws -> HerdrClient.VideoPoster? {
        let hash = Self.cacheKey(for: item, storeURL: storeURL, server: server, token: client.token,
                                 variant: "video-poster-v1-\(maxPixels)")
        let filename = "poster.json"
        if let file = existingURL(hash: hash, filename: filename),
           let data = try? Data(contentsOf: file),
           let poster = try? JSONDecoder().decode(HerdrClient.VideoPoster.self, from: data) {
            return poster
        }
        try Task.checkCancellation()
        if let pending = postersInFlight[hash] {
            let poster = try await pending.value
            try Task.checkCancellation()
            return poster
        }
        let task = Task<HerdrClient.VideoPoster?, Error> {
            guard let poster = try await client.publishedVideoPoster(id: item.id, maxPixels: maxPixels) else { return nil }
            if let data = try? JSONEncoder().encode(poster), data.count <= byteLimit {
                try? save(data, to: fileLocation(hash: hash, filename: filename), hash: hash)
            }
            return poster
        }
        postersInFlight[hash] = task
        defer { postersInFlight.removeValue(forKey: hash) }
        let poster = try await task.value
        try Task.checkCancellation()
        return poster
    }

    func data(for item: HerdrPublishedResult, in message: UUID, storeURL: URL,
              server: HerdrServer, client: HerdrClient) async throws -> Data {
        let hash = Self.cacheKey(for: item, storeURL: storeURL, server: server, token: client.token)
        if let cached = existingURL(hash: hash, filename: item.title),
           let data = try? Data(contentsOf: cached, options: .mappedIfSafe) {
            return data
        }
        let data = try await client.publishedFile(id: item.id)
        try Task.checkCancellation()
        if data.count <= byteLimit {
            let url = fileLocation(hash: hash, filename: item.title)
            // A full or read-only cache must still let the user view a successful download.
            try? save(data, to: url, hash: hash)
        }
        return data
    }

    /// Returns a direct on-disk URL for a published artifact (coalescing concurrent downloads for the same file).
    /// Oversized files that exceed `byteLimit` are written to a temporary file with the original extension.
    func fileURL(for item: HerdrPublishedResult, in message: UUID, storeURL: URL,
                 server: HerdrServer, client: HerdrClient) async throws -> URL {
        let hash = Self.cacheKey(for: item, storeURL: storeURL, server: server, token: client.token)
        if let cached = existingURL(hash: hash, filename: item.title) {
            return cached
        }
        if let pending = inFlight[hash] {
            return try await pending.value
        }
        let task = Task<URL, Error> {
            let data = try await client.publishedFile(id: item.id)
            try Task.checkCancellation()
            return try self.commitDownloaded(data, hash: hash, filename: item.title)
        }
        inFlight[hash] = task
        defer { inFlight.removeValue(forKey: hash) }
        return try await task.value
    }

    /// Fast inline image preview URL: reuses cached full-res file if present, else fetches a server-side
    /// downscaled thumbnail (`/image?w=<maxPixels>`) falling back transparently to `/download`.
    func imagePreviewURL(for item: HerdrPublishedResult, maxPixels: Int, in message: UUID, storeURL: URL,
                         server: HerdrServer, client: HerdrClient) async throws -> URL {
        let fullHash = Self.cacheKey(for: item, storeURL: storeURL, server: server, token: client.token, variant: "full")
        let ext = Self.sanitizedExtension(for: item.title)
        let version = (ext == "jpg" || ext == "jpeg") ? "thumb-v2" : "thumb"
        let variant = "\(version)-\(maxPixels)"
        let thumbHash = Self.cacheKey(for: item, storeURL: storeURL, server: server, token: client.token, variant: variant)
        if let cachedThumb = existingURL(hash: thumbHash, filename: item.title) {
            return cachedThumb
        }
        if let cachedFull = existingURL(hash: fullHash, filename: item.title) {
            return cachedFull
        }
        if let pending = inFlight[thumbHash] {
            return try await pending.value
        }
        let task = Task<URL, Error> {
            if let thumbData = try? await client.publishedImageThumbnail(id: item.id, maxPixels: maxPixels),
               !thumbData.isEmpty {
                try Task.checkCancellation()
                return try self.commitDownloaded(thumbData, hash: thumbHash, filename: item.title)
            }
            try Task.checkCancellation()
            return try await self.fileURL(for: item, in: message, storeURL: storeURL, server: server, client: client)
        }
        inFlight[thumbHash] = task
        defer { inFlight.removeValue(forKey: thumbHash) }
        return try await task.value
    }

    /// Persistent disk cache for external `http(s)` images shown in chat and the Media tab.
    func remoteImageURL(for url: URL, session: URLSession = HerdrClient.mediaSession) async throws -> URL {
        let key = "remote|" + url.absoluteString
        let hash = SHA256.hash(data: Data(key.utf8)).map { String(format: "%02x", $0) }.joined()
        let filename = url.lastPathComponent.isEmpty ? "image.bin" : url.lastPathComponent
        if let cached = existingURL(hash: hash, filename: filename) {
            return cached
        }
        if let pending = inFlight[hash] {
            return try await pending.value
        }
        let task = Task<URL, Error> {
            var req = URLRequest(url: url, timeoutInterval: 30)
            req.httpMethod = "GET"
            let (data, response) = try await session.data(for: req)
            try Task.checkCancellation()
            if let http = response as? HTTPURLResponse, !(200..<300).contains(http.statusCode) {
                throw URLError(.badServerResponse)
            }
            guard !data.isEmpty else { throw URLError(.zeroByteResource) }
            return try self.commitDownloaded(data, hash: hash, filename: filename)
        }
        inFlight[hash] = task
        defer { inFlight.removeValue(forKey: hash) }
        return try await task.value
    }

    private func commitDownloaded(_ data: Data, hash: String, filename: String) throws -> URL {
        if data.count <= byteLimit {
            let target = fileLocation(hash: hash, filename: filename)
            do {
                try save(data, to: target, hash: hash)
                return target
            } catch {
                // Fall back to temp file if cache directory is read-only/full.
            }
        }
        let ext = Self.sanitizedExtension(for: filename)
        let temp = FileManager.default.temporaryDirectory
            .appendingPathComponent("swarmhub-media-\(hash)")
            .appendingPathExtension(ext.isEmpty ? "bin" : ext)
        try data.write(to: temp, options: .atomic)
        return temp
    }

    private func save(_ data: Data, to url: URL, hash: String? = nil) throws {
        let fm = FileManager.default
        try fm.createDirectory(at: directory, withIntermediateDirectories: true, attributes: [.posixPermissions: 0o700])
        try data.write(to: url, options: .atomic)
        try recordSavedFile(at: url, length: data.count, hash: hash)
    }

    private func recordSavedFile(at url: URL, length: Int, hash: String?) throws {
        if let hash { memoryIndex[hash] = url }
        trackedBytes += length
        trackedCount += 1
        guard !hasScannedDirectory || trackedBytes > byteLimit || trackedCount > fileLimit else { return }
        let keys: Set<URLResourceKey> = [.contentModificationDateKey, .fileSizeKey]
        let fm = FileManager.default
        let urls = try fm.contentsOfDirectory(at: directory, includingPropertiesForKeys: Array(keys), options: [.skipsHiddenFiles])
        let entries = try urls.map { ($0, try $0.resourceValues(forKeys: keys)) }
            .sorted { ($0.1.contentModificationDate ?? .distantPast) > ($1.1.contentModificationDate ?? .distantPast) }
        var bytes = 0
        var keptCount = 0
        var evicted = Set<URL>()
        for (index, entry) in entries.enumerated() {
            let size = entry.1.fileSize ?? 0
            if index >= fileLimit || bytes + size > byteLimit {
                try? fm.removeItem(at: entry.0)
                evicted.insert(entry.0.standardizedFileURL)
            } else {
                bytes += size
                keptCount += 1
            }
        }
        if !evicted.isEmpty {
            memoryIndex = memoryIndex.filter { !evicted.contains($0.value.standardizedFileURL) }
        }
        trackedBytes = bytes
        trackedCount = keptCount
        hasScannedDirectory = true
    }
}

extension AppStore {
    func publishedReplyFile(_ item: HerdrPublishedResult, messageID: UUID, serverID: String) async throws -> Data {
        guard let server = herdrServer(id: serverID) else { throw BackendError.unavailable("The server that published this result is no longer configured.") }
        let client = try herdrClient(for: server)
        guard ChatMediaKind(filename: item.title) != nil else { return try await client.publishedFile(id: item.id) }
        return try await PublishedMediaCache.shared.data(for: item, in: messageID, storeURL: fileURL, server: server, client: client)
    }

    func publishedReplyFileURL(_ item: HerdrPublishedResult, messageID: UUID, serverID: String) async throws -> URL {
        guard let server = herdrServer(id: serverID) else { throw BackendError.unavailable("The server that published this result is no longer configured.") }
        let client = try herdrClient(for: server)
        return try await PublishedMediaCache.shared.fileURL(for: item, in: messageID, storeURL: fileURL, server: server, client: client)
    }

    func publishedImagePreviewURL(_ item: HerdrPublishedResult, maxPixels: Int = 840, messageID: UUID, serverID: String) async throws -> URL {
        guard let server = herdrServer(id: serverID) else { throw BackendError.unavailable("The server that published this result is no longer configured.") }
        let client = try herdrClient(for: server)
        return try await PublishedMediaCache.shared.imagePreviewURL(for: item, maxPixels: maxPixels, in: messageID, storeURL: fileURL, server: server, client: client)
    }

    func publishedVideoPoster(_ item: HerdrPublishedResult, maxPixels: Int = 840,
                              serverID: String) async throws -> HerdrClient.VideoPoster? {
        guard let server = herdrServer(id: serverID) else { throw BackendError.unavailable("The server that published this result is no longer configured.") }
        let client = try herdrClient(for: server)
        return try await PublishedMediaCache.shared.videoPoster(
            for: item, maxPixels: maxPixels, storeURL: fileURL, server: server, client: client
        )
    }

    func publishedVideoSource(_ item: HerdrPublishedResult, serverID: String) async throws -> ChatVideoSource {
        guard let server = herdrServer(id: serverID) else { throw BackendError.unavailable("The server that published this result is no longer configured.") }
        let client = try herdrClient(for: server)
        if let file = await PublishedMediaCache.shared.cachedFileURL(
            for: item, storeURL: fileURL, server: server, token: client.token
        ) {
            return .url(file)
        }
        let key = PublishedMediaCache.cacheKey(for: item, storeURL: fileURL, server: server, token: client.token)
        return .published(cacheKey: key, filename: item.title, item: item, storeURL: fileURL, server: server, client: client)
    }
}

extension PublishedMediaCache {
    /// Retain a message-scoped copy before temporary screenshots and clips are removed.
    func localFile(_ source: URL, message: UUID, storeURL: URL, extraRoots: [URL] = []) throws -> URL {
        let identity = [storeURL.standardizedFileURL.path, message.uuidString, source.path]
        let hash = SHA256.hash(data: try JSONEncoder().encode(identity)).map { String(format: "%02x", $0) }.joined()
        let cached = directory.appendingPathComponent(hash).appendingPathExtension(source.pathExtension)
        let fm = FileManager.default
        if fm.fileExists(atPath: cached.path) {
            touchLazily(cached)
            return cached
        }
        let file = source.resolvingSymlinksInPath().standardizedFileURL
        let roots = [URL(fileURLWithPath: "/tmp"), fm.temporaryDirectory,
                     fm.homeDirectoryForCurrentUser.appending(path: "swarmhub-agents")] + extraRoots
        guard roots.contains(where: { file.path.hasPrefix($0.resolvingSymlinksInPath().standardizedFileURL.path + "/") }),
              let attrs = try? fm.attributesOfItem(atPath: file.path), attrs[.type] as? FileAttributeType == .typeRegular,
              (attrs[.ownerAccountID] as? NSNumber)?.uint32Value == getuid(),
              let size = (attrs[.size] as? NSNumber)?.intValue, size > 0 else {
            throw BackendError.unavailable("Ask the bot to attach this file again.")
        }
        guard size <= byteLimit else { return file }
        let data = try Data(contentsOf: file, options: .mappedIfSafe)
        do { try save(data, to: cached); return cached }
        catch { return file }
    }
}

extension AppStore {
    func replyMediaIsOnThisMac(_ message: ChatMessage, target: ConversationActionTarget?) -> Bool {
        // A bot can move. The server stamped on the actual reply takes precedence over its current home.
        if let receipt = message.metadata["herdrJournal"] ?? message.metadata["herdrTeamEntry"],
           let key = receipt.split(separator: " ").first, let colon = key.lastIndex(of: ":") {
            return herdrServer(id: String(key[..<colon]))?.kind == .local
        }
        guard let target, let (bot, _) = actionConversation(target), bot.backend == .herdr, !bot.isDemo else { return false }
        return herdrServer(for: bot).kind == .local
    }

    /// Where the files this bot reply links to can be fetched from: the server the reply came from (else the bot's
    /// current one), asked for that bot's own folder. Nil for a reply that is not a Herdr bot's.
    func linkedFiles(_ message: ChatMessage, target: ConversationActionTarget?) -> LinkedBotFiles? {
        guard message.role == .assistant, let target, let (bot, _) = actionConversation(target), bot.backend == .herdr, !bot.isDemo else { return nil }
        let serverID: String
        if let receipt = message.metadata["herdrJournal"] ?? message.metadata["herdrTeamEntry"],
           let key = receipt.split(separator: " ").first, let colon = key.lastIndex(of: ":") {
            serverID = String(key[..<colon])
        } else {
            serverID = herdrServer(for: bot).id
        }
        return LinkedBotFiles(
            serverID: serverID,
            botID: bot.id,
            workspaceRoot: herdrWorkspaceRoots[serverID],
            projectDirectories: grantedProjectDirectories(for: bot, on: serverID),
            libraryDirectory: herdrLibraryModels[serverID]?.library?.source
        )
    }

    /// Base directories (bot workspace, granted project folders, skill library) for resolving relative markdown links.
    func replyLinkBaseDirectories(_ message: ChatMessage, target: ConversationActionTarget?) -> [URL] {
        guard let target, let (bot, _) = actionConversation(target), bot.backend == .herdr, !bot.isDemo else { return [] }
        let serverID: String
        if let receipt = message.metadata["herdrJournal"] ?? message.metadata["herdrTeamEntry"],
           let key = receipt.split(separator: " ").first, let colon = key.lastIndex(of: ":") {
            serverID = String(key[..<colon])
        } else {
            serverID = herdrServer(for: bot).id
        }
        let isLocal = herdrServer(id: serverID)?.kind == .local
        let root = herdrWorkspaceRoots[serverID]
            ?? (isLocal ? FileManager.default.homeDirectoryForCurrentUser.appending(path: "swarmhub-agents", directoryHint: .isDirectory).path : nil)
        let files = LinkedBotFiles(
            serverID: serverID,
            botID: bot.id,
            workspaceRoot: root,
            projectDirectories: isLocal ? grantedProjectDirectories(for: bot, on: serverID) : [],
            libraryDirectory: isLocal ? herdrLibraryModels[serverID]?.library?.source : nil
        )
        return files.resolutionDirectories
    }

    private func grantedProjectDirectories(for bot: Bot, on serverID: String) -> [String] {
        let granted = herdrProjects(for: bot)
        guard !granted.isEmpty, let catalog = herdrProjectModels[serverID]?.projects else { return [] }
        return granted.compactMap { grant in
            catalog.first(where: { grant.matches($0) })?.folder
        }.filter { $0.hasPrefix("/") && !$0.contains("\0") }
    }

    func linkedBotFile(_ file: LinkedBotFile) async throws -> Data {
        let (target, client) = try await linkedTarget(file)
        return try await client.linkedFile(target)
    }

    /// Probe only the initial range so refusals still appear on click, before opening the sheet.
    func linkedVideo(_ file: LinkedBotFile) async throws -> LinkedVideo {
        let (target, client) = try await linkedTarget(file)
        let (bytes, response) = try await client.videoBytes(.linked(target), start: 0, end: 1)
        defer { bytes.task.cancel() }
        let range = try HerdrClient.checkedRange(response, start: 0, end: 1)
        return LinkedVideo(file: target, client: client, length: range.total, etag: response.value(forHTTPHeaderField: "ETag"))
    }

    private func linkedTarget(_ file: LinkedBotFile) async throws -> (LinkedBotFile, HerdrClient) {
        guard let server = herdrServer(id: file.serverID) else { throw BackendError.unavailable("The server this reply came from is no longer configured.") }
        let client = try herdrClient(for: server)
        var target = file
        if target.isRelative {
            let root: String?
            if let cached = herdrWorkspaceRoots[file.serverID] {
                root = cached
            } else {
                let workspace = try await client.workspace(useCache: true)
                if let discovered = workspace.workspaceRoot, discovered.hasPrefix("/") {
                    herdrWorkspaceRoots[file.serverID] = discovered
                }
                root = workspace.workspaceRoot
            }
            guard let root, let resolved = target.resolved(workspaceRoot: root) else {
                throw BackendError.unavailable("This server keeps no folders for bots, so SwarmHub cannot open relative file links. Ask the bot to publish the file.")
            }
            target = resolved
        }
        return (target, client)
    }
}
