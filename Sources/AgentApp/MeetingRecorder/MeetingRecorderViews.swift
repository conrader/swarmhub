import AppKit
import SwiftUI
import UniformTypeIdentifiers

/// Compact top-bar button inside SwarmHub.app with live recording indicator and elapsed timer.
struct MeetingRecorderToolbarButton: View {
    @State private var showingPopover = false

    var body: some View {
        StoreAware { relay in
            MeetingRecorderToolbarButtonBody(
                recorder: relay.store.meetingRecorder,
                store: relay.store,
                showingPopover: $showingPopover
            )
        }
    }
}

private struct MeetingRecorderToolbarButtonBody: View {
    @ObservedObject var recorder: MeetingRecorderController
    let store: AppStore
    @Binding var showingPopover: Bool

    private var badgeCount: Int {
        recorder.pendingUploads.count + recorder.orphanRecordings.count
    }

    var body: some View {
        Button {
            showingPopover.toggle()
        } label: {
            HStack(spacing: 5) {
                if recorder.isRecording {
                    Circle()
                        .fill(Color.red)
                        .frame(width: 7, height: 7)
                    Text(recorder.formattedElapsed)
                        .font(.system(size: 11, weight: .semibold).monospacedDigit())
                        .foregroundStyle(Color.red)
                } else {
                    Image(systemName: badgeCount == 0 ? "waveform.circle" : "waveform.circle.fill")
                        .font(.system(size: 12, weight: .medium))
                    if badgeCount > 0 {
                        Text("\(badgeCount)")
                            .font(.system(size: 10, weight: .semibold).monospacedDigit())
                    }
                }
            }
            .padding(.horizontal, recorder.isRecording ? 7 : 6)
            .frame(height: 24)
            .contentShape(Rectangle())
        }
        .buttonStyle(.bordered)
        .controlSize(.small)
        .fixedSize()
        .help(recorder.isRecording ? "Recording meeting (\(recorder.formattedElapsed))" : "Meeting & Call Recorder")
        .accessibilityLabel(recorder.isRecording ? "Meeting recording active \(recorder.formattedElapsed)" : "Meeting Recorder")
        .accessibilityIdentifier("meeting.recorder.button")
        .popover(isPresented: $showingPopover, arrowEdge: .bottom) {
            MeetingRecorderPopoverView(recorder: recorder, store: store)
        }
    }
}

/// Full per-recording controls popover: Start/Stop, live timer, dual-channel level meters,
/// Mode (`Call` / `Offline`), Visibility (`Work` / `Personal`), Engine (`Local ($0)` / `deAPI`),
/// local audio import (`.m4a`/`.caf`), Quick Voice Memo, offline/orphan recovery queue,
/// recent ingested meetings (`GET /api/meetings`), and Post-Meeting Quick Actions (`Spotkanie -> Działania`).
struct MeetingRecorderPopoverView: View {
    @ObservedObject var recorder: MeetingRecorderController
    let store: AppStore?

    @State private var selectedBotID: UUID? = nil
    @State private var expandedMeetingID: String? = nil
    @State private var quickActionBanner: String? = nil

    init(recorder: MeetingRecorderController, store: AppStore? = nil) {
        self.recorder = recorder
        self.store = store
    }

    private var targetBots: [Bot] {
        store?.meetingQuickActionTargetBots() ?? []
    }

    private var selectedTargetBot: Bot? {
        if let selectedBotID, let match = targetBots.first(where: { $0.id == selectedBotID }) {
            return match
        }
        return store?.defaultMeetingQuickActionBot()
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 10) {
            headerRow

            if !recorder.isRecording {
                TextField("Meeting title (optional)", text: $recorder.meetingTitle)
                    .textFieldStyle(.roundedBorder)
                    .font(.callout)
                    .disabled(recorder.state.isBusy)
                    .accessibilityIdentifier("meeting.recorder.title")
            }

            if recorder.isRecording {
                liveMetersSection
            }

            if let notice = recorder.fallbackNotice {
                HStack(alignment: .top, spacing: 6) {
                    Image(systemName: "exclamationmark.triangle.fill")
                        .foregroundStyle(.orange)
                    Text(notice)
                        .font(.caption)
                        .foregroundStyle(.secondary)
                        .fixedSize(horizontal: false, vertical: true)
                }
                .padding(8)
                .frame(maxWidth: .infinity, alignment: .leading)
                .background(Color.orange.opacity(0.1), in: RoundedRectangle(cornerRadius: 6))
                .accessibilityIdentifier("meeting.recorder.fallbackNotice")
            }

            controlsSection

            if recorder.engine == .deAPI {
                priceEstimateBanner
            }

            statusAndActionSection

            if !recorder.isRecording {
                QuickVoiceMemoPopoverSection(
                    voiceMemo: recorder.voiceMemo,
                    isMeetingBusy: recorder.isBusy,
                    targetBot: selectedTargetBot,
                    store: store
                )

                Divider()
                recentAndPendingSection
            }
        }
        .padding(14)
        .frame(width: 370)
        .onAppear {
            recorder.refreshLocalRecordings()
            if selectedBotID == nil {
                selectedBotID = store?.defaultMeetingQuickActionBot()?.id
            }
        }
        .task {
            await recorder.refreshRecentMeetings()
        }
    }

    private var headerRow: some View {
        HStack {
            HStack(spacing: 6) {
                Circle()
                    .fill(recorder.isRecording ? Color.red : Color.secondary.opacity(0.4))
                    .frame(width: 8, height: 8)
                Text("Meeting Recorder")
                    .font(.headline)
            }
            Spacer()
            Text(recorder.formattedElapsed)
                .font(.system(.callout, design: .monospaced).weight(.semibold))
                .foregroundStyle(recorder.isRecording ? Color.red : .secondary)
                .accessibilityIdentifier("meeting.recorder.timer")
        }
    }

    private var liveMetersSection: some View {
        VStack(alignment: .leading, spacing: 6) {
            MeetingLevelMeterRow(
                label: recorder.mode == .call ? "Mic (L · Konrad)" : "Mic",
                level: recorder.micLevel,
                tint: .green
            )
            if recorder.mode == .call && recorder.fallbackNotice == nil {
                MeetingLevelMeterRow(
                    label: "System (R · Other)",
                    level: recorder.systemLevel,
                    tint: .blue
                )
            }
        }
        .padding(8)
        .background(Color.primary.opacity(0.04), in: RoundedRectangle(cornerRadius: 8))
    }

    private var controlsSection: some View {
        VStack(alignment: .leading, spacing: 8) {
            VStack(alignment: .leading, spacing: 3) {
                Text("Mode").font(.caption).foregroundStyle(.secondary)
                Picker("Mode", selection: $recorder.mode) {
                    ForEach(MeetingCaptureMode.allCases) { item in
                        Text(item.label).tag(item)
                    }
                }
                .pickerStyle(.segmented)
                .labelsHidden()
                .disabled(recorder.state.isBusy)
                .accessibilityIdentifier("meeting.recorder.mode")
            }

            VStack(alignment: .leading, spacing: 3) {
                Text("Visibility").font(.caption).foregroundStyle(.secondary)
                Picker("Visibility", selection: $recorder.visibility) {
                    ForEach(MeetingVisibility.allCases) { item in
                        Text(item.detailLabel).tag(item)
                    }
                }
                .pickerStyle(.segmented)
                .labelsHidden()
                .disabled(recorder.state.isBusy)
                .accessibilityIdentifier("meeting.recorder.visibility")
            }

            VStack(alignment: .leading, spacing: 3) {
                Text("Transcription Engine").font(.caption).foregroundStyle(.secondary)
                Picker("Engine", selection: $recorder.engine) {
                    ForEach(MeetingTranscriptionEngine.allCases) { item in
                        Text(item.shortLabel).tag(item)
                    }
                }
                .pickerStyle(.segmented)
                .labelsHidden()
                .disabled(recorder.state.isBusy)
                .accessibilityIdentifier("meeting.recorder.engine")
            }
        }
    }

    private var priceEstimateBanner: some View {
        HStack(spacing: 6) {
            Image(systemName: "dollarsign.circle")
                .foregroundStyle(.secondary)
            Text(recorder.preUploadPriceText)
                .font(.caption.monospacedDigit())
                .foregroundStyle(.secondary)
            Spacer()
            Toggle("Diarize", isOn: $recorder.diarize)
                .toggleStyle(.checkbox)
                .font(.caption)
                .disabled(recorder.state.isBusy)
        }
        .padding(.horizontal, 8)
        .padding(.vertical, 6)
        .background(Color.secondary.opacity(0.08), in: RoundedRectangle(cornerRadius: 6))
        .accessibilityIdentifier("meeting.recorder.priceEstimate")
    }

    @ViewBuilder
    private var statusAndActionSection: some View {
        switch recorder.state {
        case .idle:
            HStack(spacing: 8) {
                Button {
                    Task { await recorder.startRecording() }
                } label: {
                    Label("Start Recording", systemImage: "record.circle")
                        .frame(maxWidth: .infinity)
                }
                .buttonStyle(.borderedProminent)
                .tint(.red)
                .accessibilityIdentifier("meeting.recorder.start")

                Button {
                    presentAudioImportPanel()
                } label: {
                    Label("Import Audio (.m4a/.caf)", systemImage: "square.and.arrow.down")
                }
                .buttonStyle(.bordered)
                .help("Import an existing .m4a, .caf, or .wav recording through the chunk/quote/upload pipeline")
                .accessibilityIdentifier("meeting.recorder.import")
            }

        case .recording:
            HStack(spacing: 8) {
                Button(role: .destructive) {
                    Task { await recorder.stopRecording() }
                } label: {
                    Label("Stop & Process", systemImage: "stop.circle.fill")
                        .frame(maxWidth: .infinity)
                }
                .buttonStyle(.borderedProminent)
                .tint(.red)
                .accessibilityIdentifier("meeting.recorder.stop")

                Button("Cancel") {
                    Task { await recorder.cancelRecording() }
                }
                .buttonStyle(.bordered)
            }

        case .processing(let stage):
            if case .awaitingUploadConfirmation(let estimatedUSD) = stage {
                VStack(alignment: .leading, spacing: 8) {
                    Text(String(format: "Estimated deAPI cost: ~$%.3f USD. Upload to workspace?", estimatedUSD))
                        .font(.caption)
                        .foregroundStyle(.primary)
                        .fixedSize(horizontal: false, vertical: true)
                    HStack(spacing: 8) {
                        Button("Upload via deAPI") {
                            Task { await recorder.confirmStagedUpload() }
                        }
                        .buttonStyle(.borderedProminent)
                        Button("Use Local ($0)") {
                            Task { await recorder.switchStagedUploadToLocal() }
                        }
                        .buttonStyle(.bordered)
                    }
                }
                .padding(8)
                .background(Color.accentColor.opacity(0.08), in: RoundedRectangle(cornerRadius: 6))
            } else {
                HStack(spacing: 8) {
                    ProgressView().controlSize(.small)
                    Text(stage.label).font(.callout).foregroundStyle(.secondary)
                }
                .frame(maxWidth: .infinity, alignment: .leading)
            }

        case .completed(let receipt):
            VStack(alignment: .leading, spacing: 8) {
                HStack {
                    Label("Saved to \(receipt.project)", systemImage: "checkmark.circle.fill")
                        .font(.callout.weight(.medium))
                        .foregroundStyle(.green)
                    Spacer()
                    Button("Done") { recorder.dismissStatus() }
                        .buttonStyle(.borderless)
                        .font(.caption)
                }
                Text(receipt.wikiPath)
                    .font(.caption.monospaced())
                    .foregroundStyle(.secondary)
                    .lineLimit(1)
                    .truncationMode(.middle)
                if receipt.jarvisNotified {
                    Text("Jarvis notified with summary & action items.")
                        .font(.caption)
                        .foregroundStyle(.secondary)
                }

                quickActionsPanel(for: MeetingActionContext(receipt: receipt))

                Button {
                    Task { await recorder.startRecording() }
                } label: {
                    Label("New Recording", systemImage: "record.circle")
                        .frame(maxWidth: .infinity)
                }
                .buttonStyle(.bordered)
            }

        case .failed(let message):
            VStack(alignment: .leading, spacing: 6) {
                Text(message)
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

    @ViewBuilder
    private func quickActionsPanel(for context: MeetingActionContext) -> some View {
        VStack(alignment: .leading, spacing: 6) {
            HStack(spacing: 6) {
                Text("Spotkanie → Działania")
                    .font(.caption.weight(.semibold))
                    .foregroundStyle(.secondary)
                Spacer()
                if !targetBots.isEmpty {
                    Picker("Bot", selection: Binding(
                        get: { selectedTargetBot?.id ?? targetBots[0].id },
                        set: { selectedBotID = $0 }
                    )) {
                        ForEach(targetBots) { bot in
                            Text(bot.name).tag(bot.id)
                        }
                    }
                    .labelsHidden()
                    .controlSize(.mini)
                    .frame(maxWidth: 140)
                    .accessibilityIdentifier("meeting.quickActions.botPicker")
                }
            }

            LazyVGrid(columns: [GridItem(.flexible(), spacing: 6), GridItem(.flexible(), spacing: 6)], spacing: 6) {
                ForEach(MeetingQuickAction.allCases) { action in
                    Button {
                        triggerQuickAction(action, context: context)
                    } label: {
                        Label(action.label, systemImage: action.systemImage)
                            .font(.caption)
                            .frame(maxWidth: .infinity, alignment: .leading)
                    }
                    .buttonStyle(.bordered)
                    .controlSize(.small)
                    .disabled(selectedTargetBot == nil)
                    .accessibilityIdentifier("meeting.quickAction.\(action.rawValue)")
                }
            }

            Text("Drafty odpowiedzi tworzą wyłącznie drafty do akceptacji (nigdy auto-send).")
                .font(.caption2)
                .foregroundStyle(.tertiary)

            if let quickActionBanner {
                Text(quickActionBanner)
                    .font(.caption2)
                    .foregroundStyle(.green)
            }
        }
        .padding(8)
        .background(Color.primary.opacity(0.04), in: RoundedRectangle(cornerRadius: 8))
    }

    private func triggerQuickAction(_ action: MeetingQuickAction, context: MeetingActionContext) {
        guard let store, let target = selectedTargetBot else { return }
        if store.runMeetingQuickAction(action, context: context, targetBot: target) {
            quickActionBanner = "Wysłano „\(action.label)” do \(target.name)."
        }
    }

    private var recentAndPendingSection: some View {
        VStack(alignment: .leading, spacing: 8) {
            HStack {
                Text("Recent & Pending")
                    .font(.caption.weight(.semibold))
                    .foregroundStyle(.secondary)
                Spacer()
                if recorder.isLoadingRecentMeetings {
                    ProgressView().controlSize(.mini)
                }
                Button {
                    recorder.refreshLocalRecordings()
                    Task { await recorder.refreshRecentMeetings() }
                } label: {
                    Image(systemName: "arrow.clockwise")
                        .font(.caption)
                }
                .buttonStyle(.borderless)
                .help("Refresh recent & pending recordings")
                .accessibilityIdentifier("meeting.recorder.refresh")
            }

            ScrollView {
                VStack(alignment: .leading, spacing: 6) {
                    ForEach(recorder.pendingUploads) { item in
                        pendingUploadRow(item)
                    }

                    ForEach(recorder.orphanRecordings) { orphan in
                        orphanRecordingRow(orphan)
                    }

                    if let err = recorder.recentMeetingsError, recorder.recentMeetings.isEmpty {
                        Text("History unavailable: \(err)")
                            .font(.caption2)
                            .foregroundStyle(.secondary)
                    } else if recorder.recentMeetings.isEmpty && recorder.pendingUploads.isEmpty && recorder.orphanRecordings.isEmpty {
                        Text("No pending or recent meetings yet.")
                            .font(.caption2)
                            .foregroundStyle(.tertiary)
                    } else {
                        ForEach(recorder.recentMeetings.prefix(15)) { meeting in
                            recentMeetingRow(meeting)
                        }
                    }
                }
                .frame(maxWidth: .infinity, alignment: .leading)
            }
            .frame(maxHeight: 200)
        }
    }

    private func pendingUploadRow(_ item: MeetingPendingUpload) -> some View {
        VStack(alignment: .leading, spacing: 4) {
            HStack(spacing: 6) {
                Image(systemName: "clock.arrow.circlepath")
                    .font(.caption)
                    .foregroundStyle(.orange)
                Text(item.metadata.title)
                    .font(.caption.weight(.medium))
                    .lineLimit(1)
                Spacer()
                Text(MeetingTimeFormatter.format(item.metadata.durationSeconds))
                    .font(.caption2.monospacedDigit())
                    .foregroundStyle(.secondary)
            }
            if let err = item.lastError, !err.isEmpty {
                Text(err)
                    .font(.caption2)
                    .foregroundStyle(.red)
                    .lineLimit(2)
            }
            HStack(spacing: 6) {
                Button("Retry") {
                    Task { await recorder.retryPendingUpload(id: item.id) }
                }
                .buttonStyle(.bordered)
                .controlSize(.mini)
                .disabled(recorder.state.isBusy)

                Button("Re-export") {
                    Task { await recorder.reexportPendingUpload(id: item.id) }
                }
                .buttonStyle(.bordered)
                .controlSize(.mini)
                .disabled(recorder.state.isBusy)

                Spacer()
                Button(role: .destructive) {
                    recorder.deletePendingUpload(id: item.id)
                } label: {
                    Image(systemName: "trash")
                }
                .buttonStyle(.borderless)
                .controlSize(.mini)
                .disabled(recorder.isPendingUploadProcessing(id: item.id))
                .help("Delete local buffered recording")
            }
        }
        .padding(7)
        .background(Color.orange.opacity(0.08), in: RoundedRectangle(cornerRadius: 7))
    }

    private func orphanRecordingRow(_ orphan: MeetingOrphanRecording) -> some View {
        VStack(alignment: .leading, spacing: 4) {
            HStack(spacing: 6) {
                Image(systemName: "exclamationmark.circle")
                    .font(.caption)
                    .foregroundStyle(.yellow)
                Text(orphan.displayTitle)
                    .font(.caption.weight(.medium))
                    .lineLimit(1)
                Spacer()
                Text(orphan.formattedSize)
                    .font(.caption2.monospacedDigit())
                    .foregroundStyle(.secondary)
            }
            Text(orphan.cafURL != nil ? "Orphan capture (.caf) ready to recover" : "Orphan audio (.m4a) ready to upload")
                .font(.caption2)
                .foregroundStyle(.secondary)
            HStack(spacing: 6) {
                Button("Recover") {
                    Task { await recorder.recoverOrphanRecording(orphan) }
                }
                .buttonStyle(.borderedProminent)
                .controlSize(.mini)
                .disabled(recorder.state.isBusy)

                Spacer()
                Button(role: .destructive) {
                    recorder.deleteOrphanRecording(orphan)
                } label: {
                    Image(systemName: "trash")
                }
                .buttonStyle(.borderless)
                .controlSize(.mini)
                .disabled(recorder.isOrphanProcessing(orphan))
                .help("Delete orphaned recording files")
            }
        }
        .padding(7)
        .background(Color.yellow.opacity(0.08), in: RoundedRectangle(cornerRadius: 7))
    }

    private func recentMeetingRow(_ meeting: MeetingRemoteSummary) -> some View {
        let isExpanded = expandedMeetingID == meeting.id
        return VStack(alignment: .leading, spacing: 5) {
            HStack(spacing: 6) {
                Text(meeting.title)
                    .font(.caption.weight(.medium))
                    .lineLimit(1)
                Spacer()
                Text(meeting.visibility.label)
                    .font(.caption2)
                    .padding(.horizontal, 5)
                    .padding(.vertical, 1)
                    .background(Color.secondary.opacity(0.14), in: Capsule())
                if let dur = meeting.formattedDuration {
                    Text(dur)
                        .font(.caption2.monospacedDigit())
                        .foregroundStyle(.secondary)
                }
                Button(isExpanded ? "Hide" : "Actions") {
                    expandedMeetingID = isExpanded ? nil : meeting.id
                }
                .buttonStyle(.bordered)
                .controlSize(.mini)
            }

            if let excerpt = meeting.displayExcerpt {
                Text(excerpt)
                    .font(.caption2)
                    .foregroundStyle(.secondary)
                    .lineLimit(2)
            } else if let wiki = meeting.wikiPath {
                Text(wiki)
                    .font(.caption2.monospaced())
                    .foregroundStyle(.tertiary)
                    .lineLimit(1)
                    .truncationMode(.middle)
            }

            if isExpanded {
                quickActionsPanel(for: MeetingActionContext(summary: meeting))
            }
        }
        .padding(7)
        .background(Color.primary.opacity(0.035), in: RoundedRectangle(cornerRadius: 7))
    }

    private func presentAudioImportPanel() {
        let panel = NSOpenPanel()
        panel.title = "Import Meeting Audio (.m4a / .caf)"
        panel.canChooseFiles = true
        panel.canChooseDirectories = false
        panel.allowsMultipleSelection = false
        var types: [UTType] = [.mpeg4Audio, .audio]
        if let caf = UTType(filenameExtension: "caf") {
            types.insert(caf, at: 0)
        }
        if let m4a = UTType(filenameExtension: "m4a") {
            types.insert(m4a, at: 0)
        }
        panel.allowedContentTypes = types
        panel.begin { response in
            guard response == .OK, let url = panel.url else { return }
            Task { @MainActor in
                await recorder.importAudioFile(at: url)
            }
        }
    }
}

/// Isolated leaf view inside `MeetingRecorderPopoverView` for Quick Voice Memo so memo timers
/// and mic level updates never re-render the rest of the app.
private struct QuickVoiceMemoPopoverSection: View {
    @ObservedObject var voiceMemo: QuickVoiceMemoController
    let isMeetingBusy: Bool
    let targetBot: Bot?
    let store: AppStore?
    @State private var deliveredNote: String? = nil

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            HStack(spacing: 8) {
                Image(systemName: "mic.fill")
                    .font(.caption)
                    .foregroundStyle(voiceMemo.isRecording ? .red : .secondary)
                Text("Quick Voice Memo ($0)")
                    .font(.caption.weight(.semibold))
                    .foregroundStyle(.secondary)
                Spacer()
                if voiceMemo.isRecording {
                    Text(voiceMemo.formattedElapsed)
                        .font(.caption.monospacedDigit().weight(.semibold))
                        .foregroundStyle(.red)
                    Button("Stop") {
                        Task { await deliverOnStop() }
                    }
                    .buttonStyle(.borderedProminent)
                    .tint(.red)
                    .controlSize(.mini)
                    Button("Cancel") {
                        Task {
                            deliveredNote = nil
                            await voiceMemo.cancelRecording()
                        }
                    }
                    .buttonStyle(.bordered)
                    .controlSize(.mini)
                } else if case .transcribing = voiceMemo.state {
                    ProgressView().controlSize(.mini)
                    Text("Transcribing…").font(.caption2).foregroundStyle(.secondary)
                } else {
                    Button {
                        deliveredNote = nil
                        Task { await voiceMemo.startRecording() }
                    } label: {
                        Label("Voice Note", systemImage: "mic")
                    }
                    .buttonStyle(.bordered)
                    .controlSize(.mini)
                    .disabled(isMeetingBusy || voiceMemo.isBusy)
                    .accessibilityIdentifier("meeting.voiceMemo.start")
                }
            }

            if voiceMemo.isRecording {
                MeetingLevelMeterRow(label: "Mic", level: voiceMemo.micLevel, tint: .green)
            } else if case .ready(let result) = voiceMemo.state {
                VStack(alignment: .leading, spacing: 4) {
                    if let transcript = result.transcript {
                        Text(transcript)
                            .font(.caption)
                            .lineLimit(3)
                    } else {
                        Text(voiceMemo.fallbackNotice ?? "Attached voice memo (.m4a).")
                            .font(.caption2)
                            .foregroundStyle(.secondary)
                    }
                    if let deliveredNote {
                        Text(deliveredNote)
                            .font(.caption2)
                            .foregroundStyle(.green)
                    }
                    HStack(spacing: 6) {
                        if let store, let targetBot {
                            if deliveredNote == nil {
                                Button("Insert into \(targetBot.name)") {
                                    Task {
                                        store.openAndFocusComposer(.bot(targetBot))
                                        if await store.deliverVoiceMemo(result, to: targetBot, recorder: store.meetingRecorder) {
                                            deliveredNote = "Inserted into \(targetBot.name)'s draft."
                                        }
                                    }
                                }
                                .buttonStyle(.bordered)
                                .controlSize(.mini)
                            }

                            if let transcript = result.transcript {
                                Button("Send") {
                                    store.openAndFocusComposer(.bot(targetBot))
                                    _ = store.send(
                                        text: transcript,
                                        attachments: [],
                                        bot: targetBot,
                                        conversation: targetBot,
                                        replyToID: nil,
                                        waitWhenFull: true
                                    )
                                    deliveredNote = nil
                                    voiceMemo.dismissStatus(cleanupFiles: true)
                                }
                                .buttonStyle(.borderedProminent)
                                .controlSize(.mini)
                            }
                        }
                        Spacer()
                        Button("Dismiss") {
                            deliveredNote = nil
                            voiceMemo.dismissStatus(cleanupFiles: true)
                        }
                        .buttonStyle(.borderless)
                        .controlSize(.mini)
                    }
                }
            } else if case .failed(let msg) = voiceMemo.state {
                HStack {
                    Text(msg).font(.caption2).foregroundStyle(.red).lineLimit(2)
                    Spacer()
                    Button("Dismiss") {
                        deliveredNote = nil
                        voiceMemo.dismissStatus()
                    }
                    .buttonStyle(.borderless)
                    .controlSize(.mini)
                }
            }
        }
        .padding(8)
        .background(Color.primary.opacity(0.035), in: RoundedRectangle(cornerRadius: 8))
    }

    private func deliverOnStop() async {
        guard let result = await voiceMemo.stopRecording() else { return }
        if let store, let targetBot {
            if await store.deliverVoiceMemo(result, to: targetBot, recorder: store.meetingRecorder) {
                deliveredNote = result.transcript != nil
                    ? "Inserted transcript into \(targetBot.name)'s draft."
                    : "Attached .m4a voice note to \(targetBot.name)'s draft."
            }
        }
    }
}

/// Compact leaf mic button embedded in `ChatComposerHost` (`ComposerView` bottom bar) so
/// voice memo timers & levels never invalidate the composer or transcript.
struct QuickVoiceMemoComposerControl: View {
    @ObservedObject var voiceMemo: QuickVoiceMemoController
    var targetBotID: UUID? = nil
    let onDeliver: ((QuickVoiceMemoResult) -> Void)?

    var body: some View {
        HStack(spacing: 4) {
            if voiceMemo.isRecording {
                Button {
                    Task {
                        if let result = await voiceMemo.stopRecording() {
                            onDeliver?(result)
                        }
                    }
                } label: {
                    HStack(spacing: 4) {
                        Image(systemName: "stop.circle.fill")
                            .foregroundStyle(.red)
                        Text(voiceMemo.formattedElapsed)
                            .font(.caption.monospacedDigit())
                    }
                }
                .help("Stop voice memo and insert into draft")
                .accessibilityIdentifier("composer.voiceMemo.stop")

                Button {
                    Task { await voiceMemo.cancelRecording() }
                } label: {
                    Image(systemName: "xmark")
                }
                .help("Cancel voice memo")
                .accessibilityIdentifier("composer.voiceMemo.cancel")
            } else if case .transcribing = voiceMemo.state {
                HStack(spacing: 4) {
                    ProgressView().controlSize(.mini)
                    Text("Transcribing…").font(.caption)
                }
            } else {
                Button {
                    Task { await voiceMemo.startRecording(targetBotID: targetBotID) }
                } label: {
                    Label("Voice Note", systemImage: "mic")
                }
                .help("Record a local $0 voice note into this draft")
                .accessibilityIdentifier("composer.voiceMemo.start")
            }
        }
    }
}

/// Compact banner rendered in `ComposerView` when a voice memo delivery fails,
/// recording fails, or local transcription falls back to audio attachment(s).
struct QuickVoiceMemoStatusBanner: View {
    @ObservedObject var voiceMemo: QuickVoiceMemoController
    let onRetryDeliver: ((QuickVoiceMemoResult) -> Void)?

    var body: some View {
        if let failure = voiceMemo.deliveryFailure {
            HStack(spacing: 8) {
                Image(systemName: "exclamationmark.triangle.fill")
                    .foregroundStyle(.orange)
                Text(failure.message)
                    .font(.caption)
                    .foregroundStyle(.primary)
                    .textSelection(.enabled)
                    .lineLimit(3)
                Spacer(minLength: 4)
                Button("Reveal in Finder") {
                    NSWorkspace.shared.activateFileViewerSelecting(failure.result.audioURLs)
                }
                .buttonStyle(.bordered)
                .controlSize(.mini)
                if let onRetryDeliver {
                    Button("Retry") {
                        onRetryDeliver(failure.result)
                    }
                    .buttonStyle(.bordered)
                    .controlSize(.mini)
                }
                Button {
                    voiceMemo.dismissStatus(cleanupFiles: false)
                } label: {
                    Image(systemName: "xmark")
                }
                .buttonStyle(.plain)
                .help("Dismiss (keeps saved audio file)")
            }
            .padding(.horizontal, 8)
            .padding(.vertical, 6)
            .background(Color.orange.opacity(0.12), in: RoundedRectangle(cornerRadius: 6, style: .continuous))
            .accessibilityIdentifier("composer.voiceMemo.deliveryFailure")
        } else if case .failed(let message) = voiceMemo.state {
            HStack(spacing: 8) {
                Image(systemName: "exclamationmark.triangle.fill")
                    .foregroundStyle(.red)
                Text(message)
                    .font(.caption)
                    .foregroundStyle(.primary)
                    .textSelection(.enabled)
                    .lineLimit(2)
                Spacer(minLength: 4)
                Button {
                    voiceMemo.dismissStatus(cleanupFiles: false)
                } label: {
                    Image(systemName: "xmark")
                }
                .buttonStyle(.plain)
                .help("Dismiss")
            }
            .padding(.horizontal, 8)
            .padding(.vertical, 6)
            .background(Color.red.opacity(0.1), in: RoundedRectangle(cornerRadius: 6, style: .continuous))
            .accessibilityIdentifier("composer.voiceMemo.error")
        } else if let notice = voiceMemo.fallbackNotice {
            HStack(spacing: 6) {
                Image(systemName: "waveform")
                    .foregroundStyle(.secondary)
                Text(notice)
                    .font(.caption)
                    .foregroundStyle(.secondary)
                    .lineLimit(2)
                Spacer(minLength: 4)
                Button {
                    voiceMemo.clearDeliveryFailure()
                } label: {
                    Image(systemName: "xmark")
                }
                .buttonStyle(.plain)
            }
            .padding(.horizontal, 6)
            .padding(.vertical, 3)
        }
    }
}

struct MeetingLevelMeterRow: View {
    let label: String
    let level: Float
    let tint: Color

    var body: some View {
        VStack(alignment: .leading, spacing: 2) {
            HStack {
                Text(label).font(.caption2).foregroundStyle(.secondary)
                Spacer()
                Text("\(Int((min(max(level, 0), 1) * 100).rounded()))%")
                    .font(.caption2.monospacedDigit())
                    .foregroundStyle(.tertiary)
            }
            GeometryReader { geo in
                ZStack(alignment: .leading) {
                    Capsule().fill(Color.primary.opacity(0.1))
                    Capsule()
                        .fill(tint)
                        .frame(width: max(2, geo.size.width * CGFloat(min(max(level, 0), 1))))
                }
            }
            .frame(height: 5)
        }
    }
}
