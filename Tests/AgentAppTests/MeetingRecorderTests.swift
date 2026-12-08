import AppKit
import AVFoundation
import Foundation
import SwiftUI
import Testing
@testable import AgentApp

private final class MockMeetingCapture: MeetingAudioCaptureProviding, @unchecked Sendable {
    var startError: Error? = nil
    var simulateMicOnlyFallback: Bool = false
    var simulatedDuration: TimeInterval = 1800
    var emittedLevels: [MeetingAudioLevels] = [MeetingAudioLevels(mic: 0.72, system: 0.45)]
    private(set) var startedModes: [MeetingCaptureMode] = []
    private(set) var cancelCount = 0
    private var activeDir: URL?

    func startCapture(
        mode: MeetingCaptureMode,
        recordingsDirectory: URL,
        onLevels: @escaping @Sendable (MeetingAudioLevels) -> Void
    ) async throws -> MeetingCaptureStartResult {
        if let startError { throw startError }
        startedModes.append(mode)
        let dir = recordingsDirectory.appendingPathComponent(UUID().uuidString, isDirectory: true)
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        activeDir = dir
        for level in emittedLevels {
            onLevels(level)
        }
        return MeetingCaptureStartResult(
            micOnlyFallback: simulateMicOnlyFallback,
            fallbackNotice: simulateMicOnlyFallback ? LiveMeetingAudioCapture.systemAudioFallbackNotice : nil
        )
    }

    func stopCapture() async throws -> MeetingCaptureStopResult {
        guard let dir = activeDir else { throw MeetingCaptureError.notRecording }
        let raw = dir.appendingPathComponent("capture.caf")
        let chunk = dir.appendingPathComponent("audio.m4a")
        let left = dir.appendingPathComponent("channel-left.wav")
        let right = dir.appendingPathComponent("channel-right.wav")
        try Data("fake-raw".utf8).write(to: raw)
        try Data("fake-m4a-bytes".utf8).write(to: chunk)
        try Data("fake-left".utf8).write(to: left)
        if !simulateMicOnlyFallback {
            try Data("fake-right".utf8).write(to: right)
        }
        activeDir = nil
        return MeetingCaptureStopResult(
            sessionDirectory: dir,
            rawAudioURL: raw,
            chunkURLs: [chunk],
            leftChannelURL: left,
            rightChannelURL: simulateMicOnlyFallback ? nil : right,
            durationSeconds: simulatedDuration
        )
    }

    func cancelCapture() async {
        cancelCount += 1
        if let dir = activeDir {
            try? FileManager.default.removeItem(at: dir)
            activeDir = nil
        }
    }
}

private struct MockLocalTranscriber: MeetingTranscribing {
    let transcript: MeetingClientTranscript?
    func transcribeLocal(
        leftChannelURL: URL?,
        rightChannelURL: URL?,
        mode: MeetingCaptureMode,
        locale: Locale
    ) async -> MeetingClientTranscript? {
        transcript
    }
}

private final class MockMeetingUploader: MeetingUploading, @unchecked Sendable {
    var shouldFail = false
    var uploadError: Error? = nil
    var quotedUSD: Double = 0.044
    private(set) var uploadedMetadata: [MeetingUploadMetadata] = []
    private(set) var uploadedChunkCounts: [Int] = []

    func quoteMeeting(
        durationSeconds: TimeInterval,
        engine: MeetingTranscriptionEngine,
        diarize: Bool
    ) async -> Double {
        engine == .deAPI ? quotedUSD : 0.0
    }

    func uploadMeeting(
        metadata: MeetingUploadMetadata,
        chunkURLs: [URL]
    ) async throws -> MeetingUploadReceipt {
        if let uploadError {
            throw uploadError
        }
        if shouldFail {
            throw URLError(.notConnectedToInternet)
        }
        uploadedMetadata.append(metadata)
        uploadedChunkCounts.append(chunkURLs.count)
        let wikiDir = metadata.visibility == .personal ? "wiki/personal/meetings" : "wiki/meetings"
        return MeetingUploadReceipt(
            meetingId: "2026-12-08-1030-test",
            title: metadata.title,
            mode: metadata.mode,
            visibility: metadata.visibility,
            rawDir: "raw/meetings/2026/12/2026-12-08-1030-test",
            wikiPath: "\(wikiDir)/2026-12-08-test.md",
            project: metadata.visibility.targetProject,
            projectNoteId: 7,
            engine: metadata.clientTranscript?.engine ?? metadata.engine.rawValue,
            costUsd: metadata.engine == .deAPI ? quotedUSD : 0.0,
            durationMin: UInt64((metadata.durationSeconds / 60.0).rounded()),
            audioSha256: String(repeating: "a", count: 64),
            corpusIndexed: true,
            jarvisNotified: true,
            summary: "Test summary",
            actionItems: ["Konrad: review PR"],
            warnings: []
        )
    }
}

@Suite(.serialized) struct MeetingRecorderTests {
    private static func tempDir() throws -> URL {
        let dir = FileManager.default.temporaryDirectory
            .appendingPathComponent("meeting-recorder-tests-\(UUID().uuidString)", isDirectory: true)
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        return dir
    }

    @Test func twoChannelStereoInterleavingAndMetersPreserveSpeakerSplit() {
        let mic: [Float] = [0.5, -0.5, 0.5, -0.5]
        let sys: [Float] = [0.25, -0.25, 0.25, -0.25]
        let mixed = MeetingAudioMixer.interleaveStereo(left: mic, right: sys)

        #expect(mixed.interleavedStereo == [0.5, 0.25, -0.5, -0.25, 0.5, 0.25, -0.5, -0.25])
        #expect(mixed.leftLevel > mixed.rightLevel)
        #expect(mixed.rightLevel > 0.5)

        let micOnly = MeetingAudioMixer.interleaveStereo(left: mic, right: nil)
        #expect(micOnly.interleavedStereo == [0.5, 0, -0.5, 0, 0.5, 0, -0.5, 0])
        #expect(micOnly.leftLevel > 0.5)
        #expect(micOnly.rightLevel == 0)

        // Ring buffer writes, reads, and zero-pads tail on underrun.
        let ring = AudioFloatRingBuffer(capacity: 1024)
        ring.write([0.1, 0.2, 0.3])
        #expect(ring.count == 3)
        let read = ring.read(count: 5)
        #expect(read == [0.1, 0.2, 0.3, 0, 0])
        #expect(ring.count == 0)
    }

    @Test func chunkPlannerEnforces45MinuteAnd20MBLimits() {
        // 30 min at 40 kbps fits in a single chunk well under 20 MB.
        let halfHour = MeetingChunkPlanner.planChunks(totalDurationSeconds: 30 * 60, bitRateBps: 40_000)
        #expect(halfHour.count == 1)
        #expect(halfHour[0].durationSeconds == 1800)
        #expect(MeetingChunkPlanner.estimatedBytes(durationSeconds: 1800, bitRateBps: 40_000) < MeetingAudioMixer.maxChunkBytes)

        // 100 min at 40 kbps splits into 45 + 45 + 10 min chunks.
        let longCall = MeetingChunkPlanner.planChunks(totalDurationSeconds: 100 * 60, bitRateBps: 40_000)
        #expect(longCall.count == 3)
        #expect(longCall.allSatisfy { $0.durationSeconds <= 45 * 60 + 0.001 })
        #expect(longCall.allSatisfy { MeetingChunkPlanner.estimatedBytes(durationSeconds: $0.durationSeconds, bitRateBps: 40_000) < MeetingAudioMixer.maxChunkBytes })

        // High bitrate hits the <20 MB byte ceiling before 45 min.
        let highBitrate = MeetingChunkPlanner.planChunks(totalDurationSeconds: 45 * 60, bitRateBps: 256_000)
        #expect(highBitrate.count >= 4)
        #expect(highBitrate.allSatisfy { MeetingChunkPlanner.estimatedBytes(durationSeconds: $0.durationSeconds, bitRateBps: 256_000) < MeetingAudioMixer.maxChunkBytes })
    }

    @Test func diskRecorderExportsStereoM4AChunksAndExtractsLRChannels() throws {
        let dir = try Self.tempDir()
        defer { try? FileManager.default.removeItem(at: dir) }

        let recorder = try MeetingDiskRecorder(baseDirectory: dir, sampleRate: 16_000, channelCount: 2)
        // Generate 2.5 seconds of 2-channel audio (L = 440Hz tone, R = 880Hz tone).
        let frames = 40_000
        let left = (0..<frames).map { i in Float(0.3 * sin(2.0 * .pi * 440.0 * Double(i) / 16_000.0)) }
        let right = (0..<frames).map { i in Float(0.2 * sin(2.0 * .pi * 880.0 * Double(i) / 16_000.0)) }
        let mixed = MeetingAudioMixer.interleaveStereo(left: left, right: right)
        recorder.appendStereoFrames(mixed.interleavedStereo)

        let finished = recorder.finishWriting()
        #expect(abs(finished.durationSeconds - 2.5) < 0.01)

        // Extract separate L/R channels for local 2-channel SpeechAnalyzer.
        let extracted = try MeetingDiskRecorder.extractMonoChannels(from: finished.rawURL, into: recorder.sessionDirectory)
        #expect(FileManager.default.fileExists(atPath: extracted.left.path))
        let rightURL = try #require(extracted.right)
        #expect(FileManager.default.fileExists(atPath: rightURL.path))

        // Export compressed M4A/AAC chunks (1.0s max chunk duration -> 3 chunks: 1.0s, 1.0s, 0.5s).
        let chunks = try MeetingDiskRecorder.exportM4AChunks(
            from: finished.rawURL,
            into: recorder.sessionDirectory,
            bitRateBps: 40_000,
            maxChunkDuration: 1.0
        )
        #expect(chunks.count == 3)
        for url in chunks {
            let size = try url.resourceValues(forKeys: [.fileSizeKey]).fileSize ?? 0
            #expect(size > 0 && size < MeetingAudioMixer.maxChunkBytes)
            #expect(url.pathExtension == "m4a")
        }
    }

    @Test func effectiveBitRateClampsStereo48kHzAndChunkPlannerAccountsFor64kbps() {
        #expect(MeetingAudioMixer.effectiveBitRate(requested: 40_000, sampleRate: 48_000, channels: 2) == 64_000)
        #expect(MeetingAudioMixer.effectiveBitRate(requested: 32_000, sampleRate: 44_100, channels: 2) == 64_000)
        #expect(MeetingAudioMixer.effectiveBitRate(requested: 96_000, sampleRate: 48_000, channels: 2) == 96_000)
        #expect(MeetingAudioMixer.effectiveBitRate(requested: 40_000, sampleRate: 48_000, channels: 1) == 40_000)

        // At 64 kbps stereo, a 60-minute call exceeds 20 MB in one file and splits into 2 chunks < 20 MB each.
        let oneHourStereo = MeetingChunkPlanner.planChunks(
            totalDurationSeconds: 60 * 60,
            bitRateBps: MeetingAudioMixer.effectiveBitRate(requested: MeetingAudioMixer.defaultBitRate, sampleRate: 48_000, channels: 2)
        )
        #expect(oneHourStereo.count == 2)
        #expect(oneHourStereo.allSatisfy { MeetingChunkPlanner.estimatedBytes(durationSeconds: $0.durationSeconds, bitRateBps: 64_000) < MeetingAudioMixer.maxChunkBytes })
    }

    @Test func diskRecorderExportsStereo48kHzM4AWithDefaultBitRate() throws {
        let dir = try Self.tempDir()
        defer { try? FileManager.default.removeItem(at: dir) }

        let sampleRate = 48_000.0
        let recorder = try MeetingDiskRecorder(baseDirectory: dir, sampleRate: sampleRate, channelCount: 2)
        let frames = Int(sampleRate * 2.0) // 2.0s stereo 48 kHz (exact Call mode format)
        let left = (0..<frames).map { i in Float(0.3 * sin(2.0 * .pi * 440.0 * Double(i) / sampleRate)) }
        let right = (0..<frames).map { i in Float(0.2 * sin(2.0 * .pi * 880.0 * Double(i) / sampleRate)) }
        let mixed = MeetingAudioMixer.interleaveStereo(left: left, right: right)
        recorder.appendStereoFrames(mixed.interleavedStereo)

        let finished = recorder.finishWriting()
        #expect(abs(finished.durationSeconds - 2.0) < 0.01)

        let chunks = try MeetingDiskRecorder.exportM4AChunks(
            from: finished.rawURL,
            into: recorder.sessionDirectory
        )
        #expect(chunks.count == 1)
        let url = try #require(chunks.first)
        let size = try url.resourceValues(forKeys: [.fileSizeKey]).fileSize ?? 0
        #expect(size > 1_024)
        #expect(url.pathExtension == "m4a")

        let exported = try AVAudioFile(forReading: url)
        #expect(exported.fileFormat.channelCount == 2)
        #expect(exported.length > 0)
    }

    @Test func diskRecorderExportsMono48kHzM4AWithDefaultBitRate() throws {
        let dir = try Self.tempDir()
        defer { try? FileManager.default.removeItem(at: dir) }

        let sampleRate = 48_000.0
        let recorder = try MeetingDiskRecorder(baseDirectory: dir, sampleRate: sampleRate, channelCount: 1)
        let frames = Int(sampleRate * 2.0) // 2.0s mono 48 kHz (Voice note / mic-only fallback format)
        let mono = (0..<frames).map { i in Float(0.3 * sin(2.0 * .pi * 440.0 * Double(i) / sampleRate)) }
        recorder.appendStereoFrames(mono)

        let finished = recorder.finishWriting()
        #expect(abs(finished.durationSeconds - 2.0) < 0.01)

        let chunks = try MeetingDiskRecorder.exportM4AChunks(
            from: finished.rawURL,
            into: recorder.sessionDirectory
        )
        #expect(chunks.count == 1)
        let url = try #require(chunks.first)
        let size = try url.resourceValues(forKeys: [.fileSizeKey]).fileSize ?? 0
        #expect(size > 1_024)
        #expect(url.pathExtension == "m4a")

        let exported = try AVAudioFile(forReading: url)
        #expect(exported.fileFormat.channelCount == 1)
        #expect(exported.length > 0)
    }

    @Test func diskRecorderReplansM4AChunksToRespectMaxChunkBytes() throws {
        let dir = try Self.tempDir()
        defer { try? FileManager.default.removeItem(at: dir) }

        let sampleRate = 48_000.0
        let recorder = try MeetingDiskRecorder(baseDirectory: dir, sampleRate: sampleRate, channelCount: 2)
        let frames = Int(sampleRate * 20.0) // 20.0s stereo 48 kHz
        let left = (0..<frames).map { i in Float(0.3 * sin(2.0 * .pi * 440.0 * Double(i) / sampleRate)) }
        let right = (0..<frames).map { i in Float(0.2 * sin(2.0 * .pi * 880.0 * Double(i) / sampleRate)) }
        let mixed = MeetingAudioMixer.interleaveStereo(left: left, right: right)
        recorder.appendStereoFrames(mixed.interleavedStereo)

        let finished = recorder.finishWriting()
        #expect(abs(finished.durationSeconds - 20.0) < 0.01)

        let maxChunkBytes = 120_000
        let chunks = try MeetingDiskRecorder.exportM4AChunks(
            from: finished.rawURL,
            into: recorder.sessionDirectory,
            bitRateBps: 40_000,
            maxChunkBytes: maxChunkBytes
        )
        #expect(chunks.count >= 2)
        #expect(!FileManager.default.fileExists(atPath: recorder.sessionDirectory.appendingPathComponent("audio.m4a").path))
        for url in chunks {
            let size = try url.resourceValues(forKeys: [.fileSizeKey]).fileSize ?? 0
            #expect(size > 0 && size <= maxChunkBytes, "\(url.lastPathComponent) size=\(size) exceeded \(maxChunkBytes)")
            #expect(url.pathExtension == "m4a")
        }
    }

    @Test func priceEstimateMatchesSpecRatesForLocalAndDeAPI() {
        #expect(MeetingPriceEstimate.estimatedUSD(durationSeconds: 3600, engine: .local, diarize: true) == 0.0)
        #expect(MeetingPriceEstimate.formattedPrice(durationSeconds: 3600, engine: .local, diarize: true) == "$0.00")

        // 1 hour diarized: $0.078 + $0.005 = $0.083
        #expect(abs(MeetingPriceEstimate.estimatedUSD(durationSeconds: 3600, engine: .deAPI, diarize: true) - 0.083) < 0.0001)
        #expect(MeetingPriceEstimate.formattedPrice(durationSeconds: 3600, engine: .deAPI, diarize: true) == "~$0.083 USD")

        // 1 hour plain: $0.052 + $0.005 = $0.057
        #expect(abs(MeetingPriceEstimate.estimatedUSD(durationSeconds: 3600, engine: .deAPI, diarize: false) - 0.057) < 0.0001)

        // 30 minutes diarized: $0.039 + $0.005 = $0.044
        #expect(abs(MeetingPriceEstimate.estimatedUSD(durationSeconds: 1800, engine: .deAPI, diarize: true) - 0.044) < 0.0001)
    }

    @MainActor @Test func stateMachineHandlesMicOnlyFallbackLocalUploadAndVisibility() async throws {
        let dir = try Self.tempDir()
        defer { try? FileManager.default.removeItem(at: dir) }

        let capture = MockMeetingCapture()
        capture.simulateMicOnlyFallback = true
        capture.simulatedDuration = 125

        let localTranscript = MeetingClientTranscript(
            engine: "apple-2ch",
            segments: [
                MeetingTranscriptSegment(start: 0, end: 5, speaker: "Konrad", channel: "L", text: "Hello team"),
            ]
        )
        let uploader = MockMeetingUploader()
        let controller = MeetingRecorderController(
            capture: capture,
            transcriber: MockLocalTranscriber(transcript: localTranscript),
            uploader: uploader,
            recordingsDirectory: dir
        )

        controller.mode = .call
        controller.visibility = .personal
        controller.engine = .local
        controller.meetingTitle = "Doctor Call"

        await controller.startRecording()
        #expect(controller.isRecording)
        #expect(controller.fallbackNotice == LiveMeetingAudioCapture.systemAudioFallbackNotice)
        if case .recording(_, let fallback) = controller.state {
            #expect(fallback)
        } else {
            Issue.record("Expected .recording state")
        }

        await controller.stopRecording()
        if case .completed(let receipt) = controller.state {
            #expect(receipt.visibility == .personal)
            #expect(receipt.project == "second-brain-personal")
            #expect(receipt.wikiPath.hasPrefix("wiki/personal/meetings/"))
            #expect(receipt.costUsd == 0.0)
        } else {
            Issue.record("Expected .completed state, got \(controller.state)")
        }

        let sent = try #require(uploader.uploadedMetadata.first)
        #expect(sent.micOnlyFallback)
        #expect(sent.visibility == .personal)
        #expect(sent.clientTranscript == localTranscript)
        #expect(controller.pendingUploads.isEmpty)
    }

    @MainActor @Test func deAPIRequiresPreUploadPriceConfirmationAndSupportsSwitchingToLocal() async throws {
        let dir = try Self.tempDir()
        defer { try? FileManager.default.removeItem(at: dir) }

        let capture = MockMeetingCapture()
        capture.simulatedDuration = 1800
        let uploader = MockMeetingUploader()
        uploader.quotedUSD = 0.044

        let controller = MeetingRecorderController(
            capture: capture,
            transcriber: MockLocalTranscriber(transcript: nil),
            uploader: uploader,
            recordingsDirectory: dir
        )
        controller.engine = .deAPI
        controller.visibility = .work
        controller.meetingTitle = "Board Call"

        await controller.startRecording()
        await controller.stopRecording()

        // Must pause with price estimate BEFORE sending billable upload!
        #expect(uploader.uploadedMetadata.isEmpty)
        if case .processing(.awaitingUploadConfirmation(let usd)) = controller.state {
            #expect(abs(usd - 0.044) < 0.0001)
        } else {
            Issue.record("Expected awaitingUploadConfirmation, got \(controller.state)")
        }

        await controller.confirmStagedUpload()
        #expect(uploader.uploadedMetadata.count == 1)
        #expect(uploader.uploadedMetadata[0].engine == .deAPI)
        if case .completed(let receipt) = controller.state {
            #expect(receipt.project == "second-brain")
            #expect(abs(receipt.costUsd - 0.044) < 0.0001)
        } else {
            Issue.record("Expected completed receipt after confirmation")
        }

        // Second recording: user decides to switch to Local ($0) before upload.
        await controller.startRecording()
        await controller.stopRecording()
        #expect(controller.stagedPaidUpload != nil)
        await controller.switchStagedUploadToLocal()
        #expect(uploader.uploadedMetadata.count == 2)
        #expect(uploader.uploadedMetadata[1].engine == .local)
    }

    @MainActor @Test func offlineUploadFailurePersistsPendingQueueForRetryAndMicDeniedFailsCleanly() async throws {
        let dir = try Self.tempDir()
        defer { try? FileManager.default.removeItem(at: dir) }

        let capture = MockMeetingCapture()
        let uploader = MockMeetingUploader()
        uploader.shouldFail = true

        let controller = MeetingRecorderController(
            capture: capture,
            transcriber: MockLocalTranscriber(transcript: nil),
            uploader: uploader,
            recordingsDirectory: dir
        )

        await controller.startRecording()
        await controller.stopRecording()

        if case .failed(let msg) = controller.state {
            #expect(msg.contains("Saved locally"))
        } else {
            Issue.record("Expected failed state on offline upload")
        }
        #expect(controller.pendingUploads.count == 1)

        // Server comes back online -> retry succeeds and empties pending queue.
        uploader.shouldFail = false
        await controller.retryPendingUploads()
        #expect(controller.pendingUploads.isEmpty)
        if case .completed = controller.state {
            // ok
        } else {
            Issue.record("Expected completed after retry")
        }

        // Microphone permission denied fails cleanly without recording.
        capture.startError = MeetingCaptureError.microphonePermissionDenied
        await controller.startRecording()
        #expect(!controller.isRecording)
        if case .failed(let msg) = controller.state {
            #expect(msg.contains("Microphone"))
        } else {
            Issue.record("Expected mic permission failure")
        }
    }

    @Test func infoPlistDeclaresAudioOnlyTCCAndNoScreenCaptureKitIsImported() throws {
        let repoRoot = URL(fileURLWithPath: #filePath)
            .deletingLastPathComponent()
            .deletingLastPathComponent()
            .deletingLastPathComponent()

        let plistURL = repoRoot.appendingPathComponent("Resources/Info.plist")
        let plistData = try Data(contentsOf: plistURL)
        let plist = try #require(
            PropertyListSerialization.propertyList(from: plistData, format: nil) as? [String: Any]
        )
        let micDesc = try #require(plist["NSMicrophoneUsageDescription"] as? String)
        let sysDesc = try #require(plist["NSAudioCaptureUsageDescription"] as? String)
        #expect(!micDesc.isEmpty)
        #expect(!sysDesc.isEmpty)

        // Verify zero ScreenCaptureKit references in MeetingRecorder sources.
        let recorderDir = repoRoot.appendingPathComponent("Sources/AgentApp/MeetingRecorder")
        let files = try FileManager.default.contentsOfDirectory(at: recorderDir, includingPropertiesForKeys: nil)
            .filter { $0.pathExtension == "swift" }
        #expect(files.count >= 6)
        for file in files {
            let source = try String(contentsOf: file, encoding: .utf8)
            #expect(!source.contains("import ScreenCaptureKit"), "\(file.lastPathComponent) must NOT import ScreenCaptureKit")
        }
    }

    @Test func multipartUploadEncodingAndTimeFormatting() throws {
        #expect(MeetingTimeFormatter.format(0) == "00:00")
        #expect(MeetingTimeFormatter.format(65) == "01:05")
        #expect(MeetingTimeFormatter.format(3661) == "01:01:01")
        #expect(MeetingVisibility.work.targetProject == "second-brain")
        #expect(MeetingVisibility.personal.targetProject == "second-brain-personal")

        let dir = try Self.tempDir()
        defer { try? FileManager.default.removeItem(at: dir) }
        let chunk = dir.appendingPathComponent("audio.m4a")
        try Data("test-m4a-payload".utf8).write(to: chunk)

        let meta = MeetingUploadMetadata(
            title: "Sync",
            mode: .call,
            visibility: .work,
            engine: .local,
            sourceApp: "Google Meet",
            durationSeconds: 60,
            startedAt: "2026-12-08T10:30:00Z",
            language: nil,
            diarize: false,
            participants: ["Konrad"],
            micOnlyFallback: false,
            clientTranscript: nil
        )
        let body = try HerdrMeetingUploadClient.buildMultipartBody(metadata: meta, chunkURLs: [chunk], boundary: "TESTBOUNDARY")
        let text = String(decoding: body, as: UTF8.self)
        #expect(text.contains("name=\"meta\""))
        #expect(text.contains("\"visibility\":\"work\""))
        #expect(text.contains("name=\"audio\"; filename=\"audio.m4a\""))
        #expect(text.contains("test-m4a-payload"))
        #expect(text.contains("--TESTBOUNDARY--"))
    }

    @MainActor @Test func defaultTogglesAndPopoverUIControlsMatchSpec() throws {
        let dir = try Self.tempDir()
        defer { try? FileManager.default.removeItem(at: dir) }

        let controller = MeetingRecorderController(
            capture: MockMeetingCapture(),
            transcriber: MockLocalTranscriber(transcript: nil),
            uploader: MockMeetingUploader(),
            recordingsDirectory: dir
        )

        // Spec defaults: Call (Mic+System), Work (second-brain), Local ($0).
        #expect(controller.mode == .call)
        #expect(controller.visibility == .work)
        #expect(controller.engine == .local)
        #expect(controller.preUploadPriceText == "$0.00 (on-device)")

        // Toggle labels & pre-upload deAPI estimate before recording/upload.
        #expect(MeetingCaptureMode.call.label == "Call (Mic+System)")
        #expect(MeetingCaptureMode.offline.label == "Offline Mic")
        #expect(MeetingVisibility.work.detailLabel == "Work (second-brain)")
        #expect(MeetingVisibility.personal.detailLabel == "Personal (second-brain-personal)")
        #expect(MeetingTranscriptionEngine.local.label == "Local ($0)")
        #expect(MeetingTranscriptionEngine.deAPI.label == "deAPI WhisperLargeV3Ct2")

        controller.engine = .deAPI
        controller.diarize = true
        #expect(controller.preUploadPriceText.contains("$0.083 USD"))

        // Instantiate SwiftUI views & level meter row cleanly in memory.
        let popover = MeetingRecorderPopoverView(recorder: controller)
        let host = NSHostingView(rootView: popover)
        host.frame = NSRect(x: 0, y: 0, width: 340, height: 420)
        host.layoutSubtreeIfNeeded()
        #expect(host.fittingSize.width > 0)
        #expect(host.fittingSize.height > 0)
    }

    @MainActor @Test func deAPIRetryRequiresExplicitConfirmationAndConfirmedUploadCleansUpSessionDir() async throws {
        let dir = try Self.tempDir()
        defer { try? FileManager.default.removeItem(at: dir) }

        let capture = MockMeetingCapture()
        let uploader = MockMeetingUploader()
        uploader.shouldFail = true
        uploader.quotedUSD = 0.055

        let controller = MeetingRecorderController(
            capture: capture,
            transcriber: MockLocalTranscriber(transcript: nil),
            uploader: uploader,
            recordingsDirectory: dir
        )
        controller.engine = .deAPI
        controller.meetingTitle = "Paid Retry Test"

        await controller.startRecording()
        await controller.stopRecording()
        #expect(controller.stagedPaidUpload != nil)
        let sessionDirPath = try #require(controller.stagedPaidUpload?.sessionDirectoryPath)
        #expect(FileManager.default.fileExists(atPath: sessionDirPath))

        // Confirm once while offline -> fails and remains in pending queue.
        await controller.confirmStagedUpload()
        #expect(controller.pendingUploads.count == 1)
        #expect(uploader.uploadedMetadata.isEmpty)

        // Come back online -> retryPendingUploads() MUST NOT auto-upload deAPI!
        uploader.shouldFail = false
        await controller.retryPendingUploads()
        #expect(uploader.uploadedMetadata.isEmpty)
        #expect(controller.stagedPaidUpload != nil)
        if case .processing(.awaitingUploadConfirmation(let usd)) = controller.state {
            #expect(abs(usd - 0.055) < 0.0001)
        } else {
            Issue.record("Expected awaitingUploadConfirmation on deAPI retry, got \(controller.state)")
        }

        // Explicit user confirmation uploads and deletes local session directory.
        await controller.confirmStagedUpload()
        #expect(uploader.uploadedMetadata.count == 1)
        #expect(controller.pendingUploads.isEmpty)
        #expect(!FileManager.default.fileExists(atPath: sessionDirPath))
    }

    @MainActor @Test func server422SecretRejectionStopsRetryingAndRemovesFromPendingQueue() async throws {
        let dir = try Self.tempDir()
        defer { try? FileManager.default.removeItem(at: dir) }

        let capture = MockMeetingCapture()
        let uploader = MockMeetingUploader()
        uploader.uploadError = HerdrClient.Failure.http(
            422,
            "Refused: secret-shaped value (token) after 'sk-' in body line 1."
        )

        let controller = MeetingRecorderController(
            capture: capture,
            transcriber: MockLocalTranscriber(transcript: nil),
            uploader: uploader,
            recordingsDirectory: dir
        )
        controller.engine = .local
        controller.meetingTitle = "Secret Rejection Test"

        await controller.startRecording()
        await controller.stopRecording()

        #expect(controller.pendingUploads.isEmpty)
        if case .failed(let msg) = controller.state {
            #expect(msg.contains("rejected by server"))
            #expect(msg.contains("not queued for retry"))
        } else {
            Issue.record("Expected .failed state on 422 rejection, got \(controller.state)")
        }
    }
}
