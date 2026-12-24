@preconcurrency import AVFoundation
import Foundation
import Observation

/// Response from `POST /api/voice/transcribe`.
struct VoiceTranscriptionResponse: Decodable, Equatable, Sendable {
    let text: String
    let language: String?
    let durationMs: Int
}

enum VoiceMessageError: LocalizedError, Equatable {
    case permissionDenied
    case recorderStartFailed
    case notRecording
    case emptyAudio
    case emptyTranscript
    case notConnected
    case fileTooLarge(maxBytes: Int64)
    case unreadableAudio
    case notConfigured
    case busy
    case transcriptionFailed
    case transcriptionTimeout
    case payloadTooLarge
    case invalidAudio
    case serverTooOld
    case submitRejected

    var errorDescription: String? {
        switch self {
        case .permissionDenied:
            return L10n.tr("Microphone access is turned off. Enable Microphone permission for SwarmHub in Settings.")
        case .recorderStartFailed:
            return L10n.tr("Could not start voice recording.")
        case .notRecording:
            return L10n.tr("No active voice recording.")
        case .emptyAudio:
            return L10n.tr("The voice recording is empty.")
        case .emptyTranscript:
            return L10n.tr("No speech detected. Try again or discard this recording.")
        case .notConnected:
            return L10n.tr("Connect to your SwarmHub server first.")
        case .fileTooLarge(let maxBytes):
            let maxMiB = max(1, maxBytes / (1024 * 1024))
            return L10n.tr("Voice recording exceeds the %lld MB limit.", maxMiB)
        case .unreadableAudio:
            return L10n.tr("Could not read the voice recording.")
        case .notConfigured:
            return L10n.tr("Voice transcription is not set up on this server.")
        case .busy:
            return L10n.tr("The server is busy transcribing another voice message. Try again in a moment.")
        case .transcriptionFailed:
            return L10n.tr("Could not transcribe this voice recording. Try again or discard it.")
        case .transcriptionTimeout:
            return L10n.tr("Voice transcription timed out. Try again or record a shorter message.")
        case .payloadTooLarge:
            return L10n.tr("Voice recording is too large for the server.")
        case .invalidAudio:
            return L10n.tr("The server could not read this audio recording.")
        case .serverTooOld:
            return L10n.tr("This server is too old for voice messages. Update SwarmHub on the server.")
        case .submitRejected:
            return L10n.tr("Could not queue this voice message. Try again or discard it.")
        }
    }
}

struct VoiceCaptureResult: Equatable, Sendable {
    let fileURL: URL
    let durationSeconds: TimeInterval
}

@MainActor
protocol VoiceAudioRecording: AnyObject {
    func startRecording(
        directory: URL,
        levelHandler: @escaping @MainActor (Float) -> Void,
        unexpectedStopHandler: @escaping @MainActor (VoiceCaptureResult?, String) -> Void
    ) async throws
    func currentDurationSeconds() -> TimeInterval
    func stopRecording() throws -> VoiceCaptureResult
    func cancelRecording()
}

/// Lightweight mono AAC (.m4a) recorder for chat voice messages.
@MainActor
final class IOSVoiceAudioRecorder: VoiceAudioRecording {
    private final class DelegateProxy: NSObject, AVAudioRecorderDelegate, @unchecked Sendable {
        var onUnexpectedFinish: (@MainActor @Sendable (Bool) -> Void)?
        var onEncodeError: (@MainActor @Sendable (String?) -> Void)?

        func audioRecorderDidFinishRecording(_ recorder: AVAudioRecorder, successfully flag: Bool) {
            let cb = onUnexpectedFinish
            Task { @MainActor in cb?(flag) }
        }

        func audioRecorderEncodeErrorDidOccur(_ recorder: AVAudioRecorder, error: Error?) {
            let msg = error?.localizedDescription
            let cb = onEncodeError
            Task { @MainActor in cb?(msg) }
        }
    }

    private var recorder: AVAudioRecorder?
    private var fileURL: URL?
    private var meterTask: Task<Void, Never>?
    private var interruptionObserver: NSObjectProtocol?
    private var unexpectedStopCallback: (@MainActor (VoiceCaptureResult?, String) -> Void)?
    private var isStopping = false
    private let delegateProxy = DelegateProxy()

    deinit {
        meterTask?.cancel()
        if let observer = interruptionObserver {
            NotificationCenter.default.removeObserver(observer)
        }
    }

    func startRecording(
        directory: URL,
        levelHandler: @escaping @MainActor (Float) -> Void,
        unexpectedStopHandler: @escaping @MainActor (VoiceCaptureResult?, String) -> Void
    ) async throws {
        let granted = await AVAudioApplication.requestRecordPermission()
        guard granted else { throw VoiceMessageError.permissionDenied }

        cleanupTasks()
        isStopping = false

        let session = AVAudioSession.sharedInstance()
        try session.setCategory(.playAndRecord, mode: .default, options: [.defaultToSpeaker, .allowBluetoothHFP])
        try session.setActive(true)

        try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)
        let targetURL = directory.appendingPathComponent("voice-\(UUID().uuidString).m4a")
        let settings: [String: Any] = [
            AVFormatIDKey: Int(kAudioFormatMPEG4AAC),
            AVSampleRateKey: MeetingAudioChunker.targetSampleRate,
            AVNumberOfChannelsKey: 1,
            AVEncoderBitRateKey: MeetingAudioChunker.targetBitRate,
            AVEncoderAudioQualityKey: AVAudioQuality.high.rawValue,
        ]

        let newRecorder = try AVAudioRecorder(url: targetURL, settings: settings)
        newRecorder.isMeteringEnabled = true
        newRecorder.delegate = delegateProxy
        guard newRecorder.prepareToRecord(), newRecorder.record() else {
            newRecorder.delegate = nil
            try? FileManager.default.removeItem(at: targetURL)
            try? session.setActive(false, options: .notifyOthersOnDeactivation)
            throw VoiceMessageError.recorderStartFailed
        }

        self.recorder = newRecorder
        self.fileURL = targetURL
        self.unexpectedStopCallback = unexpectedStopHandler
        delegateProxy.onUnexpectedFinish = { [weak self] ok in
            guard let self else { return }
            let notice = ok
                ? L10n.tr("Voice recording stopped unexpectedly.")
                : L10n.tr("Voice recording failed due to an audio error.")
            self.finishUnexpectedStop(notice: notice)
        }
        delegateProxy.onEncodeError = { [weak self] message in
            guard let self else { return }
            self.finishUnexpectedStop(notice: message ?? L10n.tr("Voice recording failed due to an audio error."))
        }
        interruptionObserver = NotificationCenter.default.addObserver(
            forName: AVAudioSession.interruptionNotification,
            object: session,
            queue: .main
        ) { [weak self] notification in
            guard let rawType = notification.userInfo?[AVAudioSessionInterruptionTypeKey] as? UInt,
                  let type = AVAudioSession.InterruptionType(rawValue: rawType),
                  type == .began else { return }
            Task { @MainActor [weak self] in
                self?.finishUnexpectedStop(notice: L10n.tr("Voice recording was interrupted."))
            }
        }

        meterTask = Task { @MainActor [weak self] in
            while !Task.isCancelled {
                try? await Task.sleep(for: .milliseconds(100))
                guard let self, let rec = self.recorder, rec.isRecording else { continue }
                rec.updateMeters()
                levelHandler(MeetingAudioLevel.normalized(decibels: rec.averagePower(forChannel: 0)))
            }
        }
    }

    func currentDurationSeconds() -> TimeInterval {
        recorder?.currentTime ?? 0
    }

    func stopRecording() throws -> VoiceCaptureResult {
        guard let recorder, let fileURL else { throw VoiceMessageError.notRecording }
        isStopping = true
        let duration = recorder.currentTime
        cleanupTasks()
        recorder.delegate = nil
        recorder.stop()
        self.recorder = nil
        self.fileURL = nil
        try? AVAudioSession.sharedInstance().setActive(false, options: .notifyOthersOnDeactivation)

        let size = (try? FileManager.default.attributesOfItem(atPath: fileURL.path)[.size] as? NSNumber)?.int64Value ?? 0
        guard size > 0 else {
            try? FileManager.default.removeItem(at: fileURL)
            throw VoiceMessageError.emptyAudio
        }
        return VoiceCaptureResult(fileURL: fileURL, durationSeconds: duration)
    }

    func cancelRecording() {
        isStopping = true
        cleanupTasks()
        if let recorder {
            recorder.delegate = nil
            recorder.stop()
            recorder.deleteRecording()
        }
        if let fileURL {
            try? FileManager.default.removeItem(at: fileURL)
        }
        recorder = nil
        fileURL = nil
        try? AVAudioSession.sharedInstance().setActive(false, options: .notifyOthersOnDeactivation)
    }

    private func finishUnexpectedStop(notice: String) {
        guard !isStopping else { return }
        isStopping = true
        let duration = recorder?.currentTime ?? 0
        let capturedURL = fileURL
        let callback = unexpectedStopCallback
        cleanupTasks()
        if let recorder {
            recorder.delegate = nil
            if recorder.isRecording {
                recorder.stop()
            }
        }
        self.recorder = nil
        self.fileURL = nil
        try? AVAudioSession.sharedInstance().setActive(false, options: .notifyOthersOnDeactivation)

        var capture: VoiceCaptureResult?
        if let capturedURL {
            let size = (try? FileManager.default.attributesOfItem(atPath: capturedURL.path)[.size] as? NSNumber)?.int64Value ?? 0
            if size > 0 {
                capture = VoiceCaptureResult(fileURL: capturedURL, durationSeconds: duration)
            } else {
                try? FileManager.default.removeItem(at: capturedURL)
            }
        }
        callback?(capture, notice)
    }

    private func cleanupTasks() {
        meterTask?.cancel()
        meterTask = nil
        delegateProxy.onUnexpectedFinish = nil
        delegateProxy.onEncodeError = nil
        unexpectedStopCallback = nil
        if let observer = interruptionObserver {
            NotificationCenter.default.removeObserver(observer)
            interruptionObserver = nil
        }
    }
}

protocol VoiceTranscribing: Sendable {
    func transcribe(audioURL: URL, durationSeconds: TimeInterval) async throws -> VoiceTranscriptionResponse
}

struct WorkspaceVoiceTranscriber: VoiceTranscribing, Sendable {
    let apiProvider: @Sendable @MainActor () -> WorkspaceAPI?

    func transcribe(audioURL: URL, durationSeconds: TimeInterval) async throws -> VoiceTranscriptionResponse {
        guard let api = await apiProvider() else {
            throw VoiceMessageError.notConnected
        }
        return try await api.transcribeVoice(audioURL: audioURL, durationSeconds: durationSeconds)
    }
}

extension WorkspaceAPI {
    /// Matches HerdrWorkspace's 10 MiB voice audio upload limit.
    static let maxVoiceAudioBytes: Int64 = 10 * 1024 * 1024

    private struct VoiceErrorBody: Decodable {
        let error: String?
        let code: String?
    }

    static func mapVoiceHTTPError(statusCode: Int, data: Data) -> Error {
        switch statusCode {
        case 401:
            return Failure.unauthorized
        case 403:
            return Failure.forbidden
        default:
            break
        }
        let body = try? JSONDecoder().decode(VoiceErrorBody.self, from: data)
        if let code = body?.code?.trimmingCharacters(in: .whitespacesAndNewlines).lowercased() {
            switch code {
            case "voice_not_configured":
                return VoiceMessageError.notConfigured
            case "voice_busy":
                return VoiceMessageError.busy
            case "transcription_failed":
                return VoiceMessageError.transcriptionFailed
            case "transcription_timeout":
                return VoiceMessageError.transcriptionTimeout
            case "payload_too_large":
                return VoiceMessageError.payloadTooLarge
            case "invalid_audio":
                return VoiceMessageError.invalidAudio
            default:
                break
            }
        }
        if statusCode == 404 {
            return VoiceMessageError.serverTooOld
        }
        let reason = body?.error?.trimmingCharacters(in: .whitespacesAndNewlines)
        return Failure.http(
            statusCode,
            (reason?.isEmpty == false ? reason! : "The server answered with status \(statusCode).")
        )
    }

    static func buildVoiceTranscribeBody(
        audioURL: URL,
        durationSeconds: TimeInterval?,
        language: String? = nil,
        boundary: String,
        maxBytes: Int64 = WorkspaceAPI.maxVoiceAudioBytes
    ) throws -> Data {
        let audioData: Data
        do {
            audioData = try Data(contentsOf: audioURL)
        } catch {
            throw VoiceMessageError.unreadableAudio
        }
        guard !audioData.isEmpty else {
            throw VoiceMessageError.emptyAudio
        }
        if Int64(audioData.count) > maxBytes {
            throw VoiceMessageError.fileTooLarge(maxBytes: maxBytes)
        }

        let rawExt = audioURL.pathExtension.lowercased()
        let ext = rawExt == "wav" ? "wav" : "m4a"
        let mime = ext == "wav" ? "audio/wav" : "audio/mp4"
        let filename = "voice.\(ext)"
        let crlf = Data("\r\n".utf8)

        var out = Data()
        if let language, !language.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
            let clean = language.trimmingCharacters(in: .whitespacesAndNewlines)
            out.append(Data(("--\(boundary)\r\nContent-Disposition: form-data; name=\"language\"\r\n\r\n\(clean)\r\n").utf8))
        }
        if let durationSeconds, durationSeconds.isFinite, durationSeconds >= 0 {
            let formatted = String(format: "%.2f", locale: Locale(identifier: "en_US_POSIX"), durationSeconds)
            out.append(Data(("--\(boundary)\r\nContent-Disposition: form-data; name=\"duration_seconds\"\r\n\r\n\(formatted)\r\n").utf8))
        }
        out.append(Data(
            ("--\(boundary)\r\n" +
             "Content-Disposition: form-data; name=\"audio\"; filename=\"\(filename)\"\r\n" +
             "Content-Type: \(mime)\r\n\r\n").utf8
        ))
        out.append(audioData)
        out.append(crlf)
        out.append(Data("--\(boundary)--\r\n".utf8))
        return out
    }

    func transcribeVoice(
        audioURL: URL,
        durationSeconds: TimeInterval? = nil,
        language: String? = nil,
        timeout: TimeInterval = 170
    ) async throws -> VoiceTranscriptionResponse {
        let boundary = "SwarmHubVoice-\(UUID().uuidString)"
        let body = try Self.buildVoiceTranscribeBody(
            audioURL: audioURL,
            durationSeconds: durationSeconds,
            language: language,
            boundary: boundary
        )
        var req = request("/api/voice/transcribe", method: "POST", body: nil, timeout: timeout)
        req.setValue("multipart/form-data; boundary=\(boundary)", forHTTPHeaderField: "Content-Type")
        req.httpBody = body
        let (data, http) = try await rawData(for: req)
        guard (200..<300).contains(http.statusCode) else {
            throw Self.mapVoiceHTTPError(statusCode: http.statusCode, data: data)
        }
        do {
            return try Self.decoder.decode(VoiceTranscriptionResponse.self, from: data)
        } catch {
            throw Failure.undecodable
        }
    }
}

/// Manages one voice message lifecycle for a chat (owned by `MobileStore` per bot):
/// record -> elapsed time -> cancel or send -> "Transcribing…" -> submit via `store.submitVoiceTranscript`.
/// On interruption, backgrounding, or leaving the chat while recording, stops and retains the audio
/// with Send or Discard. On failure (or rejected submit), retains the local `.m4a` file and requires
/// Retry or Discard before a new recording can start.
@MainActor
@Observable
final class VoiceMessageController {
    nonisolated static let maxDurationSeconds: TimeInterval = 300
    /// Leftover crash recordings older than 24 hours are swept automatically on app launch.
    nonisolated static let maxLeftoverAge: TimeInterval = 24 * 60 * 60

    enum Phase: Equatable {
        case idle
        case recording(elapsedSeconds: TimeInterval, level: Float)
        case readyToSend(audioURL: URL, durationSeconds: TimeInterval, notice: String)
        case transcribing(audioURL: URL, durationSeconds: TimeInterval)
        case failed(audioURL: URL?, durationSeconds: TimeInterval, message: String)

        var isIdle: Bool {
            if case .idle = self { return true }
            return false
        }

        var isRecording: Bool {
            if case .recording = self { return true }
            return false
        }

        var isReadyToSend: Bool {
            if case .readyToSend = self { return true }
            return false
        }

        var isTranscribing: Bool {
            if case .transcribing = self { return true }
            return false
        }

        var failedAudioURL: URL? {
            if case .failed(let url, _, _) = self { return url }
            return nil
        }

        var readyToSendAudioURL: URL? {
            if case .readyToSend(let url, _, _) = self { return url }
            return nil
        }

        var retainedAudioURL: URL? {
            switch self {
            case .readyToSend(let url, _, _):
                return url
            case .failed(let url, _, _):
                return url
            case .idle, .recording, .transcribing:
                return nil
            }
        }

        var hasRetainedRecording: Bool {
            retainedAudioURL != nil
        }

        /// Starting a brand-new recording is allowed only when idle or after an error with no retained audio
        /// (for example, microphone permission denied). If a recording is retained on disk, require Send/Retry or Discard first.
        var canStartNewRecording: Bool {
            switch self {
            case .idle:
                return true
            case .failed(let url, _, _):
                return url == nil
            case .recording, .readyToSend, .transcribing:
                return false
            }
        }
    }

    private(set) var phase: Phase = .idle

    private let recorder: VoiceAudioRecording
    private let recordingsDirectory: URL
    private var timerTask: Task<Void, Never>?
    private var transcriptionTask: Task<Void, Never>?
    private var recordingStartedAt: Date?
    private var level: Float = 0

    init(
        recorder: VoiceAudioRecording = IOSVoiceAudioRecorder(),
        recordingsDirectory: URL = VoiceMessageController.defaultDirectory()
    ) {
        self.recorder = recorder
        self.recordingsDirectory = recordingsDirectory
    }

    nonisolated static func defaultDirectory() -> URL {
        FileManager.default.temporaryDirectory
            .appendingPathComponent("SwarmHubVoiceMessages", isDirectory: true)
    }

    nonisolated static func encodeBotDirectoryName(_ botID: String) -> String {
        let b64 = Data(botID.utf8).base64EncodedString()
            .replacingOccurrences(of: "+", with: "-")
            .replacingOccurrences(of: "/", with: "_")
            .replacingOccurrences(of: "=", with: "")
        return "b_\(b64)"
    }

    nonisolated static func decodeBotDirectoryName(_ name: String) -> String? {
        guard name.hasPrefix("b_") else { return nil }
        var b64 = String(name.dropFirst(2))
            .replacingOccurrences(of: "-", with: "+")
            .replacingOccurrences(of: "_", with: "/")
        let remainder = b64.count % 4
        if remainder != 0 {
            b64 += String(repeating: "=", count: 4 - remainder)
        }
        guard let data = Data(base64Encoded: b64),
              let botID = String(data: data, encoding: .utf8),
              !botID.isEmpty else {
            return nil
        }
        return botID
    }

    nonisolated static func directory(forBotID botID: String, root: URL = defaultDirectory()) -> URL {
        root.appendingPathComponent(encodeBotDirectoryName(botID), isDirectory: true)
    }

    /// Crash-recovery rule for leftover voice files on app launch:
    /// - Recent (< `maxAge`), non-empty recordings attributed to a bot (`b_<base64url(botID)>/...`)
    ///   are returned so that bot's chat surfaces them with Send or Discard (keeping only the newest per bot).
    /// - Empty (0-byte), stale (>= `maxAge`), duplicate older, or unattributed files are deleted immediately
    ///   so leftover audio never accumulates silently on disk.
    nonisolated static func scanLeftoverRecordings(
        in root: URL = defaultDirectory(),
        now: Date = Date(),
        maxAge: TimeInterval = maxLeftoverAge
    ) -> [String: URL] {
        let fm = FileManager.default
        guard let entries = try? fm.contentsOfDirectory(
            at: root,
            includingPropertiesForKeys: [.isDirectoryKey, .fileSizeKey, .contentModificationDateKey, .creationDateKey],
            options: [.skipsHiddenFiles]
        ) else {
            return [:]
        }

        var recovered: [String: URL] = [:]
        for entry in entries {
            let values = try? entry.resourceValues(forKeys: [.isDirectoryKey])
            if values?.isDirectory != true {
                // Unattributed loose file: delete so nothing sits unnoticed.
                try? fm.removeItem(at: entry)
                continue
            }
            guard let botID = decodeBotDirectoryName(entry.lastPathComponent) else {
                try? fm.removeItem(at: entry)
                continue
            }
            let files = (try? fm.contentsOfDirectory(
                at: entry,
                includingPropertiesForKeys: [.isRegularFileKey, .fileSizeKey, .contentModificationDateKey, .creationDateKey],
                options: [.skipsHiddenFiles]
            )) ?? []

            var candidates: [(url: URL, modified: Date)] = []
            for file in files {
                let res = try? file.resourceValues(forKeys: [.isRegularFileKey, .fileSizeKey, .contentModificationDateKey, .creationDateKey])
                let isRegular = res?.isRegularFile ?? false
                let size = res?.fileSize ?? 0
                let modified = res?.contentModificationDate ?? res?.creationDate ?? .distantPast
                let age = now.timeIntervalSince(modified)
                let ext = file.pathExtension.lowercased()
                let isSupportedExt = ext == "m4a" || ext == "wav"
                if !isRegular || !isSupportedExt || size <= 0 || age >= maxAge {
                    try? fm.removeItem(at: file)
                } else {
                    candidates.append((file, modified))
                }
            }
            candidates.sort { $0.modified > $1.modified }
            if let newest = candidates.first {
                recovered[botID] = newest.url
                for older in candidates.dropFirst() {
                    try? fm.removeItem(at: older.url)
                }
            } else {
                try? fm.removeItem(at: entry)
            }
        }
        return recovered
    }

    nonisolated static func formattedElapsed(_ seconds: TimeInterval) -> String {
        let clamped = max(0, Int(seconds.isFinite ? seconds.rounded(.down) : 0))
        let mins = clamped / 60
        let secs = clamped % 60
        return String(format: "%d:%02d", mins, secs)
    }

    func startRecording(
        transcriber: VoiceTranscribing,
        onTranscript: @escaping @MainActor (String) -> Bool
    ) async {
        // Never overwrite or delete an earlier failed or pending recording: require Send/Retry or Discard first.
        guard phase.canStartNewRecording else { return }
        if case .failed(nil, _, _) = phase {
            phase = .idle
        }

        do {
            level = 0
            try await recorder.startRecording(
                directory: recordingsDirectory,
                levelHandler: { [weak self] nextLevel in
                    guard let self, self.phase.isRecording else { return }
                    self.level = nextLevel
                    let elapsed = self.currentElapsed()
                    self.phase = .recording(elapsedSeconds: elapsed, level: nextLevel)
                },
                unexpectedStopHandler: { [weak self] capture, notice in
                    guard let self, self.phase.isRecording else { return }
                    self.timerTask?.cancel()
                    self.timerTask = nil
                    let wallElapsed = self.currentElapsed()
                    self.recordingStartedAt = nil
                    if let capture, FileManager.default.fileExists(atPath: capture.fileURL.path) {
                        let duration = max(capture.durationSeconds, wallElapsed)
                        self.phase = .readyToSend(
                            audioURL: capture.fileURL,
                            durationSeconds: duration,
                            notice: notice
                        )
                    } else {
                        self.phase = .failed(audioURL: nil, durationSeconds: 0, message: notice)
                    }
                }
            )
            recordingStartedAt = Date()
            phase = .recording(elapsedSeconds: 0, level: 0)
            startElapsedTimer(transcriber: transcriber, onTranscript: onTranscript)
        } catch {
            phase = .failed(
                audioURL: nil,
                durationSeconds: 0,
                message: error.localizedDescription
            )
        }
    }

    func cancelRecording() {
        timerTask?.cancel()
        timerTask = nil
        transcriptionTask?.cancel()
        transcriptionTask = nil
        recordingStartedAt = nil

        switch phase {
        case .idle:
            break
        case .recording:
            recorder.cancelRecording()
        case .readyToSend(let url, _, _):
            removeAudioFile(url)
        case .transcribing(let url, _):
            removeAudioFile(url)
        case .failed(let url, _, _):
            if let url { removeAudioFile(url) }
        }
        phase = .idle
    }

    func discardFailedRecording() {
        discardRetainedRecording()
    }

    func discardRetainedRecording() {
        switch phase {
        case .readyToSend(let url, _, _):
            removeAudioFile(url)
            phase = .idle
        case .failed(let url, _, _):
            if let url { removeAudioFile(url) }
            phase = .idle
        case .idle, .recording, .transcribing:
            break
        }
    }

    func sendRecording(
        transcriber: VoiceTranscribing,
        onTranscript: @escaping @MainActor (String) -> Bool
    ) {
        guard phase.isRecording else { return }
        timerTask?.cancel()
        timerTask = nil
        let wallElapsed = currentElapsed()
        recordingStartedAt = nil

        do {
            let capture = try recorder.stopRecording()
            let duration = max(capture.durationSeconds, wallElapsed)
            beginTranscription(
                audioURL: capture.fileURL,
                durationSeconds: duration,
                transcriber: transcriber,
                onTranscript: onTranscript
            )
        } catch {
            phase = .failed(
                audioURL: nil,
                durationSeconds: 0,
                message: error.localizedDescription
            )
        }
    }

    func sendPendingRecording(
        transcriber: VoiceTranscribing,
        onTranscript: @escaping @MainActor (String) -> Bool
    ) {
        guard case .readyToSend(let audioURL, let duration, _) = phase else { return }
        guard FileManager.default.fileExists(atPath: audioURL.path) else {
            phase = .failed(
                audioURL: nil,
                durationSeconds: 0,
                message: VoiceMessageError.unreadableAudio.localizedDescription
            )
            return
        }
        beginTranscription(
            audioURL: audioURL,
            durationSeconds: duration,
            transcriber: transcriber,
            onTranscript: onTranscript
        )
    }

    func retryTranscription(
        transcriber: VoiceTranscribing,
        onTranscript: @escaping @MainActor (String) -> Bool
    ) {
        guard case .failed(let audioURL, let duration, _) = phase,
              let audioURL,
              FileManager.default.fileExists(atPath: audioURL.path) else {
            return
        }
        beginTranscription(
            audioURL: audioURL,
            durationSeconds: duration,
            transcriber: transcriber,
            onTranscript: onTranscript
        )
    }

    /// Stops an active recording while preserving everything recorded so far for Send or Discard.
    func handleUnexpectedStop(notice: String) {
        guard phase.isRecording else { return }
        timerTask?.cancel()
        timerTask = nil
        let wallElapsed = currentElapsed()
        recordingStartedAt = nil

        do {
            let capture = try recorder.stopRecording()
            let duration = max(capture.durationSeconds, wallElapsed)
            phase = .readyToSend(audioURL: capture.fileURL, durationSeconds: duration, notice: notice)
        } catch VoiceMessageError.emptyAudio {
            phase = .idle
        } catch {
            phase = .failed(audioURL: nil, durationSeconds: 0, message: notice)
        }
    }

    /// Leaving a chat must never silently discard recorded speech or drop an in-flight transcription.
    /// If recording, stops and keeps the audio ready to Send or Discard when the user returns.
    func handleViewDisappear() {
        if phase.isRecording {
            handleUnexpectedStop(notice: L10n.tr("Voice recording stopped when you left this chat."))
        }
    }

    /// Moving the app to the background during recording stops and preserves whatever was recorded.
    func handleAppDidBackground() {
        if phase.isRecording {
            handleUnexpectedStop(notice: L10n.tr("Voice recording stopped when SwarmHub moved to the background."))
        }
    }

    /// Attaches a leftover recording found on launch after a crash so the user can Send or Discard it.
    func recoverLeftoverRecording(audioURL: URL, durationSeconds: TimeInterval = 0) {
        guard phase.isIdle, FileManager.default.fileExists(atPath: audioURL.path) else { return }
        phase = .readyToSend(
            audioURL: audioURL,
            durationSeconds: durationSeconds,
            notice: L10n.tr("Recovered an unsent voice recording.")
        )
    }

    /// Awaits any in-flight transcription task (used in unit tests).
    func waitForTranscriptionForTesting() async {
        await transcriptionTask?.value
    }

    private func beginTranscription(
        audioURL: URL,
        durationSeconds: TimeInterval,
        transcriber: VoiceTranscribing,
        onTranscript: @escaping @MainActor (String) -> Bool
    ) {
        transcriptionTask?.cancel()
        phase = .transcribing(audioURL: audioURL, durationSeconds: durationSeconds)

        transcriptionTask = Task { @MainActor [weak self] in
            guard let self else { return }
            do {
                let response = try await transcriber.transcribe(
                    audioURL: audioURL,
                    durationSeconds: durationSeconds
                )
                guard !Task.isCancelled else { return }
                let trimmed = response.text.trimmingCharacters(in: .whitespacesAndNewlines)
                guard !trimmed.isEmpty else {
                    // Never send empty text; keep the recording so the user can retry or discard.
                    self.phase = .failed(
                        audioURL: audioURL,
                        durationSeconds: durationSeconds,
                        message: VoiceMessageError.emptyTranscript.localizedDescription
                    )
                    return
                }
                // Delete audio ONLY after the transcript has been accepted by the store.
                let accepted = onTranscript(trimmed)
                if accepted {
                    self.removeAudioFile(audioURL)
                    self.phase = .idle
                } else {
                    self.phase = .failed(
                        audioURL: audioURL,
                        durationSeconds: durationSeconds,
                        message: VoiceMessageError.submitRejected.localizedDescription
                    )
                }
            } catch is CancellationError {
                return
            } catch {
                guard !Task.isCancelled else { return }
                // Keep the recording on disk so the user can retry without re-recording.
                self.phase = .failed(
                    audioURL: audioURL,
                    durationSeconds: durationSeconds,
                    message: error.localizedDescription
                )
            }
        }
    }

    private func removeAudioFile(_ url: URL) {
        try? FileManager.default.removeItem(at: url)
        let parent = url.deletingLastPathComponent()
        if parent.lastPathComponent.hasPrefix("b_"),
           let contents = try? FileManager.default.contentsOfDirectory(atPath: parent.path),
           contents.isEmpty {
            try? FileManager.default.removeItem(at: parent)
        }
    }

    private func currentElapsed() -> TimeInterval {
        let recTime = recorder.currentDurationSeconds()
        if recTime > 0 { return recTime }
        if let start = recordingStartedAt {
            return max(0, Date().timeIntervalSince(start))
        }
        return 0
    }

    private func startElapsedTimer(
        transcriber: VoiceTranscribing,
        onTranscript: @escaping @MainActor (String) -> Bool
    ) {
        timerTask?.cancel()
        timerTask = Task { @MainActor [weak self] in
            while !Task.isCancelled {
                try? await Task.sleep(for: .milliseconds(250))
                guard let self, !Task.isCancelled, self.phase.isRecording else { break }
                let elapsed = self.currentElapsed()
                if elapsed >= Self.maxDurationSeconds {
                    self.sendRecording(transcriber: transcriber, onTranscript: onTranscript)
                    break
                }
                self.phase = .recording(elapsedSeconds: elapsed, level: self.level)
            }
        }
    }
}
