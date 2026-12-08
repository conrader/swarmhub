@preconcurrency import AVFoundation
import Foundation
import Testing
@testable import SwarmHub

private final class MeetingMockURLProtocol: URLProtocol, @unchecked Sendable {
    private static let lock = NSLock()
    nonisolated(unsafe) static var handler: ((URLRequest) throws -> (Int, Data))?
    nonisolated(unsafe) static var recordedRequests: [URLRequest] = []

    static func reset(handler: ((URLRequest) throws -> (Int, Data))? = nil) {
        lock.withLock {
            self.handler = handler
            self.recordedRequests = []
        }
    }

    override class func canInit(with request: URLRequest) -> Bool { true }
    override class func canonicalRequest(for request: URLRequest) -> URLRequest { request }
    override func stopLoading() {}

    override func startLoading() {
        let currentHandler: ((URLRequest) throws -> (Int, Data))? = Self.lock.withLock {
            Self.recordedRequests.append(request)
            return Self.handler
        }
        guard let currentHandler else {
            client?.urlProtocol(self, didFailWithError: URLError(.notConnectedToInternet))
            return
        }
        do {
            let (status, data) = try currentHandler(request)
            let response = HTTPURLResponse(
                url: request.url!,
                statusCode: status,
                httpVersion: "HTTP/1.1",
                headerFields: ["Content-Type": "application/json"]
            )!
            client?.urlProtocol(self, didReceive: response, cacheStoragePolicy: .notAllowed)
            client?.urlProtocol(self, didLoad: data)
            client?.urlProtocolDidFinishLoading(self)
        } catch {
            client?.urlProtocol(self, didFailWithError: error)
        }
    }
}

private func requestBodyBytes(_ request: URLRequest) -> Data {
    if let body = request.httpBody { return body }
    guard let stream = request.httpBodyStream else { return Data() }
    stream.open()
    defer { stream.close() }
    var out = Data()
    let buffer = UnsafeMutablePointer<UInt8>.allocate(capacity: 4096)
    defer { buffer.deallocate() }
    while stream.hasBytesAvailable {
        let count = stream.read(buffer, maxLength: 4096)
        if count <= 0 { break }
        out.append(buffer, count: count)
    }
    return out
}

@MainActor
private final class MockMeetingCapture: MeetingAudioCaptureProviding {
    var shouldFailStart = false
    var shouldFailResume = false
    var simulatedDuration: TimeInterval = 42.5
    var didPause = false
    var didResume = false
    var didCancel = false
    var stopHandler: (@MainActor () async -> Void)?
    private var activeSessionDir: URL?

    func startCapture(
        recordingsDirectory: URL,
        levelHandler: @escaping @MainActor (Float) -> Void,
        interruptionHandler: @escaping @MainActor (Bool) -> Void,
        unexpectedStopHandler: @escaping @MainActor (String) -> Void
    ) async throws {
        if shouldFailStart { throw MeetingAudioError.permissionDenied }
        let dir = recordingsDirectory.appendingPathComponent(UUID().uuidString, isDirectory: true)
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        let chunk = dir.appendingPathComponent("audio.m4a")
        try Data("fake-m4a-bytes".utf8).write(to: chunk)
        activeSessionDir = dir
        self.unexpectedStopHandler = unexpectedStopHandler
        levelHandler(0.55)
    }

    var unexpectedStopHandler: (@MainActor (String) -> Void)?

    func pauseCapture() { didPause = true }
    func resumeCapture() throws {
        if shouldFailResume { throw MeetingAudioError.recorderStartFailed }
        didResume = true
    }
    func currentDurationSeconds() -> TimeInterval { simulatedDuration }

    func stopCapture() async throws -> MeetingCaptureStopResult {
        if let stopHandler {
            await stopHandler()
        }
        guard let dir = activeSessionDir else { throw MeetingAudioError.notRecording }
        let chunk = dir.appendingPathComponent("audio.m4a")
        return MeetingCaptureStopResult(sessionDirectory: dir, chunkURLs: [chunk], durationSeconds: simulatedDuration)
    }

    func cancelCapture() {
        didCancel = true
        if let dir = activeSessionDir {
            try? FileManager.default.removeItem(at: dir)
        }
        activeSessionDir = nil
    }
}

private final class StubMeetingUploader: MeetingUploading, @unchecked Sendable {
    var workspaceBaseURL: String? = "https://example.ts.net"
    var quoteResult: Double = 0.0125
    var quoteHandler: (@Sendable () async -> Double)?
    var uploadResult: Result<MeetingUploadReceipt, Error> = .failure(WorkspaceAPI.Failure.unreachable("Offline"))
    var uploadHandler: (@Sendable () async throws -> MeetingUploadReceipt)?
    var listResult: Result<[RecentMeetingItem], Error> = .success([])
    private(set) var quoteCalls = 0
    private(set) var uploadCalls: [(MeetingUploadMetadata, [URL], String?)] = []

    @MainActor
    func currentWorkspaceBaseURL() -> String? {
        workspaceBaseURL
    }

    func quoteMeeting(durationSeconds: TimeInterval, engine: MeetingTranscriptionEngine, diarize: Bool) async -> Double {
        quoteCalls += 1
        if let quoteHandler {
            return await quoteHandler()
        }
        return engine == .deAPI ? quoteResult : 0.0
    }

    func uploadMeeting(
        metadata: MeetingUploadMetadata,
        chunkURLs: [URL],
        expectedWorkspaceBaseURL: String?
    ) async throws -> MeetingUploadReceipt {
        uploadCalls.append((metadata, chunkURLs, expectedWorkspaceBaseURL))
        if let uploadHandler {
            return try await uploadHandler()
        }
        return try uploadResult.get()
    }

    func listMeetings() async throws -> [RecentMeetingItem] {
        try listResult.get()
    }
}

private func makeSampleReceipt(
    id: String = "2026-12-08-1100-roadmap-sync",
    title: String = "Roadmap Sync",
    visibility: MeetingVisibility = .work,
    summary: String = "Agreed on Q1 milestones.",
    actionItems: [String] = ["Ship iOS Meeting Recorder", "Run mini-m4 verification"]
) -> MeetingUploadReceipt {
    MeetingUploadReceipt(
        meetingId: id,
        title: title,
        mode: .offline,
        visibility: visibility,
        rawDir: "raw/meetings/2026/12/\(id)",
        wikiPath: visibility == .work ? "wiki/meetings/\(id).md" : "wiki/personal/meetings/\(id).md",
        project: visibility.targetProject,
        projectNoteId: 42,
        engine: "local",
        costUsd: 0.0,
        durationMin: 12,
        audioSha256: "abc123",
        corpusIndexed: true,
        jarvisNotified: true,
        summary: summary,
        actionItems: actionItems,
        warnings: []
    )
}

private func createSyntheticM4A(at url: URL, durationSeconds: Double = 2.0, sampleRate: Double = 44_100) throws {
    let format = AVAudioFormat(commonFormat: .pcmFormatFloat32, sampleRate: sampleRate, channels: 1, interleaved: false)!
    let settings: [String: Any] = [
        AVFormatIDKey: kAudioFormatMPEG4AAC,
        AVSampleRateKey: sampleRate,
        AVNumberOfChannelsKey: 1,
        AVEncoderBitRateKey: 64_000,
    ]
    let outFile = try AVAudioFile(
        forWriting: url,
        settings: settings,
        commonFormat: format.commonFormat,
        interleaved: format.isInterleaved
    )
    let totalFrames = Int(durationSeconds * sampleRate)
    let chunkSize = 4096
    let buffer = AVAudioPCMBuffer(pcmFormat: format, frameCapacity: AVAudioFrameCount(chunkSize))!
    var written = 0
    while written < totalFrames {
        let count = min(chunkSize, totalFrames - written)
        buffer.frameLength = AVAudioFrameCount(count)
        if let ch = buffer.floatChannelData?[0] {
            for i in 0..<count {
                let t = Double(written + i) / sampleRate
                ch[i] = Float(sin(2.0 * Double.pi * 440.0 * t) * 0.2)
            }
        }
        try outFile.write(from: buffer)
        written += count
    }
}

@Suite(.serialized)
struct MeetingRecorderTests {
    @Test func multipartUploadBodyEncodesMetadataAndAudioChunksMatchingHerdrContract() throws {
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: dir) }

        let chunk1 = dir.appendingPathComponent("audio-part-01.m4a")
        let chunk2 = dir.appendingPathComponent("audio-\"part\"-02\n.m4a")
        try Data([0x01, 0x02, 0x03]).write(to: chunk1)
        try Data([0x04, 0x05]).write(to: chunk2)

        let metadata = MeetingUploadMetadata(
            title: "Architecture Sync",
            mode: .offline,
            visibility: .personal,
            engine: .deAPI,
            sourceApp: "SwarmHub-iOS",
            durationSeconds: 185.5,
            startedAt: "2026-12-08T10:30:00Z",
            language: "en",
            diarize: true,
            participants: ["Konrad"],
            micOnlyFallback: false,
            clientTranscript: nil
        )

        let body = try HerdrMeetingUploadClient.buildMultipartBody(
            metadata: metadata,
            chunkURLs: [chunk1, chunk2],
            boundary: "Boundary123"
        )
        let text = String(decoding: body, as: UTF8.self)

        #expect(text.contains("--Boundary123\r\nContent-Disposition: form-data; name=\"meta\"\r\nContent-Type: application/json; charset=utf-8\r\n\r\n"))
        #expect(text.contains("\"source_app\":\"SwarmHub-iOS\""))
        #expect(text.contains("\"duration_seconds\":185.5"))
        #expect(text.contains("\"started_at\":\"2026-12-08T10:30:00Z\""))
        #expect(text.contains("\"mic_only_fallback\":false"))
        #expect(text.contains("\"visibility\":\"personal\""))
        #expect(text.contains("\"engine\":\"deapi\""))
        #expect(text.contains("Content-Disposition: form-data; name=\"audio\"; filename=\"audio-part-01.m4a\"\r\nContent-Type: audio/mp4"))
        #expect(text.contains("Content-Disposition: form-data; name=\"audio_1\"; filename=\"audio-part-02.m4a\"\r\nContent-Type: audio/mp4"))
        #expect(text.hasSuffix("--Boundary123--\r\n"))
    }

    @Test func quoteAndHistoryAndReceiptDecodeFromHerdrSnakeCaseJSON() throws {
        let quoteJSON = Data(#"{"engine":"WhisperLargeV3Ct2","estimated_usd":0.0185,"source":"deapi_api"}"#.utf8)
        let quote = try WorkspaceAPI.decoder.decode(MeetingQuoteResponse.self, from: quoteJSON)
        #expect(quote.engine == "WhisperLargeV3Ct2")
        #expect(quote.estimatedUsd == 0.0185)
        #expect(quote.source == "deapi_api")

        let receiptJSON = Data("""
        {
          "meeting_id": "2026-12-08-1100-sync",
          "title": "Sync",
          "mode": "offline",
          "visibility": "work",
          "raw_dir": "raw/meetings/2026/12/2026-12-08-1100-sync",
          "wiki_path": "wiki/meetings/2026-12-08-sync.md",
          "project": "second-brain",
          "project_note_id": 77,
          "engine": "deapi-whisper-v3-ct2",
          "cost_usd": 0.012,
          "duration_min": 5,
          "audio_sha256": "deadbeef",
          "corpus_indexed": true,
          "jarvis_notified": true,
          "summary": "Reviewed Q1 plan.",
          "action_items": ["Send summary"],
          "warnings": []
        }
        """.utf8)
        let receipt = try WorkspaceAPI.decoder.decode(MeetingUploadReceipt.self, from: receiptJSON)
        #expect(receipt.meetingId == "2026-12-08-1100-sync")
        #expect(receipt.wikiPath == "wiki/meetings/2026-12-08-sync.md")
        #expect(receipt.projectNoteId == 77)
        #expect(receipt.actionItems == ["Send summary"])

        let meetingsJSON = Data("""
        {
          "meetings": [
            {
              "meeting_id": "2026-12-08-0900-standup",
              "title": "Morning Standup",
              "mode": "offline",
              "visibility": "work",
              "source_app": "SwarmHub-iOS",
              "participants": ["Konrad"],
              "sha256": "abcd",
              "audio_files": ["audio.m4a"],
              "duration_seconds": 312.0,
              "started_at": "2026-12-08T09:00:00Z",
              "engine": "local",
              "cost_usd": 0.0,
              "mic_only_fallback": false
            },
            {
              "meeting_id": "2026-12-07-legacy"
            }
          ]
        }
        """.utf8)
        let history = try WorkspaceAPI.decoder.decode(RecentMeetingsResponse.self, from: meetingsJSON)
        #expect(history.meetings.count == 2)
        #expect(history.meetings[0].title == "Morning Standup")
        #expect(history.meetings[0].sourceApp == "SwarmHub-iOS")
        #expect(history.meetings[1].meetingId == "2026-12-07-legacy")
        #expect(history.meetings[1].visibility == .work)
        #expect(history.meetings[1].mode == .offline)
    }

    @Test func clientQuoteAndUploadAndListWorkOverHTTP() async throws {
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: dir) }

        let audioURL = dir.appendingPathComponent("audio.m4a")
        try Data([0xAA, 0xBB, 0xCC]).write(to: audioURL)

        MeetingMockURLProtocol.reset { request in
            switch request.url?.path {
            case "/api/meetings/quote":
                let body = String(decoding: requestBodyBytes(request), as: UTF8.self)
                #expect(body.contains("\"engine\":\"deapi\""))
                #expect(body.contains("\"diarize\":true"))
                return (200, Data(#"{"engine":"WhisperLargeV3Ct2","estimated_usd":0.021,"source":"deapi_api"}"#.utf8))
            case "/api/meetings/upload":
                let contentType = request.value(forHTTPHeaderField: "Content-Type") ?? ""
                #expect(contentType.hasPrefix("multipart/form-data; boundary=SwarmHubMeeting-"))
                let bodyText = String(decoding: requestBodyBytes(request), as: UTF8.self)
                #expect(bodyText.contains("name=\"meta\""))
                #expect(bodyText.contains("name=\"audio\""))
                return (200, Data("""
                {
                  "meeting_id": "2026-12-08-1100-test",
                  "title": "Test Note",
                  "mode": "offline",
                  "visibility": "work",
                  "raw_dir": "raw/meetings/2026/12/2026-12-08-1100-test",
                  "wiki_path": "wiki/meetings/2026-12-08-test.md",
                  "project": "second-brain",
                  "project_note_id": 11,
                  "engine": "deapi-whisper-v3-ct2",
                  "cost_usd": 0.021,
                  "duration_min": 10,
                  "audio_sha256": "1234",
                  "corpus_indexed": true,
                  "jarvis_notified": true,
                  "summary": "All good.",
                  "action_items": [],
                  "warnings": []
                }
                """.utf8))
            case "/api/meetings":
                return (200, Data(#"{"meetings":[{"meeting_id":"m1","title":"Recent One","visibility":"personal"}]}"#.utf8))
            default:
                return (404, Data(#"{"error":"not found"}"#.utf8))
            }
        }

        let config = URLSessionConfiguration.ephemeral
        config.protocolClasses = [MeetingMockURLProtocol.self]
        let api = WorkspaceAPI(base: URL(string: "https://example.ts.net")!, token: "tok", session: URLSession(configuration: config))
        let client = HerdrMeetingUploadClient { api }

        let localQuote = await client.quoteMeeting(durationSeconds: 600, engine: .local, diarize: true)
        #expect(localQuote == 0.0)
        let deapiQuote = await client.quoteMeeting(durationSeconds: 600, engine: .deAPI, diarize: true)
        #expect(deapiQuote == 0.021)

        let meta = MeetingUploadMetadata(
            title: "Test Note",
            mode: .offline,
            visibility: .work,
            engine: .deAPI,
            sourceApp: "SwarmHub-iOS",
            durationSeconds: 600,
            startedAt: "2026-12-08T11:00:00Z",
            language: nil,
            diarize: true,
            participants: ["Konrad"],
            micOnlyFallback: false,
            clientTranscript: nil
        )
        let receipt = try await client.uploadMeeting(metadata: meta, chunkURLs: [audioURL])
        #expect(receipt.meetingId == "2026-12-08-1100-test")
        #expect(receipt.costUsd == 0.021)

        let recent = try await client.listMeetings()
        #expect(recent.count == 1)
        #expect(recent[0].visibility == .personal)
    }

    @Test func pendingQueuePersistsAcrossRestartsAndCleansUpAfterSuccess() throws {
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        defer { try? FileManager.default.removeItem(at: dir) }

        let sessionDir = dir.appendingPathComponent("session-1", isDirectory: true)
        try FileManager.default.createDirectory(at: sessionDir, withIntermediateDirectories: true)
        let audioFile = sessionDir.appendingPathComponent("audio.m4a")
        try Data([1, 2, 3, 4]).write(to: audioFile)

        let meta = MeetingUploadMetadata(
            title: "Offline Voice Note",
            mode: .offline,
            visibility: .personal,
            engine: .local,
            sourceApp: "SwarmHub-iOS",
            durationSeconds: 95,
            startedAt: "2026-12-08T08:00:00Z",
            language: nil,
            diarize: false,
            participants: ["Konrad"],
            micOnlyFallback: false,
            clientTranscript: nil
        )
        let item = MeetingPendingUpload(
            metadata: meta,
            chunkPaths: [audioFile.path],
            sessionDirectoryPath: sessionDir.path,
            lastError: "Offline"
        )

        let storeA = PendingMeetingStore(rootDirectory: dir)
        try storeA.enqueue(item)

        // Simulate app restart with fresh PendingMeetingStore instance.
        let storeB = PendingMeetingStore(rootDirectory: dir)
        let restored = storeB.loadAll()
        #expect(restored.count == 1)
        #expect(restored.first?.metadata.title == "Offline Voice Note")
        #expect(restored.first?.metadata.visibility == .personal)
        #expect(restored.first?.lastError == "Offline")

        try storeB.remove(id: item.id)
        storeB.cleanupRecordingFiles(for: item)
        #expect(storeB.loadAll().isEmpty)
        #expect(!FileManager.default.fileExists(atPath: sessionDir.path))
    }

    @MainActor @Test func controllerSurvivesOfflineRecordingAndRetriesWhenOnline() async throws {
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        defer { try? FileManager.default.removeItem(at: dir) }

        let capture = MockMeetingCapture()
        let uploader = StubMeetingUploader()
        let controller = MeetingRecorderController(
            capture: capture,
            uploader: uploader,
            recordingsDirectory: dir
        )
        controller.visibility = .work
        controller.engine = .local
        controller.meetingTitle = "Field Notes"

        await controller.startRecording()
        #expect(controller.isRecording)
        controller.pauseRecording()
        #expect(controller.isPaused && capture.didPause)
        controller.resumeRecording()
        #expect(!controller.isPaused && capture.didResume)

        await controller.stopRecording()
        // Upload failed (offline) -> buffered in pendingUploads and persisted on disk.
        #expect(controller.pendingUploads.count == 1)
        #expect(controller.pendingUploads[0].metadata.title == "Field Notes")
        if case .failed(let msg) = controller.state {
            #expect(msg.contains("Saved offline for retry"))
        } else {
            Issue.record("Expected failed state with offline retry message")
        }

        // Simulate app restart: new controller loads pending queue from Application Support dir.
        let restarted = MeetingRecorderController(
            capture: MockMeetingCapture(),
            uploader: uploader,
            recordingsDirectory: dir
        )
        #expect(restarted.pendingUploads.count == 1)

        // Now server is reachable -> retry succeeds and cleans up queue.
        uploader.uploadResult = .success(makeSampleReceipt(title: "Field Notes"))
        await restarted.retryPendingUploads()
        #expect(restarted.pendingUploads.isEmpty)
        #expect(restarted.lastReceipt?.title == "Field Notes")
        if case .completed = restarted.state {} else {
            Issue.record("Expected completed state after retry")
        }
    }

    @MainActor @Test func deAPIRequiresPreUploadQuoteConfirmationBeforeBilling() async throws {
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        defer { try? FileManager.default.removeItem(at: dir) }

        let capture = MockMeetingCapture()
        let uploader = StubMeetingUploader()
        uploader.quoteResult = 0.015
        uploader.uploadResult = .success(makeSampleReceipt(title: "Paid Sync"))

        let controller = MeetingRecorderController(
            capture: capture,
            uploader: uploader,
            recordingsDirectory: dir
        )
        controller.engine = .deAPI
        controller.meetingTitle = "Paid Sync"

        await controller.startRecording()
        await controller.stopRecording()

        #expect(uploader.quoteCalls == 1)
        #expect(uploader.uploadCalls.isEmpty, "deAPI must never upload before user confirms quote")
        #expect(controller.stagedPaidUpload != nil)
        #expect(controller.state == .processing(.awaitingUploadConfirmation(estimatedUSD: 0.015)))

        await controller.confirmStagedUpload()
        #expect(uploader.uploadCalls.count == 1)
        #expect(controller.pendingUploads.isEmpty)
        if case .completed = controller.state {} else {
            Issue.record("Expected completed state after confirming deAPI upload")
        }
    }

    @Test func audioChunkerSplitsLargeM4AUnderByteCeiling() throws {
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        let outDir = dir.appendingPathComponent("chunks", isDirectory: true)
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: dir) }

        let sourceURL = dir.appendingPathComponent("long.m4a")
        try createSyntheticM4A(at: sourceURL, durationSeconds: 30.0)
        let sourceSize = try #require(
            (try FileManager.default.attributesOfItem(atPath: sourceURL.path)[.size] as? NSNumber)?.intValue
        )
        #expect(sourceSize > 150_000, "sourceSize=\(sourceSize)")

        let maxBytes = max(140_000, Int(Double(sourceSize) * 0.6))
        let prepared = try MeetingAudioChunker.prepareUploadChunks(
            from: sourceURL,
            into: outDir,
            maxChunkBytes: maxBytes
        )

        #expect(prepared.chunkURLs.count >= 2, "chunks=\(prepared.chunkURLs.count) sourceSize=\(sourceSize) maxBytes=\(maxBytes)")
        #expect(prepared.durationSeconds > 28.0)
        for chunkURL in prepared.chunkURLs {
            let chunkBytes = try #require(
                (try FileManager.default.attributesOfItem(atPath: chunkURL.path)[.size] as? NSNumber)?.intValue
            )
            #expect(chunkBytes > 0, "chunk \(chunkURL.lastPathComponent) was empty")
            #expect(chunkBytes <= maxBytes, "chunk \(chunkURL.lastPathComponent) size \(chunkBytes) exceeded maxBytes \(maxBytes) (sourceSize=\(sourceSize))")
            let readable = try AVAudioFile(forReading: chunkURL)
            #expect(readable.length > 0)
        }

        // Production planner stays under 19 MB (< 20 MB deAPI ceiling) for a 3-hour recording.
        let prodPlan = MeetingChunkPlanner.planChunks(totalDurationSeconds: 3 * 3600)
        #expect(prodPlan.count >= 5)
        #expect(prodPlan.allSatisfy { $0.durationSeconds <= MeetingAudioChunker.maxChunkDurationSeconds })
    }

    @Test func quickActionPromptBuilderFormatsWorkPersonalAndRecentMeetings() {
        let workReceipt = makeSampleReceipt(id: "m-work", title: "Q1 Planning", visibility: .work)
        let todosPrompt = MeetingQuickActionPromptBuilder.buildPrompt(action: .createTodos, receipt: workReceipt)
        #expect(todosPrompt.contains("Q1 Planning"))
        #expect(todosPrompt.contains("m-work"))
        #expect(todosPrompt.contains("wiki/meetings/m-work.md"))
        #expect(todosPrompt.contains("second-brain"))
        #expect(todosPrompt.contains("todos"))

        let personalReceipt = makeSampleReceipt(
            id: "m-personal",
            title: "Doctor Call",
            visibility: .personal,
            summary: "Private medical detail that should not leak",
            actionItems: ["Private follow-up"]
        )
        let sendPrompt = MeetingQuickActionPromptBuilder.buildPrompt(action: .sendToBot, receipt: personalReceipt)
        #expect(sendPrompt.contains("Doctor Call"))
        #expect(sendPrompt.contains("second-brain-personal"))
        #expect(!sendPrompt.contains("Private medical detail"), "Personal quick action omits summary body")

        let recent = RecentMeetingItem(
            meetingId: "m-recent",
            title: "Design Review",
            mode: .offline,
            visibility: .work,
            durationSeconds: 900,
            startedAt: "2026-12-08T12:00:00Z",
            engine: "deapi-whisper-v3-ct2",
            costUsd: 0.02
        )
        let actionPlanPrompt = MeetingQuickActionPromptBuilder.buildPrompt(action: .actionPlan, meeting: recent)
        #expect(actionPlanPrompt.contains("Design Review"))
        #expect(actionPlanPrompt.contains("m-recent"))
        #expect(actionPlanPrompt.contains("15m"))
        #expect(actionPlanPrompt.contains("action plan"))
    }

    @MainActor @Test func titleClampsByUnicodeScalarsAnd422PreservesAudioFiles() async throws {
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        defer { try? FileManager.default.removeItem(at: dir) }

        // 100 family emojis = 100 Swift Characters, but 700 Unicode scalars -> must clamp to <= 160 scalars.
        let multiScalarTitle = String(repeating: "👨‍👩‍👧‍👦", count: 100)
        #expect(multiScalarTitle.count == 100)
        #expect(multiScalarTitle.unicodeScalars.count > 160)
        let resolved = MeetingRecorderController.resolvedTitle(multiScalarTitle, startedAt: .now)
        #expect(resolved.unicodeScalars.count <= 160)

        let capture = MockMeetingCapture()
        let uploader = StubMeetingUploader()
        uploader.uploadResult = .failure(WorkspaceAPI.Failure.http(422, "Invalid title"))

        let controller = MeetingRecorderController(
            capture: capture,
            uploader: uploader,
            recordingsDirectory: dir
        )
        controller.meetingTitle = "Bad Metadata"

        await controller.startRecording()
        await controller.stopRecording()

        // HTTP 422 must NEVER delete the pending item or its audio files.
        #expect(controller.pendingUploads.count == 1)
        let pending = try #require(controller.pendingUploads.first)
        #expect(pending.lastError?.contains("Invalid title") == true)
        for path in pending.chunkPaths {
            #expect(FileManager.default.fileExists(atPath: path), "Audio file must be preserved on HTTP 422")
        }
        if case .failed(let msg) = controller.state {
            #expect(msg.contains("Invalid title"))
        } else {
            Issue.record("Expected failed state on HTTP 422")
        }

        // User edits metadata and retries -> succeeds.
        controller.updatePendingMetadata(
            id: pending.id,
            title: "Fixed Title",
            visibility: .work,
            engine: .local,
            diarize: false
        )
        uploader.uploadResult = .success(makeSampleReceipt(title: "Fixed Title"))
        await controller.retryPendingUploads()
        #expect(controller.pendingUploads.isEmpty)
        #expect(controller.lastReceipt?.title == "Fixed Title")
    }

    @MainActor @Test func workspaceBindingBlocksSilentCrossWorkspaceUpload() async throws {
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        defer { try? FileManager.default.removeItem(at: dir) }

        let capture = MockMeetingCapture()
        let uploader = StubMeetingUploader()
        uploader.workspaceBaseURL = "https://workspace-a.ts.net"
        uploader.uploadResult = .failure(WorkspaceAPI.Failure.unreachable("Offline"))

        let controller = MeetingRecorderController(
            capture: capture,
            uploader: uploader,
            recordingsDirectory: dir
        )
        controller.meetingTitle = "Workspace A Recording"
        await controller.startRecording()
        await controller.stopRecording()

        #expect(controller.pendingUploads.count == 1)
        #expect(controller.pendingUploads[0].workspaceBaseURL == "https://workspace-a.ts.net")

        // Switch paired workspace to Workspace B -> silent/auto retry must NOT upload.
        uploader.workspaceBaseURL = "https://workspace-b.ts.net"
        uploader.uploadResult = .success(makeSampleReceipt(title: "Workspace A Recording"))
        let priorUploadCount = uploader.uploadCalls.count

        await controller.retryPendingUploads()
        #expect(uploader.uploadCalls.count == priorUploadCount, "Must never silently upload workspace A recording to workspace B")
        #expect(controller.pendingUploads.count == 1)
        #expect(controller.isWorkspaceMismatch(controller.pendingUploads[0]))

        // Direct HerdrMeetingUploadClient also rejects mismatched workspace.
        let apiB = WorkspaceAPI(base: URL(string: "https://workspace-b.ts.net")!, token: "tok")
        let client = HerdrMeetingUploadClient { apiB }
        do {
            _ = try await client.uploadMeeting(
                metadata: controller.pendingUploads[0].metadata,
                chunkURLs: controller.pendingUploads[0].chunkPaths.map { URL(fileURLWithPath: $0) },
                expectedWorkspaceBaseURL: "https://workspace-a.ts.net"
            )
            Issue.record("Expected workspaceMismatch error")
        } catch let error as MeetingUploadError {
            if case .workspaceMismatch = error {} else {
                Issue.record("Unexpected error: \(error)")
            }
        }

        // Explicit user confirmation binds and uploads to Workspace B.
        await controller.bindAndRetryPendingUpload(controller.pendingUploads[0])
        #expect(uploader.uploadCalls.count == priorUploadCount + 1)
        #expect(controller.pendingUploads.isEmpty)
    }

    @Test func manualPauseIsPreservedAcrossAudioInterruptions() {
        var tracker = MeetingInterruptionState()

        // Not capturing yet -> interruption is ignored.
        #expect(tracker.handleInterruptionBegan() == false)
        #expect(tracker.wasInterruptedWhileActive == false)

        // Active capture interrupted -> pauses and resumes on .shouldResume even if iOS already paused AVAudioRecorder.
        tracker.beginCapture()
        #expect(tracker.isActivelyCapturing == true)
        #expect(tracker.handleInterruptionBegan() == true)
        #expect(tracker.wasInterruptedWhileActive == true)
        #expect(tracker.handleInterruptionEnded(shouldResume: true) == true)
        #expect(tracker.wasInterruptedWhileActive == false)

        // Manually paused capture interrupted -> never resumes on .shouldResume.
        tracker.beginManualPause()
        #expect(tracker.handleInterruptionBegan() == false)
        #expect(tracker.wasInterruptedWhileActive == false)
        #expect(tracker.handleInterruptionEnded(shouldResume: true) == false)
        #expect(tracker.isManuallyPaused == true)

        // Even if interruption ended without .shouldResume, active capture stays paused.
        tracker.endManualPause()
        #expect(tracker.handleInterruptionBegan() == true)
        #expect(tracker.handleInterruptionEnded(shouldResume: false) == false)

        // Ending capture clears active-capture state.
        tracker.endCapture()
        #expect(tracker.isActivelyCapturing == false)
        #expect(tracker.handleInterruptionBegan() == false)
    }

    @MainActor @Test func paidRetryMarksBusyBeforeQuoteAndIgnoresStaleQuote() async throws {
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        defer { try? FileManager.default.removeItem(at: dir) }

        let sessionDir = dir.appendingPathComponent("session-paid", isDirectory: true)
        try FileManager.default.createDirectory(at: sessionDir, withIntermediateDirectories: true)
        let audioURL = sessionDir.appendingPathComponent("audio.m4a")
        try Data("fake-audio".utf8).write(to: audioURL)

        let capture = MockMeetingCapture()
        let uploader = StubMeetingUploader()
        let controller = MeetingRecorderController(
            capture: capture,
            uploader: uploader,
            recordingsDirectory: dir
        )

        let meta = MeetingUploadMetadata(
            title: "Paid Retry",
            mode: .offline,
            visibility: .work,
            engine: .deAPI,
            sourceApp: "SwarmHub-iOS",
            durationSeconds: 120,
            startedAt: "2026-12-08T11:00:00Z",
            language: nil,
            diarize: true,
            participants: ["Konrad"],
            micOnlyFallback: false,
            clientTranscript: nil
        )
        let pending = MeetingPendingUpload(
            metadata: meta,
            chunkPaths: [audioURL.path],
            sessionDirectoryPath: sessionDir.path,
            workspaceBaseURL: uploader.workspaceBaseURL
        )
        try controller.pendingStore.enqueue(pending)
        controller.reloadPendingFromDisk()

        var observedBusyDuringQuote = false
        uploader.quoteHandler = { [weak controller] in
            await MainActor.run {
                observedBusyDuringQuote = controller?.state == .processing(.quoting)
                // Concurrent startRecording must be blocked while quoting.
            }
            await controller?.startRecording()
            try? await Task.sleep(for: .milliseconds(20))
            return 0.042
        }

        await controller.retryPendingUpload(pending)
        #expect(observedBusyDuringQuote)
        #expect(controller.state == .processing(.awaitingUploadConfirmation(estimatedUSD: 0.042)))
    }

    @Test func multipartBodyPreCheckRejectsPayloadsOver128MiBWithoutAllocating() throws {
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: dir) }

        let oversizedURL = dir.appendingPathComponent("huge.m4a")
        FileManager.default.createFile(atPath: oversizedURL.path, contents: nil)
        let handle = try FileHandle(forWritingTo: oversizedURL)
        try handle.truncate(atOffset: UInt64(HerdrMeetingUploadClient.maxMultipartBytes) + 1024)
        try handle.close()

        let meta = MeetingUploadMetadata(
            title: "Huge Recording",
            mode: .offline,
            visibility: .work,
            engine: .local,
            sourceApp: "SwarmHub-iOS",
            durationSeconds: 7200,
            startedAt: "2026-12-08T11:00:00Z",
            language: nil,
            diarize: false,
            participants: ["Konrad"],
            micOnlyFallback: false,
            clientTranscript: nil
        )

        do {
            _ = try HerdrMeetingUploadClient.buildMultipartBody(
                metadata: meta,
                chunkURLs: [oversizedURL],
                boundary: "Boundary128"
            )
            Issue.record("Expected payloadTooLarge error")
        } catch let error as MeetingUploadError {
            if case .payloadTooLarge(let actual, let max) = error {
                #expect(actual > max)
                #expect(max == HerdrMeetingUploadClient.maxMultipartBytes)
            } else {
                Issue.record("Unexpected error: \(error)")
            }
        }
        #expect(FileManager.default.fileExists(atPath: oversizedURL.path), "Local audio file must remain intact")
    }

    @MainActor @Test func persistenceFailurePropagatesAndDoesNotClaimSavedOffline() async throws {
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: dir) }

        // Place a directory at `pending-uploads.json` so atomic write fails with an error.
        let blockingManifest = dir.appendingPathComponent("pending-uploads.json", isDirectory: true)
        try FileManager.default.createDirectory(at: blockingManifest, withIntermediateDirectories: true)

        let store = PendingMeetingStore(rootDirectory: dir)
        let meta = MeetingUploadMetadata(
            title: "Unwritable",
            mode: .offline,
            visibility: .work,
            engine: .local,
            sourceApp: "SwarmHub-iOS",
            durationSeconds: 10,
            startedAt: "2026-12-08T11:00:00Z",
            language: nil,
            diarize: false,
            participants: ["Konrad"],
            micOnlyFallback: false,
            clientTranscript: nil
        )
        let item = MeetingPendingUpload(metadata: meta, chunkPaths: ["/tmp/missing.m4a"])

        #expect(throws: (any Error).self) {
            try store.enqueue(item)
        }

        // Also verify controller surfaces persistence error when manifest write fails during upload failure handling.
        let controllerDir = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        try FileManager.default.createDirectory(at: controllerDir, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: controllerDir) }

        let capture = MockMeetingCapture()
        let uploader = StubMeetingUploader()
        let controller = MeetingRecorderController(
            capture: capture,
            uploader: uploader,
            recordingsDirectory: controllerDir
        )
        await controller.startRecording()
        // Block manifest writes before stopping.
        try FileManager.default.createDirectory(
            at: controllerDir.appendingPathComponent("pending-uploads.json", isDirectory: true),
            withIntermediateDirectories: true
        )
        await controller.stopRecording()

        if case .failed(let msg) = controller.state {
            #expect(!msg.contains("Saved offline for retry"), "Must not claim Saved offline for retry when manifest write failed: \(msg)")
        } else {
            Issue.record("Expected failed state when manifest write failed")
        }
    }

    @MainActor @Test func recordingSnapshotsWorkspaceAtStartAndLeavesParticipantsEmpty() async throws {
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        defer { try? FileManager.default.removeItem(at: dir) }

        let capture = MockMeetingCapture()
        let uploader = StubMeetingUploader()
        uploader.workspaceBaseURL = "https://workspace-a.ts.net"
        let controller = MeetingRecorderController(
            capture: capture,
            uploader: uploader,
            recordingsDirectory: dir
        )

        await controller.startRecording()
        // Workspace changes while recording is in progress.
        uploader.workspaceBaseURL = "https://workspace-b.ts.net"
        await controller.stopRecording()

        #expect(controller.pendingUploads.count == 1)
        let saved = try #require(controller.pendingUploads.first)
        #expect(saved.workspaceBaseURL == "https://workspace-a.ts.net")
        #expect(saved.metadata.participants.isEmpty)
        #expect(uploader.uploadCalls.isEmpty)
        if case .failed(let msg) = controller.state {
            #expect(msg.contains("Confirm in Pending Uploads"))
        } else {
            Issue.record("Expected workspace mismatch failure when workspace changed mid-recording")
        }
    }

    @MainActor @Test func stagedPaidUploadCapturedWhileUnpairedRequiresDestinationConfirmation() async throws {
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        defer { try? FileManager.default.removeItem(at: dir) }

        let capture = MockMeetingCapture()
        let uploader = StubMeetingUploader()
        uploader.workspaceBaseURL = nil
        uploader.quoteResult = 0.025
        let controller = MeetingRecorderController(
            capture: capture,
            uploader: uploader,
            recordingsDirectory: dir
        )
        controller.engine = .deAPI

        await controller.startRecording()
        await controller.stopRecording()

        #expect(controller.state == .processing(.awaitingUploadConfirmation(estimatedUSD: 0.025)))
        #expect(controller.pendingUploads.first?.workspaceBaseURL == nil)

        // User pairs a workspace before tapping Confirm.
        uploader.workspaceBaseURL = "https://newly-paired.ts.net"
        uploader.uploadResult = .success(makeSampleReceipt())
        await controller.confirmStagedUpload()

        #expect(uploader.uploadCalls.isEmpty, "Unbound staged paid upload must not upload without explicit bind confirmation")
        #expect(controller.pendingUploads.count == 1)
        if case .failed(let msg) = controller.state {
            #expect(msg.contains("unpaired"))
        } else {
            Issue.record("Expected confirmation-required failure for unbound staged upload")
        }
    }

    @MainActor @Test func manualResumeFailureKeepsSessionPausedAndAllowsStop() async throws {
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        defer { try? FileManager.default.removeItem(at: dir) }

        let capture = MockMeetingCapture()
        capture.shouldFailResume = true
        let uploader = StubMeetingUploader()
        uploader.uploadResult = .success(makeSampleReceipt())
        let controller = MeetingRecorderController(
            capture: capture,
            uploader: uploader,
            recordingsDirectory: dir
        )

        await controller.startRecording()
        controller.pauseRecording()
        #expect(controller.isPaused)

        controller.resumeRecording()
        #expect(controller.isRecording)
        #expect(controller.isPaused, "Failed resume must keep session paused so Stop/Cancel remain available")
        #expect(controller.resumeErrorMessage != nil)

        // Stopping from the preserved paused state must still finalize and upload the recording.
        await controller.stopRecording()
        #expect(controller.resumeErrorMessage == nil)
        #expect(uploader.uploadCalls.count == 1)
        if case .completed = controller.state {} else {
            Issue.record("Expected completed state after stopping preserved paused recording")
        }
    }

    @MainActor @Test func unexpectedStopEntersPreparingBeforeAwaitingStopCapture() async throws {
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        defer { try? FileManager.default.removeItem(at: dir) }

        let capture = MockMeetingCapture()
        let uploader = StubMeetingUploader()
        let controller = MeetingRecorderController(
            capture: capture,
            uploader: uploader,
            recordingsDirectory: dir
        )

        var observedPreparingDuringStop = false
        capture.stopHandler = { [weak controller] in
            observedPreparingDuringStop = controller?.state == .processing(.preparing)
        }

        await controller.startRecording()
        capture.unexpectedStopHandler?("Audio services were reset by iOS.")
        // Let the scheduled MainActor task run.
        for _ in 0..<20 where controller.pendingUploads.isEmpty {
            try? await Task.sleep(for: .milliseconds(10))
        }

        #expect(observedPreparingDuringStop)
        #expect(controller.pendingUploads.count == 1)
    }

    @MainActor @Test func deletePendingUploadIsBlockedWhileUploadIsInFlight() async throws {
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        defer { try? FileManager.default.removeItem(at: dir) }

        let sessionDir = dir.appendingPathComponent("inflight", isDirectory: true)
        try FileManager.default.createDirectory(at: sessionDir, withIntermediateDirectories: true)
        let audioURL = sessionDir.appendingPathComponent("audio.m4a")
        try Data("fake-audio".utf8).write(to: audioURL)

        let capture = MockMeetingCapture()
        let uploader = StubMeetingUploader()
        let controller = MeetingRecorderController(
            capture: capture,
            uploader: uploader,
            recordingsDirectory: dir
        )

        let meta = MeetingUploadMetadata(
            title: "In-flight Item",
            mode: .offline,
            visibility: .work,
            engine: .local,
            sourceApp: "SwarmHub-iOS",
            durationSeconds: 30,
            startedAt: "2026-12-08T11:00:00Z",
            language: nil,
            diarize: false,
            participants: [],
            micOnlyFallback: false,
            clientTranscript: nil
        )
        let pending = MeetingPendingUpload(
            metadata: meta,
            chunkPaths: [audioURL.path],
            sessionDirectoryPath: sessionDir.path,
            workspaceBaseURL: uploader.workspaceBaseURL
        )
        try controller.pendingStore.enqueue(pending)
        controller.reloadPendingFromDisk()

        var observedUploadingIDDuringCall = false
        var countAfterAttemptedDeleteDuringUpload = 0
        uploader.uploadHandler = { [weak controller] in
            await MainActor.run {
                if let controller {
                    observedUploadingIDDuringCall = controller.uploadingPendingIDs.contains(pending.id)
                    controller.deletePendingUpload(pending)
                    countAfterAttemptedDeleteDuringUpload = controller.pendingUploads.count
                }
            }
            return makeSampleReceipt()
        }

        await controller.retryPendingUpload(pending)
        #expect(observedUploadingIDDuringCall)
        #expect(countAfterAttemptedDeleteDuringUpload == 1, "In-flight upload must not be deleted")
        #expect(controller.uploadingPendingIDs.isEmpty)
        #expect(controller.pendingUploads.isEmpty)
    }

    @MainActor @Test func importSnapshotsWorkspaceAtStartAndLeavesParticipantsEmpty() async throws {
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: dir) }

        let sourceURL = dir.appendingPathComponent("team_sync.m4a")
        try createSyntheticM4A(at: sourceURL, durationSeconds: 1.0)

        let capture = MockMeetingCapture()
        let uploader = StubMeetingUploader()
        uploader.workspaceBaseURL = "https://workspace-a.ts.net"
        let controller = MeetingRecorderController(
            capture: capture,
            uploader: uploader,
            recordingsDirectory: dir.appendingPathComponent("recordings", isDirectory: true)
        )

        let switchWorkspaceTask = Task { @MainActor in
            uploader.workspaceBaseURL = "https://workspace-b.ts.net"
        }
        await controller.importAudioFile(from: sourceURL)
        await switchWorkspaceTask.value

        #expect(controller.pendingUploads.count == 1)
        let saved = try #require(controller.pendingUploads.first)
        #expect(saved.workspaceBaseURL == "https://workspace-a.ts.net")
        #expect(saved.metadata.participants.isEmpty)
        #expect(uploader.uploadCalls.isEmpty)
    }
}
