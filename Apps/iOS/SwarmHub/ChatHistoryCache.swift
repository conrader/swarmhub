import CryptoKit
import Foundation

/// Serial off-main-thread I/O worker for per-bot chat history cache files.
/// Coalesces rapid updates per bot file so updating one bot never re-encodes or rewrites the rest of the fleet.
final class ChatHistoryCacheWriter: @unchecked Sendable {
    static let shared = ChatHistoryCacheWriter()

    private enum PendingWrite {
        case save(botID: String, snapshot: ChatHistoryCache.SavedBot)
        case remove
    }

    private struct StoredBotEnvelope: Codable {
        let botID: String
        let saved: ChatHistoryCache.SavedBot
    }

    private let queue = DispatchQueue(label: "com.swarmhub.chathistorycache.io", qos: .utility)
    private let lock = NSLock()
    private var pendingByFile: [URL: PendingWrite] = [:]
    private var scheduledFiles: Set<URL> = []

    func enqueueBot(_ botID: String, snapshot: ChatHistoryCache.SavedBot?, in directory: URL) {
        let key = ChatHistoryCache.botFile(for: botID, in: directory).standardizedFileURL
        let op: PendingWrite = snapshot.map { .save(botID: botID, snapshot: $0) } ?? .remove
        let shouldSchedule: Bool = lock.withLock {
            pendingByFile[key] = op
            return scheduledFiles.insert(key).inserted
        }
        guard shouldSchedule else { return }
        queue.async { [self] in
            self.drainScheduled(for: key)
        }
    }

    private func drainScheduled(for key: URL) {
        while true {
            let next: PendingWrite? = lock.withLock {
                guard let pending = pendingByFile.removeValue(forKey: key) else {
                    scheduledFiles.remove(key)
                    return nil
                }
                return pending
            }
            guard let next else { return }
            switch next {
            case .save(let botID, let saved):
                try? Self.writeEnvelopeAtomically(StoredBotEnvelope(botID: botID, saved: saved), to: key)
            case .remove:
                try? FileManager.default.removeItem(at: key)
            }
        }
    }

    func flushBotsSynchronously(_ items: [(botID: String, snapshot: ChatHistoryCache.SavedBot?)], in directory: URL) {
        for (botID, _) in items {
            let key = ChatHistoryCache.botFile(for: botID, in: directory).standardizedFileURL
            lock.withLock { _ = pendingByFile.removeValue(forKey: key) }
        }
        queue.sync {
            for (botID, snapshot) in items {
                let file = ChatHistoryCache.botFile(for: botID, in: directory).standardizedFileURL
                if let snapshot {
                    try? Self.writeEnvelopeAtomically(StoredBotEnvelope(botID: botID, saved: snapshot), to: file)
                } else {
                    try? FileManager.default.removeItem(at: file)
                }
            }
        }
    }

    func loadAll(directory: URL, legacyFile: URL) async -> [String: ChatHistoryCache.SavedBot] {
        await withCheckedContinuation { continuation in
            queue.async {
                let loaded = Self.readDirectoryAndMigrateLegacy(directory: directory, legacyFile: legacyFile)
                continuation.resume(returning: loaded)
            }
        }
    }

    func loadAllSynchronously(directory: URL, legacyFile: URL) -> [String: ChatHistoryCache.SavedBot] {
        queue.sync {
            Self.readDirectoryAndMigrateLegacy(directory: directory, legacyFile: legacyFile)
        }
    }

    func drainSynchronously() {
        queue.sync {}
    }

    func waitUntilIdle() async {
        await withCheckedContinuation { continuation in
            queue.async { continuation.resume() }
        }
    }

    private static func ensureDirectory(_ directory: URL) throws {
        var dir = directory
        try FileManager.default.createDirectory(
            at: dir,
            withIntermediateDirectories: true,
            attributes: [.protectionKey: FileProtectionType.complete]
        )
        var values = URLResourceValues()
        values.isExcludedFromBackup = true
        try dir.setResourceValues(values)
    }

    private static func writeEnvelopeAtomically(_ envelope: StoredBotEnvelope, to file: URL) throws {
        try ensureDirectory(file.deletingLastPathComponent())
        let data = try JSONEncoder().encode(envelope)
        try data.write(to: file, options: [.atomic, .completeFileProtection])
    }

    private static func readDirectoryAndMigrateLegacy(directory: URL, legacyFile: URL) -> [String: ChatHistoryCache.SavedBot] {
        var result: [String: ChatHistoryCache.SavedBot] = [:]
        let fm = FileManager.default
        let decoder = JSONDecoder()

        if let urls = try? fm.contentsOfDirectory(at: directory, includingPropertiesForKeys: nil) {
            for url in urls where url.pathExtension == "json" {
                guard let data = try? Data(contentsOf: url),
                      let envelope = try? decoder.decode(StoredBotEnvelope.self, from: data) else { continue }
                result[envelope.botID] = envelope.saved
            }
        }

        // Clean one-time migration from legacy monolithic `<key>.history.json`.
        if fm.fileExists(atPath: legacyFile.path),
           let data = try? Data(contentsOf: legacyFile),
           let legacy = try? decoder.decode([String: ChatHistoryCache.SavedBot].self, from: data) {
            var migratedAny = false
            for (botID, saved) in legacy where result[botID] == nil {
                result[botID] = saved
                let target = ChatHistoryCache.botFile(for: botID, in: directory)
                try? writeEnvelopeAtomically(StoredBotEnvelope(botID: botID, saved: saved), to: target)
                migratedAny = true
            }
            if migratedAny || legacy.isEmpty {
                try? fm.removeItem(at: legacyFile)
            }
        }

        return result
    }
}

/// Pairing-isolated on-disk cache of each bot's recent chat window (`items`, `before`, `notices`).
/// Stores one small file per bot and performs all JSON decoding/encoding off `MainActor`.
@MainActor final class ChatHistoryCache {
    nonisolated static let maxItemsPerBot = 120
    nonisolated static let maxNoticesPerBot = 120

    struct SavedBot: Codable, Equatable, Sendable {
        let session: SessionRef
        var botName: String? = nil
        let items: [HistoryPage.Item]
        let before: Int?
        let notices: [BotHistory.Entry]
        let readTarget: Int?
    }

    static func file(for api: WorkspaceAPI, directory: URL) -> URL {
        let identity = api.base.absoluteString + "\u{0}" + api.token
        let key = SHA256.hash(data: Data(identity.utf8)).map { String(format: "%02x", $0) }.joined()
        return directory.appendingPathComponent(key + ".history.json")
    }

    nonisolated static func botDirectory(for legacyFile: URL) -> URL {
        let stem = legacyFile.deletingPathExtension().lastPathComponent
        return legacyFile.deletingLastPathComponent().appendingPathComponent(stem, isDirectory: true)
    }

    nonisolated static func botFile(for botID: String, in directory: URL) -> URL {
        let key = SHA256.hash(data: Data(botID.utf8)).map { String(format: "%02x", $0) }.joined()
        return directory.appendingPathComponent(key + ".json")
    }

    let file: URL
    let directory: URL
    private let writer: ChatHistoryCacheWriter
    private(set) var entries: [String: SavedBot] = [:]
    private var dirtyBotIDs: Set<String> = []
    private var locallyWrittenBotIDs: Set<String> = []
    private var loaded = false
    private var loadTask: Task<[String: SavedBot], Never>?

    init(file: URL, writer: ChatHistoryCacheWriter = .shared) {
        self.file = file
        self.directory = Self.botDirectory(for: file)
        self.writer = writer
    }

    /// Loads cache off MainActor and invokes `onLoaded` on MainActor once ready.
    func loadAsync(onLoaded: @escaping @MainActor ([String: SavedBot]) -> Void) {
        if loaded {
            onLoaded(entries)
            return
        }
        if let existing = loadTask {
            Task { @MainActor [weak self] in
                _ = await existing.value
                guard let self else { return }
                onLoaded(self.entries)
            }
            return
        }
        let dir = directory
        let legacy = file
        let writer = writer
        let task = Task<[String: SavedBot], Never> {
            await writer.loadAll(directory: dir, legacyFile: legacy)
        }
        loadTask = task
        Task { @MainActor [weak self] in
            let decoded = await task.value
            guard let self else { return }
            for (botID, saved) in decoded where !self.locallyWrittenBotIDs.contains(botID) {
                self.entries[botID] = saved
            }
            self.loaded = true
            self.loadTask = nil
            onLoaded(decoded)
        }
    }

    func waitForLoad() async {
        if let task = loadTask {
            _ = await task.value
            // Yield once so the @MainActor continuation that applies entries finishes.
            await Task.yield()
        }
    }

    func load() {
        guard !loaded else { return }
        loaded = true
        let decoded = writer.loadAllSynchronously(directory: directory, legacyFile: file)
        for (botID, saved) in decoded where !locallyWrittenBotIDs.contains(botID) {
            entries[botID] = saved
        }
    }

    func save(_ snapshot: SavedBot?, for botID: String) {
        if entries[botID] == snapshot && locallyWrittenBotIDs.contains(botID) { return }
        if entries[botID] == snapshot && loaded { return }
        locallyWrittenBotIDs.insert(botID)
        if let snapshot {
            entries[botID] = snapshot
        } else {
            entries.removeValue(forKey: botID)
        }
        dirtyBotIDs.remove(botID)
        writer.enqueueBot(botID, snapshot: snapshot, in: directory)
    }

    func flush() {
        if !dirtyBotIDs.isEmpty {
            let pending = dirtyBotIDs.map { ($0, entries[$0]) }
            dirtyBotIDs.removeAll()
            writer.flushBotsSynchronously(pending, in: directory)
        } else {
            writer.drainSynchronously()
        }
    }

    func waitForPendingWrites() async {
        await writer.waitUntilIdle()
    }
}
