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

    func loadBotSynchronously(_ botID: String, directory: URL) -> ChatHistoryCache.SavedBot? {
        let target = ChatHistoryCache.botFile(for: botID, in: directory).standardizedFileURL
        if let pending = lock.withLock({ pendingByFile[target] }) {
            switch pending {
            case .save(let pendingBotID, let saved) where pendingBotID == botID:
                return saved
            case .remove:
                return nil
            default:
                break
            }
        }
        // Cache files are written atomically, so reading this single bot's file directly
        // avoids blocking behind a full-directory background `loadAll` on `queue`.
        guard let data = try? Data(contentsOf: target),
              let envelope = try? JSONDecoder().decode(StoredBotEnvelope.self, from: data),
              envelope.botID == botID else {
            return nil
        }
        return envelope.saved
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
            var allMigratedOrPresent = true
            for (botID, saved) in legacy where result[botID] == nil {
                result[botID] = saved
                let target = ChatHistoryCache.botFile(for: botID, in: directory)
                do {
                    try writeEnvelopeAtomically(StoredBotEnvelope(botID: botID, saved: saved), to: target)
                } catch {
                    allMigratedOrPresent = false
                }
            }
            if allMigratedOrPresent {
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
    private var locallyWrittenBotIDs: Set<String> = []
    private var loaded = false
    private var loadTask: Task<Void, Never>?
    private var pendingOnLoaded: [@MainActor ([String: SavedBot]) -> Void] = []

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
        pendingOnLoaded.append(onLoaded)
        if loadTask != nil {
            return
        }
        let dir = directory
        let legacy = file
        let writer = writer
        loadTask = Task { @MainActor [weak self] in
            let decoded = await writer.loadAll(directory: dir, legacyFile: legacy)
            guard let self else { return }
            let filtered = decoded.filter { !self.locallyWrittenBotIDs.contains($0.key) }
            for (botID, saved) in filtered {
                self.entries[botID] = saved
            }
            self.loaded = true
            self.loadTask = nil
            let callbacks = self.pendingOnLoaded
            self.pendingOnLoaded.removeAll()
            for callback in callbacks {
                callback(filtered)
            }
        }
    }

    func waitForLoad() async {
        await loadTask?.value
    }

    func load() {
        guard !loaded else { return }
        loaded = true
        let decoded = writer.loadAllSynchronously(directory: directory, legacyFile: file)
        for (botID, saved) in decoded where !locallyWrittenBotIDs.contains(botID) {
            entries[botID] = saved
        }
    }

    /// Fast single-bot disk read so opening a bot chat at launch renders its cached messages
    /// immediately without waiting for every other bot's cache file to decode.
    func loadBotIfNeeded(_ botID: String) -> SavedBot? {
        if let existing = entries[botID] { return existing }
        if loaded || locallyWrittenBotIDs.contains(botID) { return nil }
        guard let saved = writer.loadBotSynchronously(botID, directory: directory) else { return nil }
        if !locallyWrittenBotIDs.contains(botID) {
            entries[botID] = saved
        }
        return entries[botID]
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
        writer.enqueueBot(botID, snapshot: snapshot, in: directory)
    }

    func flush() {
        writer.drainSynchronously()
    }

    func waitForPendingWrites() async {
        await writer.waitUntilIdle()
    }
}
