import Foundation
import SwarmHubCore
import Testing
@testable import SwarmHub

@MainActor
private final class MockVoiceRecorder: VoiceAudioRecording {
    var startError: Error?
    var recordedDuration: TimeInterval = 4.2
    var audioBytes: Data = Data("fake-m4a-audio".utf8)
    var startCount = 0
    var startDelay: Duration = .zero
    var cancelled = false
    var stopCount = 0
    private var currentURL: URL?
    private var unexpectedStopHandler: (@MainActor (VoiceCaptureResult?, String) -> Void)?

    func startRecording(
        directory: URL,
        levelHandler: @escaping @MainActor (Float) -> Void,
        unexpectedStopHandler: @escaping @MainActor (VoiceCaptureResult?, String) -> Void
    ) async throws {
        startCount += 1
        if let startError { throw startError }
        if startDelay > .zero { try await Task.sleep(for: startDelay) }
        try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)
        let url = directory.appendingPathComponent("mock-\(UUID().uuidString).m4a")
        try audioBytes.write(to: url)
        currentURL = url
        self.unexpectedStopHandler = unexpectedStopHandler
        levelHandler(0.45)
    }

    func currentDurationSeconds() -> TimeInterval { recordedDuration }

    func stopRecording() throws -> VoiceCaptureResult {
        stopCount += 1
        guard let url = currentURL else { throw VoiceMessageError.notRecording }
        currentURL = nil
        unexpectedStopHandler = nil
        if audioBytes.isEmpty {
            try? FileManager.default.removeItem(at: url)
            throw VoiceMessageError.emptyAudio
        }
        return VoiceCaptureResult(fileURL: url, durationSeconds: recordedDuration)
    }

    func cancelRecording() {
        cancelled = true
        if let url = currentURL {
            try? FileManager.default.removeItem(at: url)
        }
        currentURL = nil
        unexpectedStopHandler = nil
    }

    func simulateUnexpectedInterruption(notice: String, preserveFile: Bool = true) {
        let handler = unexpectedStopHandler
        let url = currentURL
        currentURL = nil
        unexpectedStopHandler = nil
        if preserveFile, let url {
            handler?(VoiceCaptureResult(fileURL: url, durationSeconds: recordedDuration), notice)
        } else {
            if let url { try? FileManager.default.removeItem(at: url) }
            handler?(nil, notice)
        }
    }
}

private final class SequenceTranscriber: VoiceTranscribing, @unchecked Sendable {
    private let lock = NSLock()
    private var results: [Result<VoiceTranscriptionResponse, Error>]
    private(set) var calls: [URL] = []
    var delay: Duration = .zero

    init(_ results: [Result<VoiceTranscriptionResponse, Error>]) {
        self.results = results
    }

    func transcribe(audioURL: URL, durationSeconds: TimeInterval) async throws -> VoiceTranscriptionResponse {
        if delay > .zero {
            try await Task.sleep(for: delay)
        }
        let next: Result<VoiceTranscriptionResponse, Error> = lock.withLock {
            calls.append(audioURL)
            if results.isEmpty {
                return .failure(VoiceMessageError.notConfigured)
            }
            return results.removeFirst()
        }
        return try next.get()
    }
}

private final class VoiceURLProtocolStub: URLProtocol, @unchecked Sendable {
    nonisolated(unsafe) static var handler: ((URLRequest) throws -> (HTTPURLResponse, Data))?

    override class func canInit(with request: URLRequest) -> Bool { true }
    override class func canonicalRequest(for request: URLRequest) -> URLRequest { request }

    override func startLoading() {
        guard let handler = Self.handler else {
            client?.urlProtocol(self, didFailWithError: URLError(.badURL))
            return
        }
        do {
            let (resp, data) = try handler(request)
            client?.urlProtocol(self, didReceive: resp, cacheStoragePolicy: .notAllowed)
            client?.urlProtocol(self, didLoad: data)
            client?.urlProtocolDidFinishLoading(self)
        } catch {
            client?.urlProtocol(self, didFailWithError: error)
        }
    }

    override func stopLoading() {}
}

@Suite(.serialized)
struct VoiceMessageTests {
    @Test func formattedElapsedFormatsMinutesAndSecondsAndAppLimitStaysAt300s() {
        #expect(VoiceMessageController.maxDurationSeconds == 300)
        #expect(VoiceMessageController.formattedElapsed(0) == "0:00")
        #expect(VoiceMessageController.formattedElapsed(5.9) == "0:05")
        #expect(VoiceMessageController.formattedElapsed(65) == "1:05")
        #expect(VoiceMessageController.formattedElapsed(-3) == "0:00")
    }

    @Test @MainActor func recordSendTranscribesSubmitsThroughStoreHoldAndSupportsCancel() async throws {
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent("voice-test-\(UUID().uuidString)")
        defer { try? FileManager.default.removeItem(at: dir) }

        let recorder = MockVoiceRecorder()
        let transcriber = SequenceTranscriber([
            .success(VoiceTranscriptionResponse(text: "  Cześć, sprawdź raport.  ", language: "pl", durationMs: 4200)),
        ])
        let controller = VoiceMessageController(recorder: recorder, recordingsDirectory: dir)

        let journalDir = dir.appendingPathComponent("journal")
        try FileManager.default.createDirectory(at: journalDir, withIntermediateDirectories: true)
        let api = WorkspaceAPI(base: URL(string: "https://example.ts.net:8444")!, token: "tok")
        let store = MobileStore(api: api, journalDirectory: journalDir, voiceRecordingsDirectory: dir.appendingPathComponent("voice"))
        store.burstQuiet = .seconds(5)
        let bot = Bot(id: "bot-1", name: "Jarvis", agentName: "jarvis-1", main: true, template: "t", model: "", instructions: "")
        let connection = store.connectionID

        var submitted: [String] = []
        await controller.startRecording(transcriber: transcriber) { _ in true }
        #expect(controller.phase.isRecording)

        controller.sendRecording(transcriber: transcriber) { text in
            submitted.append(text)
            return store.submitVoiceTranscript(text, to: bot, in: connection)
        }
        #expect(controller.phase.isTranscribing)
        await controller.waitForTranscriptionForTesting()

        #expect(controller.phase.isIdle)
        #expect(submitted == ["Cześć, sprawdź raport."])
        let uploadedURL = try #require(transcriber.calls.first)
        #expect(!FileManager.default.fileExists(atPath: uploadedURL.path))

        #expect(store.heldBursts[bot.id]?.mergedText == "Cześć, sprawdź raport.")
        let cancelled = store.cancelHeldBurstWithAttachments(for: bot.id)
        #expect(cancelled?.text == "Cześć, sprawdź raport.")
        #expect(store.heldBursts[bot.id] == nil)
    }

    @Test @MainActor func cancelDuringRecordingDeletesAudioAndNeverTranscribes() async throws {
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent("voice-cancel-\(UUID().uuidString)")
        defer { try? FileManager.default.removeItem(at: dir) }

        let recorder = MockVoiceRecorder()
        let transcriber = SequenceTranscriber([])
        let controller = VoiceMessageController(recorder: recorder, recordingsDirectory: dir)

        await controller.startRecording(transcriber: transcriber) { _ in true }
        #expect(controller.phase.isRecording)

        controller.cancelRecording()
        #expect(controller.phase.isIdle)
        #expect(recorder.cancelled)
        #expect(transcriber.calls.isEmpty)
        let remaining = (try? FileManager.default.contentsOfDirectory(atPath: dir.path)) ?? []
        #expect(remaining.isEmpty)
    }

    // Fix 2: Leaving a chat must never silently drop a running recording or an in-flight/failed transcription.
    @Test @MainActor func leavingChatPreservesRecordingAndKeepsFailedTranscriptionReachableInStore() async throws {
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent("voice-leave-\(UUID().uuidString)")
        defer { try? FileManager.default.removeItem(at: dir) }
        let journalDir = dir.appendingPathComponent("journal")
        let voiceDir = dir.appendingPathComponent("voice")
        try FileManager.default.createDirectory(at: journalDir, withIntermediateDirectories: true)

        let api = WorkspaceAPI(base: URL(string: "https://example.ts.net:8444")!, token: "tok")
        let store = MobileStore(api: api, journalDirectory: journalDir, voiceRecordingsDirectory: voiceDir)
        store.burstQuiet = .seconds(5)
        let recorder = MockVoiceRecorder()
        store.voiceRecorderFactory = { recorder }

        let bot = Bot(id: "bot-leave", name: "Ada", agentName: "ada-1", main: false, template: "t", model: "", instructions: "")
        let connection = store.connectionID
        let transcriber = SequenceTranscriber([
            .failure(VoiceMessageError.transcriptionTimeout),
            .success(VoiceTranscriptionResponse(text: "Delivered after returning", language: "en", durationMs: 4200)),
        ])

        let controller = store.voiceController(for: bot.id, in: connection)
        await controller.startRecording(transcriber: transcriber) { text in
            store.submitVoiceTranscript(text, to: bot, in: connection)
        }
        #expect(controller.phase.isRecording)

        // User navigates out of ChatView: recording stops and stays ready to Send or Discard.
        controller.handleViewDisappear()
        let pendingURL = try #require(controller.phase.readyToSendAudioURL)
        #expect(FileManager.default.fileExists(atPath: pendingURL.path))
        #expect(!recorder.cancelled)

        // Re-opening ChatView retrieves the exact same store-owned controller with the preserved audio.
        let reopened = store.voiceController(for: bot.id, in: connection)
        #expect(reopened === controller)
        #expect(reopened.phase.readyToSendAudioURL == pendingURL)

        // User taps Send, leaves again while transcribing, and transcription fails.
        reopened.sendPendingRecording(transcriber: transcriber) { text in
            store.submitVoiceTranscript(text, to: bot, in: connection)
        }
        reopened.handleViewDisappear()
        await reopened.waitForTranscriptionForTesting()

        // Returning to the chat still finds the failed recording with Retry and Discard available.
        let reopenedAfterFail = store.voiceController(for: bot.id, in: connection)
        #expect(reopenedAfterFail.phase.failedAudioURL == pendingURL)
        #expect(FileManager.default.fileExists(atPath: pendingURL.path))

        // Retry succeeds and submits to the originating chat.
        reopenedAfterFail.retryTranscription(transcriber: transcriber) { text in
            store.submitVoiceTranscript(text, to: bot, in: connection)
        }
        await reopenedAfterFail.waitForTranscriptionForTesting()
        #expect(reopenedAfterFail.phase.isIdle)
        #expect(store.heldBursts[bot.id]?.mergedText == "Delivered after returning")
        #expect(!FileManager.default.fileExists(atPath: pendingURL.path))
    }

    // Fix 3: Unexpected stop (phone call / audio error / app backgrounding) preserves audio and offers Send or Discard.
    @Test @MainActor func unexpectedStopAndBackgroundingPreserveAudioForSendOrDiscard() async throws {
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent("voice-interrupt-\(UUID().uuidString)")
        defer { try? FileManager.default.removeItem(at: dir) }

        let recorder = MockVoiceRecorder()
        let transcriber = SequenceTranscriber([
            .success(VoiceTranscriptionResponse(text: "Before phone call", language: "en", durationMs: 4200)),
        ])
        let controller = VoiceMessageController(recorder: recorder, recordingsDirectory: dir)

        var submitted: [String] = []
        await controller.startRecording(transcriber: transcriber) { text in
            submitted.append(text)
            return true
        }
        recorder.simulateUnexpectedInterruption(notice: "Voice recording was interrupted.")

        let keptURL = try #require(controller.phase.readyToSendAudioURL)
        #expect(FileManager.default.fileExists(atPath: keptURL.path))
        #expect(!recorder.cancelled)

        // User chooses Send on the preserved recording.
        controller.sendPendingRecording(transcriber: transcriber) { text in
            submitted.append(text)
            return true
        }
        await controller.waitForTranscriptionForTesting()
        #expect(controller.phase.isIdle)
        #expect(submitted == ["Before phone call"])
        #expect(!FileManager.default.fileExists(atPath: keptURL.path))

        // Second recording: app moves to background -> preserved, then user chooses Discard.
        await controller.startRecording(transcriber: transcriber) { _ in true }
        controller.handleAppDidBackground()
        let bgURL = try #require(controller.phase.readyToSendAudioURL)
        #expect(FileManager.default.fileExists(atPath: bgURL.path))

        controller.discardRetainedRecording()
        #expect(controller.phase.isIdle)
        #expect(!FileManager.default.fileExists(atPath: bgURL.path))
    }

    // Fix 4: startRecording must NOT delete an earlier failed recording; require Retry or Discard first.
    @Test @MainActor func startRecordingRefusesToOverwriteEarlierFailedOrPendingRecording() async throws {
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent("voice-no-overwrite-\(UUID().uuidString)")
        defer { try? FileManager.default.removeItem(at: dir) }

        let recorder = MockVoiceRecorder()
        let transcriber = SequenceTranscriber([
            .failure(VoiceMessageError.transcriptionFailed),
        ])
        let controller = VoiceMessageController(recorder: recorder, recordingsDirectory: dir)

        await controller.startRecording(transcriber: transcriber) { _ in true }
        controller.sendRecording(transcriber: transcriber) { _ in true }
        await controller.waitForTranscriptionForTesting()

        let failedURL = try #require(controller.phase.failedAudioURL)
        #expect(FileManager.default.fileExists(atPath: failedURL.path))
        #expect(!controller.phase.canStartNewRecording)

        let startsBefore = recorder.startCount
        await controller.startRecording(transcriber: transcriber) { _ in true }

        // Recorder must not have been started again, and the failed recording must remain intact.
        #expect(recorder.startCount == startsBefore)
        #expect(controller.phase.failedAudioURL == failedURL)
        #expect(FileManager.default.fileExists(atPath: failedURL.path))

        // Only after explicit Discard can a new recording start.
        controller.discardFailedRecording()
        #expect(controller.phase.isIdle)
        #expect(!FileManager.default.fileExists(atPath: failedURL.path))
        #expect(controller.phase.canStartNewRecording)

        await controller.startRecording(transcriber: transcriber) { _ in true }
        #expect(recorder.startCount == startsBefore + 1)
        #expect(controller.phase.isRecording)
        controller.cancelRecording()
    }

    // Fix 5: Voice submission must send ONLY the transcript and leave typed draft and photos untouched.
    @Test @MainActor func submitVoiceTranscriptLeavesTypedDraftAndPhotosUntouched() throws {
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent("voice-draft-\(UUID().uuidString)")
        defer { try? FileManager.default.removeItem(at: dir) }
        let journalDir = dir.appendingPathComponent("journal")
        try FileManager.default.createDirectory(at: journalDir, withIntermediateDirectories: true)

        let api = WorkspaceAPI(base: URL(string: "https://example.ts.net:8444")!, token: "tok")
        let store = MobileStore(api: api, journalDirectory: journalDir, voiceRecordingsDirectory: dir.appendingPathComponent("voice"))
        store.burstQuiet = .seconds(5)

        let bot = Bot(id: "bot-draft", name: "Nova", agentName: "nova-1", main: false, template: "t", model: "", instructions: "")
        let connection = store.connectionID
        let photo = TaskAttachment(name: "photo-1.jpg", mime: "image/jpeg", data: Data([0xFF, 0xD8, 0xFF, 0xD9]))
        store.setDraft("Work in progress draft", attachments: [photo], for: bot, in: connection, immediately: true)

        let accepted = store.submitVoiceTranscript("Spoken voice note", to: bot, in: connection)
        #expect(accepted)

        // Held burst contains ONLY the voice transcript and no photos.
        #expect(store.heldBursts[bot.id]?.mergedText == "Spoken voice note")
        #expect(store.heldBursts[bot.id]?.attachments.isEmpty == true)

        // Typed draft and attached photo remain untouched.
        #expect(store.chats[bot.id]?.draft == "Work in progress draft")
        #expect(store.chats[bot.id]?.draftAttachments == [photo])

        // Even if the spoken text happens to equal the typed draft, the draft must not be cleared.
        store.cancelHeldBurst(for: bot.id)
        store.setDraft("Same text", attachments: [], for: bot, in: connection, immediately: true)
        let acceptedSame = store.submitVoiceTranscript("Same text", to: bot, in: connection)
        #expect(acceptedSame)
        #expect(store.chats[bot.id]?.draft == "Same text")
    }

    // Fix 6: Audio must NOT be deleted until store.submit actually accepts the transcript.
    @Test @MainActor func audioIsRetainedWhenSubmitRejectsTranscriptAndDeletedOnlyAfterAccept() async throws {
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent("voice-submit-gate-\(UUID().uuidString)")
        defer { try? FileManager.default.removeItem(at: dir) }

        let recorder = MockVoiceRecorder()
        let transcriber = SequenceTranscriber([
            .success(VoiceTranscriptionResponse(text: "Important note", language: "en", durationMs: 2100)),
            .success(VoiceTranscriptionResponse(text: "Important note", language: "en", durationMs: 2100)),
        ])
        let controller = VoiceMessageController(recorder: recorder, recordingsDirectory: dir)

        var fileExistedDuringCallback = false
        await controller.startRecording(transcriber: transcriber) { _ in false }
        controller.sendRecording(transcriber: transcriber) { _ in
            if case .transcribing(let url, _) = controller.phase {
                fileExistedDuringCallback = FileManager.default.fileExists(atPath: url.path)
            }
            return false
        }
        await controller.waitForTranscriptionForTesting()

        // Audio must still exist during the callback AND stay on disk when submit returns false.
        #expect(fileExistedDuringCallback)
        let retainedURL = try #require(controller.phase.failedAudioURL)
        #expect(FileManager.default.fileExists(atPath: retainedURL.path))

        // Retry with an accepting submit deletes the audio only after returning true.
        var existedBeforeAccept = false
        controller.retryTranscription(transcriber: transcriber) { _ in
            existedBeforeAccept = FileManager.default.fileExists(atPath: retainedURL.path)
            return true
        }
        await controller.waitForTranscriptionForTesting()

        #expect(existedBeforeAccept)
        #expect(controller.phase.isIdle)
        #expect(!FileManager.default.fileExists(atPath: retainedURL.path))
    }

    // Fix 7: Crash leftover rule — recent attributed audio surfaces as readyToSend; stale/empty/unattributed is swept.
    @MainActor private static func pairingFolder(for api: WorkspaceAPI, voiceRoot: URL, journalDir: URL) -> URL {
        let journal = ChatJournal.file(for: api, directory: journalDir)
        return voiceRoot.appendingPathComponent(journal.deletingPathExtension().lastPathComponent, isDirectory: true)
    }

    @Test @MainActor func undeliveredRecordingsComeBackAtAnyAgeAndOnlyUnusableFilesAreRemoved() throws {
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent("voice-crash-\(UUID().uuidString)")
        defer { try? FileManager.default.removeItem(at: dir) }
        let journalDir = dir.appendingPathComponent("journal")
        let api = WorkspaceAPI(base: URL(string: "https://example.ts.net:8444")!, token: "tok")
        let voiceRoot = dir.appendingPathComponent("voice")
        let folder = Self.pairingFolder(for: api, voiceRoot: voiceRoot, journalDir: journalDir)

        func file(_ name: String, bot: String?, text: String = "audio", age: TimeInterval = 60) throws -> URL {
            let parent = bot.map { VoiceMessageController.directory(forBotID: $0, root: folder) } ?? folder
            try FileManager.default.createDirectory(at: parent, withIntermediateDirectories: true)
            let url = parent.appendingPathComponent(name)
            try Data(text.utf8).write(to: url)
            try FileManager.default.setAttributes([.modificationDate: Date.now.addingTimeInterval(-age)], ofItemAtPath: url.path)
            return url
        }
        let newest = try file("voice-newest.m4a", bot: "bot-crash")
        let earlier = try file("voice-earlier.m4a", bot: "bot-crash", age: 600)
        let old = try file("voice-old.m4a", bot: "bot-old", age: 30 * 24 * 3600)
        let empty = try file("voice-empty.m4a", bot: "bot-empty", text: "")
        let loose = try file("unattributed.m4a", bot: nil)

        let store = MobileStore(api: api, journalDirectory: journalDir, voiceRecordingsDirectory: voiceRoot)
        func offered(_ bot: String) -> String? {
            store.voiceController(for: bot, in: store.connectionID).phase.readyToSendAudioURL?.lastPathComponent
        }
        #expect(offered("bot-crash") == newest.lastPathComponent)
        #expect(offered("bot-old") == old.lastPathComponent)
        #expect(offered("bot-empty") == nil)
        for kept in [newest, earlier, old] { #expect(FileManager.default.fileExists(atPath: kept.path)) }
        for removed in [empty, loose] { #expect(!FileManager.default.fileExists(atPath: removed.path)) }
    }

    @Test @MainActor func anotherServerNeitherDropsNorShowsARecording() async throws {
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent("voice-servers-\(UUID().uuidString)")
        defer { try? FileManager.default.removeItem(at: dir) }
        let first = WorkspaceAPI(base: URL(string: "https://one.example.ts.net:8444")!, token: "tok")
        let second = WorkspaceAPI(base: URL(string: "https://two.example.ts.net:8444")!, token: "tok")
        let workspace = try WorkspaceAPI.decoder.decode(Workspace.self, from: Data(#"{"core":"c","agents":[],"templates":[]}"#.utf8))
        let store = MobileStore(api: first, journalDirectory: dir.appendingPathComponent("journal"),
                                voiceRecordingsDirectory: dir.appendingPathComponent("voice"))
        store.voiceRecorderFactory = { MockVoiceRecorder() }

        let controller = store.voiceController(for: "bot", in: store.connectionID)
        await controller.startRecording(transcriber: SequenceTranscriber([])) { _ in true }
        #expect(controller.phase.isRecording)

        store.activate(second, workspace: workspace)
        #expect(store.voiceController(for: "bot", in: store.connectionID).phase.isIdle)
        store.activate(first, workspace: workspace)
        let back = try #require(store.voiceController(for: "bot", in: store.connectionID).phase.readyToSendAudioURL)
        #expect(FileManager.default.fileExists(atPath: back.path))
    }

    @Test @MainActor func twoQuickTapsOpenOneRecorder() async {
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent("voice-twice-\(UUID().uuidString)")
        defer { try? FileManager.default.removeItem(at: dir) }
        let recorder = MockVoiceRecorder()
        recorder.startDelay = .milliseconds(50)
        let controller = VoiceMessageController(recorder: recorder, recordingsDirectory: dir)
        async let one: Void = controller.startRecording(transcriber: SequenceTranscriber([])) { _ in true }
        async let two: Void = controller.startRecording(transcriber: SequenceTranscriber([])) { _ in true }
        _ = await (one, two)
        #expect(recorder.startCount == 1)
        #expect(controller.phase.isRecording)
        controller.cancelRecording()
    }

    @Test func slidingAHeldMicrophoneLeftCancels() {
        #expect(VoiceHold(moved: 0) == .send)
        #expect(VoiceHold(moved: 120) == .send)
        #expect(VoiceHold(moved: -79) == .send)
        #expect(VoiceHold(moved: -80) == .cancel)
    }

    @Test @MainActor func failureKeepsRecordingForRetryAndDeletesAfterRetrySucceeds() async throws {
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent("voice-retry-\(UUID().uuidString)")
        defer { try? FileManager.default.removeItem(at: dir) }

        let recorder = MockVoiceRecorder()
        let transcriber = SequenceTranscriber([
            .failure(VoiceMessageError.notConfigured),
            .success(VoiceTranscriptionResponse(text: "Got it after retry", language: "en", durationMs: 3100)),
        ])
        let controller = VoiceMessageController(recorder: recorder, recordingsDirectory: dir)

        var submitted: [String] = []
        await controller.startRecording(transcriber: transcriber) { text in submitted.append(text); return true }
        controller.sendRecording(transcriber: transcriber) { text in submitted.append(text); return true }
        await controller.waitForTranscriptionForTesting()

        let keptURL = try #require(controller.phase.failedAudioURL)
        #expect(FileManager.default.fileExists(atPath: keptURL.path))
        #expect(submitted.isEmpty)

        controller.retryTranscription(transcriber: transcriber) { text in submitted.append(text); return true }
        await controller.waitForTranscriptionForTesting()

        #expect(controller.phase.isIdle)
        #expect(submitted == ["Got it after retry"])
        #expect(transcriber.calls == [keptURL, keptURL])
        #expect(!FileManager.default.fileExists(atPath: keptURL.path))
    }

    @Test @MainActor func emptyTranscriptNeverSubmitsAndKeepsRecordingForRetry() async throws {
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent("voice-empty-\(UUID().uuidString)")
        defer { try? FileManager.default.removeItem(at: dir) }

        let recorder = MockVoiceRecorder()
        let transcriber = SequenceTranscriber([
            .success(VoiceTranscriptionResponse(text: "   \n  ", language: nil, durationMs: 1200)),
        ])
        let controller = VoiceMessageController(recorder: recorder, recordingsDirectory: dir)

        var submitted: [String] = []
        await controller.startRecording(transcriber: transcriber) { text in submitted.append(text); return true }
        controller.sendRecording(transcriber: transcriber) { text in submitted.append(text); return true }
        await controller.waitForTranscriptionForTesting()

        #expect(submitted.isEmpty)
        let keptURL = try #require(controller.phase.failedAudioURL)
        #expect(FileManager.default.fileExists(atPath: keptURL.path))

        controller.discardFailedRecording()
        #expect(controller.phase.isIdle)
        #expect(!FileManager.default.fileExists(atPath: keptURL.path))
    }

    @Test @MainActor func permissionDeniedShowsErrorWithoutStartingAndAllowsRetryTap() async {
        let recorder = MockVoiceRecorder()
        recorder.startError = VoiceMessageError.permissionDenied
        let transcriber = SequenceTranscriber([])
        let controller = VoiceMessageController(recorder: recorder)

        await controller.startRecording(transcriber: transcriber) { _ in true }
        if case .failed(let url, _, let msg) = controller.phase {
            #expect(url == nil)
            #expect(!msg.isEmpty)
            #expect(controller.phase.canStartNewRecording)
        } else {
            Issue.record("Expected failed state on permission denied")
        }
    }

    // Fix 8: Decide errors by JSON code + HTTP 404 means server is too old.
    @Test func workspaceAPITranscribeVoiceDecodesContractAndMapsAllErrorCodesAnd404() async throws {
        let tmp = FileManager.default.temporaryDirectory.appendingPathComponent("voice-api-\(UUID().uuidString).m4a")
        try Data("sample-aac-payload".utf8).write(to: tmp)
        defer { try? FileManager.default.removeItem(at: tmp) }

        let body = try WorkspaceAPI.buildVoiceTranscribeBody(
            audioURL: tmp,
            durationSeconds: 3.5,
            language: nil,
            boundary: "TEST-B"
        )
        let bodyString = String(decoding: body, as: UTF8.self)
        #expect(bodyString.contains("name=\"audio\"; filename=\"voice.m4a\""))
        #expect(bodyString.contains("Content-Type: audio/mp4"))
        #expect(bodyString.contains("sample-aac-payload"))

        let config = WorkspaceAPI.makeSessionConfiguration(protocolClasses: [VoiceURLProtocolStub.self])
        let session = URLSession(configuration: config)
        let api = WorkspaceAPI(base: URL(string: "https://sb.example.ts.net:8444")!, token: "secret-tok", session: session)

        VoiceURLProtocolStub.handler = { req in
            #expect(req.url?.path == "/api/voice/transcribe")
            #expect(req.httpMethod == "POST")
            #expect(req.value(forHTTPHeaderField: "Authorization") == "Bearer secret-tok")
            #expect(req.value(forHTTPHeaderField: "Content-Type")?.hasPrefix("multipart/form-data; boundary=") == true)
            let resp = HTTPURLResponse(url: req.url!, statusCode: 200, httpVersion: nil, headerFields: ["Content-Type": "application/json"])!
            return (resp, Data(#"{"text":"Sprawdź logi.","language":"pl","duration_ms":3500}"#.utf8))
        }
        let result = try await api.transcribeVoice(audioURL: tmp, durationSeconds: 3.5)
        #expect(result == VoiceTranscriptionResponse(text: "Sprawdź logi.", language: "pl", durationMs: 3500))

        let codeCases: [(Int, String, VoiceMessageError)] = [
            (503, "voice_not_configured", .notConfigured),
            (429, "voice_busy", .busy),
            (502, "transcription_failed", .transcriptionFailed),
            (504, "transcription_timeout", .transcriptionTimeout),
            (413, "payload_too_large", .payloadTooLarge),
            (400, "invalid_audio", .invalidAudio),
            // Decides by JSON code even if HTTP status differs:
            (500, "voice_busy", .busy),
        ]
        for (status, code, expected) in codeCases {
            VoiceURLProtocolStub.handler = { req in
                let resp = HTTPURLResponse(url: req.url!, statusCode: status, httpVersion: nil, headerFields: ["Content-Type": "application/json"])!
                return (resp, Data(#"{"error":"raw server msg","code":"\#(code)"}"#.utf8))
            }
            await #expect(throws: expected) {
                _ = try await api.transcribeVoice(audioURL: tmp, durationSeconds: 3.5)
            }
        }

        // 404 without a voice error code means the server is too old for voice messages.
        VoiceURLProtocolStub.handler = { req in
            let resp = HTTPURLResponse(url: req.url!, statusCode: 404, httpVersion: nil, headerFields: ["Content-Type": "text/plain"])!
            return (resp, Data("Not Found".utf8))
        }
        await #expect(throws: VoiceMessageError.serverTooOld) {
            _ = try await api.transcribeVoice(audioURL: tmp, durationSeconds: 3.5)
        }
    }
}
