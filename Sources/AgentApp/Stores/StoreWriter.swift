import CryptoKit
import Darwin
import Foundation

/// store.json on disk, from one `stat`: enough to notice that someone else wrote it since this window did.
/// Another writer's atomic save is a new file (inode); any other change moves its size or times.
struct StoreDiskStamp: Equatable, Sendable {
    let device: Int32, inode: UInt64, size: Int64
    let modified: [Int], changed: [Int]

    /// nil: there is no file.
    static func of(_ url: URL) throws -> StoreDiskStamp? {
        var info = stat()
        guard stat(url.path, &info) == 0 else {
            if errno == ENOENT { return nil }
            throw POSIXError(POSIXErrorCode(rawValue: errno) ?? .EIO)
        }
        return StoreDiskStamp(device: info.st_dev, inode: info.st_ino, size: info.st_size,
                              modified: [info.st_mtimespec.tv_sec, info.st_mtimespec.tv_nsec],
                              changed: [info.st_ctimespec.tv_sec, info.st_ctimespec.tv_nsec])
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

    init(url: URL) { self.url = url }

    /// SHA-256 of the bytes on disk as this window last wrote or loaded them (nil: no file).
    var digest: Data? { lock.withLock { lastDigest } }
    /// Files actually written (unchanged and refused saves are not counted).
    var writeCount: Int { lock.withLock { writes } }
    /// store.json still looks the way this window left it.
    var diskMatchesLastWrite: Bool { lock.withLock { (try? StoreDiskStamp.of(url)) == expected } }

    /// The store as it is on disk now (`data`: its bytes; nil: there is none). `digest` saves hashing it again;
    /// without one it is hashed on the writer's queue, before any later write.
    func adopt(_ data: Data?, digest known: Data? = nil) {
        let stamp = try? StoreDiskStamp.of(url)
        lock.withLock { queued = nil; expected = stamp; lastDigest = known }
        guard let data, known == nil else { return }
        queue.async { [self] in
            let hashed = Data(SHA256.hash(data: data))
            lock.withLock { lastDigest = hashed }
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
        let (expected, last) = lock.withLock { (self.expected, lastDigest) }
        let found = try StoreDiskStamp.of(url)
        if found != expected {
            // Rare: the file was touched. Only the same bytes as this window last wrote are not a conflict.
            guard let found, let last, Data(SHA256.hash(data: try Data(contentsOf: url))) == last else {
                throw BackendError.unavailable(Self.conflict)
            }
            lock.withLock { self.expected = found }
        }
        if found != nil, digest == last { return }
        try data.write(to: url, options: .atomic)   // a temporary file renamed over store.json
        let stamp = try StoreDiskStamp.of(url)
        lock.withLock { self.expected = stamp; lastDigest = digest; writes += 1 }
    }
}
