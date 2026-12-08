@preconcurrency import AVFoundation
import Foundation

struct MeetingAudioLevels: Equatable, Sendable {
    let mic: Float
    let system: Float
}

struct MeetingCaptureStartResult: Sendable {
    let micOnlyFallback: Bool
    let fallbackNotice: String?
}

struct MeetingCaptureStopResult: Sendable {
    let sessionDirectory: URL
    let rawAudioURL: URL
    let chunkURLs: [URL]
    let leftChannelURL: URL?
    let rightChannelURL: URL?
    let durationSeconds: TimeInterval
}

enum MeetingCaptureError: LocalizedError, Equatable, Sendable {
    case microphonePermissionDenied
    case alreadyRecording
    case notRecording
    case engineFailure(String)

    var errorDescription: String? {
        switch self {
        case .microphonePermissionDenied:
            "Microphone access is denied. Enable Microphone permission for SwarmHub in System Settings → Privacy & Security."
        case .alreadyRecording:
            "A recording is already in progress."
        case .notRecording:
            "No active recording to stop."
        case .engineFailure(let msg):
            msg
        }
    }
}

/// Abstract audio capture backend so unit tests can exercise start/stop, permission denial,
/// mic-only fallback, and level metering deterministically without audio hardware.
protocol MeetingAudioCaptureProviding: AnyObject, Sendable {
    var activeSessionDirectory: URL? { get }

    func startCapture(
        mode: MeetingCaptureMode,
        recordingsDirectory: URL,
        onLevels: @escaping @Sendable (MeetingAudioLevels) -> Void
    ) async throws -> MeetingCaptureStartResult

    func stopCapture() async throws -> MeetingCaptureStopResult
    func cancelCapture() async
}

extension MeetingAudioCaptureProviding {
    var activeSessionDirectory: URL? { nil }
}

/// Live macOS 2-channel audio capture:
/// - Left channel: `AVAudioEngine` microphone (`Konrad`)
/// - Right channel (in `.call` mode): CoreAudio Process Tap (`Other`) — audio-only, no ScreenCaptureKit!
/// Falls back cleanly to mic-only with an explicit user notice when system audio permission is denied.
final class LiveMeetingAudioCapture: MeetingAudioCaptureProviding, @unchecked Sendable {
    static let systemAudioFallbackNotice =
        "System audio permission was denied or is unavailable — recording microphone only."

    private let lock = NSLock()
    private var engine: AVAudioEngine?
    private var processTap: CoreAudioProcessTap?
    private var diskRecorder: MeetingDiskRecorder?
    private var systemRingBuffer: AudioFloatRingBuffer?
    private var activeMode: MeetingCaptureMode = .call
    private var activeMicOnlyFallback = false

    var activeSessionDirectory: URL? {
        lock.withLock { diskRecorder?.sessionDirectory }
    }

    func startCapture(
        mode: MeetingCaptureMode,
        recordingsDirectory: URL,
        onLevels: @escaping @Sendable (MeetingAudioLevels) -> Void
    ) async throws -> MeetingCaptureStartResult {
        guard await ensureMicrophonePermission() else {
            throw MeetingCaptureError.microphonePermissionDenied
        }

        let audioEngine = AVAudioEngine()
        let inputNode = audioEngine.inputNode
        let hwFormat = inputNode.outputFormat(forBus: 0)
        let sampleRate = hwFormat.sampleRate > 0 ? hwFormat.sampleRate : MeetingAudioMixer.sampleRate

        var micOnlyFallback = false
        var fallbackNotice: String? = nil
        let ring = AudioFloatRingBuffer(capacity: Int(sampleRate * 8))
        var tap: CoreAudioProcessTap? = nil

        if mode == .call {
            let candidateTap = CoreAudioProcessTap(ringBuffer: ring)
            do {
                try candidateTap.start()
                tap = candidateTap
            } catch {
                // Clean graceful fallback to mic-only with explicit user notice.
                micOnlyFallback = true
                fallbackNotice = Self.systemAudioFallbackNotice
                candidateTap.stop()
            }
        }

        let channelCount = (mode == .call && !micOnlyFallback) ? 2 : 1
        let recorder = try MeetingDiskRecorder(
            baseDirectory: recordingsDirectory,
            sampleRate: sampleRate,
            channelCount: channelCount
        )

        let tapFormat = AVAudioFormat(
            commonFormat: .pcmFormatFloat32,
            sampleRate: sampleRate,
            channels: max(1, hwFormat.channelCount),
            interleaved: false
        ) ?? hwFormat

        let includeSystem = (mode == .call && !micOnlyFallback)
        inputNode.installTap(onBus: 0, bufferSize: 2048, format: tapFormat) { buffer, _ in
            let frameCount = Int(buffer.frameLength)
            guard frameCount > 0, let channelData = buffer.floatChannelData else { return }
            let chCount = Int(buffer.format.channelCount)
            var left = Array(repeating: Float(0), count: frameCount)
            if chCount == 1 {
                left.withUnsafeMutableBufferPointer { dst in
                    dst.baseAddress?.update(from: channelData[0], count: frameCount)
                }
            } else {
                let scale = 1.0 / Float(chCount)
                for i in 0..<frameCount {
                    var sum: Float = 0
                    for c in 0..<chCount { sum += channelData[c][i] }
                    left[i] = sum * scale
                }
            }

            if includeSystem {
                let right = ring.read(count: frameCount)
                let mixed = MeetingAudioMixer.interleaveStereo(left: left, right: right)
                recorder.appendStereoFrames(mixed.interleavedStereo)
                onLevels(MeetingAudioLevels(mic: mixed.leftLevel, system: mixed.rightLevel))
            } else {
                let mixed = MeetingAudioMixer.interleaveStereo(left: left, right: nil)
                recorder.appendStereoFrames(left)
                onLevels(MeetingAudioLevels(mic: mixed.leftLevel, system: 0))
            }
        }

        audioEngine.prepare()
        do {
            try audioEngine.start()
        } catch {
            inputNode.removeTap(onBus: 0)
            tap?.stop()
            _ = recorder.finishWriting()
            throw MeetingCaptureError.engineFailure("Could not start audio capture: \(error.localizedDescription)")
        }

        lock.withLock {
            self.engine = audioEngine
            self.processTap = tap
            self.diskRecorder = recorder
            self.systemRingBuffer = ring
            self.activeMode = mode
            self.activeMicOnlyFallback = micOnlyFallback
        }

        return MeetingCaptureStartResult(micOnlyFallback: micOnlyFallback, fallbackNotice: fallbackNotice)
    }

    func stopCapture() async throws -> MeetingCaptureStopResult {
        let (audioEngine, tap, recorder, mode, fallback) = lock.withLock {
            let state = (engine, processTap, diskRecorder, activeMode, activeMicOnlyFallback)
            engine = nil
            processTap = nil
            diskRecorder = nil
            systemRingBuffer = nil
            return state
        }

        guard let recorder else {
            throw MeetingCaptureError.notRecording
        }

        audioEngine?.inputNode.removeTap(onBus: 0)
        audioEngine?.stop()
        tap?.stop()

        let (rawURL, durationSeconds) = recorder.finishWriting()
        let dir = recorder.sessionDirectory

        return try await Task.detached(priority: .userInitiated) {
            let chunkURLs = try MeetingDiskRecorder.exportM4AChunks(from: rawURL, into: dir)
            let channels = try? MeetingDiskRecorder.extractMonoChannels(from: rawURL, into: dir)
            let rightURL = (mode == .call && !fallback) ? channels?.right : nil
            return MeetingCaptureStopResult(
                sessionDirectory: dir,
                rawAudioURL: rawURL,
                chunkURLs: chunkURLs,
                leftChannelURL: channels?.left,
                rightChannelURL: rightURL,
                durationSeconds: durationSeconds
            )
        }.value
    }

    func cancelCapture() async {
        let (audioEngine, tap, recorder) = lock.withLock {
            let state = (engine, processTap, diskRecorder)
            engine = nil
            processTap = nil
            diskRecorder = nil
            systemRingBuffer = nil
            return state
        }
        audioEngine?.inputNode.removeTap(onBus: 0)
        audioEngine?.stop()
        tap?.stop()
        if let recorder {
            _ = recorder.finishWriting()
            try? FileManager.default.removeItem(at: recorder.sessionDirectory)
        }
    }

    private func ensureMicrophonePermission() async -> Bool {
        switch AVCaptureDevice.authorizationStatus(for: .audio) {
        case .authorized:
            return true
        case .notDetermined:
            return await AVCaptureDevice.requestAccess(for: .audio)
        case .denied, .restricted:
            return false
        @unknown default:
            return false
        }
    }
}
