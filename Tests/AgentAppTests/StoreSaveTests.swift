import AppKit
import Foundation
import Testing
@testable import AgentApp

// Audit #1 (2026-12-04): store.json is written off the main thread. A save takes a value snapshot on main later,
// coalesced to one write per window with the latest state; terminate and an update relaunch flush at once.

@MainActor private func coalescingStore(_ url: URL = temporaryStore(), delay: Duration) throws -> AppStore {
    try FileManager.default.createDirectory(at: url.deletingLastPathComponent(), withIntermediateDirectories: true)
    let store = AppStore(storeURL: url, autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
    store.saveDelay = delay
    return store
}

private func savedNames(_ url: URL) throws -> [String] { try StoreFile.decode(Data(contentsOf: url)).bots.map(\.name) }

@Test @MainActor func manySavesInOneWindowWriteOnceWithTheLastState() async throws {
    let store = try coalescingStore(delay: .milliseconds(200))
    let bot = Bot(name: "v0", backend: .herdr)
    store.bots = [bot]
    for step in 1...25 { bot.name = "v\(step)"; store.save() }
    // Nothing is encoded or written by the calls themselves.
    #expect(store.storeWriter.writeCount == 0)
    #expect(!FileManager.default.fileExists(atPath: store.fileURL.path))
    try await waitUntil { store.storeWriter.writeCount == 1 }
    store.storeWriter.drain()
    #expect(!store.hasPendingSave)
    #expect(store.storeWriter.writeCount == 1)
    #expect(try savedNames(store.fileURL) == ["v25"])
}

@Test @MainActor func aWriterKeepsOnlyTheLatestOfQueuedSnapshots() async throws {
    let store = try coalescingStore(delay: .seconds(600))
    let bot = Bot(name: "first", backend: .herdr); store.bots = [bot]
    store.storeWriter.pause()
    store.commitPendingSave()
    bot.name = "second"; store.commitPendingSave()
    bot.name = "third"; store.commitPendingSave()
    store.storeWriter.resume()
    store.storeWriter.drain()
    #expect(store.storeWriter.writeCount == 1)
    #expect(try savedNames(store.fileURL) == ["third"])
}

@Test @MainActor func flushNowWritesAPendingSaveSynchronously() throws {
    let store = try coalescingStore(delay: .seconds(600))
    store.bots = [Bot(name: "Kept", backend: .herdr)]
    store.save()
    #expect(store.hasPendingSave)
    store.flushNow()
    #expect(!store.hasPendingSave)
    #expect(try savedNames(store.fileURL) == ["Kept"])
}

// No launch work ran (as after a store recovery): the first coalesced save watches for quit, sleep and relaunch.
@Test @MainActor func terminateFlushesThePendingSaveSynchronously() throws {
    let store = try coalescingStore(delay: .seconds(600))
    store.bots = [Bot(name: "Quit", backend: .herdr)]
    store.save()
    NotificationCenter.default.post(name: NSApplication.willTerminateNotification, object: nil)
    #expect(!store.hasPendingSave)
    #expect(try savedNames(store.fileURL) == ["Quit"])
}

@Test @MainActor func anUpdateRelaunchFlushesThePendingSaveSynchronously() throws {
    let store = try coalescingStore(delay: .seconds(600))
    store.bots = [Bot(name: "Update", backend: .herdr)]
    store.save()
    NotificationCenter.default.post(name: AppUpdater.willRelaunchNotification, object: nil)
    #expect(try savedNames(store.fileURL) == ["Update"])
}

@Test @MainActor func sleepFlushesThePendingSaveSynchronously() throws {
    let store = try coalescingStore(delay: .seconds(600))
    store.bots = [Bot(name: "Sleep", backend: .herdr)]
    store.save()
    NSWorkspace.shared.notificationCenter.post(name: NSWorkspace.willSleepNotification, object: nil)
    #expect(try savedNames(store.fileURL) == ["Sleep"])
}

@Test @MainActor func aForeignWriteRightAfterOurRenameIsNotAdoptedAsOurs() throws {
    let store = try coalescingStore(delay: .seconds(600))
    store.bots = [Bot(name: "Mine", backend: .herdr)]
    let foreign = Data("{\"version\":2,\"bots\":[],\"groups\":[]}".utf8)
    store.storeWriter.afterRename = { [url = store.fileURL] in try? foreign.write(to: url, options: .atomic) }
    store.flushNow()
    store.storeWriter.afterRename = nil
    #expect(!store.turns.saveFailing)
    store.bots[0].name = "Later"
    store.flushNow()
    #expect(store.turns.saveFailing)
    #expect(try Data(contentsOf: store.fileURL) == foreign)
}

@Test @MainActor func aForeignWriteRightAfterTheLoadIsNotAdoptedAsTheLoadedFile() throws {
    let url = temporaryStore()
    try FileManager.default.createDirectory(at: url.deletingLastPathComponent(), withIntermediateDirectories: true)
    let original = try StoreSnapshot(StoreFile(bots: [Bot(name: "Loaded", backend: .herdr)], groups: [])).encoded()
    try original.write(to: url)
    let foreign = Data("{\"version\":2,\"bots\":[],\"groups\":[]}".utf8)
    let (data, stamp) = try StoreWriter.read(url, afterRead: { try? foreign.write(to: url, options: .atomic) })
    #expect(data == original)
    let writer = StoreWriter(url: url)
    writer.adopt(data, stamp: stamp)
    #expect(throws: (any Error).self) { try writer.write(StoreSnapshot(StoreFile(bots: [Bot(name: "Stale", backend: .herdr)], groups: []))) }
    #expect(try Data(contentsOf: url) == foreign)
}

@Test @MainActor func aCorruptLaunchLeavesNoDigestOfTheSetAsideFile() throws {
    let url = temporaryStore()
    try FileManager.default.createDirectory(at: url.deletingLastPathComponent(), withIntermediateDirectories: true)
    try Data("not json".utf8).write(to: url)
    let store = AppStore(storeURL: url, autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
    store.storeWriter.drain()
    #expect(store.storeRevision == nil)
}

@Test @MainActor func anOpenSaveWindowHoldsOffAppNapUntilItCloses() throws {
    let store = try coalescingStore(delay: .seconds(600))
    store.bots = [Bot(name: "Nap", backend: .herdr)]
    store.save()
    #expect(store.savingActivityHeld)
    store.flushNow()
    #expect(!store.savingActivityHeld)
}

@Test @MainActor func aQuickQuitLosesNothingEvenWithAWriteInFlight() throws {
    let url = temporaryStore()
    var store: AppStore? = try coalescingStore(url, delay: .milliseconds(1))
    let bot = Bot(name: "a", backend: .herdr)
    store?.bots = [bot]
    store?.save(); store?.commitPendingSave()      // a background write is queued
    bot.name = "b"; store?.save()                    // and a newer one is waiting for its window
    bot.messages.append(ChatMessage(role: .user, content: "last words"))
    store?.save()
    store?.flushNow()                                // quit
    store = nil
    let reopened = AppStore(storeURL: url, autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
    #expect(reopened.bots.map(\.name) == ["b"])
    #expect(reopened.bots.first?.messages.map(\.content) == ["last words"])
}

@Test @MainActor func aBackgroundSaveStillRefusesToOverwriteAnotherWritersStore() async throws {
    let store = try coalescingStore(delay: .milliseconds(1))
    store.bots = [Bot(name: "Mine", backend: .herdr)]
    store.flushNow()
    // Another writer replaces store.json after this window's last write.
    var other = try Data(contentsOf: store.fileURL); other.append(0x20)
    try other.write(to: store.fileURL, options: .atomic)
    store.bots[0].name = "Stale"
    store.save()
    try await waitUntil { store.turns.saveFailing }
    #expect(try Data(contentsOf: store.fileURL) == other)
    // A synchronous flush is refused the same way.
    store.flushNow()
    #expect(store.turns.saveFailing)
    #expect(try Data(contentsOf: store.fileURL) == other)
}

@Test @MainActor func aDeletedStoreIsNotSilentlyRecreatedByAStaleWindow() throws {
    let store = try coalescingStore(delay: .seconds(600))
    store.bots = [Bot(name: "Mine", backend: .herdr)]
    store.flushNow()
    try FileManager.default.removeItem(at: store.fileURL)
    store.save(); store.flushNow()
    #expect(store.turns.saveFailing)
    #expect(!FileManager.default.fileExists(atPath: store.fileURL.path))
}

@Test @MainActor func theStoreKeepsADigestNotASecondCopyOfTheFile() throws {
    let store = try coalescingStore(delay: .seconds(600))
    store.bots = [Bot(name: "Digest", backend: .herdr)]
    store.bots[0].messages = (0..<50).map { ChatMessage(role: .user, content: String(repeating: "x", count: 1_000) + "\($0)") }
    store.flushNow()
    #expect(store.storeRevision?.count == 32)
    let reopened = AppStore(storeURL: store.fileURL, autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
    reopened.storeWriter.drain()
    #expect(reopened.storeRevision == store.storeRevision)
}

@Test @MainActor func anUnchangedSaveDoesNotRewriteTheFile() throws {
    let store = try coalescingStore(delay: .seconds(600))
    store.bots = [Bot(name: "Same", backend: .herdr)]
    store.flushNow()
    #expect(store.storeWriter.writeCount == 1)
    store.save(); store.flushNow()
    #expect(store.storeWriter.writeCount == 1)
    #expect(!store.turns.saveFailing)
}

@Test @MainActor func aSnapshotEncodesExactlyLikeTheStoreFile() throws {
    let store = try coalescingStore(delay: .seconds(600))
    let bot = Bot(name: "Encoder", backend: .herdr)
    bot.messages = [ChatMessage(role: .user, content: "hi", metadata: ["k": "v"]), ChatMessage(role: .assistant, content: "yo", turnState: .finished)]
    let group = GroupChat(name: "G", memberIDs: [bot.id], messages: [ChatMessage(role: .user, content: "all")])
    store.bots = [bot]; store.groups = [group]
    let encoder = JSONEncoder(); encoder.outputFormatting = .sortedKeys
    #expect(try encoder.encode(store.storeSnapshot()) == encoder.encode(store.storeFile))
}

@Test @MainActor func aForeignReplaceOrRemovalDuringStagingIsNotOverwritten() throws {
    let store = try coalescingStore(delay: .seconds(600))
    store.bots = [Bot(name: "Mine", backend: .herdr)]
    store.flushNow()
    let restored = Data("{\"version\":2,\"bots\":[],\"groups\":[]}".utf8)
    store.storeWriter.beforeRename = { [url = store.fileURL] in try? restored.write(to: url, options: .atomic) }
    store.bots[0].name = "Stale"
    store.flushNow()
    store.storeWriter.beforeRename = nil
    #expect(store.turns.saveFailing)
    #expect(try Data(contentsOf: store.fileURL) == restored)

    // Also verify removal during staging is not silently recreated.
    let store2 = try coalescingStore(delay: .seconds(600))
    store2.bots = [Bot(name: "Original", backend: .herdr)]
    store2.flushNow()
    store2.storeWriter.beforeRename = { [url = store2.fileURL] in try? FileManager.default.removeItem(at: url) }
    store2.bots[0].name = "Changed"
    store2.flushNow()
    store2.storeWriter.beforeRename = nil
    #expect(store2.turns.saveFailing)
    #expect(!FileManager.default.fileExists(atPath: store2.fileURL.path))
}

@Test @MainActor func aFailedDurabilityFlushThrowsWithoutReplacingTheStore() throws {
    let store = try coalescingStore(delay: .seconds(600))
    store.bots = [Bot(name: "Durable", backend: .herdr)]
    store.flushNow()
    let before = try Data(contentsOf: store.fileURL)
    store.storeWriter.syncFileDescriptor = { _ in errno = EIO; return -1 }
    store.bots[0].name = "Unsynced"
    store.flushNow()
    store.storeWriter.syncFileDescriptor = nil
    #expect(store.turns.saveFailing && store.storeWriter.lastWriteFailed)
    #expect(try Data(contentsOf: store.fileURL) == before)
}

@Test @MainActor func groupSendCommitsDurablyBeforeDispatchAndAbortsOnSaveFailure() async throws {
    let url = temporaryStore()
    try FileManager.default.createDirectory(at: url.deletingLastPathComponent(), withIntermediateDirectories: true)
    let botA = Bot(name: "Alpha", backend: .herdr)
    let botB = Bot(name: "Beta", backend: .herdr)
    let backends = [botA.id: GroupBackend(name: "Alpha"), botB.id: GroupBackend(name: "Beta")]
    let store = AppStore(storeURL: url, autoStart: false, backendFactory: { bot in backends[bot.id]! },
                         keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
    store.saveDelay = .seconds(600)
    let group = GroupChat(name: "Team", memberIDs: [botA.id, botB.id])
    store.bots = [botA, botB]; store.groups = [group]
    store.flushNow()

    // Even with a 600s coalescing delay, group send commits synchronously before dispatching to the backend.
    #expect(store.send(text: "@Alpha hello", to: group))
    let savedBeforeReply = try StoreFile.decode(Data(contentsOf: store.fileURL))
    #expect(savedBeforeReply.groups.first?.messages.contains { $0.role == .user && $0.content == "@Alpha hello" } == true)
    try await waitUntil { store.isIdle(group) }
    let sentBefore = await backends[botA.id]!.turns().count
    #expect(sentBefore == 1)

    // When commit fails (fsync error), group dispatch aborts and never reaches the backend.
    store.storeWriter.syncFileDescriptor = { _ in errno = EIO; return -1 }
    #expect(!store.send(text: "@Alpha blocked", to: group))
    store.storeWriter.syncFileDescriptor = nil
    #expect(await backends[botA.id]!.turns().count == sentBefore)
    #expect(group.round == nil)
}

@Test @MainActor func groupDeletionRollsBackAndKeepsArchiveWhenSaveFails() throws {
    let store = try coalescingStore(delay: .seconds(600))
    let botA = Bot(name: "Alpha", backend: .herdr)
    let botB = Bot(name: "Beta", backend: .herdr)
    let group = GroupChat(name: "Imported", memberIDs: [botA.id, botB.id])
    store.bots = [botA, botB]; store.groups = [group]
    let archiveURL = store.grokHistory.fileURL(for: group.id)
    try FileManager.default.createDirectory(at: archiveURL.deletingLastPathComponent(), withIntermediateDirectories: true)
    try Data("{\"lines\":[]}".utf8).write(to: archiveURL)
    store.flushNow()

    store.storeWriter.syncFileDescriptor = { _ in errno = EIO; return -1 }
    store.deleteGroup(group)
    store.storeWriter.syncFileDescriptor = nil
    #expect(store.turns.saveFailing)
    #expect(store.groups.contains { $0.id == group.id })
    #expect(FileManager.default.fileExists(atPath: archiveURL.path))
}
