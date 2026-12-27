import AppKit
import Foundation
import SwiftUI
import Testing
@testable import AgentApp

private final class FakeVoiceRecorder: VoiceMessageRecording, @unchecked Sendable {
    var startError: Error? = nil
    var stopError: Error? = nil
    var simulatedDuration: TimeInterval = 4.2
    var audioFileExtension: String = "m4a"
    var audioPayload: Data = Data("fake-m4a-voice-message".utf8)
    var startGate: (@Sendable () async -> Void)? = nil
    var stopGate: (@Sendable () async -> Void)? = nil
    var onStopBeforeThrow: (@Sendable (URL) throws -> Void)? = nil

    private(set) var startCallCount = 0
    private(set) var stopCallCount = 0
    private(set) var cancelCallCount = 0
    private(set) var activeSessionDir: URL?
    private(set) var lastAudioURL: URL?

    var activeSessionDirectory: URL? { activeSessionDir }

    func startRecording(
        in directory: URL,
        onLevel: @escaping @Sendable (Float) -> Void
    ) async throws {
        startCallCount += 1
        if let startGate { await startGate() }
        if let startError { throw startError }
        let sessionDir = directory.appendingPathComponent(UUID().uuidString, isDirectory: true)
        try FileManager.default.createDirectory(at: sessionDir, withIntermediateDirectories: true)
        activeSessionDir = sessionDir
        onLevel(0.65)
    }

    func stopRecording() async throws -> VoiceMessageCaptureResult {
        stopCallCount += 1
        if let stopGate { await stopGate() }
        if let stopError {
            if let sessionDir = activeSessionDir {
                try onStopBeforeThrow?(sessionDir)
                activeSessionDir = nil
            }
            throw stopError
        }
        guard let sessionDir = activeSessionDir else {
            throw MeetingCaptureError.notRecording
        }
        let audioURL = sessionDir.appendingPathComponent("voice.\(audioFileExtension)")
        try audioPayload.write(to: audioURL)
        lastAudioURL = audioURL
        activeSessionDir = nil
        return VoiceMessageCaptureResult(
            audioURL: audioURL,
            sessionDirectory: sessionDir,
            durationSeconds: simulatedDuration
        )
    }

    func cancelRecording() async {
        cancelCallCount += 1
        if let sessionDir = activeSessionDir {
            try? FileManager.default.removeItem(at: sessionDir)
            activeSessionDir = nil
        }
    }
}

/// Captures requests made to the fake workspace HTTP server via `URLProtocol`.
private final class FakeVoiceURLProtocol: URLProtocol, @unchecked Sendable {
    struct RecordedRequest: Sendable {
        let method: String?
        let path: String?
        let authorization: String?
        let contentType: String?
        let body: Data
    }

    struct StubResponse: Sendable {
        let status: Int
        let body: Data
        let error: Error?
    }

    private final class State: @unchecked Sendable {
        let lock = NSLock()
        var handler: (@Sendable (RecordedRequest) -> StubResponse)? = nil
        var requests: [RecordedRequest] = []
    }

    private static let state = State()

    static func install(_ newHandler: @escaping @Sendable (RecordedRequest) -> StubResponse) {
        state.lock.withLock {
            state.handler = newHandler
            state.requests = []
        }
    }

    static func reset() {
        state.lock.withLock {
            state.handler = nil
            state.requests = []
        }
    }

    static var recordedRequests: [RecordedRequest] {
        state.lock.withLock { state.requests }
    }

    override class func canInit(with request: URLRequest) -> Bool { true }
    override class func canonicalRequest(for request: URLRequest) -> URLRequest { request }

    override func startLoading() {
        let bodyData = Self.readBody(from: request)
        let recorded = RecordedRequest(
            method: request.httpMethod,
            path: request.url?.path,
            authorization: request.value(forHTTPHeaderField: "Authorization"),
            contentType: request.value(forHTTPHeaderField: "Content-Type"),
            body: bodyData
        )
        let stub = Self.state.lock.withLock { () -> StubResponse in
            Self.state.requests.append(recorded)
            return Self.state.handler?(recorded) ?? StubResponse(status: 404, body: Data(), error: nil)
        }

        if let error = stub.error {
            client?.urlProtocol(self, didFailWithError: error)
            return
        }
        let response = HTTPURLResponse(
            url: request.url ?? URL(string: "http://127.0.0.1:8787/api/voice/transcribe")!,
            statusCode: stub.status,
            httpVersion: "HTTP/1.1",
            headerFields: ["Content-Type": "application/json"]
        )!
        client?.urlProtocol(self, didReceive: response, cacheStoragePolicy: .notAllowed)
        client?.urlProtocol(self, didLoad: stub.body)
        client?.urlProtocolDidFinishLoading(self)
    }

    override func stopLoading() {}

    private static func readBody(from request: URLRequest) -> Data {
        if let body = request.httpBody { return body }
        guard let stream = request.httpBodyStream else { return Data() }
        stream.open()
        defer { stream.close() }
        var out = Data()
        var buffer = [UInt8](repeating: 0, count: 4096)
        while stream.hasBytesAvailable {
            let count = stream.read(&buffer, maxLength: buffer.count)
            if count <= 0 { break }
            out.append(buffer, count: count)
        }
        return out
    }
}

private final class BlockingVoiceCapture: MeetingAudioCaptureProviding, @unchecked Sendable {
    private(set) var startCount = 0
    private(set) var cancelCount = 0

    func startCapture(
        mode: MeetingCaptureMode,
        recordingsDirectory: URL,
        onLevels: @escaping @Sendable (MeetingAudioLevels) -> Void
    ) async throws -> MeetingCaptureStartResult {
        startCount += 1
        return MeetingCaptureStartResult(micOnlyFallback: false, fallbackNotice: nil)
    }

    func stopCapture() async throws -> MeetingCaptureStopResult {
        throw MeetingCaptureError.notRecording
    }

    func cancelCapture() async {
        cancelCount += 1
    }
}

private struct DummyMeetingUploader: MeetingUploading {
    func uploadMeeting(metadata: MeetingUploadMetadata, chunkURLs: [URL]) async throws -> MeetingUploadReceipt {
        throw URLError(.notConnectedToInternet)
    }
    func quoteMeeting(durationSeconds: TimeInterval, engine: MeetingTranscriptionEngine, diarize: Bool) async -> Double { 0 }
}

private struct DummyLocalTranscriber: MeetingTranscribing {
    func transcribeLocal(leftChannelURL: URL?, rightChannelURL: URL?, mode: MeetingCaptureMode, locale: Locale, userName: String) async -> MeetingClientTranscript? { nil }
}

@Suite(.serialized) struct VoiceMessageTests {
    private static func tempDir() throws -> URL {
        let dir = FileManager.default.temporaryDirectory
            .appendingPathComponent("voice-message-tests-\(UUID().uuidString)", isDirectory: true)
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        return dir
    }

    private static func makeFakeSession() -> URLSession {
        let config = URLSessionConfiguration.ephemeral
        config.protocolClasses = [FakeVoiceURLProtocol.self]
        return URLSession(configuration: config)
    }

    @MainActor
    private static func makeStore(burstQuiet: Duration = .zero) -> (AppStore, Bot, Bot) {
        let store = AppStore(
            storeURL: temporaryStore(),
            autoStart: false,
            backendFactory: { _ in TestBackend() },
            keyStore: InMemoryKeyStore(),
            defaults: isolatedDefaults()
        )
        store.burstQuiet = burstQuiet
        let botA = Bot(name: "Alpha", backend: .herdr)
        let botB = Bot(name: "Beta", backend: .herdr)
        store.bots = [botA, botB]
        store.selectedBot = botA
        return (store, botA, botB)
    }

    @MainActor
    private static func makeController(
        store: AppStore,
        recorder: FakeVoiceRecorder,
        dir: URL,
        session: URLSession,
        meetingRecorder: MeetingRecorderController? = nil
    ) -> VoiceMessageController {
        let transcriber = HerdrVoiceTranscriptionClient { _ in
            HerdrClient(
                baseURL: URL(string: "http://127.0.0.1:8787")!,
                token: "ws-secret-token",
                session: session
            )
        }
        return VoiceMessageController(
            recorder: recorder,
            transcriber: transcriber,
            recordingsDirectory: dir,
            isMeetingRecordingActive: { meetingRecorder?.isMeetingRecordingActive ?? false },
            reserveCapture: { meetingRecorder?.reserveVoiceMessageCapture() ?? true },
            releaseCapture: { meetingRecorder?.releaseVoiceMessageCapture() },
            deliverTranscript: { text, target in store.sendVoiceTranscript(text, to: target) }
        )
    }

    @MainActor @Test func happyPathSendsMultipartToFakeServerUsesBurstHoldAndCleansUpAudio() async throws {
        let dir = try Self.tempDir()
        defer { try? FileManager.default.removeItem(at: dir); FakeVoiceURLProtocol.reset() }

        let (store, botA, _) = Self.makeStore(burstQuiet: .seconds(5))
        store.drafts.set("My existing draft", for: botA.id)

        FakeVoiceURLProtocol.install { _ in
            let json = #"{"text":"Hello from my Mac microphone","language":"en","duration_ms":4200}"#
            return .init(status: 200, body: Data(json.utf8), error: nil)
        }

        let recorder = FakeVoiceRecorder()
        let controller = Self.makeController(store: store, recorder: recorder, dir: dir, session: Self.makeFakeSession())

        await controller.startRecording(for: .bot(botA.id))
        #expect(controller.isRecording)
        #expect(controller.state.activeTarget == .bot(botA.id))

        await controller.sendRecording()
        #expect(controller.state == .idle)

        // Verify multipart contract: POST /api/voice/transcribe, Bearer token, single field "audio".
        let req = try #require(FakeVoiceURLProtocol.recordedRequests.first)
        #expect(req.method == "POST")
        #expect(req.path == "/api/voice/transcribe")
        #expect(req.authorization == "Bearer ws-secret-token")
        #expect(req.contentType?.hasPrefix("multipart/form-data; boundary=") == true)
        let bodyString = String(decoding: req.body, as: UTF8.self)
        #expect(bodyString.contains("name=\"duration_seconds\"\r\n\r\n4.20"))
        #expect(bodyString.contains("name=\"audio\"; filename=\"voice.m4a\""))
        #expect(bodyString.contains("Content-Type: audio/mp4"))
        #expect(bodyString.contains("fake-m4a-voice-message"))

        // Verify 5-second burst hold & Cancel work identically to a typed message.
        let held = try #require(botA.messages.last)
        #expect(held.role == .user)
        #expect(held.content == "Hello from my Mac microphone")
        #expect(held.isHeldForBurst)
        #expect(store.heldBurstBot(forLastRow: held) === botA)

        // Existing typed draft is completely preserved!
        #expect(store.drafts.text(for: botA.id) == "My existing draft")

        // Audio file was deleted after success.
        let audioURL = try #require(recorder.lastAudioURL)
        #expect(!FileManager.default.fileExists(atPath: audioURL.path))

        // Cancel on the 5-second held burst works as usual and keeps the existing draft intact.
        let cancelled = store.cancelHeldBurst(for: botA, restoreDraft: true)
        #expect(cancelled == "Hello from my Mac microphone")
        #expect(botA.messages.isEmpty)
        #expect(store.drafts.text(for: botA.id) == "Hello from my Mac microphone\nMy existing draft")
    }

    @MainActor @Test func chatSwitchingDeliversToOriginalChatAndPreservesBothDrafts() async throws {
        let dir = try Self.tempDir()
        defer { try? FileManager.default.removeItem(at: dir); FakeVoiceURLProtocol.reset() }

        let (store, botA, botB) = Self.makeStore(burstQuiet: .seconds(5))
        store.drafts.set("Draft in Alpha", for: botA.id)
        store.drafts.set("Draft in Beta", for: botB.id)

        FakeVoiceURLProtocol.install { _ in
            let json = #"{"text":"Stay in Alpha please","language":"en","duration_ms":2100}"#
            return .init(status: 200, body: Data(json.utf8), error: nil)
        }

        let recorder = FakeVoiceRecorder()
        let controller = Self.makeController(store: store, recorder: recorder, dir: dir, session: Self.makeFakeSession())

        await controller.startRecording(for: .bot(botA.id))
        #expect(controller.isRecording)

        // User switches to Beta before hitting Send.
        store.selectedBot = botB
        #expect(store.selectedBot === botB)

        await controller.sendRecording()
        #expect(controller.state == .idle)

        // Message landed in Alpha (where recording started), NOT Beta.
        #expect(botA.messages.count == 1)
        #expect(botA.messages[0].content == "Stay in Alpha please")
        #expect(botA.messages[0].isHeldForBurst)
        #expect(botB.messages.isEmpty)

        // Both drafts were preserved!
        #expect(store.drafts.text(for: botA.id) == "Draft in Alpha")
        #expect(store.drafts.text(for: botB.id) == "Draft in Beta")

        store.cancelHeldBurst(for: botA, restoreDraft: false)
    }

    @MainActor @Test func cancelRecordingDeletesAudioAndSendsNothing() async throws {
        let dir = try Self.tempDir()
        defer { try? FileManager.default.removeItem(at: dir); FakeVoiceURLProtocol.reset() }

        let (store, botA, _) = Self.makeStore(burstQuiet: .seconds(5))
        store.drafts.set("Untouched draft", for: botA.id)

        let recorder = FakeVoiceRecorder()
        let controller = Self.makeController(store: store, recorder: recorder, dir: dir, session: Self.makeFakeSession())

        await controller.startRecording(for: .bot(botA.id))
        let sessionDir = try #require(recorder.activeSessionDir)
        #expect(FileManager.default.fileExists(atPath: sessionDir.path))

        await controller.cancelRecording()
        #expect(controller.state == .idle)
        #expect(recorder.cancelCallCount == 1)
        #expect(!FileManager.default.fileExists(atPath: sessionDir.path))
        #expect(botA.messages.isEmpty)
        #expect(store.drafts.text(for: botA.id) == "Untouched draft")
        #expect(FakeVoiceURLProtocol.recordedRequests.isEmpty)
    }

    @MainActor @Test func failureKeepsRecordingForRetryAndDeletesAfterRetrySucceedsOrDiscard() async throws {
        let dir = try Self.tempDir()
        defer { try? FileManager.default.removeItem(at: dir); FakeVoiceURLProtocol.reset() }

        let (store, botA, botB) = Self.makeStore(burstQuiet: .seconds(5))
        store.drafts.set("Keep me", for: botA.id)

        final class AttemptCounter: @unchecked Sendable {
            private let lock = NSLock()
            private var count = 0
            func next() -> Int { lock.withLock { count += 1; return count } }
        }
        let attempts = AttemptCounter()
        FakeVoiceURLProtocol.install { _ in
            if attempts.next() == 1 {
                return .init(status: 0, body: Data(), error: URLError(.cannotConnectToHost))
            }
            let json = #"{"text":"Recovered transcript","language":"en","duration_ms":3000}"#
            return .init(status: 200, body: Data(json.utf8), error: nil)
        }

        let recorder = FakeVoiceRecorder()
        let controller = Self.makeController(store: store, recorder: recorder, dir: dir, session: Self.makeFakeSession())

        await controller.startRecording(for: .bot(botA.id))
        await controller.sendRecording()

        // First attempt failed -> server unreachable, audio file preserved, Retry & Discard available.
        let pending = try #require(controller.state.pendingRecording)
        #expect(pending.target == .bot(botA.id))
        #expect(FileManager.default.fileExists(atPath: pending.audioURL.path))
        if case .failed(let kind, _) = controller.state {
            #expect(kind == .serverUnreachable)
        } else {
            Issue.record("Expected serverUnreachable failure, got \(controller.state)")
        }

        // Switch chats before Retry: Retry still delivers to original chat Alpha!
        store.selectedBot = botB
        await controller.retryPending()

        #expect(controller.state == .idle)
        #expect(!FileManager.default.fileExists(atPath: pending.audioURL.path))
        #expect(botA.messages.count == 1)
        #expect(botA.messages[0].content == "Recovered transcript")
        #expect(botB.messages.isEmpty)
        #expect(store.drafts.text(for: botA.id) == "Keep me")
        store.cancelHeldBurst(for: botA, restoreDraft: false)

        // Second recording fails and user clicks Discard -> audio file deleted.
        FakeVoiceURLProtocol.install { _ in
            let json = #"{"error":"Not configured","code":"voice_not_configured"}"#
            return .init(status: 503, body: Data(json.utf8), error: nil)
        }
        await controller.startRecording(for: .bot(botA.id))
        await controller.sendRecording()
        let pendingDiscard = try #require(controller.state.pendingRecording)
        #expect(FileManager.default.fileExists(atPath: pendingDiscard.audioURL.path))
        if case .failed(let kind, _) = controller.state {
            #expect(kind == .voiceNotConfigured)
        } else {
            Issue.record("Expected voiceNotConfigured failure, got \(controller.state)")
        }

        controller.discardPending()
        #expect(controller.state == .idle)
        #expect(!FileManager.default.fileExists(atPath: pendingDiscard.audioURL.path))
        #expect(botA.messages.isEmpty)
    }

    @MainActor @Test func emptyTranscriptNeverSendsAndKeepsRecordingForRetryOrDiscard() async throws {
        let dir = try Self.tempDir()
        defer { try? FileManager.default.removeItem(at: dir); FakeVoiceURLProtocol.reset() }

        let (store, botA, _) = Self.makeStore(burstQuiet: .seconds(5))
        store.drafts.set("Existing text", for: botA.id)

        FakeVoiceURLProtocol.install { _ in
            let json = #"{"text":"   \n\t  ","language":null,"duration_ms":900}"#
            return .init(status: 200, body: Data(json.utf8), error: nil)
        }

        let recorder = FakeVoiceRecorder()
        let controller = Self.makeController(store: store, recorder: recorder, dir: dir, session: Self.makeFakeSession())

        await controller.startRecording(for: .bot(botA.id))
        await controller.sendRecording()

        #expect(botA.messages.isEmpty)
        #expect(store.drafts.text(for: botA.id) == "Existing text")
        if case .failed(let kind, let pending) = controller.state {
            #expect(kind == .emptyTranscript)
            let saved = try #require(pending)
            #expect(FileManager.default.fileExists(atPath: saved.audioURL.path))
        } else {
            Issue.record("Expected emptyTranscript failure, got \(controller.state)")
        }

        controller.discardPending()
        #expect(controller.state == .idle)
    }

    @MainActor @Test func clearMessagesForMicDeniedOlderServerAndMeetingRecordingConflict() async throws {
        let dir = try Self.tempDir()
        defer { try? FileManager.default.removeItem(at: dir); FakeVoiceURLProtocol.reset() }

        let (store, botA, _) = Self.makeStore()

        // 1. Meeting recording active -> do NOT disturb meeting and report why unavailable.
        let meetingCapture = BlockingVoiceCapture()
        let meetingRecorder = MeetingRecorderController(
            capture: meetingCapture,
            transcriber: DummyLocalTranscriber(),
            uploader: DummyMeetingUploader(),
            recordingsDirectory: dir.appendingPathComponent("meetings", isDirectory: true)
        )
        await meetingRecorder.startRecording()
        #expect(meetingRecorder.isRecording)

        let voiceDir = dir.appendingPathComponent("voice-messages", isDirectory: true)
        let recorder = FakeVoiceRecorder()
        let controller = Self.makeController(
            store: store,
            recorder: recorder,
            dir: voiceDir,
            session: Self.makeFakeSession(),
            meetingRecorder: meetingRecorder
        )

        await controller.startRecording(for: .bot(botA.id))
        #expect(meetingRecorder.isRecording)
        #expect(meetingCapture.cancelCount == 0)
        #expect(recorder.startCallCount == 0)
        if case .failed(let kind, let pending) = controller.state {
            #expect(kind == .meetingRecordingActive)
            #expect(pending == nil)
            #expect(kind.localizedMessage.lowercased().contains("meeting"))
        } else {
            Issue.record("Expected meetingRecordingActive failure, got \(controller.state)")
        }

        await meetingRecorder.cancelRecording()

        // 2. Microphone permission denied.
        recorder.startError = MeetingCaptureError.microphonePermissionDenied
        await controller.startRecording(for: .bot(botA.id))
        if case .failed(let kind, let pending) = controller.state {
            #expect(kind == .microphonePermissionDenied)
            #expect(pending == nil)
            #expect(kind.localizedMessage.lowercased().contains("microphone"))
        } else {
            Issue.record("Expected microphonePermissionDenied failure, got \(controller.state)")
        }

        // 3. Older server without /api/voice/transcribe (HTTP 404).
        recorder.startError = nil
        recorder.audioFileExtension = "wav"
        FakeVoiceURLProtocol.install { _ in
            .init(status: 404, body: Data(#"{"error":"Not found"}"#.utf8), error: nil)
        }
        await controller.startRecording(for: .bot(botA.id))
        await controller.sendRecording()
        if case .failed(let kind, let pending) = controller.state {
            #expect(kind == .unsupportedServer)
            #expect(pending != nil)
            #expect(kind.localizedMessage.lowercased().contains("update"))
        } else {
            Issue.record("Expected unsupportedServer failure, got \(controller.state)")
        }
        let wavReq = try #require(FakeVoiceURLProtocol.recordedRequests.last)
        #expect(String(decoding: wavReq.body, as: UTF8.self).contains("Content-Type: audio/wav"))
        controller.discardPending()
    }

    @MainActor @Test func transcribingStateIsShownWhileInFlightAndViewsRenderCleanly() async throws {
        let dir = try Self.tempDir()
        defer { try? FileManager.default.removeItem(at: dir); FakeVoiceURLProtocol.reset() }

        let (store, botA, _) = Self.makeStore()
        let (stream, continuation) = AsyncStream<Void>.makeStream()
        let recorder = FakeVoiceRecorder()
        recorder.stopGate = {
            for await _ in stream { break }
        }
        FakeVoiceURLProtocol.install { _ in
            .init(status: 200, body: Data(#"{"text":"Done","language":"en","duration_ms":1000}"#.utf8), error: nil)
        }

        let controller = Self.makeController(store: store, recorder: recorder, dir: dir, session: Self.makeFakeSession())
        await controller.startRecording(for: .bot(botA.id))

        let sendTask = Task { await controller.sendRecording() }
        while !controller.isTranscribing {
            try await Task.sleep(for: .milliseconds(10))
        }
        #expect(controller.state == .transcribing(target: .bot(botA.id)))

        // Render active bar & mic button cleanly in AppKit host.
        let bar = VoiceMessageActiveBar(controller: controller, currentTarget: .bot(botA.id))
        let host = NSHostingView(rootView: bar)
        host.frame = NSRect(x: 0, y: 0, width: 420, height: 44)
        host.layoutSubtreeIfNeeded()
        #expect(host.fittingSize.width > 0)

        continuation.finish()
        await sendTask.value
        #expect(controller.state == .idle)
    }

    @MainActor @Test func shortcutHasNoCollisionAndEntitlementsCoverMicrophone() throws {
        #expect(AppCommand.voiceMessage.shortcutText == "⇧⌘M")
        #expect(AppCommand.voiceMessage.section == "Chat")
        let bindings = AppCommand.allCases.map { "\($0.modifiers.rawValue):\($0.key.character)" }
        #expect(Set(bindings).count == bindings.count)

        let repoRoot = URL(fileURLWithPath: #filePath)
            .deletingLastPathComponent()
            .deletingLastPathComponent()
            .deletingLastPathComponent()

        let plistData = try Data(contentsOf: repoRoot.appendingPathComponent("Resources/Info.plist"))
        let plist = try #require(PropertyListSerialization.propertyList(from: plistData, format: nil) as? [String: Any])
        let micDesc = try #require(plist["NSMicrophoneUsageDescription"] as? String)
        #expect(micDesc.lowercased().contains("voice message"))

        let entData = try Data(contentsOf: repoRoot.appendingPathComponent("Resources/SwarmHub.entitlements"))
        let ent = try #require(PropertyListSerialization.propertyList(from: entData, format: nil) as? [String: Any])
        #expect(ent["com.apple.security.device.audio-input"] as? Bool == true)
    }

    @MainActor @Test func multiChunkRecordingTranscribesAllPartsInOrderIntoOneMessage() async throws {
        let dir = try Self.tempDir()
        defer { try? FileManager.default.removeItem(at: dir); FakeVoiceURLProtocol.reset() }

        final class MultiChunkCapture: MeetingAudioCaptureProviding, @unchecked Sendable {
            private let lock = NSLock()
            private var sessionDir: URL?
            private(set) var chunkURLs: [URL] = []

            var activeSessionDirectory: URL? { lock.withLock { sessionDir } }

            func startCapture(
                mode: MeetingCaptureMode,
                recordingsDirectory: URL,
                onLevels: @escaping @Sendable (MeetingAudioLevels) -> Void
            ) async throws -> MeetingCaptureStartResult {
                #expect(mode == .offline)
                let session = recordingsDirectory.appendingPathComponent(UUID().uuidString, isDirectory: true)
                try FileManager.default.createDirectory(at: session, withIntermediateDirectories: true)
                lock.withLock { sessionDir = session }
                return MeetingCaptureStartResult(micOnlyFallback: false, fallbackNotice: nil)
            }

            func stopCapture() async throws -> MeetingCaptureStopResult {
                let session = try #require(lock.withLock { sessionDir })
                let raw = session.appendingPathComponent("capture.caf")
                try Data("raw".utf8).write(to: raw)
                let part1 = session.appendingPathComponent("audio-part-01.m4a")
                let part2 = session.appendingPathComponent("audio-part-02.m4a")
                let part3 = session.appendingPathComponent("audio-part-03.m4a")
                try Data("chunk-one".utf8).write(to: part1)
                try Data("chunk-two".utf8).write(to: part2)
                try Data("chunk-three".utf8).write(to: part3)
                lock.withLock {
                    chunkURLs = [part1, part2, part3]
                    sessionDir = nil
                }
                return MeetingCaptureStopResult(
                    sessionDirectory: session,
                    rawAudioURL: raw,
                    chunkURLs: [part1, part2, part3],
                    leftChannelURL: nil,
                    rightChannelURL: nil,
                    durationSeconds: 3000
                )
            }

            func cancelCapture() async {}
        }

        let (store, botA, _) = Self.makeStore(burstQuiet: .seconds(5))
        store.drafts.set("Keep draft", for: botA.id)

        FakeVoiceURLProtocol.install { req in
            let body = String(decoding: req.body, as: UTF8.self)
            let text: String
            if body.contains("chunk-one") {
                text = "First part."
            } else if body.contains("chunk-two") {
                text = "   "
            } else if body.contains("chunk-three") {
                text = "Third part."
            } else {
                text = "Unexpected"
            }
            let json = #"{"text":"\#(text)","language":"en","duration_ms":1000}"#
            return .init(status: 200, body: Data(json.utf8), error: nil)
        }

        let capture = MultiChunkCapture()
        let liveRecorder = LiveVoiceMessageRecorder(capture: capture)
        let session = Self.makeFakeSession()
        let transcriber = HerdrVoiceTranscriptionClient { _ in
            HerdrClient(baseURL: URL(string: "http://127.0.0.1:8787")!, token: "tok", session: session)
        }
        let controller = VoiceMessageController(
            recorder: liveRecorder,
            transcriber: transcriber,
            recordingsDirectory: dir,
            deliverTranscript: { text, target in store.sendVoiceTranscript(text, to: target) }
        )

        await controller.startRecording(for: .bot(botA.id))
        await controller.sendRecording()

        #expect(controller.state == .idle)
        #expect(FakeVoiceURLProtocol.recordedRequests.count == 3)
        let bodies = FakeVoiceURLProtocol.recordedRequests.map { String(decoding: $0.body, as: UTF8.self) }
        #expect(bodies[0].contains("audio-part-01.m4a"))
        #expect(bodies[1].contains("audio-part-02.m4a"))
        #expect(bodies[2].contains("audio-part-03.m4a"))

        // Joined in order into one message without dropping later speech.
        #expect(botA.messages.count == 1)
        #expect(botA.messages[0].content == "First part. Third part.")
        #expect(store.drafts.text(for: botA.id) == "Keep draft")

        // All chunk files cleaned up after delivery.
        for url in capture.chunkURLs {
            #expect(!FileManager.default.fileExists(atPath: url.path))
        }
        _ = store.cancelHeldBurst(for: botA, restoreDraft: false)
    }

    @MainActor @Test func oversizedUploadIsRejectedBeforeSendingAndMaxDurationAutoStopsCleanly() async throws {
        let dir = try Self.tempDir()
        defer { try? FileManager.default.removeItem(at: dir); FakeVoiceURLProtocol.reset() }

        let (store, botA, _) = Self.makeStore()
        let recorder = FakeVoiceRecorder()
        recorder.audioPayload = Data(repeating: 0x41, count: 512)

        FakeVoiceURLProtocol.install { _ in
            .init(status: 200, body: Data(#"{"text":"Should not reach server"}"#.utf8), error: nil)
        }

        let session = Self.makeFakeSession()
        let smallLimitClient = HerdrVoiceTranscriptionClient(maxUploadBytes: 128) { _ in
            HerdrClient(baseURL: URL(string: "http://127.0.0.1:8787")!, token: "tok", session: session)
        }
        let limitController = VoiceMessageController(
            recorder: recorder,
            transcriber: smallLimitClient,
            recordingsDirectory: dir,
            deliverTranscript: { text, target in store.sendVoiceTranscript(text, to: target) }
        )

        await limitController.startRecording(for: .bot(botA.id))
        await limitController.sendRecording()
        #expect(FakeVoiceURLProtocol.recordedRequests.isEmpty)
        if case .failed(let kind, let pending) = limitController.state {
            #expect(kind == .fileTooLarge(maxBytes: 128))
            #expect(pending != nil)
        } else {
            Issue.record("Expected fileTooLarge failure, got \(limitController.state)")
        }
        limitController.discardPending()

        // HTTP 413 also maps to fileTooLarge.
        #expect(HerdrVoiceTranscriptionClient.mapHTTPFailure(status: 413, body: Data(), maxUploadBytes: 1024) == .fileTooLarge(maxBytes: 1024))

        // Auto-stop at max recording duration sends cleanly before losing audio.
        final class MutableClock: @unchecked Sendable {
            private let lock = NSLock()
            private var current: Date
            init(_ start: Date) { self.current = start }
            func now() -> Date { lock.withLock { current } }
            func advance(by seconds: TimeInterval) { lock.withLock { current = current.addingTimeInterval(seconds) } }
        }

        let clock = MutableClock(Date(timeIntervalSince1970: 1_000))
        recorder.audioPayload = Data("short-ok".utf8)
        FakeVoiceURLProtocol.install { _ in
            .init(status: 200, body: Data(#"{"text":"Auto-stopped at limit","language":"en","duration_ms":5000}"#.utf8), error: nil)
        }

        let autoStopClient = HerdrVoiceTranscriptionClient { _ in
            HerdrClient(baseURL: URL(string: "http://127.0.0.1:8787")!, token: "tok", session: session)
        }
        let autoController = VoiceMessageController(
            recorder: recorder,
            transcriber: autoStopClient,
            recordingsDirectory: dir,
            maxRecordingDuration: 5,
            deliverTranscript: { text, target in store.sendVoiceTranscript(text, to: target) },
            now: { clock.now() }
        )
        #expect(autoController.formattedMaxDuration == "00:05")

        await autoController.startRecording(for: .bot(botA.id))
        #expect(autoController.isRecording)
        clock.advance(by: 6)

        // Wait for the 250ms timer tick to detect the limit and finish sending.
        for _ in 0..<40 {
            if autoController.state == .idle && !botA.messages.isEmpty { break }
            try await Task.sleep(for: .milliseconds(50))
        }
        #expect(autoController.state == .idle)
        let userMessages = botA.messages.filter { $0.role == .user }
        #expect(userMessages.count == 1)
        #expect(userMessages[0].content == "Auto-stopped at limit")
    }

    @MainActor @Test func failedRecordingIsPreservedUntilRetryOrDiscardIncludingViaShortcut() async throws {
        let dir = try Self.tempDir()
        defer { try? FileManager.default.removeItem(at: dir); FakeVoiceURLProtocol.reset() }

        let (store, botA, botB) = Self.makeStore()
        FakeVoiceURLProtocol.install { _ in
            .init(status: 0, body: Data(), error: URLError(.cannotConnectToHost))
        }

        let recorder = FakeVoiceRecorder()
        let controller = Self.makeController(store: store, recorder: recorder, dir: dir, session: Self.makeFakeSession())
        store.voiceMessage = controller

        await controller.startRecording(for: .bot(botA.id))
        await controller.sendRecording()
        let pending = try #require(controller.state.pendingRecording)
        #expect(FileManager.default.fileExists(atPath: pending.audioURL.path))
        #expect(recorder.startCallCount == 1)

        // Starting a new recording directly must NOT delete the failed recording.
        await controller.startRecording(for: .bot(botB.id))
        #expect(recorder.startCallCount == 1)
        #expect(FileManager.default.fileExists(atPath: pending.audioURL.path))
        if case .failed(let kind, let kept) = controller.state {
            #expect(kind == .pendingRecordingExists)
            #expect(kept == pending)
            #expect(kind.localizedMessage.lowercased().contains("retry"))
            #expect(kind.localizedMessage.lowercased().contains("discard"))
        } else {
            Issue.record("Expected pendingRecordingExists failure, got \(controller.state)")
        }

        // Triggering via the keyboard shortcut must also preserve it and show the clear message,
        // even after switching chats.
        store.selectedBot = botB
        #expect(AppCommand.voiceMessage.isEnabled(in: store))
        await store.toggleVoiceMessageFromShortcut()
        #expect(recorder.startCallCount == 1)
        #expect(FileManager.default.fileExists(atPath: pending.audioURL.path))
        if case .failed(let kind, let kept) = controller.state {
            #expect(kind == .pendingRecordingExists)
            #expect(kept == pending)
        } else {
            Issue.record("Expected pendingRecordingExists after shortcut, got \(controller.state)")
        }

        // After Discard, the audio is deleted and starting a new recording works normally.
        controller.discardPending()
        #expect(controller.state == .idle)
        #expect(!FileManager.default.fileExists(atPath: pending.audioURL.path))

        await store.toggleVoiceMessageFromShortcut()
        #expect(recorder.startCallCount == 2)
        #expect(controller.isRecording)
        await controller.cancelRecording()
    }

    @MainActor @Test func cancelDuringIsStartingEndsIdleStopsRecorderReleasesCaptureAndLeavesNoFiles() async throws {
        let dir = try Self.tempDir()
        defer { try? FileManager.default.removeItem(at: dir); FakeVoiceURLProtocol.reset() }

        let (store, botA, _) = Self.makeStore()
        let meetingCapture = BlockingVoiceCapture()
        let meetingRecorder = MeetingRecorderController(
            capture: meetingCapture,
            transcriber: DummyLocalTranscriber(),
            uploader: DummyMeetingUploader(),
            recordingsDirectory: dir.appendingPathComponent("meetings", isDirectory: true)
        )

        // 1. Cancelled start where recorder.startRecording succeeds after cancelRecording() ran.
        let (stream1, cont1) = AsyncStream<Void>.makeStream()
        let recorder = FakeVoiceRecorder()
        recorder.startGate = {
            for await _ in stream1 { break }
        }
        let voiceDir = dir.appendingPathComponent("voice-messages", isDirectory: true)
        let controller = Self.makeController(
            store: store,
            recorder: recorder,
            dir: voiceDir,
            session: Self.makeFakeSession(),
            meetingRecorder: meetingRecorder
        )

        let startTask = Task { await controller.startRecording(for: .bot(botA.id)) }
        while !controller.isStarting {
            try await Task.sleep(for: .milliseconds(10))
        }
        #expect(controller.isStarting)

        await controller.cancelRecording()
        #expect(controller.state == .idle)
        #expect(!controller.isStarting)

        // Now let startRecording resume and finish creating its session directory.
        cont1.finish()
        await startTask.value

        #expect(controller.state == .idle)
        #expect(!controller.isStarting)
        #expect(!controller.isBusy)
        #expect(recorder.activeSessionDir == nil)
        #expect(recorder.cancelCallCount >= 2)
        let leftover = (try? FileManager.default.contentsOfDirectory(atPath: voiceDir.path)) ?? []
        #expect(leftover.isEmpty)

        // Capture reservation was released, so meeting recording (or a new voice recording) can proceed.
        #expect(meetingRecorder.reserveVoiceMessageCapture())
        meetingRecorder.releaseVoiceMessageCapture()

        // 2. Cancelled start where recorder.startRecording throws after cancelRecording() ran.
        let (stream2, cont2) = AsyncStream<Void>.makeStream()
        recorder.startGate = {
            for await _ in stream2 { break }
        }
        recorder.startError = MeetingCaptureError.engineFailure("aborted")

        let failStartTask = Task { await controller.startRecording(for: .bot(botA.id)) }
        while !controller.isStarting {
            try await Task.sleep(for: .milliseconds(10))
        }
        await controller.cancelRecording()
        cont2.finish()
        await failStartTask.value

        #expect(controller.state == .idle)
        #expect(!controller.isBusy)
        #expect(meetingRecorder.reserveVoiceMessageCapture())
        meetingRecorder.releaseVoiceMessageCapture()
    }

    @MainActor @Test func stopRecordingFailureRecoversRawAudioWhenPresentAndReportsClearlyWhenLost() async throws {
        let dir = try Self.tempDir()
        defer { try? FileManager.default.removeItem(at: dir); FakeVoiceURLProtocol.reset() }

        let (store, botA, _) = Self.makeStore()
        let recorder = FakeVoiceRecorder()
        let controller = Self.makeController(store: store, recorder: recorder, dir: dir, session: Self.makeFakeSession())

        // 1. stopRecording throws after a real capture.caf was written on disk -> recoverable via Retry.
        recorder.stopError = MeetingCaptureError.engineFailure("AAC encoder failed")
        recorder.onStopBeforeThrow = { sessionDir in
            let sampleRate = 16_000.0
            let sessionUUID = UUID(uuidString: sessionDir.lastPathComponent) ?? UUID()
            let disk = try MeetingDiskRecorder(
                baseDirectory: sessionDir.deletingLastPathComponent(),
                sessionID: sessionUUID,
                sampleRate: sampleRate,
                channelCount: 1
            )
            let frames = Int(sampleRate * 0.25)
            let mono = (0..<frames).map { i in Float(0.2 * sin(2.0 * .pi * 440.0 * Double(i) / sampleRate)) }
            disk.appendStereoFrames(mono)
            _ = disk.finishWriting()
        }

        await controller.startRecording(for: .bot(botA.id))
        await controller.sendRecording()

        let recoveredPending = try #require(controller.state.pendingRecording)
        #expect(recoveredPending.audioURL.lastPathComponent == "capture.caf")
        #expect(FileManager.default.fileExists(atPath: recoveredPending.audioURL.path))
        if case .failed(let kind, _) = controller.state {
            #expect(kind == .stopFailedRecoverable("AAC encoder failed"))
            #expect(kind.localizedMessage.lowercased().contains("saved"))
        } else {
            Issue.record("Expected stopFailedRecoverable, got \(controller.state)")
        }

        // Retry converts the recovered capture.caf, uploads, delivers, and cleans up the session directory.
        FakeVoiceURLProtocol.install { _ in
            .init(status: 200, body: Data(#"{"text":"Recovered from raw caf","language":"en","duration_ms":250}"#.utf8), error: nil)
        }
        await controller.retryPending()
        #expect(controller.state == .idle)
        let userMessages = botA.messages.filter { $0.role == .user }
        #expect(userMessages.count == 1)
        #expect(userMessages[0].content == "Recovered from raw caf")
        #expect(!FileManager.default.fileExists(atPath: recoveredPending.sessionDirectory.path))
        let req = try #require(FakeVoiceURLProtocol.recordedRequests.last)
        let bodyString = String(decoding: req.body, as: UTF8.self)
        #expect(bodyString.contains("Content-Type: audio/mp4") || bodyString.contains("Content-Type: audio/wav"))

        // 2. stopRecording throws with NO audio file written -> clear lost-audio message and empty dir cleaned up.
        recorder.onStopBeforeThrow = nil
        recorder.stopError = MeetingCaptureError.engineFailure("Audio device disconnected")

        await controller.startRecording(for: .bot(botA.id))
        let emptySessionDir = try #require(recorder.activeSessionDir)
        await controller.sendRecording()

        if case .failed(let kind, let pending) = controller.state {
            #expect(kind == .stopFailedLostAudio("Audio device disconnected"))
            #expect(pending == nil)
            #expect(kind.localizedMessage.lowercased().contains("could not be recovered"))
        } else {
            Issue.record("Expected stopFailedLostAudio, got \(controller.state)")
        }
        #expect(!FileManager.default.fileExists(atPath: emptySessionDir.path))
    }

    @MainActor @Test func leftoverAudioAfterCrashOrQuitIsRestoredOrCleanedOnStartup() async throws {
        let dir = try Self.tempDir()
        defer { try? FileManager.default.removeItem(at: dir); FakeVoiceURLProtocol.reset() }

        let (store, botA, _) = Self.makeStore()

        // 1. Failed recording persisted across restart -> restored into UI for Retry/Discard.
        FakeVoiceURLProtocol.install { _ in
            .init(status: 0, body: Data(), error: URLError(.cannotConnectToHost))
        }
        let recorder1 = FakeVoiceRecorder()
        let controller1 = Self.makeController(store: store, recorder: recorder1, dir: dir, session: Self.makeFakeSession())
        await controller1.startRecording(for: .bot(botA.id))
        await controller1.sendRecording()
        let savedPending = try #require(controller1.state.pendingRecording)
        #expect(FileManager.default.fileExists(atPath: dir.appendingPathComponent("pending.json").path))

        // Also plant an unrelated orphaned mid-recording session alongside it to ensure it is swept.
        let staleOrphanDir = dir.appendingPathComponent(UUID().uuidString, isDirectory: true)
        try FileManager.default.createDirectory(at: staleOrphanDir, withIntermediateDirectories: true)
        try Data("orphan-caf".utf8).write(to: staleOrphanDir.appendingPathComponent("capture.caf"))

        // Simulate fresh app launch on the same recordings directory.
        let controller2 = Self.makeController(store: store, recorder: FakeVoiceRecorder(), dir: dir, session: Self.makeFakeSession())
        if case .failed(let kind, let restored) = controller2.state {
            #expect(kind == .recoveredAfterRestart)
            let pending = try #require(restored)
            #expect(pending.target == .bot(botA.id))
            #expect(pending.audioURLs == savedPending.audioURLs)
            #expect(FileManager.default.fileExists(atPath: pending.audioURL.path))
        } else {
            Issue.record("Expected recoveredAfterRestart state, got \(controller2.state)")
        }
        #expect(!FileManager.default.fileExists(atPath: staleOrphanDir.path))

        // Retry on the restarted controller delivers to original chat and cleans up audio + manifest.
        FakeVoiceURLProtocol.install { _ in
            .init(status: 200, body: Data(#"{"text":"Sent after restart","language":"en","duration_ms":2000}"#.utf8), error: nil)
        }
        await controller2.retryPending()
        #expect(controller2.state == .idle)
        let userMessages = botA.messages.filter { $0.role == .user }
        #expect(userMessages.count == 1)
        #expect(userMessages[0].content == "Sent after restart")
        let remainingAfterRetry = try FileManager.default.contentsOfDirectory(atPath: dir.path)
        #expect(remainingAfterRetry.isEmpty)

        // 2. Crash mid-recording (untracked capture.caf, no pending.json) -> cleaned up on startup with clear notice.
        let crashedSession = dir.appendingPathComponent(UUID().uuidString, isDirectory: true)
        try FileManager.default.createDirectory(at: crashedSession, withIntermediateDirectories: true)
        try Data("interrupted-audio".utf8).write(to: crashedSession.appendingPathComponent("capture.caf"))

        let controller3 = Self.makeController(store: store, recorder: FakeVoiceRecorder(), dir: dir, session: Self.makeFakeSession())
        if case .failed(let kind, let pending) = controller3.state {
            #expect(kind == .discardedInterruptedRecording)
            #expect(pending == nil)
        } else {
            Issue.record("Expected discardedInterruptedRecording notice, got \(controller3.state)")
        }
        #expect(!FileManager.default.fileExists(atPath: crashedSession.path))
        let remainingAfterCrash = try FileManager.default.contentsOfDirectory(atPath: dir.path)
        #expect(remainingAfterCrash.isEmpty)

        controller3.discardPending()
        #expect(controller3.state == .idle)
    }

    @MainActor @Test func quitWhileRecordingOffersTheRecordingAgainInItsChat() async throws {
        let dir = try Self.tempDir()
        defer { try? FileManager.default.removeItem(at: dir); FakeVoiceURLProtocol.reset() }
        let (store, botA, _) = Self.makeStore()

        // Quit mid-recording: the raw capture is on disk beside a half-written export.
        let recorder = FakeVoiceRecorder()
        let interrupted = Self.makeController(store: store, recorder: recorder, dir: dir, session: Self.makeFakeSession())
        await interrupted.startRecording(for: .bot(botA.id))
        let session = try #require(recorder.activeSessionDirectory)
        try Data("raw-audio".utf8).write(to: session.appendingPathComponent("capture.caf"))
        try Data("cut".utf8).write(to: session.appendingPathComponent("chunk-1.m4a"))

        let relaunched = Self.makeController(store: store, recorder: FakeVoiceRecorder(), dir: dir, session: Self.makeFakeSession())
        guard case .failed(.recoveredAfterRestart, let pending?) = relaunched.state else {
            Issue.record("Expected the recording to be offered again, got \(relaunched.state)"); return
        }
        #expect(pending.target == .bot(botA.id))
        #expect(pending.audioURLs.map(\.lastPathComponent) == ["capture.caf"])
        relaunched.discardPending()
        #expect(try FileManager.default.contentsOfDirectory(atPath: dir.path).isEmpty)

        // Quit before any audio was written: nothing to offer and nothing left on disk.
        let silent = Self.makeController(store: store, recorder: FakeVoiceRecorder(), dir: dir, session: Self.makeFakeSession())
        await silent.startRecording(for: .bot(botA.id))
        let afterSilence = Self.makeController(store: store, recorder: FakeVoiceRecorder(), dir: dir, session: Self.makeFakeSession())
        #expect(afterSilence.state == .idle)
        #expect(try FileManager.default.contentsOfDirectory(atPath: dir.path).isEmpty)

        // Cancel leaves nothing that a relaunch could bring back.
        let cancelled = Self.makeController(store: store, recorder: FakeVoiceRecorder(), dir: dir, session: Self.makeFakeSession())
        await cancelled.startRecording(for: .bot(botA.id))
        await cancelled.cancelRecording()
        #expect(!FileManager.default.fileExists(atPath: dir.appendingPathComponent("pending.json").path))
    }

    @MainActor @Test func serverContractLimitsAndErrorCodesTakePrecedenceOverHTTPStatus() async throws {
        #expect(VoiceMessageController.defaultMaxRecordingDuration == 5 * 60)
        #expect(HerdrVoiceTranscriptionClient.defaultMaxUploadBytes == 10 * 1024 * 1024)

        // Error JSON {error, code}: decide by code BEFORE HTTP status.
        #expect(
            HerdrVoiceTranscriptionClient.mapHTTPFailure(
                status: 503,
                body: Data(#"{"error":"Voice disabled","code":"voice_not_configured"}"#.utf8)
            ) == .voiceNotConfigured
        )
        #expect(
            HerdrVoiceTranscriptionClient.mapHTTPFailure(
                status: 429,
                body: Data(#"{"error":"Another job running","code":"voice_busy"}"#.utf8)
            ) == .voiceBusy
        )
        #expect(
            HerdrVoiceTranscriptionClient.mapHTTPFailure(
                status: 502,
                body: Data(#"{"error":"Upstream STT crashed","code":"transcription_failed"}"#.utf8)
            ) == .transcriptionFailed("Upstream STT crashed")
        )
        #expect(
            HerdrVoiceTranscriptionClient.mapHTTPFailure(
                status: 504,
                body: Data(#"{"error":"STT timed out","code":"transcription_timeout"}"#.utf8)
            ) == .transcriptionTimeout
        )
        #expect(
            HerdrVoiceTranscriptionClient.mapHTTPFailure(
                status: 413,
                body: Data(#"{"error":"Exceeds 10 MiB","code":"payload_too_large"}"#.utf8),
                maxUploadBytes: 10 * 1024 * 1024
            ) == .fileTooLarge(maxBytes: 10 * 1024 * 1024)
        )
        #expect(
            HerdrVoiceTranscriptionClient.mapHTTPFailure(
                status: 400,
                body: Data(#"{"error":"Malformed audio","code":"invalid_audio"}"#.utf8)
            ) == .invalidAudio("Malformed audio")
        )

        // Plain 502/504 without a recognized server code still maps to serverUnreachable.
        #expect(HerdrVoiceTranscriptionClient.mapHTTPFailure(status: 502, body: Data("Bad Gateway".utf8)) == .serverUnreachable)
        #expect(HerdrVoiceTranscriptionClient.mapHTTPFailure(status: 504, body: Data("Gateway Timeout".utf8)) == .serverUnreachable)

        // End-to-end controller check: 502 transcription_failed and 504 transcription_timeout keep pending recording
        // and do NOT surface serverUnreachable.
        let dir = try Self.tempDir()
        defer { try? FileManager.default.removeItem(at: dir); FakeVoiceURLProtocol.reset() }
        let (store, botA, _) = Self.makeStore()
        let recorder = FakeVoiceRecorder()
        let controller = Self.makeController(store: store, recorder: recorder, dir: dir, session: Self.makeFakeSession())

        FakeVoiceURLProtocol.install { _ in
            .init(status: 502, body: Data(#"{"error":"STT failed","code":"transcription_failed"}"#.utf8), error: nil)
        }
        await controller.startRecording(for: .bot(botA.id))
        await controller.sendRecording()
        if case .failed(let kind, let pending) = controller.state {
            #expect(kind == .transcriptionFailed("STT failed"))
            #expect(pending != nil)
        } else {
            Issue.record("Expected transcriptionFailed, got \(controller.state)")
        }

        FakeVoiceURLProtocol.install { _ in
            .init(status: 504, body: Data(#"{"error":"Timed out","code":"transcription_timeout"}"#.utf8), error: nil)
        }
        await controller.retryPending()
        if case .failed(let kind, let pending) = controller.state {
            #expect(kind == .transcriptionTimeout)
            #expect(pending != nil)
        } else {
            Issue.record("Expected transcriptionTimeout, got \(controller.state)")
        }
        controller.discardPending()
    }
}
