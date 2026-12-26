import AppKit
import SwiftUI

/// The one-click setup of the Browser Box, the same in the setup window, a bot's Browser view and Settings → Servers:
/// what it does and how much it downloads with "Set up", then how far it is, a failure with "Try again", or which bot
/// has the browser. `BrowserBoxSwitch` is its model everywhere; the setup itself runs at the server.
struct BrowserBoxSetup: View {
    @ObservedObject var model: BrowserBoxSwitch
    let server: HerdrServer
    let store: AppStore
    /// In Settings the switch starts the setup and the browser bot's picker is always there: only the progress and a
    /// failure are shown.
    var besideSwitch = false

    var body: some View {
        if model.settingUp {
            BrowserBoxInstallProgress(job: model.installing ? model.status?.installJob : nil, silent: model.installSilent)
        } else if let why = model.installFailure {
            failure(why)
        } else if !besideSwitch, let status = model.status {
            if status.enabled { holder } else if status.installsItself || status.canTurnOn { offer }
        }
    }

    private var offer: some View {
        VStack(alignment: .leading, spacing: 10) {
            Text(model.setupMessage).font(.callout).fixedSize(horizontal: false, vertical: true)
            Button(BrowserBoxSwitch.setupAction) { Task { await model.setUp() } }
                .buttonStyle(.appleProminent)
                .disabled(model.busy)
                .accessibilityLabel("Set up the browser")
                .accessibilityIdentifier("browserBox.setup")
        }
    }

    /// Which bot has the browser, and the way to give it to another. Nobody had to be chosen first.
    private var holder: some View {
        BrowserBotPicker(server: server, model: model).environmentObject(store)
    }

    private func failure(_ why: String) -> some View {
        VStack(alignment: .leading, spacing: 8) {
            Label(BrowserBoxSwitch.installFailed, systemImage: "exclamationmark.triangle.fill")
                .font(.callout.weight(.semibold)).foregroundStyle(.orange)
            Text(why).font(.callout).foregroundStyle(.secondary)
                .fixedSize(horizontal: false, vertical: true).textSelection(.enabled)
                .accessibilityIdentifier("browserBox.install.problem")
            Button("Try again") { Task { await model.retryInstall() } }
                .buttonStyle(.appleProminent)
                .controlSize(.small)
                .disabled(model.busy || model.checking || model.prepping)
                .accessibilityHint("Sets up what the browser needs and turns on the Browser Box.")
                .accessibilityIdentifier("browserBox.install.retry")
        }
    }
}

/// How far the server's setup is: a bar, the step in words and that it goes on without this view.
struct BrowserBoxInstallProgress: View {
    let job: HerdrClient.BrowserBoxServer.InstallJob?
    var silent = false

    var body: some View {
        let step = BrowserBoxSwitch.installProgress(job)
        let more = silent ? BrowserBoxSwitch.installNoAnswer : BrowserBoxSwitch.installContinues
        VStack(alignment: .leading, spacing: 6) {
            Group {
                if let fraction = job?.fraction { ProgressView(value: fraction) } else { ProgressView() }
            }
            .progressViewStyle(.linear)
            Text(step).font(.callout).monospacedDigit()
            Text(more).font(.callout).foregroundStyle(.secondary).fixedSize(horizontal: false, vertical: true)
        }
        .frame(maxWidth: .infinity, alignment: .leading)
        .accessibilityElement(children: .ignore)
        .accessibilityLabel("Setting up the browser")
        .accessibilityValue("\(step). \(more)")
        .accessibilityIdentifier("browserBox.install.progress")
    }
}

extension View {
    /// What every place with the setup needs around it: the switch's question, the readings of a running setup while
    /// this view can be seen, VoiceOver's announcements, and the app learning who has the browser once it is on.
    func browserBoxInstall(_ model: BrowserBoxSwitch, on server: HerdrServer, in store: AppStore) -> some View {
        modifier(BrowserBoxInstallFlow(model: model, server: server, store: store))
    }
}

private struct BrowserBoxInstallFlow: ViewModifier {
    @ObservedObject var model: BrowserBoxSwitch
    let server: HerdrServer
    let store: AppStore
    @State private var seen = false

    func body(content: Content) -> some View {
        content
            .confirmationDialog(BrowserBoxSwitch.installTitle,
                                isPresented: Binding(get: { model.confirmingInstall }, set: { model.confirmingInstall = $0 })) {
                Button(BrowserBoxSwitch.installConfirm) { Task { await model.confirmInstall() } }
                Button("Cancel", role: .cancel) { model.cancelInstall() }
            } message: {
                Text(model.installMessage)
            }
            .background(WindowSeenReader { seen = $0 })
            .task(id: seen && model.installing) { if seen { await model.followInstall() } }
            .onChange(of: model.installAnnouncement) { _, words in
                if seen, let words { AccessibilityNotification.Announcement(words).post() }
            }
            .onChange(of: model.justSetUp) { _, done in
                if done { Task { await store.refreshBrowserBoxHolder(on: server, force: true) } }
            }
    }
}

/// Whether the window around it can be seen. SwiftUI may keep the views of a closed Settings window, so their going
/// away is not enough to stop work that is only for the eye.
private struct WindowSeenReader: NSViewRepresentable {
    let changed: @MainActor (Bool) -> Void

    func makeNSView(context: Context) -> Reader {
        let view = Reader()
        view.changed = changed
        return view
    }

    func updateNSView(_ view: Reader, context: Context) { view.changed = changed }

    final class Reader: NSView {
        var changed: (@MainActor (Bool) -> Void)?
        private var seen = false

        override func viewDidMoveToWindow() {
            super.viewDidMoveToWindow()
            NotificationCenter.default.removeObserver(self)
            if let window {
                for name in [NSWindow.didChangeOcclusionStateNotification, NSWindow.willCloseNotification] {
                    NotificationCenter.default.addObserver(self, selector: #selector(look), name: name, object: window)
                }
            }
            look()
        }

        /// After the change: a closing window still counts as visible, and SwiftUI may be updating this view.
        @objc private func look() {
            Task { @MainActor [weak self] in
                guard let self else { return }
                let now = self.window.map { $0.isVisible && $0.occlusionState.contains(.visible) } ?? false
                guard now != self.seen else { return }
                self.seen = now
                self.changed?(now)
            }
        }
    }
}
