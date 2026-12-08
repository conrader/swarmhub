import SwiftUI

/// Compact top-bar button inside SwarmHub.app with live recording indicator and elapsed timer.
struct MeetingRecorderToolbarButton: View {
    @State private var showingPopover = false

    var body: some View {
        StoreAware { relay in
            MeetingRecorderToolbarButtonBody(
                recorder: relay.store.meetingRecorder,
                showingPopover: $showingPopover
            )
        }
    }
}

private struct MeetingRecorderToolbarButtonBody: View {
    @ObservedObject var recorder: MeetingRecorderController
    @Binding var showingPopover: Bool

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
                    Image(systemName: recorder.pendingUploads.isEmpty ? "waveform.circle" : "waveform.circle.fill")
                        .font(.system(size: 12, weight: .medium))
                    if !recorder.pendingUploads.isEmpty {
                        Text("\(recorder.pendingUploads.count)")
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
            MeetingRecorderPopoverView(recorder: recorder)
        }
    }
}

/// Full per-recording controls popover: Start/Stop, live timer, dual-channel level meters,
/// Mode (`Call` / `Offline`), Visibility (`Work` / `Personal`), Engine (`Local ($0)` / `deAPI`),
/// pre-upload deAPI price confirmation, and offline retry queue.
struct MeetingRecorderPopoverView: View {
    @ObservedObject var recorder: MeetingRecorderController

    var body: some View {
        VStack(alignment: .leading, spacing: 12) {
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
        }
        .padding(14)
        .frame(width: 330)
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
            }
            pendingUploadsRow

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
            VStack(alignment: .leading, spacing: 6) {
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
    private var pendingUploadsRow: some View {
        if !recorder.pendingUploads.isEmpty {
            HStack {
                Text("\(recorder.pendingUploads.count) recording(s) buffered locally")
                    .font(.caption)
                    .foregroundStyle(.secondary)
                Spacer()
                Button("Retry Upload") {
                    Task { await recorder.retryPendingUploads() }
                }
                .buttonStyle(.bordered)
                .controlSize(.small)
            }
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
