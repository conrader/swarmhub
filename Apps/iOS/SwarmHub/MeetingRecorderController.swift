import Foundation
import Observation

@Observable
@MainActor
final class MeetingRecorderController {
    var visibility: MeetingVisibility = .work
    var engine: MeetingTranscriptionEngine = .local
    var diarize: Bool = true
    var meetingTitle: String = ""

    private(set) var state: MeetingRecorderState = .idle
    private(set) var elapsedSeconds: TimeInterval = 0
    private(set) var micLevel: Float = 0
    private(set) var liveEstimatedPriceUSD: Double = 0
    private(set) var lastReceipt: MeetingUploadReceipt? = nil
    private(set) var pendingUploads: [MeetingPendingUpload] = []
    private(set) var stagedPaidUpload: MeetingPendingUpload? = nil
    private(set) var recentMeetings: [RecentMeetingItem] = []
    private(set) var isLoadingRecent: Bool = false
    private(set) var recentMeetingsError: String? = nil

    @ObservationIgnored private let capture: any MeetingAudioCaptureProviding
    @ObservationIgnored private let uploader: any MeetingUploading
    @ObservationIgnored let pendingStore: PendingMeetingStore
    @ObservationIgnored private let now: () -> Date
    @ObservationIgnored private var timerTask: Task<Void, Never>?
    @ObservationIgnored private var recordingStartedAt: Date?
    @ObservationIgnored private var activeSegmentStartedAt: Date?
    @ObservationIgnored private var accumulatedDuration: TimeInterval = 0

    init(
        capture: (any MeetingAudioCaptureProviding)? = nil,
        uploader: any MeetingUploading,
        recordingsDirectory: URL = PendingMeetingStore.defaultDirectory(),
        now: @escaping () -> Date = Date.init
    ) {
        self.capture = capture ?? IOSMeetingAudioCapture()
        self.uploader = uploader
        self.pendingStore = PendingMeetingStore(rootDirectory: recordingsDirectory)
        self.now = now
        self.pendingUploads = pendingStore.loadAll()
    }

    var isRecording: Bool { state.isRecording }
    var isPaused: Bool { state.isPaused }
    var formattedElapsed: String { MeetingTimeFormatter.format(elapsedSeconds) }

    var preUploadPriceText: String {
        guard engine == .deAPI else { return "$0.00 (local / server default)" }
        let previewSeconds = elapsedSeconds > 0 ? elapsedSeconds : 3600
        let prefix = elapsedSeconds > 0 ? "Est. cost: " : "Est. rate: "
        let suffix = elapsedSeconds > 0 ? "" : "/h"
        let formatted = MeetingPriceEstimate.formattedPrice(
            durationSeconds: previewSeconds,
            engine: .deAPI,
            diarize: diarize
        )
        return "\(prefix)\(formatted)\(suffix)"
    }

    func reloadPendingFromDisk() {
        pendingUploads = pendingStore.loadAll()
    }

    func startRecording() async {
        guard !state.isBusy else { return }
        stagedPaidUpload = nil
        lastReceipt = nil
        micLevel = 0
        elapsedSeconds = 0
        accumulatedDuration = 0
        liveEstimatedPriceUSD = 0

        do {
            try await capture.startCapture(
                recordingsDirectory: pendingStore.rootDirectory,
                levelHandler: { [weak self] level in
                    guard let self, self.state.isRecording, !self.state.isPaused else { return }
                    self.micLevel = level
                },
                interruptionHandler: { [weak self] interrupted in
                    guard let self, case .recording(let started, _) = self.state else { return }
                    if interrupted {
                        self.freezeAccumulatedDuration()
                        self.stopTimer()
                        self.micLevel = 0
                        self.state = .recording(startedAt: started, paused: true)
                    } else {
                        self.activeSegmentStartedAt = self.now()
                        self.state = .recording(startedAt: started, paused: false)
                        self.startTimer()
                    }
                }
            )
            let started = now()
            recordingStartedAt = started
            activeSegmentStartedAt = started
            state = .recording(startedAt: started, paused: false)
            startTimer()
        } catch {
            state = .failed(error.localizedDescription)
        }
    }

    func pauseRecording() {
        guard case .recording(let started, false) = state else { return }
        freezeAccumulatedDuration()
        stopTimer()
        capture.pauseCapture()
        micLevel = 0
        state = .recording(startedAt: started, paused: true)
    }

    func resumeRecording() {
        guard case .recording(let started, true) = state else { return }
        do {
            try capture.resumeCapture()
            activeSegmentStartedAt = now()
            state = .recording(startedAt: started, paused: false)
            startTimer()
        } catch {
            state = .failed(error.localizedDescription)
        }
    }

    func stopRecording() async {
        guard state.isRecording else { return }
        freezeAccumulatedDuration()
        stopTimer()
        let started = recordingStartedAt ?? now()
        let fallbackDuration = max(accumulatedDuration, capture.currentDurationSeconds())
        let currentVisibility = visibility
        let currentEngine = engine
        let currentDiarize = diarize
        let resolvedTitle = Self.resolvedTitle(meetingTitle, startedAt: started)

        micLevel = 0
        state = .processing(.preparing)

        do {
            let stopResult = try await capture.stopCapture()
            let duration = max(stopResult.durationSeconds, fallbackDuration)
            elapsedSeconds = duration
            let pending = enqueuePreparedRecording(
                title: resolvedTitle,
                startedAt: started,
                durationSeconds: duration,
                visibility: currentVisibility,
                engine: currentEngine,
                diarize: currentDiarize,
                sessionDirectory: stopResult.sessionDirectory,
                chunkURLs: stopResult.chunkURLs
            )
            await finalizeAfterEnqueue(pending)
        } catch {
            state = .failed(error.localizedDescription)
        }
    }

    func cancelRecording() async {
        stopTimer()
        capture.cancelCapture()
        recordingStartedAt = nil
        activeSegmentStartedAt = nil
        accumulatedDuration = 0
        micLevel = 0
        elapsedSeconds = 0
        liveEstimatedPriceUSD = 0
        stagedPaidUpload = nil
        state = .idle
    }

    func importAudioFile(from pickedURL: URL) async {
        guard !state.isBusy else { return }
        stagedPaidUpload = nil
        lastReceipt = nil
        let currentVisibility = visibility
        let currentEngine = engine
        let currentDiarize = diarize
        let importedAt = now()
        let sessionDir = pendingStore.rootDirectory.appendingPathComponent(UUID().uuidString, isDirectory: true)

        state = .processing(.preparing)

        let accessGranted = pickedURL.startAccessingSecurityScopedResource()
        defer {
            if accessGranted {
                pickedURL.stopAccessingSecurityScopedResource()
            }
        }

        do {
            let prepared = try await Task.detached(priority: .userInitiated) {
                try MeetingAudioChunker.prepareUploadChunks(from: pickedURL, into: sessionDir)
            }.value

            let stem = pickedURL.deletingPathExtension().lastPathComponent
            let resolvedTitle = Self.resolvedImportedTitle(meetingTitle, fileStem: stem, importedAt: importedAt)
            elapsedSeconds = prepared.durationSeconds

            let pending = enqueuePreparedRecording(
                title: resolvedTitle,
                startedAt: importedAt,
                durationSeconds: prepared.durationSeconds,
                visibility: currentVisibility,
                engine: currentEngine,
                diarize: currentDiarize,
                sessionDirectory: sessionDir,
                chunkURLs: prepared.chunkURLs
            )
            await finalizeAfterEnqueue(pending)
        } catch {
            try? FileManager.default.removeItem(at: sessionDir)
            state = .failed(error.localizedDescription)
        }
    }

    func confirmStagedUpload() async {
        guard let staged = stagedPaidUpload else { return }
        stagedPaidUpload = nil
        await uploadPendingItem(staged)
    }

    func switchStagedUploadToLocal() async {
        guard let staged = stagedPaidUpload else { return }
        stagedPaidUpload = nil
        let updatedMeta = MeetingUploadMetadata(
            title: staged.metadata.title,
            mode: staged.metadata.mode,
            visibility: staged.metadata.visibility,
            engine: .local,
            sourceApp: staged.metadata.sourceApp,
            durationSeconds: staged.metadata.durationSeconds,
            startedAt: staged.metadata.startedAt,
            language: staged.metadata.language,
            diarize: false,
            participants: staged.metadata.participants,
            micOnlyFallback: staged.metadata.micOnlyFallback,
            clientTranscript: staged.metadata.clientTranscript
        )
        let localItem = MeetingPendingUpload(
            id: staged.id,
            createdAt: staged.createdAt,
            metadata: updatedMeta,
            chunkPaths: staged.chunkPaths,
            sessionDirectoryPath: staged.sessionDirectoryPath,
            lastError: nil
        )
        pendingStore.enqueue(localItem)
        pendingUploads = pendingStore.loadAll()
        await uploadPendingItem(localItem)
    }

    func saveStagedUploadForLater() {
        guard stagedPaidUpload != nil else { return }
        stagedPaidUpload = nil
        state = .idle
    }

    func retryPendingUploads() async {
        guard let first = pendingStore.loadAll().first else { return }
        await retryPendingUpload(first)
    }

    func retryPendingUpload(_ item: MeetingPendingUpload) async {
        guard !state.isBusy else { return }
        let chunkURLs = item.chunkPaths.map { URL(fileURLWithPath: $0) }
        let missing = chunkURLs.contains { !FileManager.default.fileExists(atPath: $0.path) }
        if chunkURLs.isEmpty || missing {
            pendingStore.remove(id: item.id)
            pendingStore.cleanupRecordingFiles(for: item)
            pendingUploads = pendingStore.loadAll()
            state = .failed("Local audio file for \"\(item.metadata.title)\" is missing and was removed from the queue.")
            return
        }

        if item.metadata.engine == .deAPI {
            let quoted = await uploader.quoteMeeting(
                durationSeconds: item.metadata.durationSeconds,
                engine: .deAPI,
                diarize: item.metadata.diarize
            )
            liveEstimatedPriceUSD = quoted
            stagedPaidUpload = item
            state = .processing(.awaitingUploadConfirmation(estimatedUSD: quoted))
            return
        }
        await uploadPendingItem(item)
    }

    func deletePendingUpload(_ item: MeetingPendingUpload) {
        if stagedPaidUpload?.id == item.id {
            stagedPaidUpload = nil
            state = .idle
        }
        pendingStore.remove(id: item.id)
        pendingStore.cleanupRecordingFiles(for: item)
        pendingUploads = pendingStore.loadAll()
    }

    func refreshRecentMeetings() async {
        guard !isLoadingRecent else { return }
        isLoadingRecent = true
        defer { isLoadingRecent = false }
        do {
            recentMeetings = try await uploader.listMeetings()
            recentMeetingsError = nil
        } catch {
            recentMeetingsError = error.localizedDescription
        }
    }

    func dismissStatus() {
        if case .completed = state { state = .idle }
        if case .failed = state { state = .idle }
    }

    private func enqueuePreparedRecording(
        title: String,
        startedAt: Date,
        durationSeconds: TimeInterval,
        visibility: MeetingVisibility,
        engine: MeetingTranscriptionEngine,
        diarize: Bool,
        sessionDirectory: URL,
        chunkURLs: [URL]
    ) -> MeetingPendingUpload {
        let iso = ISO8601DateFormatter()
        iso.formatOptions = [.withInternetDateTime]
        let metadata = MeetingUploadMetadata(
            title: title,
            mode: .offline,
            visibility: visibility,
            engine: engine,
            sourceApp: "SwarmHub-iOS",
            durationSeconds: durationSeconds,
            startedAt: iso.string(from: startedAt),
            language: nil,
            diarize: diarize,
            participants: ["Konrad"],
            micOnlyFallback: false,
            clientTranscript: nil
        )
        let pending = MeetingPendingUpload(
            id: UUID(),
            createdAt: now(),
            metadata: metadata,
            chunkPaths: chunkURLs.map(\.path),
            sessionDirectoryPath: sessionDirectory.path,
            lastError: nil
        )
        pendingStore.enqueue(pending)
        pendingUploads = pendingStore.loadAll()
        return pending
    }

    private func finalizeAfterEnqueue(_ pending: MeetingPendingUpload) async {
        if pending.metadata.engine == .deAPI {
            let quoted = await uploader.quoteMeeting(
                durationSeconds: pending.metadata.durationSeconds,
                engine: .deAPI,
                diarize: pending.metadata.diarize
            )
            liveEstimatedPriceUSD = quoted
            stagedPaidUpload = pending
            state = .processing(.awaitingUploadConfirmation(estimatedUSD: quoted))
            return
        }
        await uploadPendingItem(pending)
    }

    private func uploadPendingItem(_ item: MeetingPendingUpload) async {
        state = .processing(.uploading)
        let urls = item.chunkPaths.map { URL(fileURLWithPath: $0) }
        do {
            let receipt = try await uploader.uploadMeeting(metadata: item.metadata, chunkURLs: urls)
            pendingStore.remove(id: item.id)
            pendingStore.cleanupRecordingFiles(for: item)
            pendingUploads = pendingStore.loadAll()
            lastReceipt = receipt
            meetingTitle = ""
            state = .completed(receipt)
            if let fresh = try? await uploader.listMeetings() {
                recentMeetings = fresh
                recentMeetingsError = nil
            }
        } catch {
            if let rejection = Self.nonRetryableRejectionMessage(error) {
                pendingStore.remove(id: item.id)
                pendingStore.cleanupRecordingFiles(for: item)
                pendingUploads = pendingStore.loadAll()
                state = .failed("Upload rejected by server (not queued for retry): \(rejection)")
                return
            }
            var failed = item
            failed.lastError = error.localizedDescription
            pendingStore.enqueue(failed)
            pendingUploads = pendingStore.loadAll()
            state = .failed("Saved offline for retry. Upload failed: \(error.localizedDescription)")
        }
    }

    private static func nonRetryableRejectionMessage(_ error: Error) -> String? {
        if case WorkspaceAPI.Failure.http(let status, let message) = error, status == 422 {
            return message.isEmpty ? "HTTP 422 (rejected)" : message
        }
        return nil
    }

    private func freezeAccumulatedDuration() {
        if let segmentStart = activeSegmentStartedAt {
            accumulatedDuration += max(0, now().timeIntervalSince(segmentStart))
            activeSegmentStartedAt = nil
        }
        elapsedSeconds = max(elapsedSeconds, accumulatedDuration)
    }

    private func startTimer() {
        stopTimer()
        timerTask = Task { @MainActor [weak self] in
            while !Task.isCancelled {
                try? await Task.sleep(for: .milliseconds(250))
                guard let self, case .recording(_, false) = self.state else { break }
                let segmentDelta = self.activeSegmentStartedAt.map { max(0, self.now().timeIntervalSince($0)) } ?? 0
                let total = max(self.accumulatedDuration + segmentDelta, self.capture.currentDurationSeconds())
                self.elapsedSeconds = total
                self.liveEstimatedPriceUSD = MeetingPriceEstimate.estimatedUSD(
                    durationSeconds: total,
                    engine: self.engine,
                    diarize: self.diarize
                )
            }
        }
    }

    private func stopTimer() {
        timerTask?.cancel()
        timerTask = nil
    }

    static func resolvedTitle(_ raw: String, startedAt: Date) -> String {
        let trimmed = raw.trimmingCharacters(in: .whitespacesAndNewlines)
        if !trimmed.isEmpty { return String(trimmed.prefix(160)) }
        let fmt = DateFormatter()
        fmt.locale = Locale(identifier: "en_US_POSIX")
        fmt.dateFormat = "yyyy-MM-dd HH:mm"
        return "Voice Note \(fmt.string(from: startedAt))"
    }

    static func resolvedImportedTitle(_ raw: String, fileStem: String, importedAt: Date) -> String {
        let trimmed = raw.trimmingCharacters(in: .whitespacesAndNewlines)
        if !trimmed.isEmpty { return String(trimmed.prefix(160)) }
        let cleanStem = fileStem
            .replacingOccurrences(of: "_", with: " ")
            .replacingOccurrences(of: "-", with: " ")
            .trimmingCharacters(in: .whitespacesAndNewlines)
        if !cleanStem.isEmpty { return String(cleanStem.prefix(160)) }
        let fmt = DateFormatter()
        fmt.locale = Locale(identifier: "en_US_POSIX")
        fmt.dateFormat = "yyyy-MM-dd HH:mm"
        return "Imported Audio \(fmt.string(from: importedAt))"
    }
}
