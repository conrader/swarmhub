import CryptoKit
import Darwin
import Foundation

/// store.json (or a bot message file) on disk, from one `stat`/`fstat`: enough to notice that someone else wrote it
/// since this window did. Another writer's atomic save is a new file (inode); any other change moves its size or
/// modification time. (The change time is left out: renaming our own temporary file over the target moves it.)
struct StoreDiskStamp: Equatable, Sendable {
    let device: Int32, inode: UInt64, size: Int64, modified: [Int]

    init(_ info: stat) {
        device = info.st_dev; inode = info.st_ino; size = info.st_size
        modified = [info.st_mtimespec.tv_sec, info.st_mtimespec.tv_nsec]
    }

    /// nil: there is no file.
    static func of(_ url: URL) throws -> StoreDiskStamp? {
        var info = stat()
        guard stat(url.path, &info) == 0 else {
            if errno == ENOENT { return nil }
            throw POSIXError(POSIXErrorCode(rawValue: errno) ?? .EIO)
        }
        return StoreDiskStamp(info)
    }

    /// The open file itself: the stamp and the bytes come from the same file, whatever replaces the path meanwhile.
    static func of(descriptor fd: Int32) throws -> StoreDiskStamp {
        var info = stat()
        guard fstat(fd, &info) == 0 else { throw POSIXError(POSIXErrorCode(rawValue: errno) ?? .EIO) }
        return StoreDiskStamp(info)
    }
}

/// On-disk state captured when loading per-bot message files alongside `store.json`.
struct LoadedBotMessagesState: Sendable {
    var stamps: [UUID: StoreDiskStamp] = [:]
    var digests: [UUID: Data] = [:]
    var snapshotIDs: [UUID: [UInt64]] = [:]
}

/// Encodes and writes lean `store.json` and dirty-tracked per-bot `bots/<id>.json` files off the main thread.
///
/// One serial queue does every write, so writes never overlap and land in order. Queued snapshots coalesce so only
/// the latest state is encoded and written, while every waiting continuation/callback is notified when that write
/// completes. `writeAsync(_:)` suspends without blocking the caller; `write(_:)` is the synchronous flush reserved
/// for termination, relaunch, sleep, and explicit synchronous flushes.
///
/// Another writer (a second SwarmHub, a headless command, a restore) is caught without reading unchanged files back:
/// `store.json` and every dirty `bots/<id>.json` must still have the stamp this writer left, or the write is refused.
final class StoreWriter: @unchecked Sendable {
    typealias Completion = @Sendable (_ failure: String?) -> Void
    private typealias ErrorCompletion = @Sendable (_ error: (any Error)?) -> Void
    static let conflict = "The store changed on disk. Reopen SwarmHub before saving."

    let url: URL
    private let queue = DispatchQueue(label: "SwarmHub.store-writer", qos: .userInitiated)
    private let lock = NSLock()
    // Guarded by `lock`.
    private var queued: (snapshot: StoreSnapshot, completions: [ErrorCompletion])?
    private var expected: StoreDiskStamp?
    private var lastDigest: Data?
    private var expectedBotStamps: [UUID: StoreDiskStamp] = [:]
    private var lastBotDigests: [UUID: Data] = [:]
    private var lastBotSnapshotIDs: [UUID: [UInt64]] = [:]
    private var writes = 0
    private var botFileWrites = 0
    private var writeFailed = false
    /// Bumped by `adopt`: a hash started for an older adopted file must not land after a newer one.
    private var generation = 0
    /// Tests: runs right after staging/syncing the temp files and before the post-stage conflict check and rename.
    var beforeRename: (() -> Void)?
    /// Tests: runs right after the rename, where a stat-after-write would have taken someone else's file for ours.
    var afterRename: (() -> Void)?
    /// Tests: overrides the durability sync syscall (`0` on success, non-zero on failure).
    var syncFileDescriptor: ((Int32) -> Int32)?
    /// Tests: overrides the `rename(from, to)` syscall (`0` on success, non-zero on failure).
    var renameFile: ((String, String) -> Int32)?

    init(url: URL) { self.url = url }

    static func botsDirectory(for storeURL: URL) -> URL {
        storeURL.deletingLastPathComponent().appending(path: "bots", directoryHint: .isDirectory)
    }

    static func botMessagesURL(for botID: UUID, storeURL: URL) -> URL {
        botsDirectory(for: storeURL).appending(path: "\(botID.uuidString.lowercased()).json")
    }

    /// SHA-256 of the `store.json` bytes on disk as this window last wrote or loaded them (nil: no file).
    var digest: Data? { lock.withLock { lastDigest } }
    /// Commit passes that actually wrote at least one file (unchanged and refused saves are not counted).
    var writeCount: Int { lock.withLock { writes } }
    var pendingWriteCount: Int { lock.withLock { queued?.completions.count ?? 0 } }
    /// Number of individual per-bot `bots/<id>.json` files written (tests use this to assert dirty-tracking).
    var botWriteCount: Int { lock.withLock { botFileWrites } }
    /// Whether the most recent write attempt failed (cleared by a later successful write or `adopt`).
    var lastWriteFailed: Bool { lock.withLock { writeFailed } }
    /// `store.json` and tracked per-bot message files still look the way this window left them.
    var diskMatchesLastWrite: Bool {
        let (expectedStore, botStamps) = lock.withLock { (expected, expectedBotStamps) }
        guard (try? StoreDiskStamp.of(url)) == expectedStore else { return false }
        for (botID, expectedStamp) in botStamps {
            let botURL = Self.botMessagesURL(for: botID, storeURL: url)
            if (try? StoreDiskStamp.of(botURL)) != expectedStamp { return false }
        }
        return true
    }

    /// Advisory lock coordinating cooperating writers and restores on `url`.
    static func withFileLock<T>(for url: URL, _ body: () throws -> T) throws -> T {
        let lockURL = url.deletingLastPathComponent().appending(path: ".\(url.lastPathComponent).lock")
        let fd = open(lockURL.path, O_RDWR | O_CREAT | O_CLOEXEC, S_IRUSR | S_IWUSR)
        guard fd >= 0 else { throw POSIXError(POSIXErrorCode(rawValue: errno) ?? .EIO) }
        defer {
            flock(fd, LOCK_UN)
            close(fd)
        }
        while flock(fd, LOCK_EX) != 0 {
            if errno == EINTR { continue }
            throw POSIXError(POSIXErrorCode(rawValue: errno) ?? .EIO)
        }
        return try body()
    }

    /// Reads a store file and its stamp from one open descriptor, so a write by someone else after the read is
    /// never taken for the file that was read. `afterRead`: tests, to write in that gap.
    static func read(_ url: URL, afterRead: (() -> Void)? = nil) throws -> (data: Data, stamp: StoreDiskStamp) {
        let fd = open(url.path, O_RDONLY | O_CLOEXEC)
        guard fd >= 0 else { throw CocoaError(errno == ENOENT ? .fileReadNoSuchFile : .fileReadUnknown, userInfo: [NSFilePathErrorKey: url.path]) }
        let handle = FileHandle(fileDescriptor: fd, closeOnDealloc: true)
        let stamp = try StoreDiskStamp.of(descriptor: fd)
        let data = try handle.readToEnd() ?? Data()
        afterRead?()
        return (data, stamp)
    }

    /// The store as it is on disk now: `data` and its `stamp` (from `read`), or nil for both when there is none.
    /// `digest` saves hashing it again; without one it is hashed on the writer's queue, before any later write.
    func adopt(_ data: Data?, stamp: StoreDiskStamp?, digest known: Data? = nil, botState: LoadedBotMessagesState = .init()) {
        let (current, dropped) = lock.withLock { () -> (Int, [ErrorCompletion]) in
            let dropped = queued?.completions ?? []
            queued = nil
            expected = stamp
            lastDigest = known
            expectedBotStamps = botState.stamps
            lastBotDigests = botState.digests
            lastBotSnapshotIDs = botState.snapshotIDs
            writeFailed = false
            generation += 1
            return (generation, dropped)
        }
        for completion in dropped {
            completion(BackendError.unavailable(Self.conflict))
        }
        guard let data, known == nil else { return }
        queue.async { [self] in
            let hashed = Data(SHA256.hash(data: data))
            lock.withLock { if generation == current { lastDigest = hashed } }
        }
    }

    /// Records the current on-disk stamps of pre-existing `bots/<id>.json` files for `botIDs` (used after restoring a
    /// backup into a directory that may already contain older `bots/` files, while leaving digests/snapshotIDs empty so
    /// the subsequent flush writes the restored messages).
    func adoptExistingBotStamps(for botIDs: [UUID]) {
        var stamps: [UUID: StoreDiskStamp] = [:]
        for botID in botIDs {
            let botURL = Self.botMessagesURL(for: botID, storeURL: url)
            if let stamp = try? StoreDiskStamp.of(botURL) {
                stamps[botID] = stamp
            }
        }
        lock.withLock {
            expectedBotStamps = stamps
            lastBotDigests = [:]
            lastBotSnapshotIDs = [:]
        }
    }

    /// Writes `snapshot` soon, coalescing with any already-queued snapshot so the latest always wins.
    /// `done` runs on the writer's queue once a write containing at least this snapshot finishes.
    func enqueue(_ snapshot: StoreSnapshot, done: @escaping Completion) {
        enqueueInternal(snapshot) { error in
            done(error?.localizedDescription)
        }
    }

    /// Writes `snapshot` asynchronously on the writer's serial queue without blocking the calling thread/actor.
    /// Concurrent queued snapshots coalesce cleanly; every awaiting caller resumes when the coalesced write finishes.
    func writeAsync(_ snapshot: StoreSnapshot) async throws {
        try await withCheckedThrowingContinuation { (continuation: CheckedContinuation<Void, any Error>) in
            enqueueInternal(snapshot) { error in
                if let error {
                    continuation.resume(throwing: error)
                } else {
                    continuation.resume()
                }
            }
        }
    }

    private func enqueueInternal(_ snapshot: StoreSnapshot, done: @escaping ErrorCompletion) {
        let shouldSchedule = lock.withLock { () -> Bool in
            if var existing = queued {
                existing.snapshot = snapshot
                existing.completions.append(done)
                queued = existing
                return false
            }
            queued = (snapshot, [done])
            return true
        }
        guard shouldSchedule else { return }
        queue.async { [self] in
            guard let next = lock.withLock({ () -> (snapshot: StoreSnapshot, completions: [ErrorCompletion])? in
                defer { queued = nil }
                return queued
            }) else { return }
            let failure: (any Error)?
            do {
                try perform(next.snapshot)
                failure = nil
            } catch {
                failure = error
            }
            for completion in next.completions {
                completion(failure)
            }
        }
    }

    /// Writes `snapshot` now, after any write in progress; any queued older snapshot is superseded and its waiters
    /// are notified with the outcome of this write.
    func write(_ snapshot: StoreSnapshot) throws {
        try queue.sync {
            let superseded = lock.withLock { () -> [ErrorCompletion] in
                defer { queued = nil }
                return queued?.completions ?? []
            }
            do {
                try perform(snapshot)
                for completion in superseded { completion(nil) }
            } catch {
                for completion in superseded { completion(error) }
                throw error
            }
        }
    }

    /// Waits for queued writes to finish.
    func drain() { queue.sync {} }
    /// Tests: hold queued writes back, then let them go.
    func pause() { queue.suspend() }
    func resume() { queue.resume() }

    private struct DirtyBot {
        let id: UUID
        let url: URL
        let data: Data
        let digest: Data
        let snapshotIDs: [UInt64]
    }

    private struct StagedFile {
        let tempURL: URL
        let targetURL: URL
        let stamp: StoreDiskStamp
        let botID: UUID?
        let digest: Data
        let snapshotIDs: [UInt64]?
    }

    private func perform(_ snapshot: StoreSnapshot) throws {
        do {
            var (expected, last, botStamps, botDigests, botSnapshotIDs) = lock.withLock {
                (self.expected, self.lastDigest, self.expectedBotStamps, self.lastBotDigests, self.lastBotSnapshotIDs)
            }
            try verifyFile(at: url, expected: &expected, last: last, updateStoreExpected: true)

            let currentBotIDs = Set(snapshot.bots.map(\.id))
            var dirtyBots: [DirtyBot] = []
            var refreshedSnapshotIDs: [UUID: [UInt64]] = [:]

            for bot in snapshot.bots {
                let ids = bot.messages.map(\.snapshotID)
                if let knownIDs = botSnapshotIDs[bot.id], knownIDs == ids {
                    continue
                }
                let botURL = Self.botMessagesURL(for: bot.id, storeURL: url)
                if bot.messages.isEmpty, botStamps[bot.id] == nil, botDigests[bot.id] == nil {
                    if !FileManager.default.fileExists(atPath: botURL.path) {
                        refreshedSnapshotIDs[bot.id] = ids
                        continue
                    }
                }
                let botData = try bot.encodedMessages()
                let botDigest = Data(SHA256.hash(data: botData))
                if botStamps[bot.id] != nil, botDigest == botDigests[bot.id] {
                    refreshedSnapshotIDs[bot.id] = ids
                    continue
                }
                dirtyBots.append(DirtyBot(
                    id: bot.id,
                    url: botURL,
                    data: botData,
                    digest: botDigest,
                    snapshotIDs: ids
                ))
            }

            let removedBotIDs = Set(botStamps.keys)
                .union(botDigests.keys)
                .union(botSnapshotIDs.keys)
                .subtracting(currentBotIDs)

            let leanData = try snapshot.encodedLean()
            let leanDigest = Data(SHA256.hash(data: leanData))
            let storeNeedsWrite = (expected == nil) || (leanDigest != last)

            if !storeNeedsWrite && dirtyBots.isEmpty {
                lock.withLock {
                    for (id, ids) in refreshedSnapshotIDs { self.lastBotSnapshotIDs[id] = ids }
                    for id in removedBotIDs {
                        self.expectedBotStamps.removeValue(forKey: id)
                        self.lastBotDigests.removeValue(forKey: id)
                        self.lastBotSnapshotIDs.removeValue(forKey: id)
                    }
                    writeFailed = false
                }
                return
            }

            var stagedBots: [StagedFile] = []
            var stagedStore: StagedFile?
            var committedTempURLs: Set<URL> = []
            defer {
                for staged in stagedBots where !committedTempURLs.contains(staged.tempURL) {
                    unlink(staged.tempURL.path)
                }
                if let stagedStore, !committedTempURLs.contains(stagedStore.tempURL) {
                    unlink(stagedStore.tempURL.path)
                }
            }

            if !dirtyBots.isEmpty {
                try FileManager.default.createDirectory(at: Self.botsDirectory(for: url), withIntermediateDirectories: true)
                for dirty in dirtyBots {
                    let staged = try stage(
                        data: dirty.data,
                        targetURL: dirty.url,
                        botID: dirty.id,
                        digest: dirty.digest,
                        snapshotIDs: dirty.snapshotIDs
                    )
                    stagedBots.append(staged)
                }
            }

            if storeNeedsWrite {
                stagedStore = try stage(
                    data: leanData,
                    targetURL: url,
                    botID: nil,
                    digest: leanDigest,
                    snapshotIDs: nil
                )
            }

            beforeRename?()

            try Self.withFileLock(for: url) {
                try verifyFile(at: url, expected: &expected, last: last, updateStoreExpected: true)
                for staged in stagedBots {
                    guard let botID = staged.botID else { continue }
                    var expectedBot = botStamps[botID]
                    try verifyFile(at: staged.targetURL, expected: &expectedBot, last: botDigests[botID], updateStoreExpected: false)
                    botStamps[botID] = expectedBot
                }

                // Publish dirty bot message files BEFORE lean store.json so a crash mid-commit never leaves
                // store.json referencing missing bot message files.
                if !stagedBots.isEmpty {
                    var renamedAnyBot = false
                    defer {
                        if renamedAnyBot {
                            syncDirectory(Self.botsDirectory(for: url))
                        }
                    }
                    for staged in stagedBots {
                        let rc = renameFile?(staged.tempURL.path, staged.targetURL.path)
                            ?? rename(staged.tempURL.path, staged.targetURL.path)
                        guard rc == 0 else {
                            throw POSIXError(POSIXErrorCode(rawValue: errno == 0 ? EIO : errno) ?? .EIO)
                        }
                        renamedAnyBot = true
                        committedTempURLs.insert(staged.tempURL)
                        // Record each committed bot file immediately so a failure on a later bot or store.json
                        // rename never leaves already-renamed bots causing false StoreWriter.conflict errors.
                        if let botID = staged.botID {
                            lock.withLock {
                                self.expectedBotStamps[botID] = staged.stamp
                                self.lastBotDigests[botID] = staged.digest
                                if let snapshotIDs = staged.snapshotIDs {
                                    self.lastBotSnapshotIDs[botID] = snapshotIDs
                                }
                                botFileWrites += 1
                            }
                        }
                    }
                }

                if let stagedStore {
                    if expected == nil {
                        guard renamex_np(stagedStore.tempURL.path, url.path, UInt32(RENAME_EXCL)) == 0 else {
                            if errno == EEXIST { throw BackendError.unavailable(Self.conflict) }
                            throw POSIXError(POSIXErrorCode(rawValue: errno) ?? .EIO)
                        }
                    } else {
                        let rc = renameFile?(stagedStore.tempURL.path, url.path)
                            ?? rename(stagedStore.tempURL.path, url.path)
                        guard rc == 0 else {
                            throw POSIXError(POSIXErrorCode(rawValue: errno == 0 ? EIO : errno) ?? .EIO)
                        }
                    }
                    committedTempURLs.insert(stagedStore.tempURL)
                    syncDirectory(url.deletingLastPathComponent())
                }
            }

            afterRename?()

            lock.withLock {
                if let stagedStore {
                    self.expected = stagedStore.stamp
                    self.lastDigest = stagedStore.digest
                }
                for (id, ids) in refreshedSnapshotIDs {
                    self.lastBotSnapshotIDs[id] = ids
                }
                for id in removedBotIDs {
                    self.expectedBotStamps.removeValue(forKey: id)
                    self.lastBotDigests.removeValue(forKey: id)
                    self.lastBotSnapshotIDs.removeValue(forKey: id)
                }
                writes += 1
                writeFailed = false
            }

            // Clean up orphaned per-bot files only AFTER store.json durably dropped those bots.
            for id in removedBotIDs {
                unlink(Self.botMessagesURL(for: id, storeURL: url).path)
            }
        } catch {
            lock.withLock { writeFailed = true }
            throw error
        }
    }

    private func verifyFile(at targetURL: URL, expected: inout StoreDiskStamp?, last: Data?, updateStoreExpected: Bool) throws {
        let found = try StoreDiskStamp.of(targetURL)
        if found != expected {
            // Rare: the file was touched. Only the same bytes as this window last wrote are not a conflict.
            guard found != nil, let last, let current = try? Self.read(targetURL),
                  Data(SHA256.hash(data: current.data)) == last else { throw BackendError.unavailable(Self.conflict) }
            expected = current.stamp
            if updateStoreExpected {
                lock.withLock { self.expected = current.stamp }
            }
        }
    }

    private func stage(data: Data, targetURL: URL, botID: UUID?, digest: Data, snapshotIDs: [UInt64]?) throws -> StagedFile {
        let temporary = targetURL.deletingLastPathComponent().appending(path: ".\(targetURL.lastPathComponent).saving-\(UUID().uuidString)")
        let fd = open(temporary.path, O_WRONLY | O_CREAT | O_EXCL | O_CLOEXEC, S_IRUSR | S_IWUSR)
        guard fd >= 0 else { throw POSIXError(POSIXErrorCode(rawValue: errno) ?? .EIO) }
        var kept = false
        defer { if !kept { unlink(temporary.path) } }
        let handle = FileHandle(fileDescriptor: fd, closeOnDealloc: true)
        try handle.write(contentsOf: data)
        if let syncFileDescriptor {
            if syncFileDescriptor(fd) != 0 {
                throw POSIXError(POSIXErrorCode(rawValue: errno == 0 ? EIO : errno) ?? .EIO)
            }
        } else {
            // Orders the bytes before the rename on disk (much cheaper than F_FULLFSYNC); fsync where unsupported.
            if fcntl(fd, F_BARRIERFSYNC) != 0 {
                guard fsync(fd) == 0 else {
                    throw POSIXError(POSIXErrorCode(rawValue: errno) ?? .EIO)
                }
            }
        }
        let stamp = try StoreDiskStamp.of(descriptor: fd)
        kept = true
        return StagedFile(tempURL: temporary, targetURL: targetURL, stamp: stamp, botID: botID, digest: digest, snapshotIDs: snapshotIDs)
    }

    private func syncDirectory(_ directory: URL) {
        let dirFD = open(directory.path, O_RDONLY)
        if dirFD >= 0 {
            _ = fsync(dirFD)
            close(dirFD)
        }
    }
}
