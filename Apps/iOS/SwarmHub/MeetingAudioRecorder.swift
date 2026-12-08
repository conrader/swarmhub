@preconcurrency import AVFoundation
import Foundation

enum MeetingAudioError: LocalizedError, Equatable {
    case permissionDenied
    case recorderStartFailed
    case notRecording
    case emptyAudio
    case unreadableAudio(String)
    case encodingFailed(String)

    var errorDescription: String? {
        switch self {
        case .permissionDenied:
            "Microphone access is turned off. Enable Microphone permission for SwarmHub in Settings."
        case .recorderStartFailed:
            "Could not start audio recording on this device."
        case .notRecording:
            "No active recording session."
        case .emptyAudio:
            "The recording contains no audio."
        case .unreadableAudio(let name):
            "Could not read audio file \(name)."
        case .encodingFailed(let reason):
            "Could not prepare M4A upload chunks: \(reason)"
        }
    }
}

enum MeetingAudioLevel {
    /// Maps `AVAudioRecorder` average power in decibels (`-160...0`) onto `[0, 1]`.
    static func normalized(decibels: Float) -> Float {
        guard decibels.isFinite else { return 0 }
        let floorDb: Float = -50.0
        if decibels <= floorDb { return 0 }
        if decibels >= 0 { return 1 }
        return min(max((decibels - floorDb) / abs(floorDb), 0), 1)
    }
}

struct AudioChunkRange: Equatable, Sendable {
    let index: Int
    let startSeconds: TimeInterval
    let durationSeconds: TimeInterval
    var endSeconds: TimeInterval { startSeconds + durationSeconds }
}

/// Deterministic chunk planner keeping every M4A chunk under deAPI's 20 MB limit and <= 45 min.
enum MeetingChunkPlanner {
    static func planChunks(
        totalDurationSeconds: TimeInterval,
        bitRateBps: Int = MeetingAudioChunker.targetBitRate,
        maxDurationSeconds: TimeInterval = MeetingAudioChunker.maxChunkDurationSeconds,
        maxBytes: Int = MeetingAudioChunker.targetChunkBytes
    ) -> [AudioChunkRange] {
        guard totalDurationSeconds.isFinite, totalDurationSeconds > 0 else { return [] }
        let safeBitRate = max(16_000, bitRateBps)
        let bytesPerSecond = Double(safeBitRate) / 8.0
        let maxDurationByBytes = (Double(maxBytes) * 0.90) / bytesPerSecond
        let chunkSpan = max(0.25, min(maxDurationSeconds, maxDurationByBytes))

        var ranges: [AudioChunkRange] = []
        var cursor: TimeInterval = 0
        var idx = 0
        while cursor < totalDurationSeconds - 0.0001 {
            let remaining = totalDurationSeconds - cursor
            let len = min(chunkSpan, remaining)
            ranges.append(AudioChunkRange(index: idx, startSeconds: cursor, durationSeconds: len))
            cursor += len
            idx += 1
        }
        return ranges
    }
}

/// Compresses/splits `.m4a` recordings or imported audio files so every chunk stays safely under 19 MB (< 20 MB deAPI limit).
enum MeetingAudioChunker {
    static let targetSampleRate: Double = 44_100
    static let targetBitRate: Int = 64_000 // 64 kbps mono AAC-LC
    static let maxChunkDurationSeconds: TimeInterval = 45 * 60
    static let maxChunkBytes: Int = 19_000_000
    static let targetChunkBytes: Int = 18_500_000

    static func effectiveBitRate(requested: Int, sampleRate: Double, channels: Int) -> Int {
        let clampedChannels = max(1, channels)
        if clampedChannels >= 2 && sampleRate >= 44_100 {
            return max(requested, 64_000)
        }
        return max(requested, 48_000)
    }

    static func prepareUploadChunks(
        from sourceURL: URL,
        into sessionDirectory: URL,
        maxChunkBytes: Int = MeetingAudioChunker.targetChunkBytes,
        maxChunkDuration: TimeInterval = MeetingAudioChunker.maxChunkDurationSeconds,
        moveSourceIfSingleChunk: Bool = false
    ) throws -> (chunkURLs: [URL], durationSeconds: TimeInterval) {
        let fm = FileManager.default
        try fm.createDirectory(at: sessionDirectory, withIntermediateDirectories: true)

        let input: AVAudioFile
        do {
            input = try AVAudioFile(forReading: sourceURL)
        } catch {
            throw MeetingAudioError.unreadableAudio(sourceURL.lastPathComponent)
        }

        let sampleRate = input.fileFormat.sampleRate
        let totalFrames = input.length
        guard sampleRate > 0, totalFrames > 0 else {
            throw MeetingAudioError.emptyAudio
        }
        let totalDuration = Double(totalFrames) / sampleRate
        let fileBytes = (try? fm.attributesOfItem(atPath: sourceURL.path)[.size] as? NSNumber)?.intValue ?? 0

        if fileBytes > 0,
           fileBytes <= maxChunkBytes,
           totalDuration <= maxChunkDuration,
           sourceURL.pathExtension.lowercased() == "m4a"
        {
            let destURL = sessionDirectory.appendingPathComponent("audio.m4a")
            if sourceURL.standardizedFileURL != destURL.standardizedFileURL {
                try? fm.removeItem(at: destURL)
                if moveSourceIfSingleChunk {
                    try fm.moveItem(at: sourceURL, to: destURL)
                } else {
                    try fm.copyItem(at: sourceURL, to: destURL)
                }
            }
            return ([destURL], totalDuration)
        }

        let channels = max(1, min(Int(input.processingFormat.channelCount), 2))
        let effectiveRate = effectiveBitRate(
            requested: targetBitRate,
            sampleRate: sampleRate,
            channels: channels
        )

        let maxSizeReplans = 3
        var didReplanForEncoderBitRate = false
        var sizeReplanCount = 0
        var planningBitRate = effectiveRate
        var encodeBitRate = effectiveRate
        let chunkReadFrames: AVAudioFrameCount = 16_384
        guard let readBuf = AVAudioPCMBuffer(pcmFormat: input.processingFormat, frameCapacity: chunkReadFrames) else {
            throw MeetingAudioError.encodingFailed("Could not allocate PCM buffer.")
        }

        while true {
            let plan = MeetingChunkPlanner.planChunks(
                totalDurationSeconds: max(totalDuration, 0.05),
                bitRateBps: planningBitRate,
                maxDurationSeconds: maxChunkDuration,
                maxBytes: maxChunkBytes
            )
            let effectivePlan = plan.isEmpty
                ? [AudioChunkRange(index: 0, startSeconds: 0, durationSeconds: max(totalDuration, 0.05))]
                : plan

            var outputURLs: [URL] = []
            var nextPlanningBitRate: Int?
            var nextEncodeBitRate: Int?
            var replannedForEncoderBitRate = false

            for range in effectivePlan {
                let startFrame = AVAudioFramePosition((range.startSeconds * sampleRate).rounded(.down))
                let targetFrames = AVAudioFramePosition((range.durationSeconds * sampleRate).rounded(.up))
                let endFrame = min(totalFrames, startFrame + targetFrames)
                guard endFrame > startFrame else { continue }

                let filename = effectivePlan.count == 1
                    ? "audio.m4a"
                    : String(format: "audio-part-%02d.m4a", range.index + 1)
                let outURL = sessionDirectory.appendingPathComponent(filename)

                let outcome = try writeAACChunk(
                    from: input,
                    startFrame: startFrame,
                    endFrame: endFrame,
                    to: outURL,
                    sampleRate: sampleRate,
                    channels: channels,
                    encodeBitRate: encodeBitRate,
                    planningBitRate: planningBitRate,
                    allowBitRateReplan: !didReplanForEncoderBitRate,
                    readBuffer: readBuf
                )

                switch outcome {
                case .needsReplan(let actualBitRate):
                    try? fm.removeItem(at: outURL)
                    nextPlanningBitRate = actualBitRate
                    nextEncodeBitRate = actualBitRate
                    replannedForEncoderBitRate = true
                case .written:
                    let actualBytes = (try? fm.attributesOfItem(atPath: outURL.path)[.size] as? NSNumber)?.intValue ?? 0
                    if actualBytes > maxChunkBytes && sizeReplanCount < maxSizeReplans {
                        let chunkDuration = Double(endFrame - startFrame) / sampleRate
                        let observedBitRate = Int((Double(actualBytes) * 8.0 / max(chunkDuration, 0.05)) * 1.2)
                        if observedBitRate > planningBitRate {
                            try? fm.removeItem(at: outURL)
                            nextPlanningBitRate = observedBitRate
                        }
                    }
                }

                if nextPlanningBitRate != nil {
                    for priorURL in outputURLs {
                        try? fm.removeItem(at: priorURL)
                    }
                    break
                }

                outputURLs.append(outURL)
            }

            if let replanBitRate = nextPlanningBitRate {
                planningBitRate = replanBitRate
                if let newEncodeBitRate = nextEncodeBitRate {
                    encodeBitRate = newEncodeBitRate
                }
                if replannedForEncoderBitRate {
                    didReplanForEncoderBitRate = true
                } else {
                    sizeReplanCount += 1
                }
                continue
            }

            if moveSourceIfSingleChunk && sourceURL.standardizedFileURL.deletingLastPathComponent() == sessionDirectory.standardizedFileURL {
                if !outputURLs.contains(where: { $0.standardizedFileURL == sourceURL.standardizedFileURL }) {
                    try? fm.removeItem(at: sourceURL)
                }
            }

            return (outputURLs, totalDuration)
        }
    }

    private enum ChunkWriteOutcome {
        case written
        case needsReplan(actualBitRate: Int)
    }

    private static func writeAACChunk(
        from input: AVAudioFile,
        startFrame: AVAudioFramePosition,
        endFrame: AVAudioFramePosition,
        to outURL: URL,
        sampleRate: Double,
        channels: Int,
        encodeBitRate: Int,
        planningBitRate: Int,
        allowBitRateReplan: Bool,
        readBuffer: AVAudioPCMBuffer
    ) throws -> ChunkWriteOutcome {
        let (outFile, actualBitRate) = try openAACFileForWriting(
            url: outURL,
            sampleRate: sampleRate,
            channels: channels,
            bitRateBps: encodeBitRate,
            commonFormat: input.processingFormat.commonFormat,
            interleaved: input.processingFormat.isInterleaved
        )

        if allowBitRateReplan, let actualBitRate, actualBitRate > planningBitRate {
            return .needsReplan(actualBitRate: actualBitRate)
        }

        let chunkReadFrames = readBuffer.frameCapacity
        input.framePosition = startFrame
        while input.framePosition < endFrame {
            let remaining = AVAudioFrameCount(min(AVAudioFramePosition(chunkReadFrames), endFrame - input.framePosition))
            try input.read(into: readBuffer, frameCount: remaining)
            if readBuffer.frameLength == 0 { break }
            try outFile.write(from: readBuffer)
        }
        return .written
    }

    private static func openAACFileForWriting(
        url: URL,
        sampleRate: Double,
        channels: Int,
        bitRateBps: Int,
        commonFormat: AVAudioCommonFormat,
        interleaved: Bool
    ) throws -> (file: AVAudioFile, actualBitRate: Int?) {
        let baseSettings: [String: Any] = [
            AVFormatIDKey: kAudioFormatMPEG4AAC,
            AVSampleRateKey: sampleRate,
            AVNumberOfChannelsKey: channels,
            AVEncoderAudioQualityKey: AVAudioQuality.medium.rawValue,
        ]

        var candidateSettings: [(settings: [String: Any], bitRate: Int?)] = []
        var primary = baseSettings
        primary[AVEncoderBitRateKey] = bitRateBps
        candidateSettings.append((primary, bitRateBps))

        let scaledBitRate = max(bitRateBps, 64_000 * max(1, channels))
        if scaledBitRate != bitRateBps {
            var fallback = baseSettings
            fallback[AVEncoderBitRateKey] = scaledBitRate
            candidateSettings.append((fallback, scaledBitRate))
        }

        candidateSettings.append((baseSettings, nil))

        var lastError: Error?
        for candidate in candidateSettings {
            try? FileManager.default.removeItem(at: url)
            do {
                let file = try AVAudioFile(
                    forWriting: url,
                    settings: candidate.settings,
                    commonFormat: commonFormat,
                    interleaved: interleaved
                )
                return (file, candidate.bitRate)
            } catch {
                lastError = error
            }
        }
        throw lastError ?? MeetingAudioError.encodingFailed("Could not open AAC file for writing.")
    }
}

struct MeetingInterruptionState: Equatable, Sendable {
    private(set) var isActivelyCapturing: Bool = false
    private(set) var isManuallyPaused: Bool = false
    private(set) var wasInterruptedWhileActive: Bool = false

    mutating func beginCapture() {
        isActivelyCapturing = true
        isManuallyPaused = false
        wasInterruptedWhileActive = false
    }

    mutating func endCapture() {
        isActivelyCapturing = false
        isManuallyPaused = false
        wasInterruptedWhileActive = false
    }

    mutating func beginManualPause() {
        isManuallyPaused = true
        wasInterruptedWhileActive = false
    }

    mutating func endManualPause() {
        isManuallyPaused = false
        wasInterruptedWhileActive = false
    }

    /// Returns `true` when an active, non-manually-paused capture was interrupted and should pause.
    mutating func handleInterruptionBegan() -> Bool {
        guard isActivelyCapturing, !isManuallyPaused else {
            wasInterruptedWhileActive = false
            return false
        }
        wasInterruptedWhileActive = true
        return true
    }

    /// Returns `true` only when the interruption had paused an active capture and `.shouldResume` is set.
    mutating func handleInterruptionEnded(shouldResume: Bool) -> Bool {
        let shouldAttemptResume = isActivelyCapturing && wasInterruptedWhileActive && !isManuallyPaused && shouldResume
        wasInterruptedWhileActive = false
        return shouldAttemptResume
    }
}

struct MeetingCaptureStopResult: Sendable {
    let sessionDirectory: URL
    let chunkURLs: [URL]
    let durationSeconds: TimeInterval
}

@MainActor
protocol MeetingAudioCaptureProviding: AnyObject {
    func startCapture(
        recordingsDirectory: URL,
        levelHandler: @escaping @MainActor (Float) -> Void,
        interruptionHandler: @escaping @MainActor (Bool) -> Void,
        unexpectedStopHandler: @escaping @MainActor (String) -> Void
    ) async throws
    func pauseCapture()
    func resumeCapture() throws
    func currentDurationSeconds() -> TimeInterval
    func stopCapture() async throws -> MeetingCaptureStopResult
    func cancelCapture()
}

/// iOS mono AAC (.m4a, 44.1 kHz, 64 kbps) voice/meeting recorder backed by `AVAudioSession (.playAndRecord)` + `AVAudioRecorder`.
@MainActor
final class IOSMeetingAudioCapture: MeetingAudioCaptureProviding {
    private final class RecorderDelegateProxy: NSObject, AVAudioRecorderDelegate, @unchecked Sendable {
        var onUnexpectedFinish: (@MainActor @Sendable (Bool) -> Void)?
        var onEncodeError: (@MainActor @Sendable (String?) -> Void)?

        func audioRecorderDidFinishRecording(_ recorder: AVAudioRecorder, successfully flag: Bool) {
            let callback = onUnexpectedFinish
            Task { @MainActor in
                callback?(flag)
            }
        }

        func audioRecorderEncodeErrorDidOccur(_ recorder: AVAudioRecorder, error: Error?) {
            let message = error?.localizedDescription
            let callback = onEncodeError
            Task { @MainActor in
                callback?(message)
            }
        }
    }

    private var recorder: AVAudioRecorder?
    private var sessionDirectory: URL?
    private var rawURL: URL?
    private var meterTask: Task<Void, Never>?
    private var interruptionObserver: NSObjectProtocol?
    private var mediaServicesLostObserver: NSObjectProtocol?
    private var mediaServicesResetObserver: NSObjectProtocol?
    private var levelHandler: (@MainActor (Float) -> Void)?
    private var interruptionHandler: (@MainActor (Bool) -> Void)?
    private var unexpectedStopHandler: (@MainActor (String) -> Void)?
    private var interruptionState = MeetingInterruptionState()
    private var isStoppingOrCancelling = false
    private let delegateProxy = RecorderDelegateProxy()

    deinit {
        if let observer = interruptionObserver {
            NotificationCenter.default.removeObserver(observer)
        }
        if let observer = mediaServicesLostObserver {
            NotificationCenter.default.removeObserver(observer)
        }
        if let observer = mediaServicesResetObserver {
            NotificationCenter.default.removeObserver(observer)
        }
        meterTask?.cancel()
    }

    func startCapture(
        recordingsDirectory: URL,
        levelHandler: @escaping @MainActor (Float) -> Void,
        interruptionHandler: @escaping @MainActor (Bool) -> Void,
        unexpectedStopHandler: @escaping @MainActor (String) -> Void
    ) async throws {
        let granted = await AVAudioApplication.requestRecordPermission()
        guard granted else { throw MeetingAudioError.permissionDenied }

        cleanupObserversAndTasks()
        interruptionState = MeetingInterruptionState()
        isStoppingOrCancelling = false

        let session = AVAudioSession.sharedInstance()
        try session.setCategory(.playAndRecord, mode: .default, options: [.defaultToSpeaker, .allowBluetoothHFP])
        try session.setActive(true)

        let dir = recordingsDirectory.appendingPathComponent(UUID().uuidString, isDirectory: true)
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        let fileURL = dir.appendingPathComponent("recording.m4a")

        let settings: [String: Any] = [
            AVFormatIDKey: Int(kAudioFormatMPEG4AAC),
            AVSampleRateKey: MeetingAudioChunker.targetSampleRate,
            AVNumberOfChannelsKey: 1,
            AVEncoderBitRateKey: MeetingAudioChunker.targetBitRate,
            AVEncoderAudioQualityKey: AVAudioQuality.high.rawValue,
        ]

        let newRecorder = try AVAudioRecorder(url: fileURL, settings: settings)
        newRecorder.isMeteringEnabled = true
        newRecorder.delegate = delegateProxy
        guard newRecorder.prepareToRecord(), newRecorder.record() else {
            newRecorder.delegate = nil
            try? FileManager.default.removeItem(at: dir)
            try? session.setActive(false, options: .notifyOthersOnDeactivation)
            throw MeetingAudioError.recorderStartFailed
        }

        self.recorder = newRecorder
        self.sessionDirectory = dir
        self.rawURL = fileURL
        self.levelHandler = levelHandler
        self.interruptionHandler = interruptionHandler
        self.unexpectedStopHandler = unexpectedStopHandler
        self.interruptionState.beginCapture()

        delegateProxy.onUnexpectedFinish = { [weak self] successfully in
            guard let self, !self.isStoppingOrCancelling else { return }
            let notice = successfully
                ? "Recording was stopped unexpectedly by iOS."
                : "Recording stopped due to an audio session error."
            self.unexpectedStopHandler?(notice)
        }
        delegateProxy.onEncodeError = { [weak self] message in
            guard let self, !self.isStoppingOrCancelling else { return }
            self.unexpectedStopHandler?(message ?? "Audio encoding error stopped recording.")
        }

        installInterruptionObserver()
        installMediaServicesObservers()
        startMetering()
    }

    func pauseCapture() {
        interruptionState.beginManualPause()
        pauseRecorderAndMetering()
    }

    private func pauseRecorderAndMetering() {
        if let recorder, recorder.isRecording {
            recorder.pause()
        }
        meterTask?.cancel()
        meterTask = nil
        levelHandler?(0)
    }

    func resumeCapture() throws {
        guard let recorder else { throw MeetingAudioError.notRecording }
        let session = AVAudioSession.sharedInstance()
        try session.setActive(true)
        guard recorder.record() else {
            throw MeetingAudioError.recorderStartFailed
        }
        interruptionState.endManualPause()
        startMetering()
    }

    func currentDurationSeconds() -> TimeInterval {
        recorder?.currentTime ?? 0
    }

    func stopCapture() async throws -> MeetingCaptureStopResult {
        guard let recorder, let dir = sessionDirectory, let fileURL = rawURL else {
            throw MeetingAudioError.notRecording
        }
        isStoppingOrCancelling = true
        interruptionState.endCapture()
        recorder.delegate = nil
        let recordedTime = recorder.currentTime
        cleanupObserversAndTasks()
        recorder.stop()
        self.recorder = nil
        self.sessionDirectory = nil
        self.rawURL = nil
        levelHandler?(0)
        try? AVAudioSession.sharedInstance().setActive(false, options: .notifyOthersOnDeactivation)

        let prepared = try await Task.detached(priority: .userInitiated) {
            try MeetingAudioChunker.prepareUploadChunks(
                from: fileURL,
                into: dir,
                moveSourceIfSingleChunk: true
            )
        }.value

        return MeetingCaptureStopResult(
            sessionDirectory: dir,
            chunkURLs: prepared.chunkURLs,
            durationSeconds: max(recordedTime, prepared.durationSeconds)
        )
    }

    func cancelCapture() {
        isStoppingOrCancelling = true
        interruptionState.endCapture()
        cleanupObserversAndTasks()
        if let recorder {
            recorder.delegate = nil
            recorder.stop()
            recorder.deleteRecording()
        }
        if let dir = sessionDirectory {
            try? FileManager.default.removeItem(at: dir)
        }
        recorder = nil
        sessionDirectory = nil
        rawURL = nil
        levelHandler?(0)
        try? AVAudioSession.sharedInstance().setActive(false, options: .notifyOthersOnDeactivation)
    }

    private func startMetering() {
        meterTask?.cancel()
        meterTask = Task { @MainActor [weak self] in
            while !Task.isCancelled {
                try? await Task.sleep(for: .milliseconds(100))
                guard let self, let recorder = self.recorder, recorder.isRecording else { continue }
                recorder.updateMeters()
                let db = recorder.averagePower(forChannel: 0)
                self.levelHandler?(MeetingAudioLevel.normalized(decibels: db))
            }
        }
    }

    private func installInterruptionObserver() {
        interruptionObserver = NotificationCenter.default.addObserver(
            forName: AVAudioSession.interruptionNotification,
            object: nil,
            queue: .main
        ) { [weak self] notification in
            let typeRaw = notification.userInfo?[AVAudioSessionInterruptionTypeKey] as? UInt
            let optionsRaw = notification.userInfo?[AVAudioSessionInterruptionOptionKey] as? UInt
            Task { @MainActor [weak self] in
                guard let self, let typeRaw,
                      let type = AVAudioSession.InterruptionType(rawValue: typeRaw) else { return }
                switch type {
                case .began:
                    if self.interruptionState.handleInterruptionBegan() {
                        self.pauseRecorderAndMetering()
                        self.interruptionHandler?(true)
                    }
                case .ended:
                    let options = optionsRaw.map { AVAudioSession.InterruptionOptions(rawValue: $0) } ?? []
                    guard self.interruptionState.handleInterruptionEnded(shouldResume: options.contains(.shouldResume)) else {
                        return
                    }
                    do {
                        try self.resumeCapture()
                        self.interruptionHandler?(false)
                    } catch {
                        // Do not emit resumed state change when resumeCapture() throws.
                    }
                @unknown default:
                    break
                }
            }
        }
    }

    private func installMediaServicesObservers() {
        mediaServicesLostObserver = NotificationCenter.default.addObserver(
            forName: AVAudioSession.mediaServicesWereLostNotification,
            object: nil,
            queue: .main
        ) { [weak self] _ in
            Task { @MainActor [weak self] in
                guard let self, !self.isStoppingOrCancelling, self.recorder != nil else { return }
                self.unexpectedStopHandler?("Audio services were interrupted by iOS.")
            }
        }
        mediaServicesResetObserver = NotificationCenter.default.addObserver(
            forName: AVAudioSession.mediaServicesWereResetNotification,
            object: nil,
            queue: .main
        ) { [weak self] _ in
            Task { @MainActor [weak self] in
                guard let self, !self.isStoppingOrCancelling, self.recorder != nil else { return }
                self.unexpectedStopHandler?("Audio services were reset by iOS.")
            }
        }
    }

    private func cleanupObserversAndTasks() {
        meterTask?.cancel()
        meterTask = nil
        delegateProxy.onUnexpectedFinish = nil
        delegateProxy.onEncodeError = nil
        if let observer = interruptionObserver {
            NotificationCenter.default.removeObserver(observer)
            interruptionObserver = nil
        }
        if let observer = mediaServicesLostObserver {
            NotificationCenter.default.removeObserver(observer)
            mediaServicesLostObserver = nil
        }
        if let observer = mediaServicesResetObserver {
            NotificationCenter.default.removeObserver(observer)
            mediaServicesResetObserver = nil
        }
    }
}
