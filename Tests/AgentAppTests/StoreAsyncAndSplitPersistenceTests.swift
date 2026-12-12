import CryptoKit
import Darwin
import Foundation
import Testing
@testable import AgentApp

@MainActor struct StoreAsyncAndSplitPersistenceTests {
    private static let noon = Date(timeIntervalSince1970: 1_800_000_000)

    private func makeStore(url: URL = temporaryStore(), delay: Duration = .seconds(600)) throws -> AppStore {
        try FileManager.default.createDirectory(at: url.deletingLastPathComponent(), withIntermediateDirectories: true)
        let store = AppStore(storeURL: url, autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
        store.saveDelay = delay
        return store
    }

    // MARK: - 1. Non-blocking async StoreWriter.writeAsync & coalescing

    @Test func writeAsyncCoalescesConcurrentWritesAndResumesEveryContinuation() async throws {
        let url = temporaryStore()
        try FileManager.default.createDirectory(at: url.deletingLastPathComponent(), withIntermediateDirectories: true)
        let writer = StoreWriter(url: url)
        let bot = Bot(name: "v0", backend: .herdr)

        writer.pause()
        var paused = true
        defer { if paused { writer.resume() } }
        bot.name = "v1"
        let snap1 = StoreSnapshot(StoreFile(bots: [bot], groups: []))
        bot.name = "v2"
        let snap2 = StoreSnapshot(StoreFile(bots: [bot], groups: []))
        bot.name = "v3"
        let snap3 = StoreSnapshot(StoreFile(bots: [bot], groups: []))

        let t1 = Task { try await writer.writeAsync(snap1) }
        // Task creation order does not determine the order in which the writer sees them.
        try await waitUntil { writer.pendingWriteCount == 1 }
        let t2 = Task { try await writer.writeAsync(snap2) }
        try await waitUntil { writer.pendingWriteCount == 2 }
        let t3 = Task { try await writer.writeAsync(snap3) }
        try await waitUntil { writer.pendingWriteCount == 3 }
        #expect(writer.writeCount == 0)

        writer.resume()
        paused = false
        try await t1.value
        try await t2.value
        try await t3.value

        #expect(writer.writeCount == 1, "All three coalesced snapshots should write once with the latest state")
        let loaded = try StoreFile.load(from: url)
        #expect(loaded.bots.map(\.name) == ["v3"])
    }

    @Test func saveNowAsyncDoesNotBlockMainActorWhileWriterIsBusy() async throws {
        let store = try makeStore()
        let bot = Bot(name: "AsyncBot", backend: .herdr)
        bot.messages = [ChatMessage(role: .user, content: "hello async")]
        store.bots = [bot]

        store.storeWriter.pause()
        let saveTask = Task { @MainActor in
            await store.saveNowAsync()
        }

        // MainActor remains responsive while the background writer queue is paused.
        var mainActorTicks = 0
        for _ in 0..<5 {
            await Task.yield()
            mainActorTicks += 1
        }
        #expect(mainActorTicks == 5)
        #expect(store.storeWriter.writeCount == 0)

        store.storeWriter.resume()
        let failure = await saveTask.value
        #expect(failure == nil)
        #expect(!store.turns.saveFailing)
        #expect(store.storeWriter.writeCount == 1)

        let reloaded = AppStore(storeURL: store.fileURL, autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
        #expect(reloaded.bots.first?.messages.map(\.content) == ["hello async"])
    }

    @Test func commitPendingSaveDoesNotBlockMainActorInProductionCoalescingMode() async throws {
        let store = try makeStore(delay: .seconds(2))
        let bot = Bot(name: "QueuedBot", backend: .herdr)
        bot.messages = [ChatMessage(role: .user, content: "hello coalesced")]
        store.bots = [bot]

        store.storeWriter.pause()
        store.save()
        store.commitPendingSave()
        #expect(store.storeWriter.writeCount == 0, "Returned immediately without blocking on paused writer")

        store.storeWriter.resume()
        try await waitUntil { store.storeWriter.writeCount == 1 }
        let loaded = try StoreFile.load(from: store.fileURL)
        #expect(loaded.bots.first?.messages.map(\.content) == ["hello coalesced"])
    }

    @Test func partialBotRenameFailureDoesNotPoisonAlreadyRenamedBotStamps() async throws {
        let store = try makeStore()
        let botA = Bot(name: "Alpha", backend: .herdr)
        let botB = Bot(name: "Beta", backend: .herdr)
        botA.messages = [ChatMessage(role: .user, content: "A-v1")]
        botB.messages = [ChatMessage(role: .user, content: "B-v1")]
        store.bots = [botA, botB]
        #expect(await store.saveNowAsync() == nil)

        let urlA = StoreWriter.botMessagesURL(for: botA.id, storeURL: store.fileURL)
        let urlB = StoreWriter.botMessagesURL(for: botB.id, storeURL: store.fileURL)
        let oldBBytes = try Data(contentsOf: urlB)

        // Mutate both bots; let botA's rename succeed while botB's rename fails with EIO.
        botA.messages.append(ChatMessage(role: .assistant, content: "A-v2"))
        botB.messages.append(ChatMessage(role: .assistant, content: "B-v2"))
        store.storeWriter.renameFile = { from, to in
            if to == urlB.path {
                errno = EIO
                return -1
            }
            return Darwin.rename(from, to)
        }
        let firstFailure = await store.saveNowAsync()
        store.storeWriter.renameFile = nil
        #expect(firstFailure != nil)
        #expect(store.turns.saveFailing)
        // botA was already renamed on disk; botB remains untouched.
        #expect(try Data(contentsOf: urlB) == oldBBytes)

        // Retrying the save must NOT fail with StoreWriter.conflict on botA; botB commits cleanly.
        let retryFailure = await store.saveNowAsync()
        #expect(retryFailure == nil, "Already-renamed botA must not cause false StoreWriter.conflict: \(retryFailure ?? "")")
        #expect(!store.turns.saveFailing)

        // Subsequent edits to botA also succeed with zero conflict.
        botA.messages.append(ChatMessage(role: .user, content: "A-v3"))
        #expect(await store.saveNowAsync() == nil)

        let loaded = try StoreFile.load(from: store.fileURL)
        #expect(loaded.bots.first { $0.id == botA.id }?.messages.map(\.content) == ["A-v1", "A-v2", "A-v3"])
        #expect(loaded.bots.first { $0.id == botB.id }?.messages.map(\.content) == ["B-v1", "B-v2"])
    }

    @Test func waitForTurnAndQueueDrainPreserveDurabilityOrderingOnSaveFailure() async throws {
        // Production saveDelay > .zero: waitForTurn must still roll back synchronously on save failure.
        let store = try makeStore(delay: .seconds(600))
        let bot = Bot(name: "DurableBot", backend: .herdr)
        bot.messages = [ChatMessage(role: .user, content: "initial")]
        store.bots = [bot]
        #expect(await store.saveNowAsync() == nil)

        store.storeWriter.syncFileDescriptor = { _ in errno = EIO; return -1 }
        let failedWaitUser = ChatMessage(role: .user, content: "should rollback")
        bot.messages.append(failedWaitUser)
        let accepted = store.waitForTurn(failedWaitUser, in: bot, reason: TurnWaitCopy.afterAnswer, predecessor: .unknown)
        store.storeWriter.syncFileDescriptor = nil

        #expect(!accepted, "waitForTurn must return false synchronously when persistence fails")
        #expect(store.turns.nextMessages.isEmpty)
        #expect(!bot.messages.contains { $0 === failedWaitUser })
        let afterRollbackRecords = try store.journal().records(NextMessageRecord.self, kind: AppStore.nextMessageKind)
        #expect(afterRollbackRecords.allSatisfy { $0.state == .removed })

        // Enqueue a valid waiting turn with .unknown predecessor (so sendQueuedNextMessage takes the giveBack path).
        #expect(await store.saveNowAsync() == nil)
        let queuedUser = ChatMessage(role: .user, content: "queued turn")
        bot.messages.append(queuedUser)
        #expect(store.waitForTurn(queuedUser, in: bot, reason: TurnWaitCopy.afterAnswer, predecessor: .unknown))
        let claimID = try #require(store.turns.nextMessages.first?.id)

        // When save fails during sendQueuedNextMessage, do NOT remove from nextMessages or retire the ledger record.
        store.storeWriter.syncFileDescriptor = { _ in errno = EIO; return -1 }
        store.sendQueuedNextMessage()
        store.storeWriter.syncFileDescriptor = nil
        #expect(store.turns.nextMessages.contains { $0.id == claimID }, "Queue claim must stay pending when save fails")
        let recordsWhileFailing = try store.journal().records(NextMessageRecord.self, kind: AppStore.nextMessageKind)
        #expect(recordsWhileFailing.first { $0.id == claimID }?.state == .waiting,
                "Ledger must not retire the claim before the store save succeeds")

        // Once disk recovers, sendQueuedNextMessage persists first and then retires both queue and ledger.
        store.sendQueuedNextMessage()
        #expect(!store.turns.nextMessages.contains { $0.id == claimID })
        let recordsAfterRecovery = try store.journal().records(NextMessageRecord.self, kind: AppStore.nextMessageKind)
        #expect(recordsAfterRecovery.first { $0.id == claimID }?.state == .removed)
    }

    @Test func restoreNextMessagesDoesNotCommitJournalWhenStoreSaveFails() async throws {
        let store = try makeStore(delay: .seconds(600))
        let bot = Bot(name: "RecoveryBot", backend: .herdr)
        let anchor = ChatMessage(role: .user, content: "in-flight queued turn", metadata: [TurnWaitCopy.key: "waiting"])
        bot.messages = [anchor, ChatMessage(role: .system, content: TurnWaitCopy.afterAnswer, metadata: [TurnWaitCopy.key: "line"])]
        store.bots = [bot]
        #expect(await store.saveNowAsync() == nil)

        // Inject a .submitting ledger record and simulate a store write failure during recovery.
        let claimID = UUID()
        let record = NextMessageRecord(id: claimID, anchorID: anchor.id, kind: .turn, text: anchor.content,
                                       state: .submitting, predecessor: .independent)
        try store.journal().put(record, kind: AppStore.nextMessageKind, id: claimID.uuidString)

        store.storeWriter.syncFileDescriptor = { _ in errno = EIO; return -1 }
        store.restoreNextMessages()
        store.storeWriter.syncFileDescriptor = nil

        let recordsAfterFailure = try store.journal().records(NextMessageRecord.self, kind: AppStore.nextMessageKind)
        #expect(recordsAfterFailure.first { $0.id == claimID }?.state == .submitting,
                "Journal must remain .submitting when the store save fails during recovery")

        // Once saving succeeds, recovery persists the updated chat state first and then transitions the journal to .uncertain.
        store.restoreNextMessages()
        let recordsAfterSuccess = try store.journal().records(NextMessageRecord.self, kind: AppStore.nextMessageKind)
        #expect(recordsAfterSuccess.first { $0.id == claimID }?.state == .uncertain)
        let reloaded = try StoreFile.load(from: store.fileURL)
        #expect(reloaded.bots.first?.messages.first { $0.id == anchor.id }?.metadata[SteerKey.steer] == "uncertain")
    }

    @Test func reconcileOrphanedSteersDoesNotOverwriteRestoreUndoWhenStoreRevisionIsNil() throws {
        let store = try makeStore(delay: .seconds(600))
        let bot = Bot(name: "UndoCheckBot", backend: .herdr)
        let orphan = ChatMessage(role: .user, content: "orphan steer", metadata: [SteerKey.steer: "sent"])
        bot.messages = [orphan]
        store.bots = [bot]

        // No store file has been saved or adopted yet, so storeRevision is nil.
        let sentinel = Data(repeating: 0xAB, count: 32)
        store.rememberRestoreUndo(sentinel)
        #expect(store.storeRevision == nil)

        store.reconcileOrphanedSteers()
        #expect(orphan.metadata[SteerKey.steer] == "uncertain")
        #expect(store.storeRevision != nil, "reconcileOrphanedSteers persisted the reconciled store")
        #expect(store.restoreUndoRevision == sentinel,
                "When previous storeRevision was nil, reconcileOrphanedSteers must NOT treat it as matching restoreUndoRevision")
    }

    // MARK: - 2. Per-bot dirty-tracked storage & legacy migration

    @Test func perBotDirtyTrackingWritesOnlyChangedBotAndKeepsStoreJsonLean() async throws {
        let store = try makeStore()
        let botA = Bot(name: "Alpha", backend: .herdr)
        let botB = Bot(name: "Beta", backend: .herdr)
        botA.messages = (0..<20).map { ChatMessage(role: .user, content: "Alpha-\($0)-" + String(repeating: "a", count: 500)) }
        botB.messages = (0..<20).map { ChatMessage(role: .user, content: "Beta-\($0)-" + String(repeating: "b", count: 500)) }
        store.bots = [botA, botB]

        let failure1 = await store.saveNowAsync()
        #expect(failure1 == nil)
        #expect(store.storeWriter.writeCount == 1)
        #expect(store.storeWriter.botWriteCount == 2)

        let urlA = StoreWriter.botMessagesURL(for: botA.id, storeURL: store.fileURL)
        let urlB = StoreWriter.botMessagesURL(for: botB.id, storeURL: store.fileURL)
        #expect(FileManager.default.fileExists(atPath: urlA.path))
        #expect(FileManager.default.fileExists(atPath: urlB.path))

        // Verify raw store.json is lean (no inline bot messages).
        let rawStoreData = try Data(contentsOf: store.fileURL)
        let rawDecoded = try StoreFile.decode(rawStoreData)
        #expect(rawDecoded.bots.allSatisfy { $0.messages.isEmpty })
        #expect(rawStoreData.count < 4_000, "Lean store.json should only contain metadata, not 20+ KB of chat history")

        let storeStampBefore = try StoreDiskStamp.of(store.fileURL)
        let stampABefore = try StoreDiskStamp.of(urlA)
        let stampBBefore = try StoreDiskStamp.of(urlB)

        // Mutate ONLY botA's messages; botB and store.json metadata are untouched.
        botA.messages.append(ChatMessage(role: .assistant, content: "Fresh reply for Alpha"))
        let failure2 = await store.saveNowAsync()
        #expect(failure2 == nil)
        #expect(store.storeWriter.writeCount == 2)
        #expect(store.storeWriter.botWriteCount == 3, "Only botA's file should be written (2 -> 3)")

        #expect(try StoreDiskStamp.of(urlA) != stampABefore, "botA file should have been replaced")
        #expect(try StoreDiskStamp.of(urlB) == stampBBefore, "botB file must NOT be rewritten")
        #expect(try StoreDiskStamp.of(store.fileURL) == storeStampBefore, "Lean store.json must NOT be rewritten when metadata is unchanged")

        // A repeat save with no mutations writes nothing at all.
        let failure3 = await store.saveNowAsync()
        #expect(failure3 == nil)
        #expect(store.storeWriter.writeCount == 2)
        #expect(store.storeWriter.botWriteCount == 3)

        // Reloading from disk recovers every message and skips re-encoding unchanged bots on subsequent saves.
        let reopened = AppStore(storeURL: store.fileURL, autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
        reopened.saveDelay = .seconds(600)
        #expect(reopened.bots.first { $0.id == botA.id }?.messages.count == 21)
        #expect(reopened.bots.first { $0.id == botA.id }?.messages.last?.content == "Fresh reply for Alpha")
        #expect(reopened.bots.first { $0.id == botB.id }?.messages.count == 20)

        let failure4 = await reopened.saveNowAsync()
        #expect(failure4 == nil)
        #expect(reopened.storeWriter.writeCount == 0, "Unchanged reloaded store should write zero files")
        #expect(reopened.storeWriter.botWriteCount == 0)
    }

    @Test func legacyMonolithicStoreMigratesSeamlesslyWithFullRoundTripFidelity() async throws {
        let url = temporaryStore()
        try FileManager.default.createDirectory(at: url.deletingLastPathComponent(), withIntermediateDirectories: true)

        let bot1 = Bot(name: "LegacyOne", backend: .herdr)
        let bot2 = Bot(name: "LegacyTwo", backend: .herdr)
        var activity = ToolActivity()
        activity.apply(.init(phase: .started, name: "Read"), at: Self.noon, textOffset: 0)
        activity.finish(at: Self.noon.addingTimeInterval(2))
        let attachment = ChatAttachment(id: UUID(), kind: .text, name: "notes.txt", mimeType: "text/plain", byteCount: 42)
        let richReply = ChatMessage(
            role: .assistant,
            content: "Detailed answer " + String(repeating: "z", count: 5_000),
            createdAt: Self.noon,
            metadata: ["herdrJournal": "srv:12", "custom": "value"],
            reactions: ["👍", "🔥"],
            attachments: [attachment],
            turnState: .finished
        )
        richReply.activity = activity
        richReply.runSummary = RunSummary(model: "gemini-pro", seconds: 4, tools: 1)
        bot1.messages = [ChatMessage(role: .user, content: "Question 1", createdAt: Self.noon), richReply]
        bot2.messages = [ChatMessage(role: .user, content: "Question 2", createdAt: Self.noon)]

        // Write a legacy monolithic store.json (messages inline, NO bots/ directory).
        let legacyData = try StoreSnapshot(StoreFile(bots: [bot1, bot2], groups: [])).encoded()
        try legacyData.write(to: url)
        #expect(!FileManager.default.fileExists(atPath: StoreWriter.botsDirectory(for: url).path))

        // Open with AppStore: must load all legacy messages seamlessly.
        let store = AppStore(storeURL: url, autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
        store.saveDelay = .seconds(600)
        let loaded1 = try #require(store.bots.first { $0.id == bot1.id })
        let loaded2 = try #require(store.bots.first { $0.id == bot2.id })
        #expect(loaded1.messages.count == 2)
        #expect(loaded1.messages.last?.content == richReply.content)
        #expect(loaded2.messages.map(\.content) == ["Question 2"])

        // Trigger a save: migrates per-bot files and shrinks store.json.
        loaded2.messages.append(ChatMessage(role: .assistant, content: "Answer 2", createdAt: Self.noon))
        let failure = await store.saveNowAsync()
        #expect(failure == nil)
        #expect(store.storeWriter.botWriteCount == 2)

        let migratedStoreBytes = try Data(contentsOf: url)
        #expect(migratedStoreBytes.count < legacyData.count / 2, "Migrated store.json should drop inline message payload")
        #expect(FileManager.default.fileExists(atPath: StoreWriter.botMessagesURL(for: bot1.id, storeURL: url).path))
        #expect(FileManager.default.fileExists(atPath: StoreWriter.botMessagesURL(for: bot2.id, storeURL: url).path))

        // Reopen and verify full round-trip fidelity of all rich message fields.
        let reopened = AppStore(storeURL: url, autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
        let roundTrip1 = try #require(reopened.bots.first { $0.id == bot1.id })
        let roundTripReply = try #require(roundTrip1.messages.last)
        #expect(roundTripReply.id == richReply.id)
        #expect(roundTripReply.content == richReply.content)
        #expect(roundTripReply.metadata == richReply.metadata)
        #expect(roundTripReply.reactions == richReply.reactions)
        #expect(roundTripReply.attachments.map(\.name) == ["notes.txt"])
        #expect(roundTripReply.turnState == .finished)
        #expect(roundTripReply.activity?.total == 1)
        #expect(roundTripReply.runSummary?.model == "gemini-pro")
        #expect(reopened.bots.first { $0.id == bot2.id }?.messages.map(\.content) == ["Question 2", "Answer 2"])
    }

    @Test func partialCrashBetweenBotFilesAndLeanStoreRecoversZeroDataLoss() throws {
        let url = temporaryStore()
        try FileManager.default.createDirectory(at: url.deletingLastPathComponent(), withIntermediateDirectories: true)

        let bot1 = Bot(name: "MigratedBot", backend: .herdr)
        let bot2 = Bot(name: "StillLegacyBot", backend: .herdr)
        bot1.messages = [ChatMessage(role: .user, content: "Old bot1 message")]
        bot2.messages = [ChatMessage(role: .user, content: "Legacy bot2 message")]

        // Legacy monolithic store.json is still on disk (crash occurred before store.json was renamed).
        try StoreSnapshot(StoreFile(bots: [bot1, bot2], groups: [])).encoded().write(to: url)

        // bot1's external file was already atomically written with a newer message before the crash.
        let botsDir = StoreWriter.botsDirectory(for: url)
        try FileManager.default.createDirectory(at: botsDir, withIntermediateDirectories: true)
        let newerBot1 = Bot(id: bot1.id, name: bot1.name, backend: .herdr, messages: [
            bot1.messages[0],
            ChatMessage(role: .assistant, content: "Newer pre-crash reply")
        ])
        try Bot.Saved(newerBot1).encodedMessages().write(to: StoreWriter.botMessagesURL(for: bot1.id, storeURL: url))

        // Reload: bot1 prefers its newer bots/<id>.json; bot2 falls back to legacy store.json.
        let recovered = AppStore(storeURL: url, autoStart: false, keyStore: InMemoryKeyStore(), defaults: isolatedDefaults())
        #expect(recovered.bots.first { $0.id == bot1.id }?.messages.map(\.content) == ["Old bot1 message", "Newer pre-crash reply"])
        #expect(recovered.bots.first { $0.id == bot2.id }?.messages.map(\.content) == ["Legacy bot2 message"])
    }

    @Test func failedDurabilitySyncAndForeignBotFileEditAreCrashSafe() async throws {
        let store = try makeStore()
        let bot = Bot(name: "SafeBot", backend: .herdr)
        bot.messages = [ChatMessage(role: .user, content: "Committed")]
        store.bots = [bot]
        #expect(await store.saveNowAsync() == nil)

        let botURL = StoreWriter.botMessagesURL(for: bot.id, storeURL: store.fileURL)
        let committedBotBytes = try Data(contentsOf: botURL)

        // Failed fsync leaves bots/<id>.json untouched and removes staged temp files.
        store.storeWriter.syncFileDescriptor = { _ in errno = EIO; return -1 }
        bot.messages.append(ChatMessage(role: .assistant, content: "Unsynced"))
        #expect(await store.saveNowAsync() != nil)
        store.storeWriter.syncFileDescriptor = nil
        #expect(store.turns.saveFailing)
        #expect(try Data(contentsOf: botURL) == committedBotBytes)
        let leftovers = try FileManager.default.contentsOfDirectory(atPath: StoreWriter.botsDirectory(for: store.fileURL).path)
            .filter { $0.contains(".saving-") }
        #expect(leftovers.isEmpty)

        // Recover with a normal save.
        #expect(await store.saveNowAsync() == nil)
        #expect(!store.turns.saveFailing)

        // Foreign modification to bots/<id>.json is caught and refused without overwriting it.
        var foreign = try Data(contentsOf: botURL)
        foreign.append(0x20)
        try foreign.write(to: botURL, options: .atomic)
        bot.messages.append(ChatMessage(role: .user, content: "Stale edit"))
        #expect(await store.saveNowAsync() != nil)
        #expect(store.turns.saveFailing)
        #expect(try Data(contentsOf: botURL) == foreign)
    }

    @Test func clearingMessagesAndDeletingBotMaintainConsistentBotFiles() async throws {
        let store = try makeStore()
        let botA = Bot(name: "Keep", backend: .herdr)
        let botB = Bot(name: "Remove", backend: .herdr)
        botA.messages = [ChatMessage(role: .user, content: "Hello")]
        botB.messages = [ChatMessage(role: .user, content: "Goodbye")]
        store.bots = [botA, botB]
        #expect(await store.saveNowAsync() == nil)

        let urlA = StoreWriter.botMessagesURL(for: botA.id, storeURL: store.fileURL)
        let urlB = StoreWriter.botMessagesURL(for: botB.id, storeURL: store.fileURL)
        #expect(FileManager.default.fileExists(atPath: urlA.path))
        #expect(FileManager.default.fileExists(atPath: urlB.path))

        // Clearing botA's messages persists [] so reload never revives old messages.
        botA.messages.removeAll()
        #expect(await store.saveNowAsync() == nil)
        let afterClear = try StoreFile.load(from: store.fileURL)
        #expect(afterClear.bots.first { $0.id == botA.id }?.messages.isEmpty == true)

        // Deleting botB with a failing fsync keeps its bot file intact and rolls back.
        store.storeWriter.syncFileDescriptor = { _ in errno = EIO; return -1 }
        store.delete(botB)
        store.storeWriter.syncFileDescriptor = nil
        #expect(store.bots.contains { $0.id == botB.id })
        #expect(FileManager.default.fileExists(atPath: urlB.path))

        // Deleting botB cleanly removes its orphaned bots/<id>.json after commit.
        store.delete(botB)
        #expect(!store.bots.contains { $0.id == botB.id })
        #expect(!FileManager.default.fileExists(atPath: urlB.path))
    }

    // MARK: - 3. Zero-churn ChoiceLifecycle seen updates

    @Test func choiceLifecycleSeenFreshnessStaysInMemoryWithoutHourlyPersistenceChurn() async throws {
        var clock = Self.noon
        let fixture = ServerFixture { _ in (503, [:]) }
        let store = fixture.store
        store.saveDelay = .seconds(600)
        store.now = { clock }

        let bot = Bot(name: "Jarvis", backend: .herdr)
        let question = ChatMessage(
            role: .assistant,
            content: "Before I continue:\n\n```choices\nKeep the old lease?\n- Keep it\n- Replace it\n```",
            createdAt: Self.noon,
            metadata: ["herdrJournal": "\(fixture.server.id):42"]
        )
        bot.messages = [question]
        store.bots = [bot]
        store.setHerdrServer(fixture.server.id, for: bot)

        let openCard = HerdrServerCard(
            id: 1,
            bot: bot.id.uuidString.lowercased(),
            journal: 42,
            card: 0,
            state: "open",
            reason: "Open",
            note: nil,
            askedMs: Int64(Self.noon.timeIntervalSince1970 * 1000),
            kept: true,
            question: "Keep the old lease?",
            options: ["Keep it", "Replace it"]
        )

        // First poll records initial server state on the row and persists once.
        #expect(store.applyServerCards([openCard], on: fixture.server))
        #expect(await store.saveNowAsync() == nil)
        let initialMetadata = question.metadata[ChoiceLifecycle.serverKey("picked.1")]
        let writesAfterInitial = store.storeWriter.writeCount
        let evalsAfterInitial = store.lookupCaches.serverCardsEvaluations

        // Advance time by 2 hours, 25 hours, and 4 days (> 3-day feedWindow!):
        // Repeating the identical open card must NOT mutate metadata, must return false, and must NOT write to disk,
        // while keeping the card open (never stale) via in-memory seen freshness.
        for hours in [2.0, 25.0, 96.0] {
            clock = Self.noon.addingTimeInterval(hours * 3600)
            let changed = store.applyServerCards([openCard], on: fixture.server)
            #expect(!changed, "No persistence churn after \(hours)h when card state is unchanged")
            #expect(question.metadata[ChoiceLifecycle.serverKey("picked.1")] == initialMetadata)
            #expect(store.choiceClosure(question, target: .bot(botID: bot.id), key: "picked.1") == nil,
                    "Card kept alive by feed must remain open via in-memory freshness even after \(hours)h")
        }
        #expect(store.storeWriter.writeCount == writesAfterInitial)
        #expect(store.lookupCaches.serverCardsEvaluations == evalsAfterInitial, "Repeat polls stay O(1) without full rescan")

        // Even if chat history revision changes (forcing a full scan), an unchanged open card still causes ZERO metadata churn.
        clock = Self.noon.addingTimeInterval(100 * 3600)
        bot.messages.append(ChatMessage(role: .system, content: "Notice", createdAt: clock))
        #expect(!store.applyServerCards([openCard], on: fixture.server))
        #expect(question.metadata[ChoiceLifecycle.serverKey("picked.1")] == initialMetadata)
        #expect(store.choiceClosure(question, target: .bot(botID: bot.id), key: "picked.1") == nil)

        // When a meaningful card state changes (open -> withdrawn), it updates metadata and returns changed == true.
        let withdrawnCard = HerdrServerCard(
            id: 1,
            bot: bot.id.uuidString.lowercased(),
            journal: 42,
            card: 0,
            state: "withdrawn",
            reason: "Withdrawn by the bot: done",
            note: "done",
            askedMs: Int64(Self.noon.timeIntervalSince1970 * 1000),
            kept: false,
            question: "Keep the old lease?",
            options: ["Keep it", "Replace it"]
        )
        #expect(store.applyServerCards([withdrawnCard], on: fixture.server))
        #expect(question.metadata[ChoiceLifecycle.serverKey("picked.1")] != initialMetadata)
        #expect(store.choiceClosure(question, target: .bot(botID: bot.id), key: "picked.1") == .withdrawn("done"))
    }
}
