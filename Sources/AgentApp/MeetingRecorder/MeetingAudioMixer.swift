@preconcurrency import AVFoundation
import Foundation

/// Lock-protected single-channel PCM float ring buffer bridging CoreAudio Process Tap IO callbacks
/// into the `AVAudioEngine` microphone tap thread without heap allocations on the audio thread.
final class AudioFloatRingBuffer: @unchecked Sendable {
    private let lock = NSLock()
    private var storage: [Float]
    private var readIndex = 0
    private var writeIndex = 0
    private var available = 0

    init(capacity: Int = 48_000 * 8) {
        self.storage = Array(repeating: 0, count: max(1024, capacity))
    }

    var count: Int {
        lock.lock()
        defer { lock.unlock() }
        return available
    }

    func write(_ samples: UnsafeBufferPointer<Float>) {
        guard !samples.isEmpty else { return }
        lock.lock()
        defer { lock.unlock() }
        let cap = storage.count
        for sample in samples {
            storage[writeIndex] = sample
            writeIndex = (writeIndex + 1) % cap
            if available == cap {
                readIndex = (readIndex + 1) % cap
            } else {
                available += 1
            }
        }
    }

    func write(_ array: [Float]) {
        array.withUnsafeBufferPointer { write($0) }
    }

    /// Reads up to `frameCount` samples, zero-padding the tail if system audio is silent/underrun.
    func read(count frameCount: Int) -> [Float] {
        guard frameCount > 0 else { return [] }
        lock.lock()
        defer { lock.unlock() }
        var out = Array(repeating: Float(0), count: frameCount)
        let cap = storage.count
        let toRead = min(frameCount, available)
        for i in 0..<toRead {
            out[i] = storage[readIndex]
            readIndex = (readIndex + 1) % cap
        }
        available -= toRead
        return out
    }

    func reset() {
        lock.lock()
        defer { lock.unlock() }
        readIndex = 0
        writeIndex = 0
        available = 0
    }
}

/// Pure 2-channel mixing, level metering, and deAPI-safe chunk planning (<= 45 min, < 20 MB).
enum MeetingAudioMixer {
    static let sampleRate: Double = 48_000
    static let defaultBitRate: Int = 40_000 // 40 kbps AAC for mono; stereo >= 44.1 kHz clamps to 64 kbps
    static let minimumStereoBitRate: Int = 64_000
    static let minimumMonoBitRate: Int = 40_000
    static let maxChunkDurationSeconds: TimeInterval = 45 * 60 // 45 minutes
    static let maxChunkBytes: Int = 20_000_000 // deAPI 20 MB upload ceiling
    /// Safety margin below 20 MB when splitting AAC files by duration.
    static let targetMaxChunkBytes: Int = 18_500_000

    /// Returns a CoreAudio-valid AAC-LC bitrate for the given sample rate and channel count.
    /// macOS CoreAudio rejects < 64 kbps for 2-channel >= 44.1 kHz AAC-LC (error 560226676).
    static func effectiveBitRate(requested: Int, sampleRate: Double, channels: Int) -> Int {
        let clampedChannels = max(1, channels)
        if clampedChannels >= 2 && sampleRate >= 44_100 {
            return max(requested, minimumStereoBitRate)
        }
        return max(requested, minimumMonoBitRate)
    }

    struct MixResult: Equatable, Sendable {
        let interleavedStereo: [Float]
        let leftLevel: Float
        let rightLevel: Float
    }

    /// Interleaves Left (microphone / the user) and Right (system / Other) mono PCM buffers
    /// into 2-channel stereo while preserving strict L/R speaker separation and computing RMS meters.
    static func interleaveStereo(left: [Float], right: [Float]?) -> MixResult {
        let frames = max(left.count, right?.count ?? 0)
        guard frames > 0 else {
            return MixResult(interleavedStereo: [], leftLevel: 0, rightLevel: 0)
        }
        var stereo = Array(repeating: Float(0), count: frames * 2)
        var leftSumSq: Double = 0
        var rightSumSq: Double = 0
        for i in 0..<frames {
            let l = i < left.count ? clampSample(left[i]) : 0
            let r = (right != nil && i < right!.count) ? clampSample(right![i]) : 0
            stereo[i * 2] = l
            stereo[i * 2 + 1] = r
            leftSumSq += Double(l) * Double(l)
            rightSumSq += Double(r) * Double(r)
        }
        let leftRMS = Float(sqrt(leftSumSq / Double(frames)))
        let rightRMS = Float(sqrt(rightSumSq / Double(frames)))
        return MixResult(
            interleavedStereo: stereo,
            leftLevel: normalizedMeterLevel(rms: leftRMS),
            rightLevel: right == nil ? 0 : normalizedMeterLevel(rms: rightRMS)
        )
    }

    /// Maps linear RMS amplitude onto a visually responsive `[0, 1]` meter range (approx -50 dB..0 dB).
    static func normalizedMeterLevel(rms: Float) -> Float {
        guard rms.isFinite, rms > 0.000_1 else { return 0 }
        let db = 20.0 * log10(Double(rms))
        let normalized = (db + 50.0) / 50.0
        return Float(min(max(normalized, 0), 1))
    }

    private static func clampSample(_ v: Float) -> Float {
        guard v.isFinite else { return 0 }
        return min(max(v, -1.0), 1.0)
    }
}

struct AudioChunkRange: Equatable, Sendable {
    let index: Int
    let startSeconds: TimeInterval
    let durationSeconds: TimeInterval
    var endSeconds: TimeInterval { startSeconds + durationSeconds }
}

/// Deterministic chunk planner guaranteeing every output chunk is <= 45 min AND < 20 MB.
enum MeetingChunkPlanner {
    static func planChunks(
        totalDurationSeconds: TimeInterval,
        bitRateBps: Int = MeetingAudioMixer.defaultBitRate,
        maxDurationSeconds: TimeInterval = MeetingAudioMixer.maxChunkDurationSeconds,
        maxBytes: Int = MeetingAudioMixer.targetMaxChunkBytes
    ) -> [AudioChunkRange] {
        guard totalDurationSeconds.isFinite, totalDurationSeconds > 0 else { return [] }
        let safeBitRate = max(16_000, bitRateBps)
        let bytesPerSecond = Double(safeBitRate) / 8.0
        // Leave ~5% container overhead for M4A atoms.
        let maxDurationByBytes = (Double(maxBytes) * 0.95) / bytesPerSecond
        let chunkSpan = max(1.0, min(maxDurationSeconds, maxDurationByBytes))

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

    /// Estimates encoded M4A size in bytes for a given duration and bitrate.
    static func estimatedBytes(durationSeconds: TimeInterval, bitRateBps: Int = MeetingAudioMixer.defaultBitRate) -> Int {
        guard durationSeconds.isFinite, durationSeconds > 0 else { return 0 }
        let bytesPerSecond = Double(max(16_000, bitRateBps)) / 8.0
        return Int((durationSeconds * bytesPerSecond * 1.05).rounded(.up))
    }
}

/// Offline-resilient local disk buffer during capture + M4A/AAC compression & chunking on Stop.
final class MeetingDiskRecorder: @unchecked Sendable {
    let sessionDirectory: URL
    let rawPCMURL: URL
    let sampleRate: Double
    let channelCount: Int
    private let queue = DispatchQueue(label: "com.konrad.swarmhub.meeting-disk-recorder")
    private var audioFile: AVAudioFile?
    private var framesWritten: AVAudioFramePosition = 0

    init(baseDirectory: URL, sessionID: UUID = UUID(), sampleRate: Double = MeetingAudioMixer.sampleRate, channelCount: Int = 2) throws {
        self.sampleRate = sampleRate
        self.channelCount = max(1, min(channelCount, 2))
        self.sessionDirectory = baseDirectory.appendingPathComponent(sessionID.uuidString, isDirectory: true)
        self.rawPCMURL = sessionDirectory.appendingPathComponent("capture.caf")
        try FileManager.default.createDirectory(at: sessionDirectory, withIntermediateDirectories: true)

        let settings: [String: Any] = [
            AVFormatIDKey: kAudioFormatLinearPCM,
            AVSampleRateKey: sampleRate,
            AVNumberOfChannelsKey: self.channelCount,
            AVLinearPCMBitDepthKey: 32,
            AVLinearPCMIsFloatKey: true,
            AVLinearPCMIsBigEndianKey: false,
            AVLinearPCMIsNonInterleaved: false,
        ]
        self.audioFile = try AVAudioFile(forWriting: rawPCMURL, settings: settings, commonFormat: .pcmFormatFloat32, interleaved: true)
    }

    func appendStereoFrames(_ interleaved: [Float]) {
        guard !interleaved.isEmpty else { return }
        let frames = interleaved.count / channelCount
        guard frames > 0 else { return }
        queue.sync {
            guard let file = audioFile,
                  let format = AVAudioFormat(
                    commonFormat: .pcmFormatFloat32,
                    sampleRate: sampleRate,
                    channels: AVAudioChannelCount(channelCount),
                    interleaved: true
                  ),
                  let buffer = AVAudioPCMBuffer(pcmFormat: format, frameCapacity: AVAudioFrameCount(frames))
            else { return }
            buffer.frameLength = AVAudioFrameCount(frames)
            if let dst = buffer.audioBufferList.pointee.mBuffers.mData?.assumingMemoryBound(to: Float.self) {
                interleaved.withUnsafeBufferPointer { src in
                    guard let base = src.baseAddress else { return }
                    dst.update(from: base, count: frames * channelCount)
                }
            }
            try? file.write(from: buffer)
            framesWritten += AVAudioFramePosition(frames)
        }
    }

    func finishWriting() -> (rawURL: URL, durationSeconds: TimeInterval) {
        queue.sync {
            audioFile = nil
            let dur = Double(framesWritten) / sampleRate
            return (rawPCMURL, dur)
        }
    }

    /// Extracts Left (the user) and optional Right (`Other`) mono WAV files from the raw stereo capture
    /// so on-device Apple `SpeechAnalyzer` preserves free 2-channel 1:1 speaker separation.
    static func extractMonoChannels(from stereoURL: URL, into directory: URL) throws -> (left: URL, right: URL?) {
        let input = try AVAudioFile(forReading: stereoURL)
        let format = input.processingFormat
        let sampleRate = format.sampleRate
        let channels = Int(format.channelCount)
        let monoFormat = AVAudioFormat(commonFormat: .pcmFormatFloat32, sampleRate: sampleRate, channels: 1, interleaved: false)!

        let leftURL = directory.appendingPathComponent("channel-left.wav")
        let rightURL = channels >= 2 ? directory.appendingPathComponent("channel-right.wav") : nil
        let leftFile = try AVAudioFile(forWriting: leftURL, settings: monoFormat.settings, commonFormat: .pcmFormatFloat32, interleaved: false)
        let rightFile = try rightURL.map {
            try AVAudioFile(forWriting: $0, settings: monoFormat.settings, commonFormat: .pcmFormatFloat32, interleaved: false)
        }

        let chunkFrames: AVAudioFrameCount = 16_384
        let readBuf = AVAudioPCMBuffer(pcmFormat: format, frameCapacity: chunkFrames)!
        let leftBuf = AVAudioPCMBuffer(pcmFormat: monoFormat, frameCapacity: chunkFrames)!
        let rightBuf = AVAudioPCMBuffer(pcmFormat: monoFormat, frameCapacity: chunkFrames)!

        while input.framePosition < input.length {
            try input.read(into: readBuf, frameCount: chunkFrames)
            let count = Int(readBuf.frameLength)
            if count == 0 { break }
            leftBuf.frameLength = readBuf.frameLength
            rightBuf.frameLength = readBuf.frameLength
            if let chData = readBuf.floatChannelData {
                leftBuf.floatChannelData?[0].update(from: chData[0], count: count)
                try leftFile.write(from: leftBuf)
                if let rightFile, channels >= 2 {
                    rightBuf.floatChannelData?[0].update(from: chData[1], count: count)
                    try rightFile.write(from: rightBuf)
                }
            }
        }
        return (leftURL, rightURL)
    }

    private enum ChunkWriteOutcome {
        case written
        case needsReplan(actualBitRate: Int)
    }

    /// Compresses the captured PCM file into 1..N M4A/AAC chunks (each <= 45 min & < 20 MB).
    static func exportM4AChunks(
        from rawURL: URL,
        into directory: URL,
        bitRateBps: Int = MeetingAudioMixer.defaultBitRate,
        maxChunkDuration: TimeInterval = MeetingAudioMixer.maxChunkDurationSeconds,
        maxChunkBytes: Int = MeetingAudioMixer.targetMaxChunkBytes
    ) throws -> [URL] {
        let input = try AVAudioFile(forReading: rawURL)
        let sampleRate = input.fileFormat.sampleRate
        let channels = max(1, min(Int(input.fileFormat.channelCount), 2))
        let totalDuration = Double(input.length) / sampleRate
        let effectiveBitRate = MeetingAudioMixer.effectiveBitRate(
            requested: bitRateBps,
            sampleRate: sampleRate,
            channels: channels
        )

        let maxSizeReplans = 2
        var didReplanForEncoderBitRate = false
        var sizeReplanCount = 0
        var planningBitRate = effectiveBitRate
        var encodeBitRate = effectiveBitRate
        let chunkReadFrames: AVAudioFrameCount = 16_384
        let readBuf = AVAudioPCMBuffer(pcmFormat: input.processingFormat, frameCapacity: chunkReadFrames)!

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
                let endFrame = min(input.length, startFrame + targetFrames)
                guard endFrame > startFrame else { continue }

                let filename = effectivePlan.count == 1
                    ? "audio.m4a"
                    : String(format: "audio-part-%02d.m4a", range.index + 1)
                let outURL = directory.appendingPathComponent(filename)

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
                    try? FileManager.default.removeItem(at: outURL)
                    nextPlanningBitRate = actualBitRate
                    nextEncodeBitRate = actualBitRate
                    replannedForEncoderBitRate = true
                case .written:
                    let actualBytes = (try? FileManager.default.attributesOfItem(atPath: outURL.path)[.size] as? NSNumber)?.intValue ?? 0
                    if actualBytes > maxChunkBytes && sizeReplanCount < maxSizeReplans {
                        let chunkDuration = Double(endFrame - startFrame) / sampleRate
                        let observedBitRate = Int((Double(actualBytes) * 8.0 / max(chunkDuration, 0.1)) * 1.15)
                        if observedBitRate > planningBitRate {
                            try? FileManager.default.removeItem(at: outURL)
                            nextPlanningBitRate = observedBitRate
                        }
                    }
                }

                if nextPlanningBitRate != nil {
                    for priorURL in outputURLs {
                        try? FileManager.default.removeItem(at: priorURL)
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

            return outputURLs
        }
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

        // Last resort: omit AVEncoderBitRateKey so CoreAudio selects a valid bitrate.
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
        throw lastError!
    }

    struct PreparedAudioSession: Equatable, Sendable {
        let sessionDirectory: URL
        let chunkURLs: [URL]
        let leftChannelURL: URL?
        let rightChannelURL: URL?
        let durationSeconds: TimeInterval
        let channelCount: Int
    }

    /// Prepares an existing `.caf` or `.m4a` recording (orphan recovery or local file import)
    /// into `sessionDirectory` with M4A chunks (`<= 45 min` and `< 20 MB`) and mono channel WAVs
    /// for local on-device transcription. Never modifies or deletes `sourceURL`.
    static func prepareAudioSession(
        from sourceURL: URL,
        into sessionDirectory: URL,
        copyIfAlreadySingleM4AChunk: Bool = true,
        maxChunkDuration: TimeInterval = MeetingAudioMixer.maxChunkDurationSeconds,
        maxChunkBytes: Int = MeetingAudioMixer.targetMaxChunkBytes
    ) throws -> PreparedAudioSession {
        let fm = FileManager.default
        try fm.createDirectory(at: sessionDirectory, withIntermediateDirectories: true)

        let input = try AVAudioFile(forReading: sourceURL)
        let sampleRate = input.fileFormat.sampleRate
        let channels = max(1, min(Int(input.fileFormat.channelCount), 2))
        let durationSeconds = sampleRate > 0 ? Double(input.length) / sampleRate : 0
        guard input.length > 0, durationSeconds.isFinite, durationSeconds > 0 else {
            throw MeetingCaptureError.engineFailure("Audio file '\(sourceURL.lastPathComponent)' contains no playable audio.")
        }

        let fileSize = (try? sourceURL.resourceValues(forKeys: [.fileSizeKey]).fileSize) ?? 0
        let isSingleM4AChunk = sourceURL.pathExtension.lowercased() == "m4a"
            && copyIfAlreadySingleM4AChunk
            && durationSeconds <= maxChunkDuration
            && fileSize > 0
            && fileSize <= maxChunkBytes

        let sourceInSessionDir = sourceURL.deletingLastPathComponent().standardizedFileURL == sessionDirectory.standardizedFileURL
        let usesStaging = !isSingleM4AChunk && sourceInSessionDir
        let workDir = usesStaging
            ? sessionDirectory.appendingPathComponent(".staging-\(UUID().uuidString)", isDirectory: true)
            : sessionDirectory
        if usesStaging {
            try fm.createDirectory(at: workDir, withIntermediateDirectories: true)
        }

        do {
            let channelsResult = try? extractMonoChannels(from: sourceURL, into: workDir)

            let stagedChunkURLs: [URL]
            if isSingleM4AChunk {
                let destURL = sessionDirectory.appendingPathComponent("audio.m4a")
                if sourceURL.standardizedFileURL != destURL.standardizedFileURL {
                    try? fm.removeItem(at: destURL)
                    try fm.copyItem(at: sourceURL, to: destURL)
                }
                stagedChunkURLs = [destURL]
            } else {
                stagedChunkURLs = try exportM4AChunks(
                    from: sourceURL,
                    into: workDir,
                    bitRateBps: MeetingAudioMixer.defaultBitRate,
                    maxChunkDuration: maxChunkDuration,
                    maxChunkBytes: maxChunkBytes
                )
            }

            if usesStaging {
                defer { try? fm.removeItem(at: workDir) }
                var finalChunkURLs: [URL] = []
                for stagedURL in stagedChunkURLs {
                    let finalURL = sessionDirectory.appendingPathComponent(stagedURL.lastPathComponent)
                    if fm.fileExists(atPath: finalURL.path) {
                        try fm.removeItem(at: finalURL)
                    }
                    try fm.moveItem(at: stagedURL, to: finalURL)
                    finalChunkURLs.append(finalURL)
                }

                let finalLeft = try Self.moveChannelIfPresent(channelsResult?.left, into: sessionDirectory, fm: fm)
                let finalRight = try Self.moveChannelIfPresent(
                    channels >= 2 ? channelsResult?.right : nil,
                    into: sessionDirectory,
                    fm: fm
                )

                return PreparedAudioSession(
                    sessionDirectory: sessionDirectory,
                    chunkURLs: finalChunkURLs,
                    leftChannelURL: finalLeft,
                    rightChannelURL: finalRight,
                    durationSeconds: durationSeconds,
                    channelCount: channels
                )
            }

            return PreparedAudioSession(
                sessionDirectory: sessionDirectory,
                chunkURLs: stagedChunkURLs,
                leftChannelURL: channelsResult?.left,
                rightChannelURL: channels >= 2 ? channelsResult?.right : nil,
                durationSeconds: durationSeconds,
                channelCount: channels
            )
        } catch {
            if usesStaging {
                try? fm.removeItem(at: workDir)
            }
            throw error
        }
    }

    private static func moveChannelIfPresent(_ stagedURL: URL?, into destinationDirectory: URL, fm: FileManager) throws -> URL? {
        guard let stagedURL else { return nil }
        let finalURL = destinationDirectory.appendingPathComponent(stagedURL.lastPathComponent)
        if fm.fileExists(atPath: finalURL.path) {
            try fm.removeItem(at: finalURL)
        }
        try fm.moveItem(at: stagedURL, to: finalURL)
        return finalURL
    }
}
