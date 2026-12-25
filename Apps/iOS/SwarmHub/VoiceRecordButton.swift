import SwiftUI

/// What lifting the finger does while the microphone is held.
enum VoiceHold: Equatable {
    case send
    case cancel

    /// How far left the finger moves before lifting it cancels.
    static let cancelDistance: CGFloat = 80

    init(moved: CGFloat) { self = moved <= -Self.cancelDistance ? .cancel : .send }
}

/// The round button beside the empty message box. A tap starts a recording that waits for Send or Cancel. Holding it
/// records until the finger lifts, which sends, or slides left first, which cancels.
struct VoiceRecordButton: View {
    /// A press this long is a hold. It starts recording while the finger is still down.
    static let holdDelay: Duration = .milliseconds(250)
    /// A hold let go sooner than this said nothing yet. It goes on as a tapped recording.
    static let shortestHold: Duration = .milliseconds(750)

    let isRecording: Bool
    let isEnabled: Bool
    @Binding var hold: VoiceHold?
    /// Starts a recording. The argument tells whether the finger is still down.
    let start: (Bool) -> Void
    let send: () -> Void
    let cancel: () -> Void

    @GestureState private var touching = false
    @State private var pressed = false
    @State private var heldSince: ContinuousClock.Instant?
    @State private var holdTask: Task<Void, Never>?

    var body: some View {
        Image(systemName: isRecording && hold == nil ? "arrow.up.circle.fill" : "mic.circle.fill")
            .font(.system(size: 30))
            .foregroundStyle(tint)
            .scaleEffect(hold == nil ? 1 : 1.5)
            .animation(.easeOut(duration: 0.15), value: hold)
            .frame(minWidth: 34, minHeight: 34)
            .contentShape(Rectangle())
            .gesture(press)
            .allowsHitTesting(isEnabled || isRecording)
            .onChange(of: touching) { _, touching in
                // An alert or a system gesture can take the touch away without ending it.
                if !touching { release() }
            }
            .accessibilityElement()
            .accessibilityAddTraits(.isButton)
            .accessibilityLabel(isRecording ? L10n.tr("Send voice message") : L10n.tr("Record voice message"))
            .accessibilityIdentifier(isRecording ? "chat.voiceSend" : "chat.voiceRecord")
            .accessibilityAction { isRecording ? send() : start(false) }
            .disabled(!isEnabled && !isRecording)
    }

    private var tint: Color {
        if hold == .cancel { return .secondary }
        if hold != nil { return .red }
        return isEnabled || isRecording ? .accentColor : .secondary.opacity(0.4)
    }

    private var press: some Gesture {
        // Global: the button moves with the keyboard, and that is not a slide of the finger.
        DragGesture(minimumDistance: 0, coordinateSpace: .global)
            .updating($touching) { _, touching, _ in touching = true }
            .onChanged { value in
                if !pressed {
                    pressed = true
                    if !isRecording { beginHoldAfterDelay() }
                }
                if heldSince != nil { hold = VoiceHold(moved: value.translation.width) }
            }
            .onEnded { value in
                let since = heldSince
                release()
                if let since {
                    if VoiceHold(moved: value.translation.width) == .cancel { cancel() }
                    else if since.duration(to: .now) >= Self.shortestHold { send() }
                } else {
                    isRecording ? send() : start(false)
                }
            }
    }

    private func beginHoldAfterDelay() {
        holdTask?.cancel()
        holdTask = Task {
            try? await Task.sleep(for: Self.holdDelay)
            guard !Task.isCancelled, pressed else { return }
            heldSince = .now
            hold = .send
            start(true)
        }
    }

    private func release() {
        holdTask?.cancel()
        holdTask = nil
        pressed = false
        heldSince = nil
        hold = nil
    }
}
