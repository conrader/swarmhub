import SwiftUI
import SwarmHubCore

/// Full-screen iOS Browser Box Watch & Take Over viewer.
struct MobileBrowserBoxView: View {
    @Environment(\.dismiss) private var dismiss
    @Environment(\.scenePhase) private var scenePhase

    @State private var model: MobileBrowserBoxModel
    @State private var dismissedNote: String?

    init(bot: Bot, api: WorkspaceAPI, initialWaitingForPerson: BrowserBoxWaitingForPerson? = nil) {
        _model = State(initialValue: MobileBrowserBoxModel(
            botID: bot.id,
            botName: bot.name,
            api: api,
            initialWaitingForPerson: initialWaitingForPerson
        ))
    }

    var body: some View {
        VStack(spacing: 0) {
            topBar
            banners
            ZStack {
                Color(red: 20.0 / 255.0, green: 20.0 / 255.0, blue: 22.0 / 255.0)
                    .ignoresSafeArea(edges: .horizontal)
                contentArea
            }
            .frame(maxWidth: .infinity, maxHeight: .infinity)
            if showsBottomBar {
                bottomBar
            }
        }
        .background(Color(red: 20.0 / 255.0, green: 20.0 / 255.0, blue: 22.0 / 255.0))
        .preferredColorScheme(.dark)
        .task {
            await model.follow()
        }
        .onChange(of: scenePhase) { _, next in
            model.handleScenePhase(next)
        }
        .onDisappear {
            model.close()
        }
    }

    // MARK: - Top Bar

    private var topBar: some View {
        HStack(spacing: 10) {
            Button {
                model.close()
                dismiss()
            } label: {
                Image(systemName: "xmark")
                    .font(.system(size: 15, weight: .semibold))
                    .foregroundStyle(.white)
                    .frame(width: 32, height: 32)
                    .background(Color.white.opacity(0.12), in: Circle())
            }
            .accessibilityLabel("Close Browser Box")
            .accessibilityIdentifier("browserBox.close")

            VStack(alignment: .leading, spacing: 1) {
                Text(model.botName)
                    .font(.subheadline.weight(.semibold))
                    .foregroundStyle(.white)
                    .lineLimit(1)
                HStack(spacing: 5) {
                    Circle()
                        .fill(statusDotColor)
                        .frame(width: 7, height: 7)
                    Text(statusPillLabel)
                        .font(.caption2.weight(.medium))
                        .foregroundStyle(.white.opacity(0.8))
                        .lineLimit(1)
                }
            }

            Spacer(minLength: 8)

            Menu {
                Button {
                    Task { await model.reconnect() }
                } label: {
                    Label("Reconnect", systemImage: "arrow.clockwise")
                }

                if model.transport == .h264 {
                    Button {
                        model.requestFitToScreen()
                    } label: {
                        Label("Fit to Screen", systemImage: "arrow.up.left.and.arrow.down.right")
                    }
                }

                if model.state == .running || model.state == .starting {
                    Divider()
                    Button(role: .destructive) {
                        Task { await model.stop() }
                    } label: {
                        Label("Stop Browser Box", systemImage: "stop.circle")
                    }
                }

                Divider()
                Text("Transport: \(model.transport == .h264 ? "H.264" : "noVNC")")
            } label: {
                Image(systemName: "ellipsis.circle")
                    .font(.system(size: 20))
                    .foregroundStyle(.white)
                    .frame(width: 32, height: 32)
            }
            .accessibilityLabel("Browser Box Actions")
        }
        .padding(.horizontal, 12)
        .padding(.vertical, 8)
        .background(Color.black.opacity(0.65))
    }

    // MARK: - Banners

    @ViewBuilder
    private var banners: some View {
        if let wait = model.waitingForPerson, !model.isControlling {
            HStack(spacing: 8) {
                Image(systemName: "hand.raised.fill")
                    .foregroundStyle(.orange)
                Text(wait.reason?.isEmpty == false ? wait.reason! : "\(model.botName) is waiting for you to take over.")
                    .font(.caption)
                    .foregroundStyle(.white)
                    .lineLimit(2)
                Spacer(minLength: 4)
                if model.state == .running || model.state == .stopped {
                    Button("Take Over") {
                        Task { await model.open(control: true) }
                    }
                    .font(.caption.weight(.semibold))
                    .buttonStyle(.borderedProminent)
                    .controlSize(.mini)
                }
            }
            .padding(.horizontal, 12)
            .padding(.vertical, 7)
            .background(Color.orange.opacity(0.18))
        }

        if let note = model.note, note != dismissedNote {
            HStack(spacing: 8) {
                Image(systemName: "info.circle.fill")
                    .foregroundStyle(.blue)
                Text(note)
                    .font(.caption)
                    .foregroundStyle(.white)
                    .fixedSize(horizontal: false, vertical: true)
                Spacer(minLength: 4)
                Button {
                    dismissedNote = note
                } label: {
                    Image(systemName: "xmark")
                        .font(.caption2.weight(.semibold))
                        .foregroundStyle(.white.opacity(0.7))
                }
            }
            .padding(.horizontal, 12)
            .padding(.vertical, 7)
            .background(Color.blue.opacity(0.2))
        }

        if let bannerMessage = errorBannerMessage {
            HStack(spacing: 8) {
                Image(systemName: "exclamationmark.triangle.fill")
                    .foregroundStyle(.yellow)
                Text(bannerMessage)
                    .font(.caption)
                    .foregroundStyle(.white)
                    .fixedSize(horizontal: false, vertical: true)
                Spacer(minLength: 4)
                Button("Retry") {
                    Task { await model.reconnect() }
                }
                .font(.caption.weight(.semibold))
                .buttonStyle(.bordered)
                .controlSize(.mini)
            }
            .padding(.horizontal, 12)
            .padding(.vertical, 7)
            .background(Color.red.opacity(0.24))
        }
    }

    // MARK: - Main Canvas

    @ViewBuilder
    private var contentArea: some View {
        if model.chromeMode {
            ContentUnavailableView(
                "Using Chrome on Mac",
                systemImage: "macbook",
                description: Text("\(model.botName) is using Chrome mode on your Mac instead of the container Browser Box.")
            )
        } else if let state = model.state, state == .off || state == .unavailable || state == .unknownBot {
            ContentUnavailableView(
                "Browser Box Unavailable",
                systemImage: "globe",
                description: Text(state.label)
            )
        } else if model.state == .stopped && model.link == .idle {
            VStack(spacing: 14) {
                Image(systemName: "globe")
                    .font(.system(size: 42))
                    .foregroundStyle(.secondary)
                Text("Browser Box is Stopped")
                    .font(.headline)
                    .foregroundStyle(.white)
                Text("Start the browser to watch \(model.botName) or take over for logins and CAPTCHAs.")
                    .font(.subheadline)
                    .foregroundStyle(.secondary)
                    .multilineTextAlignment(.center)
                    .padding(.horizontal, 28)
                Button {
                    Task { await model.open(control: false) }
                } label: {
                    Label("Start Browser Box", systemImage: "play.fill")
                }
                .buttonStyle(.borderedProminent)
                .controlSize(.regular)
                .disabled(model.busy != nil)
            }
        } else {
            ZStack {
                if model.transport == .h264 {
                    MobileBrowserBoxNativeView(model: model)
                } else {
                    MobileBrowserBoxWebView(model: model)
                }

                if case .opening(let control) = model.link {
                    MobileBrowserBoxOpeningCard(
                        step: control ? .takingOver : (model.state == nil ? .checking : model.state == .running ? .connecting : .starting),
                        refresh: { await model.refreshWhileOpening() },
                        retry: { Task { await model.open(control: control) } }
                    )
                } else if let busy = model.busy {
                    VStack(spacing: 10) {
                        ProgressView().tint(.white)
                        Text(busy).font(.subheadline).foregroundStyle(.white)
                    }
                    .padding(.horizontal, 18)
                    .padding(.vertical, 14)
                    .background(.ultraThinMaterial, in: RoundedRectangle(cornerRadius: 12))
                } else if model.state == nil && model.problem == nil {
                    MobileBrowserBoxOpeningCard(
                        step: .checking,
                        refresh: {},
                        retry: { Task { await model.open(control: false) } }
                    )
                }
            }
        }
    }

    // MARK: - Bottom Bar

    private var showsBottomBar: Bool {
        guard !model.chromeMode else { return false }
        if let state = model.state, state == .off || state == .unavailable || state == .unknownBot {
            return false
        }
        return model.link != .idle || model.state == .running
    }

    private var bottomBar: some View {
        HStack(spacing: 10) {
            if model.isControlling {
                Button {
                    Task { await model.handBack() }
                } label: {
                    Label("Hand Back", systemImage: "hand.raised.slash.fill")
                        .font(.subheadline.weight(.semibold))
                }
                .buttonStyle(.borderedProminent)
                .tint(.orange)
                .controlSize(.small)
                .accessibilityIdentifier("browserBox.handBack")

                Spacer(minLength: 4)

                if model.transport == .h264 {
                    Button {
                        model.keyboardVisible.toggle()
                    } label: {
                        Image(systemName: model.keyboardVisible ? "keyboard.chevron.compact.down" : "keyboard")
                            .font(.system(size: 16, weight: .medium))
                    }
                    .buttonStyle(.bordered)
                    .tint(model.keyboardVisible ? .accentColor : .white)
                    .controlSize(.small)
                    .accessibilityLabel("Keyboard")

                    Button {
                        model.rightClickMode.toggle()
                    } label: {
                        Image(systemName: "computermouse.fill")
                            .font(.system(size: 15, weight: .medium))
                    }
                    .buttonStyle(.bordered)
                    .tint(model.rightClickMode ? .orange : .white)
                    .controlSize(.small)
                    .accessibilityLabel(model.rightClickMode ? "Right-Click Mode On" : "Right-Click Mode Off")
                }

                Button {
                    model.pasteFromClipboard()
                } label: {
                    Label("Paste", systemImage: "doc.on.clipboard")
                        .font(.caption.weight(.semibold))
                }
                .buttonStyle(.bordered)
                .tint(.white)
                .controlSize(.small)
            } else {
                Button {
                    Task { await model.open(control: true) }
                } label: {
                    Label("Take Over", systemImage: "hand.point.up.left.fill")
                        .font(.subheadline.weight(.semibold))
                }
                .buttonStyle(.borderedProminent)
                .controlSize(.small)
                .disabled(model.busy != nil || model.link == .opening(control: true) || !model.screenReachable)
                .accessibilityIdentifier("browserBox.takeOver")

                Spacer(minLength: 4)

                if model.transport == .h264 {
                    Button {
                        model.requestFitToScreen()
                    } label: {
                        Label("Fit", systemImage: "arrow.up.left.and.arrow.down.right")
                            .font(.caption.weight(.semibold))
                    }
                    .buttonStyle(.bordered)
                    .tint(.white)
                    .controlSize(.small)
                }
            }
        }
        .padding(.horizontal, 12)
        .padding(.vertical, 8)
        .background(Color.black.opacity(0.75))
    }

    // MARK: - Status Helpers

    private var statusPillLabel: String {
        switch model.link {
        case .controlling:
            return model.rightClickMode ? "Controlling · Right-Click" : "Controlling"
        case .watching:
            return "Watching"
        case .opening(let control):
            return control ? "Taking over…" : "Connecting…"
        case .conflict:
            return "In Use Elsewhere"
        case .ended:
            return "Disconnected"
        case .idle:
            if let state = model.state { return state.label }
            return model.problem != nil ? "Disconnected" : "Checking…"
        }
    }

    private var statusDotColor: Color {
        switch model.link {
        case .controlling: return .orange
        case .watching: return .green
        case .opening: return .blue
        case .conflict, .ended: return .yellow
        case .idle:
            if model.state == .running { return .green }
            if model.problem != nil { return .yellow }
            return .secondary
        }
    }

    private var errorBannerMessage: String? {
        switch model.link {
        case .conflict(let detail):
            return detail
        case .ended(let detail?):
            return detail
        default:
            return model.problem
        }
    }
}

/// What the Browser Box is doing while its picture is on the way: the step at once, after five seconds the
/// reason and a way to try again. It never only spins.
struct MobileBrowserBoxOpeningCard: View {
    enum Step: Equatable { case checking, starting, connecting, takingOver }
    let step: Step
    /// Asks the server for the box's state, so the step follows a cold start.
    let refresh: () async -> Void
    let retry: () -> Void
    @State private var waited = 0
    @State private var attempt = 0

    private var title: String {
        switch step {
        case .checking: "Checking the browser"
        case .starting: "Starting the browser"
        case .connecting: "Connecting"
        case .takingOver: "Taking over"
        }
    }

    private var reason: String {
        switch step {
        case .checking: "The server has not answered yet. The connection may be slow."
        case .starting: "The browser was off, so the server is starting it. This takes longer when the server is busy."
        case .connecting: "The browser is running, but its picture has not arrived yet. The connection may be slow."
        case .takingOver: "The server has not handed the browser over yet. The connection may be slow."
        }
    }

    var body: some View {
        let late = waited >= 5
        VStack(alignment: .leading, spacing: 8) {
            HStack(spacing: 8) {
                if !late { ProgressView().controlSize(.small).tint(.white) }
                Text(late ? "\(title) (\(waited) s)" : title)
                    .font(.system(size: 16, weight: .medium))
                    .monospacedDigit()
                    .foregroundStyle(Color(red: 0.94, green: 0.94, blue: 0.93))
            }
            if late {
                Text(reason)
                    .font(.system(size: 14))
                    .foregroundStyle(Color(red: 0.69, green: 0.69, blue: 0.66))
                    .fixedSize(horizontal: false, vertical: true)
                Button {
                    attempt += 1
                    retry()
                } label: {
                    Text("Try again")
                        .font(.system(size: 14, weight: .medium))
                        .foregroundStyle(.black)
                        .padding(.horizontal, 12)
                        .frame(minHeight: 44)
                        .background(Color(red: 0.94, green: 0.94, blue: 0.93), in: RoundedRectangle(cornerRadius: 7))
                }
                .buttonStyle(.plain)
            }
        }
        .padding(.horizontal, 16).padding(.vertical, 12)
        .frame(maxWidth: 320, alignment: .leading)
        .fixedSize(horizontal: !late, vertical: true)
        .background(Color(red: 0.165, green: 0.165, blue: 0.157), in: RoundedRectangle(cornerRadius: 14))
        .overlay { RoundedRectangle(cornerRadius: 14).strokeBorder(.white.opacity(0.12), lineWidth: 0.5) }
        .accessibilityElement(children: .contain)
        // A new try starts its own clock.
        .task(id: attempt) {
            waited = 0
            while !Task.isCancelled {
                try? await Task.sleep(for: .seconds(1))
                if Task.isCancelled { return }
                waited += 1
            }
        }
        // Apart from the clock: a server that hangs must not stop it.
        .task(id: attempt) {
            while !Task.isCancelled {
                try? await Task.sleep(for: .seconds(1))
                if Task.isCancelled { return }
                await refresh()
            }
        }
    }
}
