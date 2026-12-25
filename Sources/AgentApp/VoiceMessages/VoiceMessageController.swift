import Combine
import Foundation

enum VoiceMessageTarget: Equatable, Hashable, Sendable {
    case bot(UUID)
    case group(UUID)

    var conversationID: UUID {
        switch self {
        case .bot(let id), .group(let id): id
        }
    }
}

struct VoiceMessageCaptureResult: Equatable, Sendable {
    let audioURLs: [URL]
    let sessionDirectory: URL
    let durationSeconds: TimeInterval

    var audioURL: URL { audioURLs[0] }

    init(audioURLs: [URL], sessionDirectory: URL, durationSeconds: TimeInterval) {
        self.audioURLs = audioURLs
        self.sessionDirectory = sessionDirectory
        self.durationSeconds = durationSeconds
    }

    init(audioURL: URL, sessionDirectory: URL, durationSeconds: TimeInterval) {
        self.audioURLs = [audioURL]
        self.sessionDirectory = sessionDirectory
        self.durationSeconds = durationSeconds
    }
}

/// Microphone-only recorder abstraction so unit tests can drive recording deterministically without audio hardware.
protocol VoiceMessageRecording: AnyObject, Sendable {
    var activeSessionDirectory: URL? { get }

    func startRecording(
        in directory: URL,
        onLevel: @escaping @Sendable (Float) -> Void
    ) async throws

    func stopRecording() async throws -> VoiceMessageCaptureResult
    func cancelRecording() async
}

extension VoiceMessageRecording {
    var activeSessionDirectory: URL? { nil }
}

/// Live microphone-only recorder backed by `LiveMeetingAudioCapture` in `.offline` mode.
/// Never starts `CoreAudioProcessTap` or captures system audio.
final class LiveVoiceMessageRecorder: VoiceMessageRecording, @unchecked Sendable {
    private let capture: any MeetingAudioCaptureProviding

    init(capture: any MeetingAudioCaptureProviding = LiveMeetingAudioCapture()) {
        self.capture = capture
    }

    var activeSessionDirectory: URL? {
        capture.activeSessionDirectory
    }

    func startRecording(
        in directory: URL,
        onLevel: @escaping @Sendable (Float) -> Void
    ) async throws {
        // Hardcode `.offline` so voice messages capture the microphone only and never system audio.
        _ = try await capture.startCapture(mode: .offline, recordingsDirectory: directory) { levels in
            onLevel(levels.mic)
        }
    }

    func stopRecording() async throws -> VoiceMessageCaptureResult {
        let result = try await capture.stopCapture()
        let urls = result.chunkURLs.isEmpty
            ? [result.leftChannelURL ?? result.rawAudioURL]
            : result.chunkURLs
        return VoiceMessageCaptureResult(
            audioURLs: urls,
            sessionDirectory: result.sessionDirectory,
            durationSeconds: result.durationSeconds
        )
    }

    func cancelRecording() async {
        await capture.cancelCapture()
    }
}

struct VoiceMessagePendingRecording: Equatable, Sendable {
    let target: VoiceMessageTarget
    let audioURLs: [URL]
    let sessionDirectory: URL
    let durationSeconds: TimeInterval

    var audioURL: URL { audioURLs[0] }

    init(target: VoiceMessageTarget, audioURLs: [URL], sessionDirectory: URL, durationSeconds: TimeInterval) {
        self.target = target
        self.audioURLs = audioURLs
        self.sessionDirectory = sessionDirectory
        self.durationSeconds = durationSeconds
    }

    init(target: VoiceMessageTarget, audioURL: URL, sessionDirectory: URL, durationSeconds: TimeInterval) {
        self.target = target
        self.audioURLs = [audioURL]
        self.sessionDirectory = sessionDirectory
        self.durationSeconds = durationSeconds
    }
}

enum VoiceMessageFailureKind: Equatable, Sendable {
    case meetingRecordingActive
    case microphonePermissionDenied
    case voiceNotConfigured
    case voiceBusy
    case transcriptionFailed(String?)
    case transcriptionTimeout
    case invalidAudio(String?)
    case serverUnreachable
    case unsupportedServer
    case fileTooLarge(maxBytes: Int)
    case pendingRecordingExists
    case stopFailedRecoverable(String)
    case stopFailedLostAudio(String)
    case audioPreparationFailed
    case recoveredAfterRestart
    case discardedInterruptedRecording
    case emptyTranscript
    case deliveryFailed
    case other(String)

    var localizedMessage: String {
        switch self {
        case .meetingRecordingActive:
            L10n.tr("Voice recording is unavailable while a meeting is being recorded.")
        case .microphonePermissionDenied:
            L10n.tr("Microphone access is denied. Enable Microphone permission for SwarmHub in System Settings → Privacy & Security.")
        case .voiceNotConfigured:
            L10n.tr("Voice transcription is not configured on this workspace server.")
        case .voiceBusy:
            L10n.tr("Voice transcription is busy right now. Wait a moment and retry.")
        case .transcriptionFailed(let detail):
            if let detail, !detail.isEmpty {
                detail
            } else {
                L10n.tr("Voice transcription failed on the workspace server. Retry to try again.")
            }
        case .transcriptionTimeout:
            L10n.tr("Voice transcription timed out. Retry to try again.")
        case .invalidAudio(let detail):
            if let detail, !detail.isEmpty {
                detail
            } else {
                L10n.tr("The recorded audio could not be transcribed.")
            }
        case .serverUnreachable:
            L10n.tr("Could not reach the workspace server. Check your connection and try again.")
        case .unsupportedServer:
            L10n.tr("This workspace server does not support voice messages yet. Update the server and try again.")
        case .fileTooLarge(let maxBytes):
            L10n.tr(
                "The recording is too large to upload (maximum %@).",
                ByteCountFormatter.string(fromByteCount: Int64(maxBytes), countStyle: .binary)
            )
        case .pendingRecordingExists:
            L10n.tr("Retry or discard the previous voice message before recording a new one.")
        case .stopFailedRecoverable(let detail):
            L10n.tr("Could not finish processing the recording (%@). Your audio was saved — retry to send it or discard it.", detail)
        case .stopFailedLostAudio(let detail):
            L10n.tr("Could not finish recording (%@). The audio could not be recovered.", detail)
        case .audioPreparationFailed:
            L10n.tr("The saved voice recording could not be prepared for upload.")
        case .recoveredAfterRestart:
            L10n.tr("Found an unsent voice message from an earlier session. Retry to send it or discard it.")
        case .discardedInterruptedRecording:
            L10n.tr("Removed an unfinished voice recording left over from an earlier session.")
        case .emptyTranscript:
            L10n.tr("No speech was detected in the recording.")
        case .deliveryFailed:
            L10n.tr("Could not send the voice message to this chat.")
        case .other(let message):
            message
        }
    }
}

enum VoiceMessageState: Equatable, Sendable {
    case idle
    case recording(target: VoiceMessageTarget, startedAt: Date)
    case transcribing(target: VoiceMessageTarget)
    case failed(kind: VoiceMessageFailureKind, pending: VoiceMessagePendingRecording?)

    var isRecording: Bool {
        if case .recording = self { return true }
        return false
    }

    var isTranscribing: Bool {
        if case .transcribing = self { return true }
        return false
    }

    var isBusy: Bool {
        isRecording || isTranscribing
    }

    var activeTarget: VoiceMessageTarget? {
        switch self {
        case .idle: nil
        case .recording(let target, _), .transcribing(let target): target
        case .failed(_, let pending): pending?.target
        }
    }

    var pendingRecording: VoiceMessagePendingRecording? {
        if case .failed(_, let pending) = self { return pending }
        return nil
    }
}

/// Isolated controller for chat voice messages: records microphone-only audio, uploads to
/// `POST /api/voice/transcribe`, and delivers the transcript through the normal chat send path
/// to the chat where recording started without disturbing any typed draft.
@MainActor final class VoiceMessageController: ObservableObject {
    /// Server limit: 5 minutes per voice message.
    nonisolated static let defaultMaxRecordingDuration: TimeInterval = 5 * 60

    @Published private(set) var state: VoiceMessageState = .idle
    @Published private(set) var isStarting: Bool = false
    @Published private(set) var elapsedSeconds: TimeInterval = 0
    @Published private(set) var micLevel: Float = 0

    private let recorder: any VoiceMessageRecording
    private let transcriber: any VoiceMessageTranscribing
    let recordingsDirectory: URL
    let maxRecordingDuration: TimeInterval
    var isMeetingRecordingActive: @MainActor () -> Bool
    var reserveCapture: @MainActor () -> Bool
    var releaseCapture: @MainActor () -> Void
    var deliverTranscript: @MainActor (String, VoiceMessageTarget) -> Bool
    private let now: () -> Date

    private var timerTask: Task<Void, Never>?
    private var startedAt: Date?
    private var activeStartToken: UUID?
    private var cancelledStartTokens: Set<UUID> = []
    private var holdsCaptureReservation: Bool = false

    init(
        recorder: any VoiceMessageRecording = LiveVoiceMessageRecorder(),
        transcriber: any VoiceMessageTranscribing,
        recordingsDirectory: URL,
        maxRecordingDuration: TimeInterval = VoiceMessageController.defaultMaxRecordingDuration,
        isMeetingRecordingActive: @escaping @MainActor () -> Bool = { false },
        reserveCapture: @escaping @MainActor () -> Bool = { true },
        releaseCapture: @escaping @MainActor () -> Void = {},
        deliverTranscript: @escaping @MainActor (String, VoiceMessageTarget) -> Bool = { _, _ in false },
        now: @escaping () -> Date = Date.init
    ) {
        self.recorder = recorder
        self.transcriber = transcriber
        self.recordingsDirectory = recordingsDirectory
        self.maxRecordingDuration = max(1, maxRecordingDuration)
        self.isMeetingRecordingActive = isMeetingRecordingActive
        self.reserveCapture = reserveCapture
        self.releaseCapture = releaseCapture
        self.deliverTranscript = deliverTranscript
        self.now = now
        self.reconcileLeftoverRecordings()
    }

    var isRecording: Bool { state.isRecording }
    var isTranscribing: Bool { state.isTranscribing }
    var hasPendingRecording: Bool { state.pendingRecording != nil }
    var isBusy: Bool { state.isBusy || isStarting || activeStartToken != nil }
    var formattedElapsed: String { MeetingTimeFormatter.format(elapsedSeconds) }
    var formattedMaxDuration: String { MeetingTimeFormatter.format(maxRecordingDuration) }

    func requireResolutionOfPendingRecording() {
        guard let pending = state.pendingRecording else { return }
        state = .failed(kind: .pendingRecordingExists, pending: pending)
    }

    func startRecording(for target: VoiceMessageTarget) async {
        guard !isBusy else { return }

        // Keep any failed recording intact until the user explicitly retries or discards it.
        if state.pendingRecording != nil {
            requireResolutionOfPendingRecording()
            return
        }

        // If a meeting is currently being recorded, never disturb it and explain why recording is unavailable.
        if isMeetingRecordingActive() {
            state = .failed(kind: .meetingRecordingActive, pending: nil)
            return
        }

        guard reserveCapture() else {
            state = .failed(kind: .meetingRecordingActive, pending: nil)
            return
        }
        holdsCaptureReservation = true

        let startToken = UUID()
        activeStartToken = startToken
        isStarting = true
        defer {
            if activeStartToken == startToken {
                activeStartToken = nil
                isStarting = false
            }
            cancelledStartTokens.remove(startToken)
        }
        micLevel = 0
        elapsedSeconds = 0

        do {
            try await recorder.startRecording(in: recordingsDirectory) { [weak self] level in
                Task { @MainActor [weak self] in
                    guard let self, self.state.isRecording else { return }
                    self.micLevel = level
                }
            }
            if cancelledStartTokens.contains(startToken) || activeStartToken != startToken {
                await recorder.cancelRecording()
                releaseCaptureIfHeld()
                stopTimer()
                startedAt = nil
                micLevel = 0
                elapsedSeconds = 0
                state = .idle
                return
            }
            let started = now()
            startedAt = started
            state = .recording(target: target, startedAt: started)
            // Note the chat from the first second, so a crash or quit mid-recording can be offered again there.
            if let sessionDirectory = recorder.activeSessionDirectory {
                persistPendingManifest(VoiceMessagePendingRecording(
                    target: target, audioURLs: [], sessionDirectory: sessionDirectory, durationSeconds: 0
                ))
            }
            startTimer()
        } catch {
            if cancelledStartTokens.contains(startToken) || activeStartToken != startToken {
                await recorder.cancelRecording()
                releaseCaptureIfHeld()
                stopTimer()
                startedAt = nil
                micLevel = 0
                elapsedSeconds = 0
                state = .idle
                return
            }
            releaseCaptureIfHeld()
            if let captureError = error as? MeetingCaptureError, captureError == .microphonePermissionDenied {
                state = .failed(kind: .microphonePermissionDenied, pending: nil)
            } else {
                state = .failed(kind: .other(error.localizedDescription), pending: nil)
            }
        }
    }

    func sendRecording() async {
        guard case .recording(let target, _) = state else { return }
        stopTimer()
        let activeStart = startedAt ?? now()
        let wallDuration = max(0, now().timeIntervalSince(activeStart))
        startedAt = nil
        micLevel = 0
        state = .transcribing(target: target)

        let trackedSessionDir = recorder.activeSessionDirectory
        let captured: VoiceMessageCaptureResult
        do {
            captured = try await recorder.stopRecording()
            releaseCaptureIfHeld()
        } catch {
            releaseCaptureIfHeld()
            if let sessionDir = trackedSessionDir,
               let recoveredURLs = Self.recoverAudioFiles(in: sessionDir) {
                let pending = VoiceMessagePendingRecording(
                    target: target,
                    audioURLs: recoveredURLs,
                    sessionDirectory: sessionDir,
                    durationSeconds: wallDuration
                )
                persistPendingManifest(pending)
                elapsedSeconds = wallDuration
                state = .failed(kind: .stopFailedRecoverable(error.localizedDescription), pending: pending)
            } else {
                if let sessionDir = trackedSessionDir {
                    cleanupSessionDirectoryIfInsideRoot(sessionDir)
                }
                removePendingManifest()
                elapsedSeconds = 0
                state = .failed(kind: .stopFailedLostAudio(error.localizedDescription), pending: nil)
            }
            return
        }

        let duration = captured.durationSeconds > 0 ? captured.durationSeconds : wallDuration
        elapsedSeconds = duration

        let pending = VoiceMessagePendingRecording(
            target: target,
            audioURLs: captured.audioURLs,
            sessionDirectory: captured.sessionDirectory,
            durationSeconds: duration
        )
        await transcribeAndDeliver(pending)
    }

    func retryPending() async {
        guard !isBusy, case .failed(_, let pending?) = state else { return }
        state = .transcribing(target: pending.target)
        await transcribeAndDeliver(pending)
    }

    func cancelRecording() async {
        guard state.isRecording || isStarting else { return }
        let pendingStart = activeStartToken
        if let pendingStart {
            cancelledStartTokens.insert(pendingStart)
        }
        isStarting = false
        stopTimer()
        startedAt = nil
        micLevel = 0
        elapsedSeconds = 0
        state = .idle
        removePendingManifest()
        await recorder.cancelRecording()
        if pendingStart == nil {
            releaseCaptureIfHeld()
        }
    }

    private func releaseCaptureIfHeld() {
        guard holdsCaptureReservation else { return }
        holdsCaptureReservation = false
        releaseCapture()
    }

    func discardPending() {
        guard !isBusy else { return }
        if let pending = state.pendingRecording {
            cleanupRecording(pending)
        } else {
            removePendingManifest()
        }
        elapsedSeconds = 0
        micLevel = 0
        state = .idle
    }

    private enum AudioPreparationError: Error {
        case unreadable
    }

    private func transcribeAndDeliver(_ pending: VoiceMessagePendingRecording) async {
        var activePending = pending
        do {
            activePending = try await Self.prepareUploadablePending(pending)
            var parts: [String] = []
            let singlePartDuration: TimeInterval? = activePending.audioURLs.count == 1 && activePending.durationSeconds > 0
                ? activePending.durationSeconds
                : nil
            for audioURL in activePending.audioURLs {
                let response = try await transcriber.transcribe(
                    audioURL: audioURL,
                    durationSeconds: singlePartDuration,
                    for: activePending.target
                )
                let trimmed = response.text.trimmingCharacters(in: .whitespacesAndNewlines)
                if !trimmed.isEmpty {
                    parts.append(trimmed)
                }
            }
            let joined = parts.joined(separator: " ")
            guard !joined.isEmpty else {
                persistPendingManifest(activePending)
                state = .failed(kind: .emptyTranscript, pending: activePending)
                return
            }

            guard deliverTranscript(joined, activePending.target) else {
                persistPendingManifest(activePending)
                state = .failed(kind: .deliveryFailed, pending: activePending)
                return
            }

            cleanupRecording(activePending)
            elapsedSeconds = 0
            micLevel = 0
            state = .idle
        } catch is AudioPreparationError {
            persistPendingManifest(activePending)
            state = .failed(kind: .audioPreparationFailed, pending: activePending)
        } catch let error as VoiceTranscriptionError {
            persistPendingManifest(activePending)
            state = .failed(kind: Self.failureKind(from: error), pending: activePending)
        } catch {
            let mapped = HerdrVoiceTranscriptionClient.mapTransportError(error)
            persistPendingManifest(activePending)
            state = .failed(kind: Self.failureKind(from: mapped), pending: activePending)
        }
    }

    private static func prepareUploadablePending(_ pending: VoiceMessagePendingRecording) async throws -> VoiceMessagePendingRecording {
        guard pending.audioURLs.contains(where: { $0.pathExtension.lowercased() == "caf" }) else {
            return pending
        }
        let sessionDirectory = pending.sessionDirectory
        let sourceURLs = pending.audioURLs
        let convertedURLs: [URL] = try await Task.detached(priority: .userInitiated) {
            var out: [URL] = []
            for url in sourceURLs {
                if url.pathExtension.lowercased() != "caf" {
                    out.append(url)
                    continue
                }
                if let chunks = try? MeetingDiskRecorder.exportM4AChunks(
                    from: url,
                    into: sessionDirectory,
                    maxChunkDuration: VoiceMessageController.defaultMaxRecordingDuration,
                    maxChunkBytes: 9_500_000
                ), !chunks.isEmpty {
                    out.append(contentsOf: chunks)
                } else if let channels = try? MeetingDiskRecorder.extractMonoChannels(from: url, into: sessionDirectory) {
                    out.append(channels.left)
                } else {
                    throw AudioPreparationError.unreadable
                }
            }
            guard !out.isEmpty else { throw AudioPreparationError.unreadable }
            return out
        }.value

        return VoiceMessagePendingRecording(
            target: pending.target,
            audioURLs: convertedURLs,
            sessionDirectory: pending.sessionDirectory,
            durationSeconds: pending.durationSeconds
        )
    }

    static func recoverAudioFiles(in sessionDirectory: URL) -> [URL]? {
        let fm = FileManager.default
        let dirStd = sessionDirectory.standardizedFileURL
        guard let children = try? fm.contentsOfDirectory(
            at: dirStd,
            includingPropertiesForKeys: [.isDirectoryKey, .fileSizeKey],
            options: [.skipsHiddenFiles]
        ) else {
            return nil
        }

        var m4as: [URL] = []
        var wavs: [URL] = []
        var cafs: [URL] = []

        for child in children {
            let vals = try? child.resourceValues(forKeys: [.isDirectoryKey, .fileSizeKey])
            guard vals?.isDirectory != true, (vals?.fileSize ?? 0) > 0 else { continue }
            switch child.pathExtension.lowercased() {
            case "m4a": m4as.append(child.standardizedFileURL)
            case "wav": wavs.append(child.standardizedFileURL)
            case "caf": cafs.append(child.standardizedFileURL)
            default: break
            }
        }

        if !m4as.isEmpty {
            return m4as.sorted { $0.lastPathComponent < $1.lastPathComponent }
        }
        if !wavs.isEmpty {
            let sorted = wavs.sorted { lhs, rhs in
                if lhs.lastPathComponent == "channel-left.wav" { return true }
                if rhs.lastPathComponent == "channel-left.wav" { return false }
                return lhs.lastPathComponent < rhs.lastPathComponent
            }
            return [sorted[0]]
        }
        if !cafs.isEmpty {
            let sorted = cafs.sorted { lhs, rhs in
                if lhs.lastPathComponent == "capture.caf" { return true }
                if rhs.lastPathComponent == "capture.caf" { return false }
                return lhs.lastPathComponent < rhs.lastPathComponent
            }
            return [sorted[0]]
        }
        return nil
    }

    private func cleanupSessionDirectoryIfInsideRoot(_ sessionDirectory: URL) {
        let sessionStd = sessionDirectory.standardizedFileURL
        let rootStd = recordingsDirectory.standardizedFileURL
        if sessionStd != rootStd, sessionStd.path.hasPrefix(rootStd.path + "/") {
            try? FileManager.default.removeItem(at: sessionStd)
        }
    }

    private static func failureKind(from error: VoiceTranscriptionError) -> VoiceMessageFailureKind {
        switch error {
        case .voiceNotConfigured: .voiceNotConfigured
        case .voiceBusy: .voiceBusy
        case .transcriptionFailed(let detail): .transcriptionFailed(detail)
        case .transcriptionTimeout: .transcriptionTimeout
        case .invalidAudio(let detail): .invalidAudio(detail)
        case .serverUnreachable: .serverUnreachable
        case .unsupportedServer: .unsupportedServer
        case .fileTooLarge(let maxBytes): .fileTooLarge(maxBytes: maxBytes)
        case .emptyTranscript: .emptyTranscript
        case .unauthorized: .other(error.localizedDescription)
        case .serverError(let message): .other(message)
        }
    }

    private func cleanupRecording(_ pending: VoiceMessagePendingRecording) {
        let fm = FileManager.default
        for url in pending.audioURLs {
            let audioStd = url.standardizedFileURL
            if fm.fileExists(atPath: audioStd.path) {
                try? fm.removeItem(at: audioStd)
            }
        }
        cleanupSessionDirectoryIfInsideRoot(pending.sessionDirectory)
        removePendingManifest()
    }

    private struct PendingManifest: Codable {
        let targetKind: String
        let targetID: UUID
        let sessionDirectoryName: String
        let audioFileNames: [String]
        let durationSeconds: TimeInterval
    }

    private static let pendingManifestFilename = "pending.json"

    private var pendingManifestURL: URL {
        recordingsDirectory.appendingPathComponent(Self.pendingManifestFilename)
    }

    private func persistPendingManifest(_ pending: VoiceMessagePendingRecording) {
        let rootStd = recordingsDirectory.standardizedFileURL
        let sessionStd = pending.sessionDirectory.standardizedFileURL
        guard sessionStd != rootStd,
              sessionStd.deletingLastPathComponent().standardizedFileURL == rootStd else {
            return
        }
        let targetKind: String
        switch pending.target {
        case .bot: targetKind = "bot"
        case .group: targetKind = "group"
        }
        let manifest = PendingManifest(
            targetKind: targetKind,
            targetID: pending.target.conversationID,
            sessionDirectoryName: sessionStd.lastPathComponent,
            audioFileNames: pending.audioURLs.map(\.lastPathComponent),
            durationSeconds: pending.durationSeconds
        )
        do {
            try FileManager.default.createDirectory(at: rootStd, withIntermediateDirectories: true)
            let data = try JSONEncoder().encode(manifest)
            try data.write(to: pendingManifestURL, options: .atomic)
        } catch {
            // Non-fatal: the audio files remain on disk and will be swept cleanly on next launch.
        }
    }

    private func removePendingManifest() {
        try? FileManager.default.removeItem(at: pendingManifestURL)
    }

    /// Startup rule for audio left on disk after a crash or quit:
    /// 1. If a valid `pending.json` manifest exists and all its audio files are present on disk,
    ///    restore it into `.failed(kind: .recoveredAfterRestart, pending:)` so the user can Retry or Discard.
    /// 2. Remove any other leftover session directories or loose audio files (e.g., from a crash mid-recording).
    ///    If unfinished audio files were deleted and nothing was restored, show a dismissible notice.
    private func reconcileLeftoverRecordings() {
        let fm = FileManager.default
        let rootStd = recordingsDirectory.standardizedFileURL
        guard fm.fileExists(atPath: rootStd.path) else { return }

        let restoredPending = loadValidPendingFromManifest(rootStd: rootStd, fm: fm)
        let keptSessionDir = restoredPending?.sessionDirectory.standardizedFileURL
        let manifestStd = pendingManifestURL.standardizedFileURL
        if restoredPending == nil, fm.fileExists(atPath: manifestStd.path) {
            try? fm.removeItem(at: manifestStd)
        }

        var removedUnfinishedAudio = false
        if let entries = try? fm.contentsOfDirectory(
            at: rootStd,
            includingPropertiesForKeys: [.isDirectoryKey, .fileSizeKey],
            options: [.skipsHiddenFiles]
        ) {
            for entry in entries {
                let entryStd = entry.standardizedFileURL
                if restoredPending != nil, entryStd == manifestStd || entryStd == keptSessionDir {
                    continue
                }
                if Self.containsNonEmptyAudio(at: entryStd, fm: fm) {
                    removedUnfinishedAudio = true
                }
                try? fm.removeItem(at: entryStd)
            }
        }

        if let restoredPending {
            elapsedSeconds = restoredPending.durationSeconds
            state = .failed(kind: .recoveredAfterRestart, pending: restoredPending)
        } else if removedUnfinishedAudio {
            elapsedSeconds = 0
            state = .failed(kind: .discardedInterruptedRecording, pending: nil)
        }
    }

    private func loadValidPendingFromManifest(rootStd: URL, fm: FileManager) -> VoiceMessagePendingRecording? {
        guard let data = try? Data(contentsOf: pendingManifestURL),
              let manifest = try? JSONDecoder().decode(PendingManifest.self, from: data),
              Self.isSafeSingleComponent(manifest.sessionDirectoryName) else {
            return nil
        }

        let target: VoiceMessageTarget
        switch manifest.targetKind {
        case "bot": target = .bot(manifest.targetID)
        case "group": target = .group(manifest.targetID)
        default: return nil
        }

        let sessionDir = rootStd.appendingPathComponent(manifest.sessionDirectoryName, isDirectory: true).standardizedFileURL
        guard sessionDir.path.hasPrefix(rootStd.path + "/") else { return nil }

        var urls: [URL] = []
        if manifest.audioFileNames.isEmpty {
            // Interrupted before the recording was finished. Prefer the raw capture: an export may be cut short.
            let raw = sessionDir.appendingPathComponent("capture.caf").standardizedFileURL
            if Self.containsNonEmptyAudio(at: raw, fm: fm) {
                urls = [raw]
            } else if let recovered = Self.recoverAudioFiles(in: sessionDir) {
                urls = recovered
            } else {
                return nil
            }
        }
        for fileName in manifest.audioFileNames {
            guard Self.isSafeSingleComponent(fileName) else { return nil }
            let url = sessionDir.appendingPathComponent(fileName).standardizedFileURL
            guard url.path.hasPrefix(sessionDir.path + "/") else { return nil }
            let vals = try? url.resourceValues(forKeys: [.isDirectoryKey, .fileSizeKey])
            guard vals?.isDirectory != true, (vals?.fileSize ?? 0) > 0 else { return nil }
            urls.append(url)
        }

        return VoiceMessagePendingRecording(
            target: target,
            audioURLs: urls,
            sessionDirectory: sessionDir,
            durationSeconds: max(0, manifest.durationSeconds)
        )
    }

    private static func isSafeSingleComponent(_ name: String) -> Bool {
        !name.isEmpty && name != "." && name != ".." && !name.contains("/") && !name.contains("\\")
    }

    private static func containsNonEmptyAudio(at url: URL, fm: FileManager) -> Bool {
        let audioExts: Set<String> = ["m4a", "wav", "caf"]
        let vals = try? url.resourceValues(forKeys: [.isDirectoryKey, .fileSizeKey])
        if vals?.isDirectory == true {
            guard let children = try? fm.contentsOfDirectory(
                at: url,
                includingPropertiesForKeys: [.isDirectoryKey, .fileSizeKey],
                options: [.skipsHiddenFiles]
            ) else {
                return false
            }
            return children.contains { containsNonEmptyAudio(at: $0, fm: fm) }
        }
        return audioExts.contains(url.pathExtension.lowercased()) && (vals?.fileSize ?? 0) > 0
    }

    private func startTimer() {
        stopTimer()
        timerTask = Task { @MainActor [weak self] in
            while !Task.isCancelled {
                try? await Task.sleep(for: .milliseconds(250))
                guard let self, let started = self.startedAt, self.state.isRecording else { break }
                let elapsed = max(0, self.now().timeIntervalSince(started))
                self.elapsedSeconds = min(elapsed, self.maxRecordingDuration)
                if elapsed >= self.maxRecordingDuration {
                    Task { @MainActor [weak self] in
                        await self?.sendRecording()
                    }
                    break
                }
            }
        }
    }

    private func stopTimer() {
        timerTask?.cancel()
        timerTask = nil
    }
}
