import CryptoKit
import Darwin
import Foundation

/// store.json on disk, from one `stat`/`fstat`: enough to notice that someone else wrote it since this window did.
/// Another writer's atomic save is a new file (inode); any other change moves its size or modification time.
/// (The change time is left out: renaming our own temporary file over store.json moves it.)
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

/// Encodes and writes store.json off the main thread (audit #1).
///
/// One serial queue does every write, so writes never overlap and land in order. A queued snapshot is replaced by a
/// newer one before it is written: the latest always wins. `write(_:)` is the synchronous flush (terminate, an
/// update relaunch, and saves whose outcome the caller needs at once); it supersedes anything still queued.
///
/// Another writer (a second SwarmHub, a headless command, a restore) is caught without reading the file back:
/// the file must still have the stamp this writer left, or the write is refused. The digest of the last bytes
/// written replaces the copy of the whole file the store used to keep, and skips rewriting an unchanged store.
final class StoreWriter: @unchecked Sendable {
    typealias Completion = @Sendable (_ failure: String?) -> Void
    static let conflict = "The store changed on disk. Reopen SwarmHub before saving."

    let url: URL
    private let queue = DispatchQueue(label: "SwarmHub.store-writer", qos: .utility)
    private let lock = NSLock()
    // Guarded by `lock`.
    private var queued: (snapshot: StoreSnapshot, done: Completion)?
    private var expected: StoreDiskStamp?
    private var lastDigest: Data?
    private var writes = 0
    /// Bumped by `adopt`: a hash started for an older adopted file must not land after a newer one.
    private var generation = 0
    /// Tests: runs right after the rename, where a stat-after-write would have taken someone else's file for ours.
    var afterRename: (() -> Void)?

    init(url: URL) { self.url = url }

    /// SHA-256 of the bytes on disk as this window last wrote or loaded them (nil: no file).
    var digest: Data? { lock.withLock { lastDigest } }
    /// Files actually written (unchanged and refused saves are not counted).
    var writeCount: Int { lock.withLock { writes } }
    /// store.json still looks the way this window left it.
    var diskMatchesLastWrite: Bool { lock.withLock { (try? StoreDiskStamp.of(url)) == expected } }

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
    func adopt(_ data: Data?, stamp: StoreDiskStamp?, digest known: Data? = nil) {
        let current = lock.withLock { () -> Int in
            queued = nil; expected = stamp; lastDigest = known; generation += 1; return generation
        }
        guard let data, known == nil else { return }
        queue.async { [self] in
            let hashed = Data(SHA256.hash(data: data))
            lock.withLock { if generation == current { lastDigest = hashed } }
        }
    }

    /// Writes `snapshot` soon, unless a newer one arrives first. `done` runs on the writer's queue.
    func enqueue(_ snapshot: StoreSnapshot, done: @escaping Completion) {
        lock.withLock { queued = (snapshot, done) }
        queue.async { [self] in
            guard let next = lock.withLock({ () -> (snapshot: StoreSnapshot, done: Completion)? in defer { queued = nil }; return queued }) else { return }
            do { try perform(next.snapshot); next.done(nil) }
            catch { next.done(error.localizedDescription) }
        }
    }

    /// Writes `snapshot` now, after any write in progress; a snapshot still queued is older and is dropped.
    func write(_ snapshot: StoreSnapshot) throws {
        try queue.sync {
            lock.withLock { queued = nil }
            try perform(snapshot)
        }
    }

    /// Waits for queued writes to finish.
    func drain() { queue.sync {} }
    /// Tests: hold queued writes back, then let them go.
    func pause() { queue.suspend() }
    func resume() { queue.resume() }

    private func perform(_ snapshot: StoreSnapshot) throws {
        let data = try snapshot.encoded()
        let digest = Data(SHA256.hash(data: data))
        var (expected, last) = lock.withLock { (self.expected, lastDigest) }
        let found = try StoreDiskStamp.of(url)
        if found != expected {
            // Rare: the file was touched. Only the same bytes as this window last wrote are not a conflict.
            guard found != nil, let last, let current = try? Self.read(url),
                  Data(SHA256.hash(data: current.data)) == last else { throw BackendError.unavailable(Self.conflict) }
            expected = current.stamp
            lock.withLock { self.expected = current.stamp }
        }
        if expected != nil, digest == last { return }
        let stamp = try replace(with: data)
        lock.withLock { self.expected = stamp; lastDigest = digest; writes += 1 }
    }

    /// Writes a temporary file beside store.json, makes it durable, takes its stamp from the same descriptor, and
    /// renames it over store.json: a crash leaves the old file or the new one, and a write by someone else after
    /// the rename is never taken for ours.
    private func replace(with data: Data) throws -> StoreDiskStamp {
        let temporary = url.deletingLastPathComponent().appending(path: ".\(url.lastPathComponent).saving-\(UUID().uuidString)")
        let fd = open(temporary.path, O_WRONLY | O_CREAT | O_EXCL | O_CLOEXEC, S_IRUSR | S_IWUSR)
        guard fd >= 0 else { throw POSIXError(POSIXErrorCode(rawValue: errno) ?? .EIO) }
        var renamed = false
        defer { if !renamed { unlink(temporary.path) } }
        let handle = FileHandle(fileDescriptor: fd, closeOnDealloc: true)
        try handle.write(contentsOf: data)
        // Orders the bytes before the rename on disk (much cheaper than F_FULLFSYNC); fsync where unsupported.
        if fcntl(fd, F_BARRIERFSYNC) != 0 { fsync(fd) }
        let stamp = try StoreDiskStamp.of(descriptor: fd)
        guard rename(temporary.path, url.path) == 0 else { throw POSIXError(POSIXErrorCode(rawValue: errno) ?? .EIO) }
        renamed = true
        afterRename?()
        return stamp
    }
}
