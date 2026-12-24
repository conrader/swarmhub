import SwiftUI

/// Compact 28×28 microphone button rendered inside the chat composer row.
/// Observes `VoiceMessageController` directly so live recording ticks never invalidate `ChatView`.
struct VoiceMessageMicButton: View {
    @ObservedObject var controller: VoiceMessageController
    let target: VoiceMessageTarget

    var body: some View {
        Button {
            Task { await controller.startRecording(for: target) }
        } label: {
            Image(systemName: "mic")
                .font(.system(size: 14, weight: .medium))
                .frame(width: ComposerMetrics.control, height: ComposerMetrics.control)
                .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .foregroundStyle(controller.isBusy ? .tertiary : .secondary)
        .disabled(controller.isBusy)
        .accessibilityLabel(L10n.tr("Record voice message"))
        .accessibilityHint(L10n.tr("Records your microphone and sends the transcript to this chat."))
        .accessibilityIdentifier("composer.voiceMessage.record")
        .help(L10n.tr("Record voice message (%@)", AppCommand.voiceMessage.shortcutText))
        .frame(width: ComposerMetrics.control, height: ComposerMetrics.control)
        .chromeProbe("composer_voice")
    }
}

/// Active recording, transcribing, and failure/retry bar shown inside the composer card.
/// Keeps any existing typed draft visible and untouched.
struct VoiceMessageActiveBar: View {
    @ObservedObject var controller: VoiceMessageController
    let currentTarget: VoiceMessageTarget
    var targetName: ((VoiceMessageTarget) -> String?)? = nil

    var body: some View {
        switch controller.state {
        case .idle:
            EmptyView()

        case .recording(let target, _):
            HStack(spacing: 8) {
                Circle()
                    .fill(Color.red)
                    .frame(width: 8, height: 8)
                    .accessibilityHidden(true)

                HStack(spacing: 3) {
                    Text(controller.formattedElapsed)
                        .font(.system(.callout, design: .monospaced).weight(.semibold))
                        .monospacedDigit()
                        .foregroundStyle(Color.red)
                    Text("/ \(controller.formattedMaxDuration)")
                        .font(.system(.caption, design: .monospaced))
                        .monospacedDigit()
                        .foregroundStyle(.secondary)
                }
                .accessibilityElement(children: .ignore)
                .accessibilityLabel(L10n.tr("Recording duration %@ of %@", controller.formattedElapsed, controller.formattedMaxDuration))
                .accessibilityIdentifier("composer.voiceMessage.elapsed")

                VoiceMessageLevelMeter(level: controller.micLevel)
                    .frame(width: 48, height: 6)
                    .accessibilityHidden(true)

                if target != currentTarget, let name = targetName?(target) {
                    Text(L10n.tr("For %@", name))
                        .font(.caption)
                        .foregroundStyle(.secondary)
                        .lineLimit(1)
                        .truncationMode(.tail)
                }

                Spacer(minLength: 4)

                Button {
                    Task { await controller.cancelRecording() }
                } label: {
                    Text(L10n.tr("Cancel"))
                }
                .buttonStyle(.appleSecondary)
                .controlSize(.small)
                .accessibilityLabel(L10n.tr("Cancel voice message"))
                .accessibilityIdentifier("composer.voiceMessage.cancel")
                .help(L10n.tr("Cancel voice message"))

                Button {
                    Task { await controller.sendRecording() }
                } label: {
                    Label(L10n.tr("Send"), systemImage: "arrow.up")
                }
                .buttonStyle(.appleProminent)
                .controlSize(.small)
                .accessibilityLabel(L10n.tr("Send voice message"))
                .accessibilityIdentifier("composer.voiceMessage.send")
                .help(L10n.tr("Stop recording and send voice message"))
            }
            .padding(.horizontal, 10)
            .padding(.vertical, 6)
            .background(Color.red.opacity(0.08), in: RoundedRectangle(cornerRadius: 8, style: .continuous))
            .overlay(
                RoundedRectangle(cornerRadius: 8, style: .continuous)
                    .strokeBorder(Color.red.opacity(0.24), lineWidth: 1)
            )
            .accessibilityElement(children: .contain)
            .accessibilityIdentifier("composer.voiceMessage.recordingBar")

        case .transcribing(let target):
            HStack(spacing: 8) {
                ProgressView()
                    .controlSize(.small)
                Text(L10n.tr("Transcribing…"))
                    .font(.callout.weight(.medium))
                    .foregroundStyle(.secondary)
                if target != currentTarget, let name = targetName?(target) {
                    Text(L10n.tr("For %@", name))
                        .font(.caption)
                        .foregroundStyle(.tertiary)
                        .lineLimit(1)
                        .truncationMode(.tail)
                }
                Spacer(minLength: 0)
            }
            .padding(.horizontal, 10)
            .padding(.vertical, 6)
            .background(Color.primary.opacity(0.045), in: RoundedRectangle(cornerRadius: 8, style: .continuous))
            .accessibilityElement(children: .combine)
            .accessibilityLabel(L10n.tr("Transcribing…"))
            .accessibilityIdentifier("composer.voiceMessage.transcribing")

        case .failed(let kind, let pending):
            HStack(spacing: 8) {
                Image(systemName: "exclamationmark.triangle.fill")
                    .foregroundStyle(pending == nil ? Color.orange : Color.red)
                    .accessibilityHidden(true)

                VStack(alignment: .leading, spacing: 2) {
                    Text(kind.localizedMessage)
                        .font(.caption)
                        .foregroundStyle(.primary)
                        .textSelection(.enabled)
                        .fixedSize(horizontal: false, vertical: true)
                    if let pending, pending.target != currentTarget, let name = targetName?(pending.target) {
                        Text(L10n.tr("For %@", name))
                            .font(.caption2)
                            .foregroundStyle(.secondary)
                            .lineLimit(1)
                            .truncationMode(.tail)
                    }
                }
                .frame(maxWidth: .infinity, alignment: .leading)

                if pending != nil {
                    Button(L10n.tr("Retry")) {
                        Task { await controller.retryPending() }
                    }
                    .buttonStyle(.appleProminent)
                    .controlSize(.small)
                    .accessibilityLabel(L10n.tr("Retry voice message"))
                    .accessibilityIdentifier("composer.voiceMessage.retry")

                    Button(L10n.tr("Discard")) {
                        controller.discardPending()
                    }
                    .buttonStyle(.appleSecondary)
                    .controlSize(.small)
                    .accessibilityLabel(L10n.tr("Discard voice message"))
                    .accessibilityIdentifier("composer.voiceMessage.discard")
                } else {
                    Button {
                        controller.discardPending()
                    } label: {
                        Image(systemName: "xmark")
                    }
                    .buttonStyle(.plain)
                    .accessibilityLabel(L10n.tr("Dismiss"))
                    .accessibilityIdentifier("composer.voiceMessage.dismiss")
                    .help(L10n.tr("Dismiss"))
                }
            }
            .padding(.horizontal, 10)
            .padding(.vertical, 6)
            .background(
                (pending == nil ? Color.orange : Color.red).opacity(0.1),
                in: RoundedRectangle(cornerRadius: 8, style: .continuous)
            )
            .accessibilityElement(children: .contain)
            .accessibilityIdentifier("composer.voiceMessage.error")
        }
    }
}

private struct VoiceMessageLevelMeter: View {
    let level: Float

    var body: some View {
        let clamped = CGFloat(min(max(level.isFinite ? level : 0, 0), 1))
        GeometryReader { geo in
            ZStack(alignment: .leading) {
                Capsule().fill(Color.primary.opacity(0.12))
                Capsule()
                    .fill(Color.red.opacity(0.8))
                    .frame(width: max(4, geo.size.width * clamped))
            }
        }
    }
}
