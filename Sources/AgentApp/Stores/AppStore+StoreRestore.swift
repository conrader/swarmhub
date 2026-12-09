import CryptoKit
import Darwin
import Foundation

extension AppStore {
    @discardableResult func restoreSetAsideStore() -> Bool {
        guard let offer = storeRestoreOffer else { return false }
        guard bots.isEmpty, groups.isEmpty else {
            storeRestoreOffer = nil
            storeRestoreNote = StoreRestoreCopy.failed
            return false
        }
        flushPendingSave()
        let staged = fileURL.appendingPathExtension("restoring-\(UUID().uuidString).tmp")
        defer { try? FileManager.default.removeItem(at: staged) }
        do {
            let data = try StoreRestore.backupData(at: offer.url)
            guard SHA256.hash(data: data) == offer.digest else { throw CocoaError(.fileReadCorruptFile) }
            let file = try StoreRestore.snapshot(data, storeURL: fileURL, hideSamples: herdrConfigured)
            guard StoreRestore.entries(in: file, history: grokHistory) == offer.entries else { throw CocoaError(.fileReadCorruptFile) }
            for bot in file.bots where bot.goal?.state.active == true {
                bot.goal?.wait("This goal came from a backup. Review the workspace before resuming.")
            }
            // Convert any held burst rows before publishing so a crash right after rename never replays them
            // and the Undo digest matches the published bytes.
            convertHeldRowsToUnsent(in: file.bots)
            let encoder = JSONEncoder()
            encoder.outputFormatting = .sortedKeys
            let restored = try encoder.encode(file)
            try restored.write(to: staged, options: .withoutOverwriting)
            let stamp = try StoreDiskStamp.of(staged)   // our private file, before it becomes store.json
            // Publish only to a vacant path under the shared store lock, including when another writer saved during review.
            try StoreWriter.withFileLock(for: fileURL) {
                guard renamex_np(staged.path, fileURL.path, UInt32(RENAME_EXCL)) == 0 else {
                    throw POSIXError(POSIXErrorCode(rawValue: errno) ?? .EIO)
                }
            }
            let digest = Data(SHA256.hash(data: restored))
            storeWriter.adopt(restored, stamp: stamp, digest: digest)
            storeWriter.adoptExistingBotStamps(for: file.bots.map(\.id))
            resolveStoreRecovery()
            defaults.set(true, forKey: Self.samplesMigrationKey)
            adoptRestoredStore(file)
            selectVisibleChat()
            storeRestoreNote = StoreRestoreCopy.restored(offer.entries.count)
            errorMessage = nil
            restoreLedger()
            flushNow()
            // Record the Undo baseline after ledger recovery (covering both restoreNextMessages and reconcileOrphanedSteers)
            // so immediate Undo and post-relaunch Undo match the actual settled store.json.
            if !turns.saveFailing, let current = storeRevision { rememberRestoreUndo(current) }
            turns.bursts.values.forEach { $0.timer?.cancel() }; turns.bursts = [:]
            turns.pendingFlushes.values.forEach { $0.cancel() }; turns.pendingFlushes = [:]
            return true
        } catch {
            let reviewed: Date? = defaults.object(forKey: StoreRestore.decisionKey(for: fileURL)) as? Date
            let nextOffer = StoreRestore.offer(store: fileURL, resolvedThrough: reviewed, hideSamples: herdrConfigured)
            if nextOffer == nil { resumeSavingAfterRecovery() }
            storeRestoreOffer = nextOffer
            storeRestoreNote = StoreRestoreCopy.failed
            return false
        }
    }

    private var restoreUndoKey: String { StoreRestore.decisionKey(for: fileURL) + ".undoDigest" }

    func captureRestoreUndoLiveBaseline() {
        restoreUndoLiveDigest = try? Data(SHA256.hash(data: storeSnapshot().encoded()))
    }

    /// `digest`: SHA-256 of the restored store.json.
    func rememberRestoreUndo(_ digest: Data) {
        restoreUndoRevision = digest
        captureRestoreUndoLiveBaseline()
        defaults.set(digest, forKey: restoreUndoKey)
    }

    func recoverRestoreUndoIfAvailable(_ data: Data) {
        guard let saved = defaults.data(forKey: restoreUndoKey), saved == Data(SHA256.hash(data: data)) else { return }
        restoreUndoRevision = saved
        captureRestoreUndoLiveBaseline()
        storeRestoreNote = "Restored backup."
    }

    func undoStoreRestore() {
        guard let restored = restoreUndoRevision else { return }
        flushPendingSave()
        do {
            let liveDigest = Data(SHA256.hash(data: try storeSnapshot().encoded()))
            let expectedLive = restoreUndoLiveDigest ?? restored
            guard !turns.saveFailing, !storeWriter.lastWriteFailed,
                  storeWriter.diskMatchesLastWrite, storeRevision == restored, liveDigest == expectedLive,
                  runningTurns.isEmpty else {
                throw CocoaError(.fileWriteUnknown)
            }
            // Move the adopted copy aside under the shared lock so Undo is recoverable as well.
            try StoreWriter.withFileLock(for: fileURL) {
                guard storeWriter.diskMatchesLastWrite else { throw CocoaError(.fileWriteUnknown) }
                try FileManager.default.moveItem(at: fileURL, to: fileURL.appendingPathExtension("before-restore-\(UUID().uuidString)"))
            }
            storeWriter.adopt(nil, stamp: nil)
            restoreUndoRevision = nil
            restoreUndoLiveDigest = nil
            defaults.removeObject(forKey: restoreUndoKey)
            adoptRestoredStore(StoreFile(bots: [], groups: []))
            turns.nextMessages.removeAll()
            selectVisibleChat()
            resolveStoreRecovery()
            storeRestoreNote = "Restore undone. The backup is still on this Mac."
        } catch {
            storeRestoreNote = "Your chats changed after the restore. The current store has been kept."
        }
    }

    func resolveStoreRecovery() {
        storeRestoreOffer = nil
        let latest = StoreRestore.candidates(for: fileURL).first.map(StoreRestore.date) ?? .distantPast
        defaults.set(max(Date(), latest), forKey: StoreRestore.decisionKey(for: fileURL))
    }

    func declineStoreRestore() {
        guard storeRestoreOffer != nil else { return }
        resolveStoreRecovery()
        resumeSavingAfterRecovery()
    }

    var canReviewStoreBackups: Bool {
        writerLeaseAvailable && bots.isEmpty && groups.isEmpty && !FileManager.default.fileExists(atPath: fileURL.path)
            && !StoreRestore.candidates(for: fileURL).isEmpty
    }

    func reviewStoreBackups() {
        flushPendingSave()
        guard canReviewStoreBackups else { return }
        storeRestoreOffer = StoreRestore.offer(store: fileURL, resolvedThrough: nil, hideSamples: herdrConfigured)
        if storeRestoreOffer != nil { pauseSavingForRecovery() }
    }
}
