import CryptoKit
import Foundation

/// Serial background writer that coalesces pending journal snapshots off the main thread.
final class ChatJournalWriter: @unchecked Sendable {
    static let shared = ChatJournalWriter()

    private struct Pending {
        var snapshot: [String: ChatJournal.Saved]
        var onResult: (@Sendable (Result<Void, Error>) -> Void)?
    }

    private let queue = DispatchQueue(label: "com.swarmhub.chatjournal.io", qos: .utility)
    private let lock = NSLock()
    private var pendingByFile: [URL: Pending] = [:]
    private var scheduledFiles: Set<URL> = []
    private var writeCountByFile: [URL: Int] = [:]
    private var lastWriteOnMainThread = false
    var onBeforeWrite: (@Sendable () -> Void)?

    func writeCount(for file: URL) -> Int {
        lock.withLock { writeCountByFile[file.standardizedFileURL] ?? 0 }
    }

    func resetWriteCount(for file: URL) {
        lock.withLock { writeCountByFile[file.standardizedFileURL] = 0 }
    }

    var wroteOnMainThread: Bool {
        lock.withLock { lastWriteOnMainThread }
    }

    /// Enqueues a coalesced off-main-thread JSON encode + atomic write.
    func enqueue(snapshot: [String: ChatJournal.Saved], to file: URL, onResult: (@Sendable (Result<Void, Error>) -> Void)? = nil) {
        let key = file.standardizedFileURL
        let shouldSchedule: Bool = lock.withLock {
            pendingByFile[key] = Pending(snapshot: snapshot, onResult: onResult)
            return scheduledFiles.insert(key).inserted
        }
        guard shouldSchedule else { return }
        queue.async { [self] in
            self.drainScheduled(for: key)
        }
    }

    private func drainScheduled(for key: URL) {
        while true {
            let next: Pending? = lock.withLock {
                guard let pending = pendingByFile.removeValue(forKey: key) else {
                    scheduledFiles.remove(key)
                    return nil
                }
                return pending
            }
            guard let next else { return }
            do {
                onBeforeWrite?()
                let onMain = Thread.isMainThread
                try Self.writeAtomically(next.snapshot, to: key)
                lock.withLock {
                    writeCountByFile[key, default: 0] += 1
                    lastWriteOnMainThread = onMain
                }
                next.onResult?(.success(()))
            } catch {
                next.onResult?(.failure(error))
            }
        }
    }

    /// Synchronous write serialized with all background writes (used for durable send boundaries and recovery).
    func writeSynchronously(_ snapshot: [String: ChatJournal.Saved], to file: URL) throws {
        let key = file.standardizedFileURL
        lock.withLock {
            _ = pendingByFile.removeValue(forKey: key)
        }
        try queue.sync {
            let onMain = Thread.isMainThread
            try Self.writeAtomically(snapshot, to: key)
            lock.withLock {
                writeCountByFile[key, default: 0] += 1
                lastWriteOnMainThread = onMain
            }
        }
    }

    /// Waits for all queued background writes to finish.
    func waitUntilIdle() async {
        await withCheckedContinuation { continuation in
            queue.async { continuation.resume() }
        }
    }

    /// Synchronously drains any in-flight background writes before reading from disk.
    func drainSynchronously() {
        queue.sync {}
    }

    static func writeAtomically(_ snapshot: [String: ChatJournal.Saved], to file: URL) throws {
        var directory = file.deletingLastPathComponent()
        try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true,
                                              attributes: [.protectionKey: FileProtectionType.complete])
        var values = URLResourceValues()
        values.isExcludedFromBackup = true
        try directory.setResourceValues(values)
        let data = try JSONEncoder().encode(snapshot)
        try data.write(to: file, options: [.atomic, .completeFileProtection])
    }
}

/// One atomic snapshot per server and pairing. A pairing token is high entropy and
/// only participates in deriving the opaque filename. History pages are never archived.
@MainActor final class ChatJournal {
    struct Saved: Codable, Equatable, Sendable {
        var session: SessionRef?
        var draft: String
        var draftAttachments: [TaskAttachment]?
        var draftRevision: Int
        var outbox: [MobileStore.Chat.Outgoing]
        var choiceSubmissions: [String: MobileStore.Chat.ChoiceSubmission]?
        var dismissedSendFailures: Set<String>?

        init(_ chat: MobileStore.Chat) {
            session = chat.session
            draft = chat.draft
            draftAttachments = chat.draftAttachments.isEmpty ? nil : chat.draftAttachments
            draftRevision = chat.draftRevision
            outbox = chat.outbox
            choiceSubmissions = chat.choiceSubmissions.isEmpty ? nil : chat.choiceSubmissions
            dismissedSendFailures = chat.dismissedSendFailures.isEmpty ? nil : chat.dismissedSendFailures
        }

        func restored(interrupted: Bool = true) -> MobileStore.Chat {
            var chat = MobileStore.Chat()
            chat.select(session)
            chat.draft = draft
            chat.draftAttachments = draftAttachments ?? []
            chat.draftRevision = draftRevision
            chat.choiceSubmissions = choiceSubmissions ?? [:]
            chat.dismissedSendFailures = dismissedSendFailures ?? []
            var interruptedIDs: [String] = []
            chat.outbox = outbox.map { original in
                guard interrupted else { return original }
                var item = original
                switch item.delivery {
                case .waiting:
                    item.delivery = .failed("Sending was interrupted before the request started.")
                    interruptedIDs.append(item.id)
                case .sending:
                    item.delivery = .uncertain("The request may have started before the app closed.")
                    interruptedIDs.append(item.id)
                default: break
                }
                return item
            }
            if interrupted {
                for itemID in interruptedIDs.reversed() {
                    chat.restoreDraftIfUnchanged(for: itemID)
                }
                let outboxIDs = Set(chat.outbox.map(\.id))
                for (lineID, submission) in chat.choiceSubmissions where submission.phase == .submitting {
                    if let outboxID = submission.outboxID, outboxIDs.contains(outboxID) {
                        continue
                    }
                    chat.choiceSubmissions.removeValue(forKey: lineID)
                }
            }
            chat.rebuild()
            return chat
        }
    }

    static func file(for api: WorkspaceAPI, directory: URL) -> URL {
        let identity = api.base.absoluteString + "\u{0}" + api.token
        let key = SHA256.hash(data: Data(identity.utf8)).map { String(format: "%02x", $0) }.joined()
        return directory.appendingPathComponent(key + ".json")
    }

    let file: URL
    private let writer: ChatJournalWriter
    private(set) var saved: [String: Saved] = [:]
    private var dirty = false
    private(set) var loaded = false
    private var flushGeneration: UInt64 = 0
    var onAsyncFlushResult: ((Result<Void, Error>) -> Void)?

    init(file: URL, writer: ChatJournalWriter = .shared) {
        self.file = file
        self.writer = writer
    }

    func read() throws {
        guard !loaded else { return }
        writer.drainSynchronously()
        var disk: [String: Saved]
        do { disk = try JSONDecoder().decode([String: Saved].self, from: Data(contentsOf: file)) }
        catch let error as CocoaError where error.code == .fileReadNoSuchFile { disk = [:] }

        // If protection or a read error kept the file closed, merge anything typed
        // in the meantime before allowing writes. Retain both versions of a draft.
        for (id, edits) in saved {
            var chat = disk[id]?.restored() ?? MobileStore.Chat()
            if edits.draftRevision > 0 {
                if !chat.draft.isEmpty && chat.draft != edits.draft {
                    chat.outbox.append(.init(id: "local" + UUID().uuidString, text: chat.draft,
                                             atMs: Int64(Date.now.timeIntervalSince1970 * 1000),
                                             draftRevision: chat.draftRevision, delivery: .failed(MessageDelivery.recoveredDraft)))
                }
                chat.draft = edits.draft
                chat.draftRevision += edits.draftRevision
            }
            chat.outbox += edits.outbox
            for (lineID, submission) in edits.choiceSubmissions ?? [:] {
                chat.choiceSubmissions[lineID] = submission
            }
            chat.dismissedSendFailures.formUnion(edits.dismissedSendFailures ?? [])
            disk[id] = Saved(chat)
            dirty = true
        }
        saved = disk
        loaded = true
    }

    func save(_ chat: MobileStore.Chat, for botID: String, immediately: Bool = true) throws {
        let entry = Saved(chat)
        guard loaded else {
            if chat.draftRevision > 0 || !chat.outbox.isEmpty || !chat.choiceSubmissions.isEmpty { saved[botID] = entry }
            throw CocoaError(.fileReadUnknown)
        }
        if saved[botID] != entry {
            saved[botID] = entry
            dirty = true
        }
        if immediately {
            try flush()
        } else {
            scheduleFlush()
        }
    }

    /// Offloads JSON encoding + atomic write onto the serial background writer, coalescing rapid updates.
    func scheduleFlush() {
        guard dirty else { return }
        flushGeneration &+= 1
        let generation = flushGeneration
        let snapshot = saved
        dirty = false
        writer.enqueue(snapshot: snapshot, to: file) { [weak self] result in
            Task { @MainActor in
                guard let self, self.flushGeneration == generation else { return }
                if case .failure = result {
                    self.dirty = true
                }
                self.onAsyncFlushResult?(result)
            }
        }
    }

    /// Durable synchronous flush serialized with background writes.
    func flush() throws {
        guard dirty else {
            writer.drainSynchronously()
            return
        }
        flushGeneration &+= 1
        try writer.writeSynchronously(saved, to: file)
        dirty = false
    }

    func waitForPendingWrites() async {
        await writer.waitUntilIdle()
    }
}
