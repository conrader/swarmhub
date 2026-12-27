import Combine
import Foundation

/// Isolated controller for Quick Voice Memo (mono `$0` local speech-to-text into the active bot's draft,
/// falling back cleanly to attaching the `.m4a` audio file when local speech transcription is unavailable).
/// Keeps timer & meter updates isolated away from `AppStore` to preserve v0.8.168 MainActor performance invariants.
@MainActor final class QuickVoiceMemoController: ObservableObject {
    @Published private(set) var state: QuickVoiceMemoState = .idle
    @Published private(set) var isStarting: Bool = false
    @Published private(set) var elapsedSeconds: TimeInterval = 0
    @Published private(set) var micLevel: Float = 0
    @Published private(set) var fallbackNotice: String? = nil
    @Published private(set) var deliveryFailure: QuickVoiceMemoDeliveryFailure? = nil
    @Published private(set) var targetBotID: UUID? = nil

    private let capture: any MeetingAudioCaptureProviding
    private let transcriber: any MeetingTranscribing
    private let recordingsDirectory: URL
    var canStartRecording: @MainActor () -> Bool
    var reserveCapture: @MainActor () -> Bool = { true }
    var releaseCapture: @MainActor () -> Void = {}
    private let now: () -> Date
    private var timerTask: Task<Void, Never>?
    private var startedAt: Date?

    init(
        capture: any MeetingAudioCaptureProviding = LiveMeetingAudioCapture(),
        transcriber: any MeetingTranscribing = AppleLocalMeetingTranscriber(),
        recordingsDirectory: URL,
        canStartRecording: @escaping @MainActor () -> Bool = { true },
        now: @escaping () -> Date = Date.init
    ) {
        self.capture = capture
        self.transcriber = transcriber
        self.recordingsDirectory = recordingsDirectory
        self.canStartRecording = canStartRecording
        self.now = now
    }

    var isRecording: Bool { state.isRecording }
    var isBusy: Bool { state.isBusy || isStarting }
    var formattedElapsed: String { MeetingTimeFormatter.format(elapsedSeconds) }

    func startRecording(targetBotID: UUID? = nil) async {
        guard !isBusy else { return }
        guard canStartRecording(), reserveCapture() else {
            state = .failed("Meeting recording is currently active.")
            return
        }

        self.targetBotID = targetBotID
        isStarting = true
        defer { isStarting = false }
        fallbackNotice = nil
        deliveryFailure = nil
        micLevel = 0
        elapsedSeconds = 0

        do {
            _ = try await capture.startCapture(
                mode: .offline,
                recordingsDirectory: recordingsDirectory
            ) { [weak self] levels in
                Task { @MainActor [weak self] in
                    guard let self, self.state.isRecording else { return }
                    self.micLevel = levels.mic
                }
            }
            let started = now()
            startedAt = started
            state = .recording(startedAt: started)
            startTimer()
        } catch {
            self.targetBotID = nil
            releaseCapture()
            state = .failed(error.localizedDescription)
        }
    }

    @discardableResult
    func stopRecording() async -> QuickVoiceMemoResult? {
        guard state.isRecording else { return nil }
        defer { releaseCapture() }
        stopTimer()
        let activeStart = startedAt ?? now()
        let resolvedTargetBotID = targetBotID
        startedAt = nil
        targetBotID = nil
        micLevel = 0
        deliveryFailure = nil
        state = .transcribing

        do {
            let stopResult = try await capture.stopCapture()
            let duration = max(stopResult.durationSeconds, max(0, now().timeIntervalSince(activeStart)))
            elapsedSeconds = duration

            let speechInputURL = stopResult.leftChannelURL ?? stopResult.rawAudioURL
            let clientTranscript = await transcriber.transcribeLocal(
                leftChannelURL: speechInputURL,
                rightChannelURL: nil,
                mode: .offline,
                locale: Locale.current,
                userName: GroupRouting.defaultUserName // The memo keeps only the text, never the speaker.
            )

            let transcript = Self.formatTranscript(from: clientTranscript)
            let allAudioURLs = stopResult.chunkURLs.isEmpty ? [stopResult.rawAudioURL] : stopResult.chunkURLs
            let audioURL = allAudioURLs.first ?? stopResult.rawAudioURL
            if transcript == nil {
                if allAudioURLs.count > 1 {
                    fallbackNotice = "Local transcription unavailable — attaching \(allAudioURLs.count) voice memo chunks (.m4a)."
                } else {
                    fallbackNotice = "Local transcription unavailable — attached voice memo (.m4a)."
                }
            } else {
                fallbackNotice = nil
            }

            let result = QuickVoiceMemoResult(
                transcript: transcript,
                audioURL: audioURL,
                audioURLs: allAudioURLs,
                durationSeconds: duration,
                sessionDirectory: stopResult.sessionDirectory,
                targetBotID: resolvedTargetBotID
            )
            state = .ready(result)
            return result
        } catch {
            state = .failed(error.localizedDescription)
            return nil
        }
    }

    func cancelRecording() async {
        isStarting = false
        stopTimer()
        startedAt = nil
        targetBotID = nil
        await capture.cancelCapture()
        releaseCapture()
        micLevel = 0
        elapsedSeconds = 0
        fallbackNotice = nil
        deliveryFailure = nil
        state = .idle
    }

    func reportDeliveryFailure(_ message: String, result: QuickVoiceMemoResult? = nil) {
        fallbackNotice = message
        if let result {
            deliveryFailure = QuickVoiceMemoDeliveryFailure(message: message, result: result)
        }
    }

    func clearDeliveryFailure() {
        deliveryFailure = nil
        fallbackNotice = nil
    }

    func dismissStatus(cleanupFiles: Bool = true) {
        if cleanupFiles {
            if case .ready(let result) = state {
                cleanupSession(result)
            } else if let failure = deliveryFailure {
                cleanupSession(failure.result)
            }
        }
        if !state.isBusy {
            state = .idle
            elapsedSeconds = 0
            micLevel = 0
            targetBotID = nil
        }
        deliveryFailure = nil
        fallbackNotice = nil
    }

    func cleanupSession(_ result: QuickVoiceMemoResult) {
        let dirStd = result.sessionDirectory.standardizedFileURL
        let rootStd = recordingsDirectory.standardizedFileURL
        if dirStd != rootStd {
            try? FileManager.default.removeItem(at: dirStd)
        }
    }

    static func formatTranscript(from clientTranscript: MeetingClientTranscript?) -> String? {
        guard let segments = clientTranscript?.segments, !segments.isEmpty else { return nil }
        let parts = segments
            .map { $0.text.trimmingCharacters(in: .whitespacesAndNewlines) }
            .filter { !$0.isEmpty }
        guard !parts.isEmpty else { return nil }
        return parts.joined(separator: " ")
    }

    private func startTimer() {
        stopTimer()
        timerTask = Task { @MainActor [weak self] in
            while !Task.isCancelled {
                try? await Task.sleep(for: .milliseconds(250))
                guard let self, let started = self.startedAt, self.state.isRecording else { break }
                self.elapsedSeconds = max(0, self.now().timeIntervalSince(started))
            }
        }
    }

    private func stopTimer() {
        timerTask?.cancel()
        timerTask = nil
    }
}
