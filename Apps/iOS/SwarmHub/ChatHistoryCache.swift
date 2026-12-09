import CryptoKit
import Foundation

/// Serial off-main-thread writer that coalesces rapid chat history cache updates per file.
final class ChatHistoryCacheWriter: @unchecked Sendable {
    static let shared = ChatHistoryCacheWriter()

    private let queue = DispatchQueue(label: "com.swarmhub.chathistorycache.io", qos: .utility)
    private let lock = NSLock()
    private var pendingByFile: [URL: [String: ChatHistoryCache.SavedBot]] = [:]
    private var scheduledFiles: Set<URL> = []

    func enqueue(snapshot: [String: ChatHistoryCache.SavedBot], to file: URL) {
        let key = file.standardizedFileURL
        let shouldSchedule: Bool = lock.withLock {
            pendingByFile[key] = snapshot
            return scheduledFiles.insert(key).inserted
        }
        guard shouldSchedule else { return }
        queue.async { [self] in
            self.drainScheduled(for: key)
        }
    }

    private func drainScheduled(for key: URL) {
        while true {
            let next: [String: ChatHistoryCache.SavedBot]? = lock.withLock {
                guard let pending = pendingByFile.removeValue(forKey: key) else {
                    scheduledFiles.remove(key)
                    return nil
                }
                return pending
            }
            guard let next else { return }
            try? Self.writeAtomically(next, to: key)
        }
    }

    func flushSynchronously(_ snapshot: [String: ChatHistoryCache.SavedBot], to file: URL) {
        let key = file.standardizedFileURL
        lock.withLock {
            _ = pendingByFile.removeValue(forKey: key)
        }
        queue.sync {
            try? Self.writeAtomically(snapshot, to: key)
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

    static func writeAtomically(_ snapshot: [String: ChatHistoryCache.SavedBot], to file: URL) throws {
        var directory = file.deletingLastPathComponent()
        try FileManager.default.createDirectory(
            at: directory,
            withIntermediateDirectories: true,
            attributes: [.protectionKey: FileProtectionType.complete]
        )
        var values = URLResourceValues()
        values.isExcludedFromBackup = true
        try directory.setResourceValues(values)
        let data = try JSONEncoder().encode(snapshot)
        try data.write(to: file, options: [.atomic, .completeFileProtection])
    }
}

/// Pairing-isolated on-disk cache of each bot's recent chat window (`items`, `before`, `notices`).
/// Enables instant 0ms chat opening with zero spinner while fresh deltas stream in the background.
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

    let file: URL
    private let writer: ChatHistoryCacheWriter
    private(set) var entries: [String: SavedBot] = [:]
    private var dirty = false
    private var loaded = false

    init(file: URL, writer: ChatHistoryCacheWriter = .shared) {
        self.file = file
        self.writer = writer
    }

    func load() {
        guard !loaded else { return }
        loaded = true
        writer.drainSynchronously()
        guard let data = try? Data(contentsOf: file),
              let decoded = try? JSONDecoder().decode([String: SavedBot].self, from: data) else {
            entries = [:]
            return
        }
        entries = decoded
    }

    func save(_ snapshot: SavedBot?, for botID: String) {
        guard loaded else { return }
        if entries[botID] == snapshot { return }
        if let snapshot {
            entries[botID] = snapshot
        } else {
            entries.removeValue(forKey: botID)
        }
        dirty = true
        let copy = entries
        dirty = false
        writer.enqueue(snapshot: copy, to: file)
    }

    func flush() {
        guard loaded else { return }
        if dirty {
            dirty = false
            writer.flushSynchronously(entries, to: file)
        } else {
            writer.drainSynchronously()
        }
    }

    func waitForPendingWrites() async {
        await writer.waitUntilIdle()
    }
}
