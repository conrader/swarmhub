import AVFoundation
import Combine
import Foundation

/// Owns the full Meeting & Call Recorder lifecycle, live timer, live dual-channel audio meters,
/// pre-upload deAPI pricing estimate, local `$0` transcription, and offline-resilient upload queue.
@MainActor final class MeetingRecorderController: ObservableObject {
    private enum CaptureOwner {
        case meeting
        case voiceMemo
        case voiceMessage
    }

    @Published var mode: MeetingCaptureMode = .call
    @Published var visibility: MeetingVisibility = .work
    @Published var engine: MeetingTranscriptionEngine = .local
    @Published var diarize: Bool = true
    @Published var meetingTitle: String = ""
    @Published var sourceApp: String = ""

    @Published private(set) var state: MeetingRecorderState = .idle
    @Published private(set) var isStartingCapture: Bool = false
    @Published private(set) var elapsedSeconds: TimeInterval = 0
    @Published private(set) var micLevel: Float = 0
    @Published private(set) var systemLevel: Float = 0
    @Published private(set) var fallbackNotice: String? = nil
    @Published private(set) var liveEstimatedPriceUSD: Double = 0
    @Published private(set) var lastReceipt: MeetingUploadReceipt? = nil
    @Published private(set) var pendingUploads: [MeetingPendingUpload] = []
    @Published private(set) var orphanRecordings: [MeetingOrphanRecording] = []
    @Published private(set) var recentMeetings: [MeetingRemoteSummary] = []
    @Published private(set) var isLoadingRecentMeetings: Bool = false
    @Published private(set) var recentMeetingsError: String? = nil
    @Published private(set) var activeProcessingPendingIDs: Set<UUID> = []
    @Published private(set) var activeProcessingOrphanIDs: Set<String> = []

    /// Staged paid upload waiting for explicit user click after seeing the price estimate.
    @Published private(set) var stagedPaidUpload: MeetingPendingUpload? = nil

    /// Isolated Quick Voice Memo controller (keeps memo timer/levels off `AppStore`).
    let voiceMemo: QuickVoiceMemoController

    private let capture: any MeetingAudioCaptureProviding
    private let transcriber: any MeetingTranscribing
    private let uploader: any MeetingUploading
    private let pendingStore: PendingMeetingStore
    private let now: () -> Date
    private let configuredUserName: @MainActor () -> String
    private var timerTask: Task<Void, Never>?
    private var recordingStartedAt: Date?
    private var activeMicOnlyFallback = false
    private var activeCaptureOwner: CaptureOwner? = nil
    private var cachedReceiptSummariesByMeetingID: [String: MeetingRemoteSummary] = [:]
    private var processingSessionDirectories: Set<URL> = []
    private var activeQuoteToken: UUID? = nil

    init(
        capture: any MeetingAudioCaptureProviding = LiveMeetingAudioCapture(),
        transcriber: any MeetingTranscribing = AppleLocalMeetingTranscriber(),
        uploader: any MeetingUploading,
        recordingsDirectory: URL = PendingMeetingStore.defaultDirectory(),
        now: @escaping () -> Date = Date.init,
        userName: @escaping @MainActor () -> String = { GroupRouting.defaultUserName }
    ) {
        self.capture = capture
        self.transcriber = transcriber
        self.uploader = uploader
        self.pendingStore = PendingMeetingStore(rootDirectory: recordingsDirectory)
        self.now = now
        self.configuredUserName = userName
        self.voiceMemo = QuickVoiceMemoController(
            capture: capture,
            transcriber: transcriber,
            recordingsDirectory: recordingsDirectory.appendingPathComponent("voice-memos", isDirectory: true),
            now: now
        )
        self.voiceMemo.canStartRecording = { [weak self] in
            guard let self else { return false }
            return !self.isBusy && self.activeCaptureOwner == nil
        }
        self.voiceMemo.reserveCapture = { [weak self] in
            guard let self, !self.isBusy, self.activeCaptureOwner == nil else { return false }
            self.activeCaptureOwner = .voiceMemo
            return true
        }
        self.voiceMemo.releaseCapture = { [weak self] in
            if self?.activeCaptureOwner == .voiceMemo {
                self?.activeCaptureOwner = nil
            }
        }
        self.refreshLocalRecordings()
    }

    /// The person's "Your name", read at each use so a change in Settings applies to the next recording. It is the first
    /// participant (the server takes that one as the person) and the speaker of the microphone channel.
    var userName: String { configuredUserName() }

    var isRecording: Bool { state.isRecording }
    var isBusy: Bool { state.isBusy || isStartingCapture }
    var isMeetingRecordingActive: Bool { isBusy || activeCaptureOwner == .meeting }

    func reserveVoiceMessageCapture() -> Bool {
        guard !isBusy, !voiceMemo.isBusy, activeCaptureOwner == nil else { return false }
        activeCaptureOwner = .voiceMessage
        return true
    }

    func releaseVoiceMessageCapture() {
        if activeCaptureOwner == .voiceMessage {
            activeCaptureOwner = nil
        }
    }

    func isPendingUploadProcessing(id: UUID) -> Bool {
        activeProcessingPendingIDs.contains(id)
    }

    func isOrphanProcessing(_ orphan: MeetingOrphanRecording) -> Bool {
        activeProcessingOrphanIDs.contains(orphan.id)
    }

    var formattedElapsed: String { MeetingTimeFormatter.format(elapsedSeconds) }

    /// Estimated price for the current (or minimum 1-hour preview) duration when deAPI is selected.
    var preUploadPriceText: String {
        guard engine == .deAPI else { return "$0.00 (on-device)" }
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

    func startRecording() async {
        guard !isBusy else { return }
        guard !voiceMemo.isBusy, activeCaptureOwner == nil else {
            state = .failed("Finish or cancel the active Quick Voice Memo first.")
            return
        }
        activeCaptureOwner = .meeting
        activeQuoteToken = nil
        isStartingCapture = true
        defer { isStartingCapture = false }

        fallbackNotice = nil
        stagedPaidUpload = nil
        lastReceipt = nil
        micLevel = 0
        systemLevel = 0
        elapsedSeconds = 0

        do {
            let result = try await capture.startCapture(
                mode: mode,
                recordingsDirectory: pendingStore.rootDirectory
            ) { [weak self] levels in
                Task { @MainActor [weak self] in
                    guard let self, self.state.isRecording else { return }
                    self.micLevel = levels.mic
                    self.systemLevel = levels.system
                }
            }
            let started = now()
            recordingStartedAt = started
            activeMicOnlyFallback = result.micOnlyFallback
            fallbackNotice = result.fallbackNotice
            state = .recording(startedAt: started, micOnlyFallback: result.micOnlyFallback)
            startTimer()
        } catch {
            if activeCaptureOwner == .meeting {
                activeCaptureOwner = nil
            }
            state = .failed(error.localizedDescription)
        }
    }

    func stopRecording() async {
        guard state.isRecording else { return }
        defer {
            if activeCaptureOwner == .meeting {
                activeCaptureOwner = nil
            }
        }
        stopTimer()
        let started = recordingStartedAt ?? now()
        let fallback = activeMicOnlyFallback
        let currentMode = mode
        let currentVisibility = visibility
        let currentEngine = engine
        let currentDiarize = diarize
        let resolvedTitle = Self.resolvedTitle(meetingTitle, startedAt: started, mode: currentMode)
        let resolvedSourceApp = sourceApp.trimmingCharacters(in: .whitespacesAndNewlines)

        micLevel = 0
        systemLevel = 0
        state = .processing(.compressing)

        var trackedProcessingDirs: [URL] = []
        if let activeDir = capture.activeSessionDirectory,
           let insertedDir = beginProcessingSessionDirectory(activeDir) {
            trackedProcessingDirs.append(insertedDir)
        }
        defer {
            for dir in trackedProcessingDirs {
                processingSessionDirectories.remove(dir)
            }
        }

        do {
            let stopResult = try await capture.stopCapture()
            if let insertedStopDir = beginProcessingSessionDirectory(stopResult.sessionDirectory) {
                trackedProcessingDirs.append(insertedStopDir)
            }
            let duration = max(stopResult.durationSeconds, elapsedSeconds)
            elapsedSeconds = duration

            var clientTranscript: MeetingClientTranscript? = nil
            if currentEngine == .local {
                state = .processing(.transcribingLocal)
                clientTranscript = await transcriber.transcribeLocal(
                    leftChannelURL: stopResult.leftChannelURL,
                    rightChannelURL: stopResult.rightChannelURL,
                    mode: currentMode,
                    locale: Locale.current,
                    userName: userName
                )
            }

            let iso = ISO8601DateFormatter()
            iso.formatOptions = [.withInternetDateTime]
            let metadata = MeetingUploadMetadata(
                title: resolvedTitle,
                mode: currentMode,
                visibility: currentVisibility,
                engine: currentEngine,
                sourceApp: resolvedSourceApp.isEmpty ? nil : resolvedSourceApp,
                durationSeconds: duration,
                startedAt: iso.string(from: started),
                language: nil,
                diarize: currentDiarize,
                participants: [userName],
                micOnlyFallback: fallback,
                clientTranscript: clientTranscript
            )

            let pending = MeetingPendingUpload(
                id: UUID(),
                createdAt: now(),
                metadata: metadata,
                chunkPaths: stopResult.chunkURLs.map(\.path),
                sessionDirectoryPath: stopResult.sessionDirectory.path,
                leftChannelPath: stopResult.leftChannelURL?.path,
                rightChannelPath: stopResult.rightChannelURL?.path,
                lastError: nil
            )
            // Always persist on disk first so nothing is lost on network failure or crash.
            try pendingStore.enqueue(pending)
            refreshLocalRecordings()

            if currentEngine == .deAPI {
                // Show exact estimated price BEFORE uploading to billable deAPI!
                let quoteToken = UUID()
                activeQuoteToken = quoteToken
                state = .processing(.quoting)
                defer {
                    if activeQuoteToken == quoteToken { activeQuoteToken = nil }
                }
                let quoted = await uploader.quoteMeeting(
                    durationSeconds: duration,
                    engine: .deAPI,
                    diarize: currentDiarize
                )
                guard activeQuoteToken == quoteToken, state == .processing(.quoting) else { return }
                liveEstimatedPriceUSD = quoted
                stagedPaidUpload = pending
                state = .processing(.awaitingUploadConfirmation(estimatedUSD: quoted))
                return
            }

            await uploadPendingItem(pending)
        } catch {
            state = .failed(error.localizedDescription)
        }
    }

    /// Confirms and starts uploading a staged deAPI recording after the user has seen the price estimate.
    func confirmStagedUpload() async {
        guard let staged = stagedPaidUpload else { return }
        stagedPaidUpload = nil
        await uploadPendingItem(staged)
    }

    /// Switches a staged deAPI recording to Local ($0) instead of paying,
    /// running local on-device transcription first when channel files are present.
    func switchStagedUploadToLocal() async {
        guard let staged = stagedPaidUpload else { return }
        stagedPaidUpload = nil
        let inserted = activeProcessingPendingIDs.insert(staged.id).inserted
        defer {
            if inserted { activeProcessingPendingIDs.remove(staged.id) }
        }
        var transcript = staged.metadata.clientTranscript
        if transcript == nil, staged.leftChannelPath != nil || staged.rightChannelPath != nil {
            state = .processing(.transcribingLocal)
            transcript = await transcriber.transcribeLocal(
                leftChannelURL: staged.leftChannelPath.map { URL(fileURLWithPath: $0) },
                rightChannelURL: staged.rightChannelPath.map { URL(fileURLWithPath: $0) },
                mode: staged.metadata.mode,
                locale: Locale.current,
                userName: userName
            )
        }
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
            clientTranscript: transcript
        )
        let localItem = MeetingPendingUpload(
            id: staged.id,
            createdAt: staged.createdAt,
            metadata: updatedMeta,
            chunkPaths: staged.chunkPaths,
            sessionDirectoryPath: staged.sessionDirectoryPath,
            leftChannelPath: staged.leftChannelPath,
            rightChannelPath: staged.rightChannelPath,
            lastError: nil
        )
        do {
            try pendingStore.enqueue(localItem)
        } catch {
            stagedPaidUpload = staged
            state = .failed(error.localizedDescription)
            return
        }
        refreshLocalRecordings()
        await uploadPendingItem(localItem)
    }

    func refreshLocalRecordings() {
        pendingUploads = pendingStore.loadAll()
        var excluded = processingSessionDirectories
        if let activeDir = capture.activeSessionDirectory?.standardizedFileURL {
            excluded.insert(activeDir)
        }
        orphanRecordings = pendingStore.scanOrphanRecordings(excludingDirectories: excluded)
    }

    private func beginProcessingSessionDirectory(_ dir: URL) -> URL? {
        let std = dir.standardizedFileURL
        guard std != pendingStore.rootDirectory.standardizedFileURL else { return nil }
        return processingSessionDirectories.insert(std).inserted ? std : nil
    }

    func refreshRecentMeetings() async {
        guard !isLoadingRecentMeetings else { return }
        isLoadingRecentMeetings = true
        defer { isLoadingRecentMeetings = false }
        do {
            let fetched = try await uploader.fetchRecentMeetings()
            let existingByID = Dictionary(
                recentMeetings.map { ($0.meetingId, $0) },
                uniquingKeysWith: { first, _ in first }
            )
            recentMeetings = fetched.map { remote in
                guard let cached = cachedReceiptSummariesByMeetingID[remote.meetingId] ?? existingByID[remote.meetingId] else {
                    return remote
                }
                return Self.mergeSummary(remote: remote, cached: cached)
            }
            recentMeetingsError = nil
        } catch {
            recentMeetingsError = error.localizedDescription
        }
    }

    private static func mergeSummary(remote: MeetingRemoteSummary, cached: MeetingRemoteSummary) -> MeetingRemoteSummary {
        let mergedWikiPath = (remote.wikiPath?.isEmpty == false) ? remote.wikiPath : cached.wikiPath
        let mergedSummary = (remote.summary?.isEmpty == false) ? remote.summary : cached.summary
        let mergedExcerpt = (remote.excerpt?.isEmpty == false) ? remote.excerpt : cached.excerpt
        let mergedActions = !remote.actionItems.isEmpty ? remote.actionItems : cached.actionItems
        return MeetingRemoteSummary(
            id: remote.id,
            meetingId: remote.meetingId,
            title: remote.title,
            mode: remote.mode ?? cached.mode,
            visibility: remote.visibility,
            wikiPath: mergedWikiPath,
            rawDir: (remote.rawDir?.isEmpty == false) ? remote.rawDir : cached.rawDir,
            project: (remote.project?.isEmpty == false) ? remote.project : cached.project,
            summary: mergedSummary,
            excerpt: mergedExcerpt,
            actionItems: mergedActions,
            createdAt: remote.createdAt ?? cached.createdAt,
            startedAt: remote.startedAt ?? cached.startedAt,
            durationSeconds: remote.durationSeconds ?? cached.durationSeconds,
            engine: remote.engine ?? cached.engine,
            costUsd: remote.costUsd ?? cached.costUsd,
            sourceApp: remote.sourceApp ?? cached.sourceApp,
            participants: !remote.participants.isEmpty ? remote.participants : cached.participants
        )
    }

    func retryPendingUploads() async {
        guard !isBusy else { return }
        let items = pendingStore.loadAll()
        guard let first = items.first else { return }
        await triggerUploadOrQuote(for: first)
    }

    func retryPendingUpload(id: UUID) async {
        guard !isBusy else { return }
        guard let item = pendingStore.loadAll().first(where: { $0.id == id }) else { return }
        await triggerUploadOrQuote(for: item)
    }

    func deletePendingUpload(id: UUID) {
        guard !activeProcessingPendingIDs.contains(id) else { return }
        if stagedPaidUpload?.id == id {
            stagedPaidUpload = nil
            if case .processing(.awaitingUploadConfirmation) = state {
                state = .idle
            }
        }
        let items = pendingStore.loadAll()
        if let item = items.first(where: { $0.id == id }) {
            do {
                try pendingStore.remove(id: id)
                pendingStore.cleanupRecordingFiles(for: item)
            } catch {
                state = .failed("Could not delete pending upload: \(error.localizedDescription)")
            }
        }
        refreshLocalRecordings()
    }

    func reexportPendingUpload(id: UUID) async {
        guard !isBusy, !voiceMemo.isBusy else { return }
        guard let item = pendingStore.loadAll().first(where: { $0.id == id }) else { return }

        let fm = FileManager.default
        let oldSessionDir: URL
        if let existingDir = item.sessionDirectoryPath, !existingDir.isEmpty {
            oldSessionDir = URL(fileURLWithPath: existingDir)
        } else {
            oldSessionDir = pendingStore.rootDirectory.appendingPathComponent(item.id.uuidString, isDirectory: true)
        }

        let rawCAF = oldSessionDir.appendingPathComponent("capture.caf")
        let existingChunks = item.chunkPaths
            .map { URL(fileURLWithPath: $0) }
            .filter { fm.fileExists(atPath: $0.path) }

        let sourceURL: URL
        if fm.fileExists(atPath: rawCAF.path) {
            sourceURL = rawCAF
        } else if existingChunks.count > 1 {
            state = .failed("Original capture.caf is missing; cannot re-export multi-chunk recording '\(item.metadata.title)' without losing audio. Use Retry to upload all \(existingChunks.count) chunks.")
            return
        } else if let singleChunk = existingChunks.first {
            sourceURL = singleChunk
        } else {
            state = .failed("No local audio file found to re-export for '\(item.metadata.title)'.")
            return
        }

        let inserted = activeProcessingPendingIDs.insert(id).inserted
        defer {
            if inserted { activeProcessingPendingIDs.remove(id) }
        }

        let stagingSessionDir = pendingStore.rootDirectory.appendingPathComponent(UUID().uuidString, isDirectory: true)
        let trackedStagingDir = beginProcessingSessionDirectory(stagingSessionDir)
        defer {
            if let trackedStagingDir {
                processingSessionDirectories.remove(trackedStagingDir)
            }
        }
        fallbackNotice = nil
        stagedPaidUpload = nil
        lastReceipt = nil
        state = .processing(.compressing)

        do {
            let prepared = try await Task.detached(priority: .userInitiated) {
                try MeetingDiskRecorder.prepareAudioSession(
                    from: sourceURL,
                    into: stagingSessionDir,
                    copyIfAlreadySingleM4AChunk: false
                )
            }.value

            var transcript = item.metadata.clientTranscript
            if item.metadata.engine == .local, transcript == nil {
                state = .processing(.transcribingLocal)
                transcript = await transcriber.transcribeLocal(
                    leftChannelURL: prepared.leftChannelURL,
                    rightChannelURL: prepared.rightChannelURL,
                    mode: item.metadata.mode,
                    locale: Locale.current,
                    userName: userName
                )
            }

            let updatedMeta = MeetingUploadMetadata(
                title: item.metadata.title,
                mode: item.metadata.mode,
                visibility: item.metadata.visibility,
                engine: item.metadata.engine,
                sourceApp: item.metadata.sourceApp,
                durationSeconds: max(prepared.durationSeconds, item.metadata.durationSeconds),
                startedAt: item.metadata.startedAt,
                language: item.metadata.language,
                diarize: item.metadata.diarize,
                participants: item.metadata.participants,
                micOnlyFallback: item.metadata.micOnlyFallback,
                clientTranscript: transcript
            )
            let updated = MeetingPendingUpload(
                id: item.id,
                createdAt: item.createdAt,
                metadata: updatedMeta,
                chunkPaths: prepared.chunkURLs.map(\.path),
                sessionDirectoryPath: prepared.sessionDirectory.path,
                leftChannelPath: prepared.leftChannelURL?.path,
                rightChannelPath: prepared.rightChannelURL?.path,
                lastError: nil
            )
            try pendingStore.enqueue(updated)

            let oldStd = oldSessionDir.standardizedFileURL
            let newStd = stagingSessionDir.standardizedFileURL
            let rootStd = pendingStore.rootDirectory.standardizedFileURL
            if oldStd != newStd && oldStd != rootStd {
                try? fm.removeItem(at: oldStd)
            }

            refreshLocalRecordings()
            await triggerUploadOrQuote(for: updated)
        } catch {
            try? fm.removeItem(at: stagingSessionDir)
            state = .failed("Re-export failed: \(error.localizedDescription)")
        }
    }

    func recoverOrphanRecording(_ orphan: MeetingOrphanRecording) async {
        guard !isBusy, !voiceMemo.isBusy else { return }
        let inserted = activeProcessingOrphanIDs.insert(orphan.id).inserted
        let trackedOrphanDir = beginProcessingSessionDirectory(orphan.sessionDirectory)
        defer {
            if inserted { activeProcessingOrphanIDs.remove(orphan.id) }
            if let trackedOrphanDir {
                processingSessionDirectories.remove(trackedOrphanDir)
            }
        }

        if orphan.cafURL == nil, orphan.m4aURLs.count > 1 {
            await recoverMultiChunkM4AOrphan(orphan)
            return
        }

        let sourceURL = orphan.cafURL ?? orphan.primaryFileURL
        let rootStd = pendingStore.rootDirectory.standardizedFileURL
        let isRootLevel = orphan.sessionDirectory.standardizedFileURL == rootStd
        let sessionDir = isRootLevel
            ? pendingStore.rootDirectory.appendingPathComponent(UUID().uuidString, isDirectory: true)
            : orphan.sessionDirectory
        let rootOrphanURLs = isRootLevel
            ? ([orphan.cafURL].compactMap { $0 } + orphan.m4aURLs)
            : []
        await processAndQueueAudio(
            sourceURL: sourceURL,
            sessionDirectory: sessionDir,
            defaultTitle: orphan.displayTitle,
            copyIfAlreadySingleM4AChunk: orphan.cafURL == nil,
            rootOrphanURLsToAdopt: rootOrphanURLs
        )
    }

    func deleteOrphanRecording(_ orphan: MeetingOrphanRecording) {
        guard !activeProcessingOrphanIDs.contains(orphan.id) else { return }
        let sessionStd = orphan.sessionDirectory.standardizedFileURL
        guard !processingSessionDirectories.contains(sessionStd) else { return }
        if let activeDir = capture.activeSessionDirectory?.standardizedFileURL, activeDir == sessionStd {
            return
        }
        pendingStore.deleteOrphanRecording(orphan)
        refreshLocalRecordings()
    }

    func importAudioFile(at url: URL) async {
        guard !isBusy, !voiceMemo.isBusy else { return }
        let sessionDir = pendingStore.rootDirectory.appendingPathComponent(UUID().uuidString, isDirectory: true)
        let defaultTitle = url.deletingPathExtension().lastPathComponent
        await processAndQueueAudio(
            sourceURL: url,
            sessionDirectory: sessionDir,
            defaultTitle: defaultTitle.isEmpty ? "Imported Recording" : defaultTitle,
            copyIfAlreadySingleM4AChunk: true
        )
    }

    private func triggerUploadOrQuote(for item: MeetingPendingUpload) async {
        if item.metadata.engine == .deAPI {
            // Never auto-upload a billable deAPI item without explicit user confirmation.
            let quoteToken = UUID()
            activeQuoteToken = quoteToken
            state = .processing(.quoting)
            let inserted = activeProcessingPendingIDs.insert(item.id).inserted
            defer {
                if inserted { activeProcessingPendingIDs.remove(item.id) }
                if activeQuoteToken == quoteToken { activeQuoteToken = nil }
            }
            let quoted = await uploader.quoteMeeting(
                durationSeconds: item.metadata.durationSeconds,
                engine: .deAPI,
                diarize: item.metadata.diarize
            )
            guard activeQuoteToken == quoteToken, state == .processing(.quoting) else { return }
            liveEstimatedPriceUSD = quoted
            stagedPaidUpload = item
            state = .processing(.awaitingUploadConfirmation(estimatedUSD: quoted))
            return
        }
        await uploadPendingItem(item)
    }

    private func recoverMultiChunkM4AOrphan(_ orphan: MeetingOrphanRecording) async {
        let orderedChunks = orphan.m4aURLs.sorted { $0.lastPathComponent < $1.lastPathComponent }
        guard !orderedChunks.isEmpty else { return }

        fallbackNotice = nil
        stagedPaidUpload = nil
        lastReceipt = nil
        state = .processing(.compressing)

        let stats = await Task.detached(priority: .userInitiated) { () -> (duration: TimeInterval, channels: Int) in
            var totalDuration: TimeInterval = 0
            var maxChannels = 1
            for url in orderedChunks {
                guard let file = try? AVAudioFile(forReading: url) else { continue }
                let sr = file.fileFormat.sampleRate
                if sr > 0, file.length > 0 {
                    totalDuration += Double(file.length) / sr
                }
                maxChannels = max(maxChannels, min(Int(file.fileFormat.channelCount), 2))
            }
            return (totalDuration, maxChannels)
        }.value

        let duration = stats.duration
        elapsedSeconds = duration
        let resolvedMode: MeetingCaptureMode = stats.channels >= 2 ? .call : .offline
        let trimmedTitle = meetingTitle.trimmingCharacters(in: .whitespacesAndNewlines)
        let resolvedTitle = trimmedTitle.isEmpty ? orphan.displayTitle : trimmedTitle
        let resolvedSourceApp = sourceApp.trimmingCharacters(in: .whitespacesAndNewlines)

        let createdDate = now()
        let iso = ISO8601DateFormatter()
        iso.formatOptions = [.withInternetDateTime]
        let metadata = MeetingUploadMetadata(
            title: resolvedTitle,
            mode: resolvedMode,
            visibility: visibility,
            engine: engine,
            sourceApp: resolvedSourceApp.isEmpty ? nil : resolvedSourceApp,
            durationSeconds: duration,
            startedAt: iso.string(from: createdDate),
            language: nil,
            diarize: diarize,
            participants: [userName],
            micOnlyFallback: false,
            clientTranscript: nil
        )

        let pending = MeetingPendingUpload(
            id: UUID(),
            createdAt: createdDate,
            metadata: metadata,
            chunkPaths: orderedChunks.map(\.path),
            sessionDirectoryPath: orphan.sessionDirectory.path,
            leftChannelPath: nil,
            rightChannelPath: nil,
            lastError: nil
        )
        do {
            try pendingStore.enqueue(pending)
        } catch {
            state = .failed(error.localizedDescription)
            return
        }
        refreshLocalRecordings()
        await triggerUploadOrQuote(for: pending)
    }

    private func processAndQueueAudio(
        sourceURL: URL,
        sessionDirectory: URL,
        defaultTitle: String,
        copyIfAlreadySingleM4AChunk: Bool,
        rootOrphanURLsToAdopt: [URL] = []
    ) async {
        let trackedSessionDir = beginProcessingSessionDirectory(sessionDirectory)
        defer {
            if let trackedSessionDir {
                processingSessionDirectories.remove(trackedSessionDir)
            }
        }
        fallbackNotice = nil
        stagedPaidUpload = nil
        lastReceipt = nil
        state = .processing(.compressing)

        let scoped = sourceURL.startAccessingSecurityScopedResource()
        defer { if scoped { sourceURL.stopAccessingSecurityScopedResource() } }

        do {
            let prepared = try await Task.detached(priority: .userInitiated) {
                try MeetingDiskRecorder.prepareAudioSession(
                    from: sourceURL,
                    into: sessionDirectory,
                    copyIfAlreadySingleM4AChunk: copyIfAlreadySingleM4AChunk
                )
            }.value

            let duration = prepared.durationSeconds
            elapsedSeconds = duration
            let resolvedMode: MeetingCaptureMode = prepared.channelCount >= 2 ? .call : .offline
            let currentVisibility = visibility
            let currentEngine = engine
            let currentDiarize = diarize
            let trimmedTitle = meetingTitle.trimmingCharacters(in: .whitespacesAndNewlines)
            let resolvedTitle = trimmedTitle.isEmpty ? defaultTitle : trimmedTitle
            let resolvedSourceApp = sourceApp.trimmingCharacters(in: .whitespacesAndNewlines)

            var clientTranscript: MeetingClientTranscript? = nil
            if currentEngine == .local {
                state = .processing(.transcribingLocal)
                clientTranscript = await transcriber.transcribeLocal(
                    leftChannelURL: prepared.leftChannelURL,
                    rightChannelURL: prepared.rightChannelURL,
                    mode: resolvedMode,
                    locale: Locale.current,
                    userName: userName
                )
            }

            let createdDate = now()
            let iso = ISO8601DateFormatter()
            iso.formatOptions = [.withInternetDateTime]
            let metadata = MeetingUploadMetadata(
                title: resolvedTitle,
                mode: resolvedMode,
                visibility: currentVisibility,
                engine: currentEngine,
                sourceApp: resolvedSourceApp.isEmpty ? nil : resolvedSourceApp,
                durationSeconds: duration,
                startedAt: iso.string(from: createdDate),
                language: nil,
                diarize: currentDiarize,
                participants: [userName],
                micOnlyFallback: false,
                clientTranscript: clientTranscript
            )

            let pending = MeetingPendingUpload(
                id: UUID(),
                createdAt: createdDate,
                metadata: metadata,
                chunkPaths: prepared.chunkURLs.map(\.path),
                sessionDirectoryPath: prepared.sessionDirectory.path,
                leftChannelPath: prepared.leftChannelURL?.path,
                rightChannelPath: prepared.rightChannelURL?.path,
                lastError: nil
            )
            try pendingStore.enqueue(pending)

            if !rootOrphanURLsToAdopt.isEmpty {
                let fm = FileManager.default
                let sessionStd = prepared.sessionDirectory.standardizedFileURL
                for rootURL in rootOrphanURLsToAdopt {
                    let rootStd = rootURL.standardizedFileURL
                    guard rootStd.deletingLastPathComponent().standardizedFileURL != sessionStd else { continue }
                    let destURL = sessionStd.appendingPathComponent(rootStd.lastPathComponent)
                    if fm.fileExists(atPath: destURL.path) {
                        try? fm.removeItem(at: rootStd)
                    } else {
                        try? fm.moveItem(at: rootStd, to: destURL)
                    }
                }
            }

            refreshLocalRecordings()
            await triggerUploadOrQuote(for: pending)
        } catch {
            state = .failed(error.localizedDescription)
        }
    }

    func cancelRecording() async {
        isStartingCapture = false
        activeQuoteToken = nil
        stopTimer()
        await capture.cancelCapture()
        if activeCaptureOwner == .meeting {
            activeCaptureOwner = nil
        }
        micLevel = 0
        systemLevel = 0
        elapsedSeconds = 0
        fallbackNotice = nil
        stagedPaidUpload = nil
        state = .idle
    }

    func dismissStatus() {
        activeQuoteToken = nil
        if case .completed = state { state = .idle }
        if case .failed = state { state = .idle }
        fallbackNotice = nil
    }

    private func uploadPendingItem(_ item: MeetingPendingUpload) async {
        let inserted = activeProcessingPendingIDs.insert(item.id).inserted
        defer {
            if inserted { activeProcessingPendingIDs.remove(item.id) }
        }
        state = .processing(.uploading)
        let urls = item.chunkPaths.map { URL(fileURLWithPath: $0) }
        do {
            let receipt = try await uploader.uploadMeeting(metadata: item.metadata, chunkURLs: urls)
            if (try? pendingStore.remove(id: item.id)) != nil {
                pendingStore.cleanupRecordingFiles(for: item)
            }
            refreshLocalRecordings()
            lastReceipt = receipt
            meetingTitle = ""
            let summaryItem = MeetingRemoteSummary(
                receipt: receipt,
                startedAt: item.metadata.startedAt,
                durationSeconds: item.metadata.durationSeconds
            )
            cachedReceiptSummariesByMeetingID[summaryItem.meetingId] = summaryItem
            recentMeetings.removeAll { $0.meetingId == summaryItem.meetingId }
            recentMeetings.insert(summaryItem, at: 0)
            state = .completed(receipt)
        } catch {
            if let rejectionMessage = Self.nonRetryableRejectionMessage(error) {
                try? pendingStore.remove(id: item.id)
                refreshLocalRecordings()
                state = .failed("Upload rejected by server (not queued for retry): \(rejectionMessage)")
                return
            }
            var failed = item
            failed.lastError = error.localizedDescription
            try? pendingStore.enqueue(failed)
            refreshLocalRecordings()
            state = .failed("Saved locally for retry. Upload failed: \(error.localizedDescription)")
        }
    }

    private static func nonRetryableRejectionMessage(_ error: Error) -> String? {
        if case HerdrClient.Failure.http(let status, let message) = error, status == 422 {
            return message.isEmpty ? "HTTP 422 (rejected)" : message
        }
        return nil
    }

    private func startTimer() {
        stopTimer()
        timerTask = Task { @MainActor [weak self] in
            while !Task.isCancelled {
                try? await Task.sleep(for: .milliseconds(250))
                guard let self, let started = self.recordingStartedAt, self.state.isRecording else { break }
                self.elapsedSeconds = max(0, self.now().timeIntervalSince(started))
                self.liveEstimatedPriceUSD = MeetingPriceEstimate.estimatedUSD(
                    durationSeconds: self.elapsedSeconds,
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

    static func resolvedTitle(_ raw: String, startedAt: Date, mode: MeetingCaptureMode) -> String {
        let trimmed = raw.trimmingCharacters(in: .whitespacesAndNewlines)
        if !trimmed.isEmpty { return trimmed }
        let fmt = DateFormatter()
        fmt.dateFormat = "yyyy-MM-dd HH:mm"
        let prefix = mode == .call ? "Call" : "Voice Note"
        return "\(prefix) \(fmt.string(from: startedAt))"
    }
}
