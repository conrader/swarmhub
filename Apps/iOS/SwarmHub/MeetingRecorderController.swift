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
    private(set) var uploadingPendingIDs: Set<UUID> = []
    private(set) var resumeErrorMessage: String? = nil
    private(set) var recentMeetings: [RecentMeetingItem] = []
    private(set) var isLoadingRecent: Bool = false
    private(set) var recentMeetingsError: String? = nil

    @ObservationIgnored private let capture: any MeetingAudioCaptureProviding
    @ObservationIgnored private let uploader: any MeetingUploading
    @ObservationIgnored let pendingStore: PendingMeetingStore
    @ObservationIgnored private let now: () -> Date
    @ObservationIgnored private var timerTask: Task<Void, Never>?
    @ObservationIgnored private var activeQuoteToken: UUID?
    @ObservationIgnored private var recordingStartedAt: Date?
    @ObservationIgnored private var recordingWorkspaceBaseURL: String?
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
    var currentWorkspaceBaseURL: String? { uploader.currentWorkspaceBaseURL() }

    func isWorkspaceMismatch(_ item: MeetingPendingUpload) -> Bool {
        guard let current = currentWorkspaceBaseURL else { return false }
        return item.workspaceBaseURL != current
    }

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
        let intendedWorkspaceBaseURL = currentWorkspaceBaseURL
        activeQuoteToken = nil
        stagedPaidUpload = nil
        lastReceipt = nil
        resumeErrorMessage = nil
        micLevel = 0
        elapsedSeconds = 0
        accumulatedDuration = 0
        liveEstimatedPriceUSD = 0
        recordingWorkspaceBaseURL = intendedWorkspaceBaseURL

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
                        self.resumeErrorMessage = nil
                        self.activeSegmentStartedAt = self.now()
                        self.state = .recording(startedAt: started, paused: false)
                        self.startTimer()
                    }
                },
                unexpectedStopHandler: { [weak self] notice in
                    guard let self else { return }
                    Task { @MainActor [weak self] in
                        await self?.handleUnexpectedCaptureStop(notice: notice)
                    }
                }
            )
            let started = now()
            recordingStartedAt = started
            activeSegmentStartedAt = started
            state = .recording(startedAt: started, paused: false)
            startTimer()
        } catch {
            recordingWorkspaceBaseURL = nil
            state = .failed(error.localizedDescription)
        }
    }

    func pauseRecording() {
        guard case .recording(let started, false) = state else { return }
        resumeErrorMessage = nil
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
            resumeErrorMessage = nil
            activeSegmentStartedAt = now()
            state = .recording(startedAt: started, paused: false)
            startTimer()
        } catch {
            state = .recording(startedAt: started, paused: true)
            resumeErrorMessage = "Could not resume recording: \(error.localizedDescription) You can retry Resume, or Stop to save what was recorded."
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
        let boundWorkspaceBaseURL = recordingWorkspaceBaseURL
        let resolvedTitle = Self.resolvedTitle(meetingTitle, startedAt: started)

        micLevel = 0
        resumeErrorMessage = nil
        state = .processing(.preparing)

        do {
            let stopResult = try await capture.stopCapture()
            recordingStartedAt = nil
            recordingWorkspaceBaseURL = nil
            let duration = max(stopResult.durationSeconds, fallbackDuration)
            elapsedSeconds = duration
            let pending = try enqueuePreparedRecording(
                title: resolvedTitle,
                startedAt: started,
                durationSeconds: duration,
                visibility: currentVisibility,
                engine: currentEngine,
                diarize: currentDiarize,
                sessionDirectory: stopResult.sessionDirectory,
                chunkURLs: stopResult.chunkURLs,
                workspaceBaseURL: boundWorkspaceBaseURL
            )
            await finalizeAfterEnqueue(pending)
        } catch {
            recordingStartedAt = nil
            recordingWorkspaceBaseURL = nil
            state = .failed(error.localizedDescription)
        }
    }

    func cancelRecording() async {
        activeQuoteToken = nil
        stopTimer()
        capture.cancelCapture()
        recordingStartedAt = nil
        recordingWorkspaceBaseURL = nil
        activeSegmentStartedAt = nil
        accumulatedDuration = 0
        micLevel = 0
        elapsedSeconds = 0
        liveEstimatedPriceUSD = 0
        stagedPaidUpload = nil
        resumeErrorMessage = nil
        state = .idle
    }

    func importAudioFile(from pickedURL: URL) async {
        guard !state.isBusy else { return }
        let boundWorkspaceBaseURL = currentWorkspaceBaseURL
        activeQuoteToken = nil
        stagedPaidUpload = nil
        lastReceipt = nil
        resumeErrorMessage = nil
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

            let pending = try enqueuePreparedRecording(
                title: resolvedTitle,
                startedAt: importedAt,
                durationSeconds: prepared.durationSeconds,
                visibility: currentVisibility,
                engine: currentEngine,
                diarize: currentDiarize,
                sessionDirectory: sessionDir,
                chunkURLs: prepared.chunkURLs,
                workspaceBaseURL: boundWorkspaceBaseURL
            )
            await finalizeAfterEnqueue(pending)
        } catch {
            if !FileManager.default.fileExists(atPath: sessionDir.path) || pendingStore.loadAll().allSatisfy({ $0.sessionDirectoryPath != sessionDir.path }) {
                try? FileManager.default.removeItem(at: sessionDir)
            }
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
            workspaceBaseURL: staged.workspaceBaseURL,
            lastError: nil
        )
        do {
            try pendingStore.enqueue(localItem)
            pendingUploads = pendingStore.loadAll()
        } catch {
            state = .failed("Could not save pending upload changes: \(error.localizedDescription)")
            return
        }
        await uploadPendingItem(localItem)
    }

    func saveStagedUploadForLater() {
        guard stagedPaidUpload != nil else { return }
        stagedPaidUpload = nil
        state = .idle
    }

    func retryPendingUploads() async {
        guard !state.isBusy else { return }
        let items = pendingStore.loadAll()
        guard !items.isEmpty else { return }
        guard let currentWorkspace = currentWorkspaceBaseURL else {
            state = .failed(MeetingUploadError.workspaceNotPaired.localizedDescription)
            return
        }
        guard let matching = items.first(where: { $0.workspaceBaseURL == currentWorkspace }) else {
            state = .failed("Pending recordings are not bound to the current workspace. Confirm destination in Pending Uploads to upload them here.")
            return
        }
        await retryPendingUpload(matching)
    }

    func retryPendingUpload(_ item: MeetingPendingUpload, allowWorkspaceRebind: Bool = false) async {
        guard !state.isBusy else { return }
        guard let currentWorkspace = currentWorkspaceBaseURL else {
            state = .failed(MeetingUploadError.workspaceNotPaired.localizedDescription)
            return
        }
        if !allowWorkspaceRebind, let message = workspaceConfirmationMessage(for: item, currentWorkspace: currentWorkspace) {
            state = .failed(message)
            return
        }

        let chunkURLs = item.chunkPaths.map { URL(fileURLWithPath: $0) }
        let missing = chunkURLs.contains { !FileManager.default.fileExists(atPath: $0.path) }
        if chunkURLs.isEmpty || missing {
            do {
                try pendingStore.remove(id: item.id)
                pendingStore.cleanupRecordingFiles(for: item)
                pendingUploads = pendingStore.loadAll()
                state = .failed("Local audio file for \"\(item.metadata.title)\" is missing and was removed from the queue.")
            } catch {
                state = .failed("Local audio file for \"\(item.metadata.title)\" is missing, and updating the pending queue failed: \(error.localizedDescription)")
            }
            return
        }

        if item.metadata.engine == .deAPI {
            let token = UUID()
            activeQuoteToken = token
            state = .processing(.quoting)
            let quoted = await uploader.quoteMeeting(
                durationSeconds: item.metadata.durationSeconds,
                engine: .deAPI,
                diarize: item.metadata.diarize
            )
            guard activeQuoteToken == token, case .processing(.quoting) = state else { return }
            activeQuoteToken = nil
            liveEstimatedPriceUSD = quoted
            stagedPaidUpload = item
            state = .processing(.awaitingUploadConfirmation(estimatedUSD: quoted))
            return
        }
        await uploadPendingItem(item)
    }

    func bindAndRetryPendingUpload(_ item: MeetingPendingUpload) async {
        guard !state.isBusy else { return }
        guard let currentWorkspace = currentWorkspaceBaseURL else {
            state = .failed(MeetingUploadError.workspaceNotPaired.localizedDescription)
            return
        }
        var rebound = item
        rebound.workspaceBaseURL = currentWorkspace
        rebound.lastError = nil
        do {
            try pendingStore.enqueue(rebound)
            pendingUploads = pendingStore.loadAll()
        } catch {
            state = .failed("Could not bind recording to workspace: \(error.localizedDescription)")
            return
        }
        await retryPendingUpload(rebound, allowWorkspaceRebind: true)
    }

    func updatePendingMetadata(
        id: UUID,
        title: String,
        visibility: MeetingVisibility,
        engine: MeetingTranscriptionEngine,
        diarize: Bool
    ) {
        guard let existing = pendingUploads.first(where: { $0.id == id }) ?? pendingStore.loadAll().first(where: { $0.id == id }) else {
            return
        }
        let clampedTitle = MeetingUploadMetadata.clampTitle(title)
        let resolvedTitle = clampedTitle.isEmpty
            ? Self.resolvedTitle("", startedAt: existing.createdAt)
            : clampedTitle
        let updatedMeta = MeetingUploadMetadata(
            title: resolvedTitle,
            mode: existing.metadata.mode,
            visibility: visibility,
            engine: engine,
            sourceApp: existing.metadata.sourceApp,
            durationSeconds: existing.metadata.durationSeconds,
            startedAt: existing.metadata.startedAt,
            language: existing.metadata.language,
            diarize: engine == .deAPI ? diarize : false,
            participants: existing.metadata.participants,
            micOnlyFallback: existing.metadata.micOnlyFallback,
            clientTranscript: existing.metadata.clientTranscript
        )
        var updated = existing
        updated.metadata = updatedMeta
        updated.lastError = nil
        do {
            try pendingStore.enqueue(updated)
            pendingUploads = pendingStore.loadAll()
        } catch {
            state = .failed("Could not save updated metadata: \(error.localizedDescription)")
        }
    }

    func deletePendingUpload(_ item: MeetingPendingUpload) {
        guard !uploadingPendingIDs.contains(item.id) else { return }
        if stagedPaidUpload?.id == item.id {
            stagedPaidUpload = nil
            state = .idle
        }
        do {
            try pendingStore.remove(id: item.id)
            pendingStore.cleanupRecordingFiles(for: item)
            pendingUploads = pendingStore.loadAll()
        } catch {
            state = .failed("Could not remove recording from queue: \(error.localizedDescription)")
        }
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
        resumeErrorMessage = nil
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
        chunkURLs: [URL],
        workspaceBaseURL: String?,
        participants: [String] = [],
        lastError: String? = nil
    ) throws -> MeetingPendingUpload {
        let iso = ISO8601DateFormatter()
        iso.formatOptions = [.withInternetDateTime]
        let clampedTitle = MeetingUploadMetadata.clampTitle(title)
        let metadata = MeetingUploadMetadata(
            title: clampedTitle.isEmpty ? Self.resolvedTitle("", startedAt: startedAt) : clampedTitle,
            mode: .offline,
            visibility: visibility,
            engine: engine,
            sourceApp: "SwarmHub-iOS",
            durationSeconds: durationSeconds,
            startedAt: iso.string(from: startedAt),
            language: nil,
            diarize: diarize,
            participants: participants,
            micOnlyFallback: false,
            clientTranscript: nil
        )
        let pending = MeetingPendingUpload(
            id: UUID(),
            createdAt: now(),
            metadata: metadata,
            chunkPaths: chunkURLs.map(\.path),
            sessionDirectoryPath: sessionDirectory.path,
            workspaceBaseURL: workspaceBaseURL,
            lastError: lastError
        )
        try pendingStore.enqueue(pending)
        pendingUploads = pendingStore.loadAll()
        return pending
    }

    private func handleUnexpectedCaptureStop(notice: String) async {
        guard state.isRecording else { return }
        freezeAccumulatedDuration()
        stopTimer()
        let started = recordingStartedAt ?? now()
        let fallbackDuration = max(accumulatedDuration, capture.currentDurationSeconds())
        let currentVisibility = visibility
        let currentEngine = engine
        let currentDiarize = diarize
        let boundWorkspaceBaseURL = recordingWorkspaceBaseURL
        let resolvedTitle = Self.resolvedTitle(meetingTitle, startedAt: started)
        micLevel = 0
        resumeErrorMessage = nil
        state = .processing(.preparing)

        do {
            let stopResult = try await capture.stopCapture()
            recordingStartedAt = nil
            recordingWorkspaceBaseURL = nil
            let duration = max(stopResult.durationSeconds, fallbackDuration)
            elapsedSeconds = duration
            _ = try enqueuePreparedRecording(
                title: resolvedTitle,
                startedAt: started,
                durationSeconds: duration,
                visibility: currentVisibility,
                engine: currentEngine,
                diarize: currentDiarize,
                sessionDirectory: stopResult.sessionDirectory,
                chunkURLs: stopResult.chunkURLs,
                workspaceBaseURL: boundWorkspaceBaseURL,
                lastError: notice
            )
            state = .failed("\(notice) Partial recording saved to Pending Uploads.")
        } catch {
            recordingStartedAt = nil
            recordingWorkspaceBaseURL = nil
            state = .failed("\(notice) Could not finalize partial recording: \(error.localizedDescription)")
        }
    }

    private func finalizeAfterEnqueue(_ pending: MeetingPendingUpload) async {
        if pending.metadata.engine == .deAPI {
            let token = UUID()
            activeQuoteToken = token
            state = .processing(.quoting)
            let quoted = await uploader.quoteMeeting(
                durationSeconds: pending.metadata.durationSeconds,
                engine: .deAPI,
                diarize: pending.metadata.diarize
            )
            guard activeQuoteToken == token, case .processing(.quoting) = state else { return }
            activeQuoteToken = nil
            liveEstimatedPriceUSD = quoted
            stagedPaidUpload = pending
            state = .processing(.awaitingUploadConfirmation(estimatedUSD: quoted))
            return
        }
        await uploadPendingItem(pending)
    }

    private func uploadPendingItem(_ item: MeetingPendingUpload) async {
        guard let currentWorkspace = currentWorkspaceBaseURL else {
            var failed = item
            failed.lastError = MeetingUploadError.workspaceNotPaired.localizedDescription
            do {
                try pendingStore.enqueue(failed)
                pendingUploads = pendingStore.loadAll()
                state = .failed("Saved offline for retry. \(MeetingUploadError.workspaceNotPaired.localizedDescription)")
            } catch {
                state = .failed("Upload requires pairing, AND saving offline queue failed: \(error.localizedDescription)")
            }
            return
        }
        if let message = workspaceConfirmationMessage(for: item, currentWorkspace: currentWorkspace) {
            state = .failed(message)
            return
        }

        uploadingPendingIDs.insert(item.id)
        defer { uploadingPendingIDs.remove(item.id) }
        state = .processing(.uploading)
        let urls = item.chunkPaths.map { URL(fileURLWithPath: $0) }
        do {
            let receipt = try await uploader.uploadMeeting(
                metadata: item.metadata,
                chunkURLs: urls,
                expectedWorkspaceBaseURL: item.workspaceBaseURL
            )
            do {
                try pendingStore.remove(id: item.id)
                pendingStore.cleanupRecordingFiles(for: item)
                pendingUploads = pendingStore.loadAll()
            } catch {
                lastReceipt = receipt
                meetingTitle = ""
                state = .failed("Uploaded to workspace, but failed to update pending queue: \(error.localizedDescription)")
                return
            }
            lastReceipt = receipt
            meetingTitle = ""
            state = .completed(receipt)
            if let fresh = try? await uploader.listMeetings() {
                recentMeetings = fresh
                recentMeetingsError = nil
            }
        } catch {
            let errorMessage: String
            let stateMessage: String
            if let rejection = Self.serverRejectionMessage(error) {
                errorMessage = "Rejected by server: \(rejection)"
                stateMessage = "Upload rejected by server: \(rejection). Recording kept locally — edit title/settings or retry."
            } else {
                errorMessage = error.localizedDescription
                stateMessage = "Saved offline for retry. Upload failed: \(error.localizedDescription)"
            }
            guard pendingStore.loadAll().contains(where: { $0.id == item.id }) else {
                state = .failed(stateMessage)
                return
            }
            var failed = item
            failed.lastError = errorMessage
            do {
                try pendingStore.enqueue(failed)
                pendingUploads = pendingStore.loadAll()
                state = .failed(stateMessage)
            } catch let persistError {
                state = .failed("Upload failed (\(errorMessage)) AND failed to save offline queue: \(persistError.localizedDescription)")
            }
        }
    }

    private func workspaceConfirmationMessage(for item: MeetingPendingUpload, currentWorkspace: String) -> String? {
        guard item.workspaceBaseURL != currentWorkspace else { return nil }
        if let expected = item.workspaceBaseURL {
            let mismatch = MeetingUploadError.workspaceMismatch(expected: expected, actual: currentWorkspace).localizedDescription
            return "\(mismatch) Confirm in Pending Uploads to upload here instead."
        }
        return "This recording was captured while unpaired. Confirm destination in Pending Uploads to bind it to \(MeetingWorkspaceIdentity.displayName(for: currentWorkspace))."
    }

    private static func serverRejectionMessage(_ error: Error) -> String? {
        if case WorkspaceAPI.Failure.http(let status, let message) = error, (400..<500).contains(status) {
            return message.isEmpty ? "HTTP \(status) (rejected)" : message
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
        let clamped = MeetingUploadMetadata.clampTitle(raw)
        if !clamped.isEmpty { return clamped }
        let fmt = DateFormatter()
        fmt.locale = Locale(identifier: "en_US_POSIX")
        fmt.dateFormat = "yyyy-MM-dd HH:mm"
        return "Voice Note \(fmt.string(from: startedAt))"
    }

    static func resolvedImportedTitle(_ raw: String, fileStem: String, importedAt: Date) -> String {
        let clamped = MeetingUploadMetadata.clampTitle(raw)
        if !clamped.isEmpty { return clamped }
        let cleanStem = fileStem
            .replacingOccurrences(of: "_", with: " ")
            .replacingOccurrences(of: "-", with: " ")
        let clampedStem = MeetingUploadMetadata.clampTitle(cleanStem)
        if !clampedStem.isEmpty { return clampedStem }
        let fmt = DateFormatter()
        fmt.locale = Locale(identifier: "en_US_POSIX")
        fmt.dateFormat = "yyyy-MM-dd HH:mm"
        return "Imported Audio \(fmt.string(from: importedAt))"
    }
}
