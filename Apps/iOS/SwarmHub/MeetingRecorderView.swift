import SwiftUI
import UniformTypeIdentifiers

/// Compact toolbar button opening the Meeting Recorder sheet and showing live recording or pending upload status.
struct MeetingRecorderToolbarButton: View {
    let recorder: MeetingRecorderController
    let action: () -> Void

    var body: some View {
        Button(action: action) {
            HStack(spacing: 5) {
                if recorder.isRecording {
                    Circle()
                        .fill(recorder.isPaused ? Color.orange : Color.red)
                        .frame(width: 7, height: 7)
                    Text(recorder.formattedElapsed)
                        .font(.caption.weight(.semibold).monospacedDigit())
                        .foregroundStyle(recorder.isPaused ? Color.orange : Color.red)
                } else {
                    Image(systemName: recorder.pendingUploads.isEmpty ? "waveform.circle" : "waveform.circle.fill")
                    if !recorder.pendingUploads.isEmpty {
                        Text("\(recorder.pendingUploads.count)")
                            .font(.caption2.weight(.bold).monospacedDigit())
                            .padding(.horizontal, 5)
                            .padding(.vertical, 1)
                            .background(.orange.opacity(0.2), in: Capsule())
                            .foregroundStyle(.orange)
                    }
                }
            }
        }
        .accessibilityLabel(
            recorder.isRecording
                ? "Meeting recording \(recorder.isPaused ? "paused" : "active") \(recorder.formattedElapsed)"
                : "Meeting Recorder"
        )
        .accessibilityIdentifier("meeting.recorder.toolbarButton")
    }
}

/// Sheet for offline voice/meeting recording, `.m4a` import, pending upload retries,
/// recent server meetings (`GET /api/meetings`), and 1-tap Quick Action handoff to a bot chat.
struct MeetingRecorderSheet: View {
    let connection: UUID
    @Environment(MobileStore.self) private var store
    @Environment(\.dismiss) private var dismiss

    @State private var showsFileImporter = false
    @State private var selectedBotID: String = ""
    @State private var handoffError: String?
    @State private var pendingRebindItem: MeetingPendingUpload?
    @State private var editingPendingItem: MeetingPendingUpload?

    private var recorder: MeetingRecorderController { store.meetingRecorder }

    private var defaultBotID: String {
        store.bots.first(where: { $0.id == store.mainBot || $0.main })?.id ?? store.bots.first?.id ?? ""
    }

    private var selectedBot: Bot? {
        store.bots.first(where: { $0.id == selectedBotID })
            ?? store.bots.first(where: { $0.id == defaultBotID })
            ?? store.bots.first
    }

    private var importedAudioTypes: [UTType] {
        var types: [UTType] = [.mpeg4Audio]
        if let m4a = UTType(filenameExtension: "m4a"), !types.contains(m4a) {
            types.append(m4a)
        }
        return types
    }

    var body: some View {
        NavigationStack {
            List {
                recorderSection

                if !recorder.pendingUploads.isEmpty {
                    pendingUploadsSection
                }

                recentMeetingsSection
            }
            .listStyle(.insetGrouped)
            .navigationTitle("Meeting Recorder")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button("Done") { dismiss() }
                }
                ToolbarItem(placement: .primaryAction) {
                    Button {
                        Task { await recorder.refreshRecentMeetings() }
                    } label: {
                        if recorder.isLoadingRecent {
                            ProgressView().controlSize(.small)
                        } else {
                            Image(systemName: "arrow.clockwise")
                        }
                    }
                    .disabled(recorder.isLoadingRecent)
                    .accessibilityLabel("Refresh Recent Meetings")
                }
            }
            .fileImporter(
                isPresented: $showsFileImporter,
                allowedContentTypes: importedAudioTypes,
                allowsMultipleSelection: false
            ) { result in
                switch result {
                case .success(let urls):
                    if let url = urls.first {
                        Task { await recorder.importAudioFile(from: url) }
                    }
                case .failure(let error):
                    handoffError = error.localizedDescription
                }
            }
            .onAppear {
                if selectedBotID.isEmpty || !store.bots.contains(where: { $0.id == selectedBotID }) {
                    selectedBotID = defaultBotID
                }
                recorder.reloadPendingFromDisk()
            }
            .task(id: connection) {
                if store.connected {
                    await recorder.refreshRecentMeetings()
                }
            }
            .confirmationDialog(
                "Upload to Current Workspace?",
                isPresented: Binding(
                    get: { pendingRebindItem != nil },
                    set: { if !$0 { pendingRebindItem = nil } }
                ),
                titleVisibility: .visible,
                presenting: pendingRebindItem
            ) { item in
                Button("Bind & Upload to \(currentWorkspaceDisplayName)") {
                    pendingRebindItem = nil
                    Task { await recorder.bindAndRetryPendingUpload(item) }
                }
                Button("Cancel", role: .cancel) {
                    pendingRebindItem = nil
                }
            } message: { item in
                if let expected = item.workspaceBaseURL {
                    Text("\"\(item.metadata.title)\" was recorded for \(MeetingWorkspaceIdentity.displayName(for: expected)). Upload it to \(currentWorkspaceDisplayName) instead?")
                } else {
                    Text("\"\(item.metadata.title)\" was recorded while unpaired. Bind and upload it to \(currentWorkspaceDisplayName)?")
                }
            }
            .sheet(item: $editingPendingItem) { item in
                PendingMetadataEditorSheet(item: item) { title, visibility, engine, diarize in
                    recorder.updatePendingMetadata(
                        id: item.id,
                        title: title,
                        visibility: visibility,
                        engine: engine,
                        diarize: diarize
                    )
                }
            }
        }
    }

    // MARK: - Recorder Section

    @ViewBuilder
    private var recorderSection: some View {
        @Bindable var bindableRecorder = recorder
        Section {
            VStack(alignment: .leading, spacing: 12) {
                HStack(spacing: 8) {
                    Circle()
                        .fill(statusDotColor)
                        .frame(width: 9, height: 9)
                    Text(statusTitle)
                        .font(.subheadline.weight(.semibold))
                    Spacer()
                    Text(recorder.formattedElapsed)
                        .font(.system(.title3, design: .monospaced).weight(.semibold))
                        .foregroundStyle(recorder.isRecording ? (recorder.isPaused ? Color.orange : Color.red) : .primary)
                        .accessibilityIdentifier("meeting.recorder.timer")
                }

                if recorder.isRecording {
                    MeetingLevelMeterView(level: recorder.micLevel, paused: recorder.isPaused)
                }

                if !recorder.state.isBusy {
                    TextField("Meeting title (optional)", text: $bindableRecorder.meetingTitle)
                        .textFieldStyle(.roundedBorder)
                        .accessibilityIdentifier("meeting.recorder.title")

                    VStack(alignment: .leading, spacing: 4) {
                        Text("Visibility")
                            .font(.caption)
                            .foregroundStyle(.secondary)
                        Picker("Visibility", selection: $bindableRecorder.visibility) {
                            ForEach(MeetingVisibility.allCases) { item in
                                Text(item.label).tag(item)
                            }
                        }
                        .pickerStyle(.segmented)
                        .accessibilityIdentifier("meeting.recorder.visibility")
                        Text("Saves to \(recorder.visibility.targetProject)")
                            .font(.caption2)
                            .foregroundStyle(.secondary)
                    }

                    VStack(alignment: .leading, spacing: 4) {
                        Text("Transcription")
                            .font(.caption)
                            .foregroundStyle(.secondary)
                        Picker("Transcription Engine", selection: $bindableRecorder.engine) {
                            ForEach(MeetingTranscriptionEngine.allCases) { item in
                                Text(item.shortLabel).tag(item)
                            }
                        }
                        .pickerStyle(.segmented)
                        .accessibilityIdentifier("meeting.recorder.engine")
                    }
                }

                if recorder.engine == .deAPI {
                    HStack(spacing: 8) {
                        Image(systemName: "dollarsign.circle")
                            .foregroundStyle(.secondary)
                        Text(recorder.preUploadPriceText)
                            .font(.caption.monospacedDigit())
                            .foregroundStyle(.secondary)
                        Spacer()
                        if !recorder.state.isBusy {
                            Toggle("Diarize", isOn: $bindableRecorder.diarize)
                                .labelsHidden()
                            Text("Diarize")
                                .font(.caption)
                                .foregroundStyle(.secondary)
                        }
                    }
                    .padding(.horizontal, 10)
                    .padding(.vertical, 6)
                    .background(Color.secondary.opacity(0.08), in: RoundedRectangle(cornerRadius: 8))
                    .accessibilityIdentifier("meeting.recorder.priceEstimate")
                }

                actionControls

                if let handoffError {
                    Label(handoffError, systemImage: "exclamationmark.triangle")
                        .font(.caption)
                        .foregroundStyle(.orange)
                }
            }
            .padding(.vertical, 4)
        } header: {
            Text("Voice & Meeting Capture")
        } footer: {
            Text("Mono AAC (.m4a, 44.1 kHz, 64 kbps). Files over 19 MB are split automatically; offline recordings are queued locally.")
        }
    }

    @ViewBuilder
    private var actionControls: some View {
        switch recorder.state {
        case .idle:
            HStack(spacing: 10) {
                Button {
                    Task { await recorder.startRecording() }
                } label: {
                    Label("Record", systemImage: "record.circle")
                        .frame(maxWidth: .infinity)
                }
                .buttonStyle(.borderedProminent)
                .tint(.red)
                .accessibilityIdentifier("meeting.recorder.record")

                Button {
                    showsFileImporter = true
                } label: {
                    Label("Import .m4a", systemImage: "square.and.arrow.down")
                }
                .buttonStyle(.bordered)
                .accessibilityIdentifier("meeting.recorder.import")
            }

        case .recording(_, let paused):
            VStack(alignment: .leading, spacing: 8) {
                if let resumeError = recorder.resumeErrorMessage {
                    Label(resumeError, systemImage: "exclamationmark.triangle.fill")
                        .font(.caption)
                        .foregroundStyle(.orange)
                        .fixedSize(horizontal: false, vertical: true)
                }
                HStack(spacing: 8) {
                    if paused {
                        Button {
                            recorder.resumeRecording()
                        } label: {
                            Label("Resume", systemImage: "play.circle.fill")
                                .frame(maxWidth: .infinity)
                        }
                        .buttonStyle(.borderedProminent)
                        .tint(.green)
                        .accessibilityIdentifier("meeting.recorder.resume")
                    } else {
                        Button {
                            recorder.pauseRecording()
                        } label: {
                            Label("Pause", systemImage: "pause.circle.fill")
                                .frame(maxWidth: .infinity)
                        }
                        .buttonStyle(.bordered)
                        .accessibilityIdentifier("meeting.recorder.pause")
                    }

                    Button(role: .destructive) {
                        Task { await recorder.stopRecording() }
                    } label: {
                        Label("Stop", systemImage: "stop.circle.fill")
                            .frame(maxWidth: .infinity)
                    }
                    .buttonStyle(.borderedProminent)
                    .tint(.red)
                    .accessibilityIdentifier("meeting.recorder.stop")

                    Button("Cancel", role: .cancel) {
                        Task { await recorder.cancelRecording() }
                    }
                    .buttonStyle(.bordered)
                    .accessibilityIdentifier("meeting.recorder.cancel")
                }
            }

        case .processing(let stage):
            if case .awaitingUploadConfirmation(let estimatedUSD) = stage {
                VStack(alignment: .leading, spacing: 8) {
                    Text(String(format: "Pre-upload quote: ~$%.3f USD for deAPI WhisperLargeV3Ct2.", estimatedUSD))
                        .font(.caption.weight(.medium))
                        .fixedSize(horizontal: false, vertical: true)
                    HStack(spacing: 8) {
                        Button("Upload via deAPI") {
                            Task { await recorder.confirmStagedUpload() }
                        }
                        .buttonStyle(.borderedProminent)
                        Button("Local ($0)") {
                            Task { await recorder.switchStagedUploadToLocal() }
                        }
                        .buttonStyle(.bordered)
                        Button("Later") {
                            recorder.saveStagedUploadForLater()
                        }
                        .buttonStyle(.borderless)
                    }
                    .font(.caption)
                }
                .padding(10)
                .frame(maxWidth: .infinity, alignment: .leading)
                .background(Color.accentColor.opacity(0.08), in: RoundedRectangle(cornerRadius: 8))
            } else {
                HStack(spacing: 8) {
                    ProgressView().controlSize(.small)
                    Text(stage.label)
                        .font(.callout)
                        .foregroundStyle(.secondary)
                }
            }

        case .completed(let receipt):
            VStack(alignment: .leading, spacing: 10) {
                HStack {
                    Label("Saved to \(receipt.project)", systemImage: "checkmark.circle.fill")
                        .font(.subheadline.weight(.semibold))
                        .foregroundStyle(.green)
                    Spacer()
                    Button("Dismiss") { recorder.dismissStatus() }
                        .font(.caption)
                }
                Text(receipt.wikiPath)
                    .font(.caption.monospaced())
                    .foregroundStyle(.secondary)
                    .lineLimit(1)
                    .truncationMode(.middle)
                if !receipt.summary.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
                    Text(receipt.summary)
                        .font(.caption)
                        .foregroundStyle(.secondary)
                        .lineLimit(3)
                }
                if receipt.jarvisNotified {
                    Text("Jarvis notified with meeting summary.")
                        .font(.caption2)
                        .foregroundStyle(.secondary)
                }
                if !receipt.warnings.isEmpty {
                    Text(receipt.warnings.joined(separator: " "))
                        .font(.caption2)
                        .foregroundStyle(.orange)
                }

                quickActionBlock { action in
                    sendQuickAction(action, receipt: receipt)
                }

                Button {
                    Task { await recorder.startRecording() }
                } label: {
                    Label("New Recording", systemImage: "record.circle")
                        .frame(maxWidth: .infinity)
                }
                .buttonStyle(.bordered)
            }

        case .failed(let message):
            VStack(alignment: .leading, spacing: 8) {
                Label(message, systemImage: "exclamationmark.triangle.fill")
                    .font(.caption)
                    .foregroundStyle(.red)
                    .fixedSize(horizontal: false, vertical: true)
                HStack(spacing: 8) {
                    Button("Dismiss") { recorder.dismissStatus() }
                        .buttonStyle(.bordered)
                    if !recorder.pendingUploads.isEmpty {
                        Button("Retry Upload (\(recorder.pendingUploads.count))") {
                            Task { await recorder.retryPendingUploads() }
                        }
                        .buttonStyle(.borderedProminent)
                    }
                }
            }
        }
    }

    // MARK: - Pending Uploads Section

    private var pendingUploadsSection: some View {
        Section {
            ForEach(recorder.pendingUploads) { item in
                let isMismatch = recorder.isWorkspaceMismatch(item)
                VStack(alignment: .leading, spacing: 6) {
                    HStack(alignment: .top) {
                        VStack(alignment: .leading, spacing: 2) {
                            Text(item.metadata.title)
                                .font(.subheadline.weight(.medium))
                                .lineLimit(1)
                            Text(pendingSubtitle(for: item))
                                .font(.caption)
                                .foregroundStyle(.secondary)
                            Text(workspaceBindingLabel(for: item, isMismatch: isMismatch))
                                .font(.caption2)
                                .foregroundStyle(isMismatch ? .orange : .secondary)
                        }
                        Spacer()
                        HStack(spacing: 6) {
                            Button("Edit") {
                                editingPendingItem = item
                            }
                            .buttonStyle(.bordered)
                            .controlSize(.small)
                            .disabled(recorder.state.isBusy)

                            if isMismatch {
                                Button("Upload Here…") {
                                    pendingRebindItem = item
                                }
                                .buttonStyle(.bordered)
                                .controlSize(.small)
                                .disabled(recorder.state.isBusy)
                            } else {
                                Button("Retry") {
                                    Task { await recorder.retryPendingUpload(item) }
                                }
                                .buttonStyle(.bordered)
                                .controlSize(.small)
                                .disabled(recorder.state.isBusy)
                            }
                        }
                    }
                    if let error = item.lastError, !error.isEmpty {
                        Text(error)
                            .font(.caption2)
                            .foregroundStyle(.orange)
                            .lineLimit(3)
                    }
                }
                .padding(.vertical, 2)
                .swipeActions(
                    edge: .trailing,
                    allowsFullSwipe: !recorder.uploadingPendingIDs.contains(item.id)
                ) {
                    Button("Delete", role: .destructive) {
                        recorder.deletePendingUpload(item)
                    }
                    .disabled(recorder.uploadingPendingIDs.contains(item.id))
                }
            }
        } header: {
            Text("Pending Uploads (\(recorder.pendingUploads.count))")
        } footer: {
            Text("Stored locally in Application Support. Swipe left to discard.")
        }
    }

    // MARK: - Recent Meetings Section

    private var recentMeetingsSection: some View {
        Section {
            if !store.bots.isEmpty {
                botPickerRow
            }

            if let error = recorder.recentMeetingsError {
                Label(error, systemImage: "exclamationmark.triangle")
                    .font(.caption)
                    .foregroundStyle(.orange)
            }

            if recorder.isLoadingRecent && recorder.recentMeetings.isEmpty {
                HStack(spacing: 8) {
                    ProgressView().controlSize(.small)
                    Text("Loading recent meetings…")
                        .font(.subheadline)
                        .foregroundStyle(.secondary)
                }
            } else if recorder.recentMeetings.isEmpty {
                Text("No ingested meetings yet.")
                    .font(.subheadline)
                    .foregroundStyle(.secondary)
            } else {
                ForEach(recorder.recentMeetings) { meeting in
                    VStack(alignment: .leading, spacing: 8) {
                        HStack(alignment: .firstTextBaseline) {
                            Text(meeting.title)
                                .font(.subheadline.weight(.medium))
                                .lineLimit(2)
                            Spacer()
                            Text(meeting.visibility.label)
                                .font(.caption2.weight(.semibold))
                                .padding(.horizontal, 6)
                                .padding(.vertical, 2)
                                .background(
                                    (meeting.visibility == .personal ? Color.purple : Color.blue).opacity(0.14),
                                    in: Capsule()
                                )
                                .foregroundStyle(meeting.visibility == .personal ? .purple : .blue)
                        }

                        Text(recentSubtitle(for: meeting))
                            .font(.caption)
                            .foregroundStyle(.secondary)

                        quickActionButtonsRow { action in
                            sendQuickAction(action, meeting: meeting)
                        }
                    }
                    .padding(.vertical, 3)
                }
            }
        } header: {
            Text("Recent Meetings")
        }
    }

    // MARK: - Quick Actions & Helpers

    @ViewBuilder
    private var botPickerRow: some View {
        if store.bots.count > 1 {
            Picker("Handoff Bot", selection: $selectedBotID) {
                ForEach(store.bots) { bot in
                    Text(bot.name).tag(bot.id)
                }
            }
            .font(.subheadline)
        } else if let bot = selectedBot {
            LabeledContent("Handoff Bot", value: bot.name)
                .font(.subheadline)
        }
    }

    @ViewBuilder
    private func quickActionBlock(onSelect: @escaping (MeetingQuickAction) -> Void) -> some View {
        VStack(alignment: .leading, spacing: 6) {
            if let bot = selectedBot {
                Text("Quick Action -> \(bot.name)")
                    .font(.caption.weight(.semibold))
                    .foregroundStyle(.secondary)
            } else {
                Text("Connect a bot to send a Quick Action.")
                    .font(.caption)
                    .foregroundStyle(.secondary)
            }
            quickActionButtonsRow(onSelect: onSelect)
        }
        .padding(10)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(Color.secondary.opacity(0.08), in: RoundedRectangle(cornerRadius: 8))
    }

    private func quickActionButtonsRow(onSelect: @escaping (MeetingQuickAction) -> Void) -> some View {
        HStack(spacing: 6) {
            ForEach(MeetingQuickAction.allCases) { action in
                Button {
                    onSelect(action)
                } label: {
                    Label(action.label, systemImage: action.systemImage)
                        .font(.caption2.weight(.medium))
                        .lineLimit(1)
                }
                .buttonStyle(.bordered)
                .controlSize(.small)
                .disabled(selectedBot == nil || !store.connected)
            }
        }
    }

    private func sendQuickAction(_ action: MeetingQuickAction, receipt: MeetingUploadReceipt) {
        guard let bot = selectedBot, store.connected else {
            handoffError = "No bot is available for handoff."
            return
        }
        let prompt = MeetingQuickActionPromptBuilder.buildPrompt(action: action, receipt: receipt)
        store.submit(prompt, to: bot, in: connection)
        store.pendingBotNavigation = bot.id
        dismiss()
    }

    private func sendQuickAction(_ action: MeetingQuickAction, meeting: RecentMeetingItem) {
        guard let bot = selectedBot, store.connected else {
            handoffError = "No bot is available for handoff."
            return
        }
        let prompt = MeetingQuickActionPromptBuilder.buildPrompt(action: action, meeting: meeting)
        store.submit(prompt, to: bot, in: connection)
        store.pendingBotNavigation = bot.id
        dismiss()
    }

    private var statusDotColor: Color {
        switch recorder.state {
        case .recording(_, let paused): paused ? .orange : .red
        case .processing: .blue
        case .completed: .green
        case .failed: .red
        case .idle: .secondary.opacity(0.4)
        }
    }

    private var statusTitle: String {
        switch recorder.state {
        case .recording(_, let paused): paused ? "Paused" : "Recording"
        case .processing(let stage): stage.label
        case .completed: "Uploaded"
        case .failed: "Failed"
        case .idle: "Ready"
        }
    }

    private var currentWorkspaceDisplayName: String {
        if let key = recorder.currentWorkspaceBaseURL {
            return MeetingWorkspaceIdentity.displayName(for: key)
        }
        return "current workspace"
    }

    private func workspaceBindingLabel(for item: MeetingPendingUpload, isMismatch: Bool) -> String {
        if let workspace = item.workspaceBaseURL {
            let name = MeetingWorkspaceIdentity.displayName(for: workspace)
            return isMismatch ? "Bound to \(name) (different workspace)" : "Workspace: \(name)"
        }
        return isMismatch ? "Unbound (recorded offline) — confirm destination" : "Workspace: unbound (recorded offline)"
    }

    private func pendingSubtitle(for item: MeetingPendingUpload) -> String {
        let dur = MeetingTimeFormatter.compactDuration(item.metadata.durationSeconds)
        let chunks = item.chunkPaths.count
        let chunkText = chunks > 1 ? " · \(chunks) parts" : ""
        return "\(item.metadata.visibility.label) · \(item.metadata.engine.shortLabel) · \(dur)\(chunkText)"
    }

    private func recentSubtitle(for meeting: RecentMeetingItem) -> String {
        var parts: [String] = []
        if meeting.durationSeconds > 0 {
            parts.append(MeetingTimeFormatter.compactDuration(meeting.durationSeconds))
        }
        parts.append(meeting.engine)
        if meeting.costUsd > 0 {
            parts.append(String(format: "$%.3f", meeting.costUsd))
        }
        if !meeting.startedAt.isEmpty {
            parts.append(Self.shortDateString(meeting.startedAt))
        }
        return parts.joined(separator: " · ")
    }

    private static func shortDateString(_ isoString: String) -> String {
        let parser = ISO8601DateFormatter()
        parser.formatOptions = [.withInternetDateTime, .withFractionalSeconds]
        let date = parser.date(from: isoString) ?? ISO8601DateFormatter().date(from: isoString)
        guard let date else { return String(isoString.prefix(16)) }
        return date.formatted(date: .abbreviated, time: .shortened)
    }
}

private struct MeetingLevelMeterView: View {
    let level: Float
    let paused: Bool

    var body: some View {
        VStack(alignment: .leading, spacing: 4) {
            HStack {
                Text(paused ? "Microphone Paused" : "Microphone Level")
                    .font(.caption2)
                    .foregroundStyle(.secondary)
                Spacer()
                Text("\(Int((min(max(level, 0), 1) * 100).rounded()))%")
                    .font(.caption2.monospacedDigit())
                    .foregroundStyle(.tertiary)
            }
            GeometryReader { geo in
                ZStack(alignment: .leading) {
                    Capsule().fill(Color.primary.opacity(0.1))
                    Capsule()
                        .fill(paused ? Color.orange : Color.green)
                        .frame(width: max(4, geo.size.width * CGFloat(min(max(level, 0), 1))))
                        .animation(.linear(duration: 0.08), value: level)
                }
            }
            .frame(height: 6)
        }
    }
}

private struct PendingMetadataEditorSheet: View {
    let item: MeetingPendingUpload
    let onSave: (String, MeetingVisibility, MeetingTranscriptionEngine, Bool) -> Void

    @Environment(\.dismiss) private var dismiss
    @State private var title: String
    @State private var visibility: MeetingVisibility
    @State private var engine: MeetingTranscriptionEngine
    @State private var diarize: Bool

    init(
        item: MeetingPendingUpload,
        onSave: @escaping (String, MeetingVisibility, MeetingTranscriptionEngine, Bool) -> Void
    ) {
        self.item = item
        self.onSave = onSave
        _title = State(initialValue: item.metadata.title)
        _visibility = State(initialValue: item.metadata.visibility)
        _engine = State(initialValue: item.metadata.engine)
        _diarize = State(initialValue: item.metadata.diarize)
    }

    var body: some View {
        NavigationStack {
            Form {
                Section("Title (max \(MeetingUploadMetadata.maxTitleUnicodeScalars) scalars)") {
                    TextField("Meeting title", text: $title)
                }
                Section("Destination & Transcription") {
                    Picker("Visibility", selection: $visibility) {
                        ForEach(MeetingVisibility.allCases) { v in
                            Text(v.label).tag(v)
                        }
                    }
                    Picker("Engine", selection: $engine) {
                        ForEach(MeetingTranscriptionEngine.allCases) { e in
                            Text(e.shortLabel).tag(e)
                        }
                    }
                    if engine == .deAPI {
                        Toggle("Diarize", isOn: $diarize)
                    }
                }
            }
            .navigationTitle("Edit Recording")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button("Cancel") { dismiss() }
                }
                ToolbarItem(placement: .confirmationAction) {
                    Button("Save") {
                        onSave(title, visibility, engine, diarize)
                        dismiss()
                    }
                }
            }
        }
    }
}
